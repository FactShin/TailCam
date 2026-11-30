//! The plugin marketplace: browse a curated registry, install with
//! verification.
//!
//! Ported from `src/tailcam/plugins/market.py`. Plugins are single Python
//! files in `<config-dir>/plugins/`, installed by hand or from the registry.
//! The registry is a static `index.json` in which each entry pins the plugin
//! file's sha256. Installing means: download over HTTPS, verify size and
//! checksum, write atomically into the drop-in folder with a metadata
//! sidecar. Anything that does not match the registry never touches disk.
//!
//! Security model: plugins run with the app's full privileges; there is no
//! sandbox. The defences are curation (a reviewed, checksum-pinned
//! registry), verification (the checks above) and explicit user action
//! (nothing installs or runs without a click). A private registry can be
//! used by pointing `plugins.registry_url` elsewhere.
//!
//! Nothing here touches the network itself: the caller passes the function
//! that downloads, so the command line and the server share one copy of the
//! checks.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const INDEX_TIMEOUT: Duration = Duration::from_secs(15);
pub const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// A single-file plugin has no business being bigger.
pub const MAX_PLUGIN_BYTES: usize = 1_000_000;
/// Far more than any real registry index.
pub const MAX_INDEX_BYTES: usize = 8_000_000;
pub const META_SUFFIX: &str = ".meta.json";

/// Download `url`, giving up after the timeout. At most `limit + 1` bytes
/// are returned, so a caller can tell "too large" without reading it all.
pub type Fetch<'a> = &'a dyn Fn(&str, Duration, usize) -> Result<Vec<u8>, String>;

/// `^[a-z0-9][a-z0-9_-]*$`, or without the hyphen for a file stem.
fn plain_name(text: &str, hyphen: bool) -> bool {
    let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    text.chars().next().is_some_and(ok)
        && text.chars().all(|c| ok(c) || c == '_' || (hyphen && c == '-'))
}

pub fn valid_id(id: &str) -> bool {
    plain_name(id, true)
}

/// `^[a-z0-9][a-z0-9_]*\.py$`
pub fn valid_file(file: &str) -> bool {
    file.strip_suffix(".py").is_some_and(|stem| plain_name(stem, false))
}

/// One registry entry.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MarketPlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// File name inside the registry's `plugins/` directory.
    pub file: String,
    pub sha256: String,
    /// Absolute download URL.
    pub url: String,
    pub author: String,
    /// `ai`, `notification`, `event` or `other`.
    pub kinds: Vec<String>,
    pub homepage: String,
    /// A settings snippet users paste into config.toml.
    pub settings_example: String,
    pub min_tailcam: String,
}

/// A JSON value as the text Python's `str()` gives for it.
fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

/// A value that counts as given: not missing, null, empty or zero.
fn given<'a>(entry: &'a Value, key: &str) -> Option<&'a Value> {
    entry.get(key).filter(|value| match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Bool(true) => true,
    })
}

/// Read the registry. One bad entry rejects the whole index: a registry that
/// is partly wrong is not a registry to install from.
pub fn parse_index(raw: &Value, index_url: &str) -> Result<Vec<MarketPlugin>, String> {
    let base = index_url.rsplit_once('/').map_or(index_url, |(base, _)| base);
    let raw = raw.as_object().ok_or("the index is not a JSON object")?;
    let entries = match raw.get("plugins") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(entries)) => entries,
        Some(_) => return Err("'plugins' is not a list".to_string()),
    };
    let mut plugins = Vec::new();
    for entry in entries {
        if !entry.is_object() {
            return Err("a plugin entry is not an object".to_string());
        }
        let required = |key: &str| entry.get(key).map(text).ok_or(format!("'{key}'"));
        let (id, file) = (required("id")?, required("file")?);
        if !valid_id(&id) || !valid_file(&file) {
            return Err(format!("bad id/file for plugin '{id}'"));
        }
        let sha256 = required("sha256")?.to_lowercase();
        if sha256.len() != 64 || !sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(format!("bad sha256 for plugin '{id}'"));
        }
        let url = given(entry, "url").map_or_else(|| format!("{base}/plugins/{file}"), text);
        if !url.starts_with("https://") {
            return Err(format!("non-https url for plugin '{id}'"));
        }
        let optional = |key: &str| given(entry, key).map(text).unwrap_or_default();
        let kinds = given(entry, "kinds")
            .and_then(Value::as_array)
            .map(|kinds| kinds.iter().map(text).collect())
            .unwrap_or_default();
        plugins.push(MarketPlugin {
            name: given(entry, "name").map_or_else(|| id.clone(), text),
            version: given(entry, "version").map_or_else(|| "0".to_string(), text),
            description: optional("description"),
            author: optional("author"),
            kinds,
            homepage: optional("homepage"),
            settings_example: optional("settings_example"),
            min_tailcam: optional("min_tailcam"),
            id,
            file,
            sha256,
            url,
        });
    }
    Ok(plugins)
}

