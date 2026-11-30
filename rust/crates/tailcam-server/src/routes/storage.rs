//! Where recordings are saved: the storage settings page, the folder picker
//! behind it, and the update check.
//!
//! Ported from `src/tailcam/web/routes_api.py`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;
use tailcam_core::{disk, hostinfo};

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::validate::{float, int, text, Fields, Problems};

/// A fleet node as a place recordings could be sent.
#[derive(Serialize, Clone)]
struct StorageNodeInfo {
    /// `local` or the peer's key.
    node_key: String,
    host: String,
    online: bool,
    media_dir: String,
    disk_total: u64,
    disk_free: u64,
    version: Option<String>,
    storage_enabled: Option<bool>,
}

#[derive(Serialize)]
struct StorageInfo {
    storage_enabled: bool,
    media_dir: String,
    custom_dir: String,
    is_default: bool,
    writable: bool,
    disk_total: u64,
    disk_free: u64,
    disk_used: u64,
    media_bytes: i64,
    media_count: i64,
    timelapse_bytes: i64,
    node: String,
    node_online: bool,
    node_error: String,
    nodes: Vec<StorageNodeInfo>,
    low_power_host: bool,
    auto_record: bool,
    record_tail_seconds: f64,
    retention_enabled: bool,
    max_gb: f64,
    max_age_days: i64,
}

fn local_info(ctx: &AppContext) -> Result<StorageInfo, ApiError> {
    let resolved = ctx.paths.media_dir();
    // The nearest existing ancestor gives the disk figures and the answer to
    // "writable?". A read must never create directories or write a probe:
    // that would materialize an unmounted mount point on the root disk.
    let probe = disk::nearest_existing(&resolved);
    let usage = disk::usage(&probe).unwrap_or_default();
    let route = ctx.capture.status(ctx);
    let config = ctx.config.read();
    let custom = config.storage.media_dir.trim().to_string();
    Ok(StorageInfo {
        storage_enabled: ctx.has_role("storage"),
        media_dir: resolved.display().to_string(),
        is_default: custom.is_empty(),
        custom_dir: custom,
        writable: disk::writable(&probe),
        disk_total: usage.total,
        disk_free: usage.free,
        disk_used: usage.used,
        media_bytes: ctx.store.total_media_bytes()?,
        media_count: ctx.store.count_media()?,
        timelapse_bytes: ctx.store.total_timelapse_bytes()?,
        node: route.node,
        node_online: route.node_online,
        node_error: route.error,
        nodes: Vec::new(),
        low_power_host: hostinfo::is_low_power(),
        auto_record: config.motion.auto_record,
        record_tail_seconds: config.motion.record_tail_seconds,
        retention_enabled: config.retention.enabled,
        max_gb: config.retention.max_gb,
        max_age_days: config.retention.max_age_days,
    })
}