/// Fetch and read the registry index.
pub fn fetch_index(registry_url: &str, fetch: Fetch) -> Result<Vec<MarketPlugin>, String> {
    let url = registry_url.trim();
    if !url.starts_with("https://") {
        return Err("registry_url must be https://".to_string());
    }
    let unreachable = |reason: String| {
        tracing::warn!("plugin registry fetch failed: {reason}");
        format!("registry unreachable: {reason}")
    };
    let body = fetch(url, INDEX_TIMEOUT, MAX_INDEX_BYTES).map_err(unreachable)?;
    if body.len() > MAX_INDEX_BYTES {
        return Err("registry index invalid: the index is implausibly large".to_string());
    }
    let raw: Value = serde_json::from_slice(&body).map_err(|err| unreachable(err.to_string()))?;
    parse_index(&raw, url).map_err(|reason| format!("registry index invalid: {reason}"))
}

/// A drop-in on disk (marketplace-installed or hand-dropped).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DropIn {
    /// File stem: what the disabled list and uninstall use.
    pub id: String,
    pub file: String,
    /// From the sidecar; empty for hand-dropped files.
    pub version: String,
    pub sha256: String,
    /// `market` or `manual`.
    pub source: String,
    /// Registry id when installed from the marketplace.
    pub market_id: String,
    pub enabled: bool,
    /// A newer version in the registry, if any.
    pub update_available: String,
}

/// Describe one drop-in file. `catalog` is the registry as last fetched; it
/// is only used to say whether a newer version exists.
pub fn dropin(dir: &Path, file: &str, disabled: &[String], catalog: &[MarketPlugin]) -> DropIn {
    let id = file.strip_suffix(".py").unwrap_or(file).to_string();
    let meta = std::fs::read(dir.join(format!("{file}{META_SUFFIX}")))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .filter(Value::is_object);
    let field =
        |key: &str| meta.as_ref().and_then(|meta| given(meta, key)).map(text).unwrap_or_default();
    let (version, market_id) = (field("version"), field("market_id"));
    let update_available = catalog
        .iter()
        .find(|plugin| !market_id.is_empty() && plugin.id == market_id)
        .filter(|plugin| plugin.version != version)
        .map(|plugin| plugin.version.clone())
        .unwrap_or_default();
    DropIn {
        enabled: !disabled.contains(&id),
        sha256: field("sha256"),
        source: if meta.is_some() { "market" } else { "manual" }.to_string(),
        version,
        market_id,
        update_available,
        id,
        file: file.to_string(),
    }
}

/// Every drop-in on disk, with marketplace metadata when present. Files
/// whose name starts with an underscore are not plugins.
pub fn dropins(dir: &Path, disabled: &[String], catalog: &[MarketPlugin]) -> Vec<DropIn> {
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.ends_with(".py") && !name.starts_with('_'))
        .filter(|name| dir.join(name).is_file())
        .collect();
    files.sort();
    files.iter().map(|file| dropin(dir, file, disabled, catalog)).collect()
}

pub fn sha256_hex(payload: &[u8]) -> String {
    Sha256::digest(payload).iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// Download, verify and install one plugin from `catalog`. Every failure is
/// a readable reason, and nothing partial is left on disk.
pub fn install(
    catalog: &[MarketPlugin],
    dir: &Path,
    disabled: &[String],
    plugin_id: &str,
    fetch: Fetch,
) -> Result<DropIn, String> {
    let entry = catalog
        .iter()
        .find(|plugin| plugin.id == plugin_id)
        .ok_or_else(|| format!("plugin '{plugin_id}' is not in the registry"))?;
    let payload = fetch(&entry.url, DOWNLOAD_TIMEOUT, MAX_PLUGIN_BYTES)
        .map_err(|reason| format!("download failed: {reason}"))?;
    if payload.len() > MAX_PLUGIN_BYTES {
        return Err("plugin file is larger than the 1 MB limit".to_string());
    }
    if sha256_hex(&payload) != entry.sha256 {
        return Err("checksum mismatch — the downloaded file does not match the registry \
                    entry, refusing to install"
            .to_string());
    }
    // 1.x also compiled the file as a syntax check. That needs a Python
    // interpreter; the pinned checksum is what decides whether this is the
    // reviewed file.
    if let Err(err) = std::str::from_utf8(&payload) {
        return Err(format!("plugin file is not valid Python: {err}"));
    }

    let failed = |err: std::io::Error| format!("could not write to {}: {err}", dir.display());
    std::fs::create_dir_all(dir).map_err(failed)?;
    let destination = dir.join(&entry.file);
    let part = dir.join(format!("{}.part", entry.file));
    let written =
        std::fs::write(&part, &payload).and_then(|()| std::fs::rename(&part, &destination));
    if let Err(err) = written {
        let _ = std::fs::remove_file(&part);
        return Err(failed(err));
    }
    let meta = json!({
        "market_id": entry.id,
        "version": entry.version,
        "sha256": entry.sha256,
        "url": entry.url,
        "installed_ts": now(),
    });
    let meta = serde_json::to_string_pretty(&meta).unwrap_or_default();
    std::fs::write(dir.join(format!("{}{META_SUFFIX}", entry.file)), meta).map_err(failed)?;
    tracing::info!("installed plugin {} v{} ({})", entry.id, entry.version, entry.file);
    Ok(dropin(dir, &entry.file, disabled, catalog))
}

/// Remove a drop-in plugin file and its sidecar by file stem. Refuses
/// anything that is not a plain name inside the drop-in folder. `Ok(false)`
/// when there is no such plugin.
pub fn uninstall(dir: &Path, stem: &str) -> Result<bool, String> {
    if !valid_id(stem) {
        return Err("invalid plugin id".to_string());
    }
    let target = dir.join(format!("{stem}.py"));
    if !target.is_file() {
        return Ok(false);
    }
    std::fs::remove_file(&target)
        .map_err(|err| format!("could not delete {}: {err}", target.display()))?;
    let _ = std::fs::remove_file(dir.join(format!("{stem}.py{META_SUFFIX}")));
    tracing::info!("uninstalled plugin {stem}");
    Ok(true)
}

/// A marketplace plugin this build runs itself, with no Python.
///
/// The installed file stays what switches the plugin on, exactly as in 1.x:
/// install it, disable it or remove it from the Plugins page. What runs is
/// the code in this binary, and only while the file on disk is byte for byte
/// a published release. An edited copy is somebody's own plugin, and is left
/// to the Python add-on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Native {
    /// The file stem, which is also the registry id.
    pub id: &'static str,
    pub name: &'static str,
    /// "ai" | "notification" | "other"
    pub kind: &'static str,
    pub description: &'static str,
    pub version: &'static str,
    /// The SHA-256 of every published release of the file.
    releases: &'static [&'static str],
}

pub const NATIVE: [Native; 4] = [
    Native {
        id: "event_logger",
        name: "Motion event logger",
        kind: "other",
        description: "Append every motion event to a JSONL file for automation/analysis — also \
                      the reference example for building event-hook plugins.",
        version: "1.0.0",
        releases: &["d1817c75a3d823c329bdad64c56da1c930fb0a979a24e35f1558f4e75d2de0a8"],
    },
    Native {
        id: "ntfy_notifier",
        name: "ntfy push notifications",
        kind: "notification",
        description: "Native phone push via ntfy.sh (or self-hosted ntfy) — no accounts needed.",
        version: "1.0.0",
        releases: &["1a520c104e20fb5fad481c734cfb4aeac378fe37be830c8ab98dbd68bf13a3e3"],
    },
    Native {
        id: "openai_analyzer",
        name: "OpenAI-compatible analyzer",
        kind: "ai",
        description: "Label motion events with any OpenAI-compatible vision endpoint — OpenAI, \
                      OpenRouter, LM Studio, llama.cpp, vLLM, or Ollama's /v1.",
        version: "1.0.0",
        releases: &["96ffd59c8a316711d234b911bb142fbcd5f5c4ca302d1908b6e6748fca7cba9e"],
    },
    Native {
        id: "slack_notifier",
        name: "Slack notifications",
        kind: "notification",
        description: "Send motion/offline/training alerts to a Slack channel via incoming \
                      webhook.",
        version: "1.0.0",
        releases: &["e877c37ab58e1d408462f4bdc4bfd1cceba59c08e0088338f6b7e62e76f8996d"],
    },
];

/// The built-in implementation that stands in for the drop-in `file`, when
/// that file is an unmodified published plugin.
pub fn native_for(dir: &Path, file: &str) -> Option<&'static Native> {
    let native = NATIVE.iter().find(|native| file.strip_suffix(".py") == Some(native.id))?;
    let payload = std::fs::read(dir.join(file)).ok()?;
    if payload.len() > MAX_PLUGIN_BYTES {
        return None;
    }
    let digest = sha256_hex(&payload);
    native.releases.contains(&digest.as_str()).then_some(native)
}