/// This node and every peer, with their free disk, for the storage-node picker.
async fn nodes(ctx: &AppContext, local: &StorageInfo) -> Vec<StorageNodeInfo> {
    let mut nodes = vec![StorageNodeInfo {
        node_key: "local".to_string(),
        host: ctx.local_host.clone(),
        online: true,
        media_dir: local.media_dir.clone(),
        disk_total: local.disk_total,
        disk_free: local.disk_free,
        version: Some(tailcam_core::VERSION.to_string()),
        storage_enabled: Some(ctx.has_role("storage")),
    }];
    let peers = ctx.cluster.peers().await;
    let mut remote = ctx.cluster.remote_json("/api/storage", &[]).await;
    for peer in peers {
        let data = remote.remove(&peer.key);
        let number = |key: &str| {
            data.as_ref().and_then(|data| data.get(key)).and_then(|v| v.as_u64()).unwrap_or(0)
        };
        nodes.push(StorageNodeInfo {
            online: peer.online && data.as_ref().is_some_and(|data| !data.is_empty()),
            media_dir: data
                .as_ref()
                .and_then(|data| data.get("media_dir"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            disk_total: number("disk_total"),
            disk_free: number("disk_free"),
            storage_enabled: data
                .as_ref()
                .and_then(|data| data.get("storage_enabled"))
                .and_then(|v| v.as_bool()),
            node_key: peer.key,
            host: peer.host,
            version: peer.version,
        });
    }
    nodes
}

async fn blocking<T: Send + 'static>(
    ctx: &Arc<AppContext>,
    work: impl FnOnce(&AppContext) -> T + Send + 'static,
) -> Result<T, ApiError> {
    let ctx = ctx.clone();
    tokio::task::spawn_blocking(move || work(&ctx)).await.map_err(ApiError::internal)
}

/// `GET /api/storage`: where media is saved, disk usage, motion clips, the
/// retention budget and (unless `scope=local`) every node's disk.
pub async fn info(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let problems = Problems::new();
    let scope =
        Fields::query(&req, &problems).str_or("scope", "all", text().pattern("^(all|local)$"));
    problems.finish()?;
    let mut info = blocking(&ctx, local_info).await??;
    if scope == "all" {
        info.nodes = nodes(&ctx, &info).await;
    }
    Ok(reply(&info))
}

/// `POST /api/storage`: set the save folder (checked by writing to it), the
/// storage node, motion clips and retention. A blank folder returns to the
/// default location; a blank node saves on this device.
pub async fn update(ctx: Arc<AppContext>, req: Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(&req, &problems)?;
    let media_dir = body.opt_str("media_dir", text());
    let node = body.opt_str("node", text().max(300));
    let auto_record = body.opt_bool("auto_record");
    let record_tail = body.opt_float("record_tail_seconds", float());
    let retention_enabled = body.opt_bool("retention_enabled");
    let max_gb = body.opt_float("max_gb", float());
    let max_age_days = body.opt_int("max_age_days", int());
    problems.finish()?;

    let node = match node {
        Some(node) => {
            let mut node = node.trim().to_string();
            if node.eq_ignore_ascii_case("local")
                || node.to_lowercase() == ctx.local_host.to_lowercase()
            {
                node.clear();
            }
            if !node.is_empty() && ctx.resolve_node_base(&node).is_none() {
                ctx.cluster.refresh(true).await;
                if ctx.resolve_node_base(&node).is_none() {
                    return Err(ApiError::bad_request(format!(
                        "'{node}' is not a TailCam node visible on the tailnet"
                    )));
                }
            }
            Some(node)
        }
        None => None,
    };
    blocking(&ctx, move |ctx| -> Result<(), ApiError> {
        let folder = match media_dir.as_deref().map(str::trim) {
            Some("") => Some(String::new()),
            Some(given) => {
                let target = tailcam_core::paths::expand_user(given);
                if !target.is_absolute() {
                    // A relative path would be resolved against whatever
                    // directory the service starts in next time.
                    return Err(ApiError::bad_request(format!(
                        "'{given}' must be an absolute path (e.g. /mnt/usb/tailcam)"
                    )));
                }
                if !disk::prove_writable(&target) {
                    return Err(ApiError::bad_request(format!(
                        "Cannot create or write to '{given}'"
                    )));
                }
                Some(target.display().to_string())
            }
            None => None,
        };
        let mut config = ctx.config.write();
        if let Some(node) = node {
            config.storage.node = node;
        }
        if let Some(folder) = folder {
            ctx.paths.set_media_override(&folder);
            config.storage.media_dir = folder;
        }
        if let Some(auto_record) = auto_record {
            config.motion.auto_record = auto_record;
        }
        if let Some(seconds) = record_tail {
            config.motion.record_tail_seconds = seconds.max(0.0);
        }
        if let Some(enabled) = retention_enabled {
            config.retention.enabled = enabled;
        }
        if let Some(max_gb) = max_gb {
            config.retention.max_gb = max_gb.max(0.1);
        }
        if let Some(days) = max_age_days {
            config.retention.max_age_days = days.max(1);
        }
        config.save().map_err(ApiError::internal)
    })
    .await??;
    let mut info = blocking(&ctx, local_info).await??;
    info.nodes = nodes(&ctx, &info).await;
    Ok(reply(&info))
}

// -- the folder picker -------------------------------------------------------

#[derive(Serialize, Clone, PartialEq, Debug)]
struct FsEntry {
    name: String,
    path: String,
    writable: bool,
}

#[derive(Serialize)]
struct FsBrowseInfo {
    /// The resolved folder being listed; empty for the list of starting points.
    path: String,
    parent: Option<String>,
    exists: bool,
    writable: bool,
    disk_total: u64,
    disk_free: u64,
    entries: Vec<FsEntry>,
    /// Home, the default media folder, and mounted drives.
    roots: Vec<FsEntry>,
    error: String,
}

fn subfolders(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    found.sort();
    found
}

/// Sensible places to start: home, the default media folder, mounted drives.
fn roots(ctx: &AppContext) -> Vec<FsEntry> {
    let mut candidates = vec![tailcam_core::paths::expand_user("~"), ctx.paths.default_media_dir()];
    if cfg!(windows) {
        candidates.extend(
            ('A'..='Z')
                .map(|letter| PathBuf::from(format!("{letter}:\\")))
                .filter(|drive| drive.exists()),
        );
    } else {
        candidates.push(PathBuf::from("/"));
        for base in ["/media", "/mnt", "/Volumes", "/srv", "/run/media"] {
            let mounted = subfolders(Path::new(base));
            if base == "/run/media" {
                // /run/media/<user>/<drive>
                let drives: Vec<PathBuf> =
                    mounted.iter().flat_map(|user| subfolders(user)).collect();
                candidates.extend(mounted);
                candidates.extend(drives);
            } else {
                candidates.extend(mounted);
            }
        }
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for candidate in candidates {
        let resolved = disk::resolve(&candidate).display().to_string();
        if seen.contains(&resolved) || !candidate.exists() {
            continue;
        }
        seen.push(resolved.clone());
        let name =
            candidate.file_name().and_then(|name| name.to_str()).filter(|name| !name.is_empty());
        out.push(FsEntry {
            name: name.map_or_else(|| resolved.clone(), str::to_string),
            path: resolved,
            writable: disk::writable(&candidate),
        });
    }
    out
}

/// `GET /api/fs/browse`: the sub-folders of a folder on this node (folders
/// only, never file contents), so a save location can be picked without
/// typing a path from memory, including on a remote node through the proxy.
pub fn browse(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let path = query.str_or("path", "", text().max(4096));
    let show_hidden = query.bool_or("show_hidden", false);
    problems.finish()?;

    let empty = |path: String, parent: Option<String>, exists: bool, error: &str| FsBrowseInfo {
        path,
        parent,
        exists,
        writable: false,
        disk_total: 0,
        disk_free: 0,
        entries: Vec::new(),
        roots: roots(ctx),
        error: error.to_string(),
    };
    if path.trim().is_empty() {
        return Ok(reply(&empty(String::new(), None, true, "")));
    }
    let target = tailcam_core::paths::expand_user(&path);
    if !target.is_absolute() {
        return Ok(reply(&empty(path, None, false, "path must be absolute")));
    }
    let target = disk::resolve(&target);
    let shown = target.display().to_string();
    let parent = target
        .parent()
        .filter(|parent| *parent != target)
        .map(|parent| parent.display().to_string());
    if !target.exists() {
        return Ok(reply(&empty(
            shown,
            parent,
            false,
            "folder does not exist (it will be created when set)",
        )));
    }
    if !target.is_dir() {
        return Ok(reply(&empty(shown, parent, false, "not a folder")));
    }
    let Ok(listing) = std::fs::read_dir(&target) else {
        return Ok(reply(&empty(shown, parent, true, "permission denied")));
    };
    let mut entries: Vec<FsEntry> = listing
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            ((show_hidden || !name.starts_with('.')) && path.is_dir()).then(|| FsEntry {
                name,
                writable: disk::writable(&path),
                path: path.display().to_string(),
            })
        })
        .collect();
    entries.sort_by_key(|entry| entry.name.to_lowercase());
    let usage = disk::usage(&target).unwrap_or_default();
    Ok(reply(&FsBrowseInfo {
        path: shown,
        parent,
        exists: true,
        writable: disk::writable(&target),
        disk_total: usage.total,
        disk_free: usage.free,
        entries,
        roots: roots(ctx),
        error: String::new(),
    }))
}