/// The plugins that are installed, enabled and run by this build, in file
/// order.
pub fn native_active(dir: &Path, disabled: &[String]) -> Vec<&'static Native> {
    dropins(dir, disabled, &[])
        .iter()
        .filter(|dropin| dropin.enabled)
        .filter_map(|dropin| native_for(dir, &dropin.file))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn an_entry_carries_what_the_dashboard_shows() {
        let raw = json!({"plugins": [{
            "id": "ntfy", "file": "ntfy_notifier.py", "sha256": SHA, "name": "ntfy alerts",
            "version": "1.2.0", "description": "Push alerts", "author": "someone",
            "kinds": ["notification"], "homepage": "https://example.org",
            "settings_example": "[plugins.ntfy]\ntopic = \"cams\"",
        }, {"id": "bare", "file": "bare.py", "sha256": SHA}]});
        let parsed = parse_index(&raw, "https://plugins.example/market/index.json").unwrap();
        assert_eq!(parsed[0].name, "ntfy alerts");
        assert_eq!(parsed[0].kinds, ["notification"]);
        assert!(parsed[0].settings_example.starts_with("[plugins.ntfy]"));
        // What is left out falls back as 1.x did.
        let bare = &parsed[1];
        assert_eq!((bare.name.as_str(), bare.version.as_str()), ("bare", "0"));
        assert_eq!(bare.url, "https://plugins.example/market/plugins/bare.py");
        assert!(bare.kinds.is_empty() && bare.author.is_empty());
    }

    #[test]
    fn a_newer_registry_version_is_reported() {
        let dir = std::env::temp_dir().join(format!("tailcam-plugins-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("ntfy_notifier.py"), "x = 1\n").unwrap();
        std::fs::write(
            dir.join("ntfy_notifier.py.meta.json"),
            r#"{"market_id": "ntfy", "version": "1.0.0", "sha256": "abc"}"#,
        )
        .unwrap();
        std::fs::write(dir.join("by_hand.py"), "x = 1\n").unwrap();
        std::fs::write(dir.join("_private.py"), "x = 1\n").unwrap();
        let catalog =
            vec![MarketPlugin { id: "ntfy".into(), version: "1.2.0".into(), ..Default::default() }];
        let found = dropins(&dir, &["by_hand".to_string()], &catalog);
        assert_eq!(
            found.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            ["by_hand", "ntfy_notifier"]
        );
        let (manual, market) = (&found[0], &found[1]);
        assert_eq!((manual.source.as_str(), manual.enabled), ("manual", false));
        assert_eq!((market.source.as_str(), market.enabled), ("market", true));
        assert_eq!(market.update_available, "1.2.0");
        assert_eq!(market.sha256, "abc");
        // Same version in the registry: nothing to update.
        let current =
            vec![MarketPlugin { id: "ntfy".into(), version: "1.0.0".into(), ..Default::default() }];
        assert_eq!(dropins(&dir, &[], &current)[1].update_available, "");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_published_plugin_runs_natively_and_an_edited_one_does_not() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../marketplace/plugins");
        let dir = std::env::temp_dir().join(format!("tailcam-plugins-{:x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        for native in &NATIVE {
            let file = format!("{}.py", native.id);
            // A checkout on Windows may have rewritten the line endings.
            let published =
                std::fs::read_to_string(repo.join(&file)).unwrap().replace("\r\n", "\n");
            std::fs::write(dir.join(&file), published).unwrap();
            assert_eq!(native_for(&dir, &file), Some(native), "{file}");
        }
        let active = native_active(&dir, &["slack_notifier".to_string()]);
        let ids: Vec<&str> = active.iter().map(|native| native.id).collect();
        assert_eq!(ids, ["event_logger", "ntfy_notifier", "openai_analyzer"]);

        let mut edited = std::fs::read(dir.join("ntfy_notifier.py")).unwrap();
        edited.extend_from_slice(b"\n# mine\n");
        std::fs::write(dir.join("ntfy_notifier.py"), edited).unwrap();
        assert_eq!(native_for(&dir, "ntfy_notifier.py"), None);
        // Somebody's own plugin has no built-in counterpart.
        std::fs::write(dir.join("mine.py"), b"print('hi')\n").unwrap();
        assert_eq!(native_for(&dir, "mine.py"), None);
        assert_eq!(native_active(&dir, &[]).len(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