/// How long a successful lookup of the latest release is reused: the
/// dashboard asks on every load, and the release list must not be hammered.
const UPDATE_CACHE: std::time::Duration = std::time::Duration::from_secs(3600);

/// The latest released version, or `None` if it cannot be found out.
fn latest_version(ctx: &AppContext) -> Option<String> {
    static CACHE: parking_lot::Mutex<Option<(std::time::Instant, String)>> =
        parking_lot::Mutex::new(None);
    if let Some((at, version)) = CACHE.lock().as_ref() {
        if at.elapsed() < UPDATE_CACHE {
            return Some(version.clone());
        }
    }
    let http = &ctx.ai.http;
    let body: Result<bytes::Bytes, reqwest::Error> = http.block(async {
        let request = http
            .downloads
            .get(tailcam_core::update::LATEST_RELEASE_URL)
            .header("User-Agent", concat!("tailcam/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(6));
        request.send().await?.error_for_status()?.bytes().await
    });
    let version = tailcam_core::update::Release::parse(&body.ok()?).ok()?.version;
    // Only a successful lookup is remembered.
    *CACHE.lock() = Some((std::time::Instant::now(), version.clone()));
    Some(version)
}

/// `GET /api/update`: whether a newer release exists, for the dashboard's
/// banner.
pub fn update_check(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let latest = latest_version(ctx);
    let available = latest
        .as_deref()
        .is_some_and(|latest| tailcam_core::update::newer(latest, tailcam_core::VERSION));
    Ok(reply(&serde_json::json!({
        "current": tailcam_core::VERSION,
        "latest": latest,
        "available": available,
    })))
}
