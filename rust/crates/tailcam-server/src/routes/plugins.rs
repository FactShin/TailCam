//! Plugins: what is built in, and the marketplace for drop-in files:
//! `/api/plugins...`.
//!
//! Ported from `src/tailcam/web/routes_api.py`. Drop-in plugins are Python
//! files, installed, listed, enabled and removed with the same checks as
//! 1.x. The four published ones (ntfy, Slack, the motion event log and the
//! OpenAI-compatible analyzer) are part of this binary: while the published
//! file is installed and enabled, the built-in code does its job, with the
//! same settings. Any other plugin is Python that this build cannot run; it
//! is kept on disk for the Python add-on, and the responses say so.

use std::time::{Duration, Instant};

use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use tailcam_ai::OpenAiEndpoint;
use tailcam_core::plugins::{self, DropIn, MarketPlugin, Native};
use tailcam_notify::plugins::setting;
use tailcam_notify::{
    builtin_channels, plugin_info, EventLogger, NotificationChannel, NtfyChannel, PluginSettings,
    SlackChannel,
};

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::validate::{text, Fields, Problems};

/// Fetch the registry index again at most this often.
const CACHE_TTL: Duration = Duration::from_secs(600);

/// Why a plugin that is installed and enabled is not running.
const NEEDS_PYTHON: &str = "a Python plugin, which needs the Python add-on to run. That add-on \
                            is not part of this build yet; the file is kept for it";

#[derive(Default)]
struct Cache {
    plugins: Option<Vec<MarketPlugin>>,
    fetched: Option<Instant>,
    error: String,
}

/// The registry as last fetched, and which installed plugins this build is
/// running.
#[derive(Default)]
pub struct Market {
    cache: Mutex<Cache>,
    active: RwLock<Vec<&'static Native>>,
}

/// `[plugins.settings.<name>]` as it is right now, so a saved setting takes
/// effect on the next alert.
fn settings(ctx: &AppContext) -> PluginSettings {
    let config = ctx.config.clone();
    Arc::new(move |name| match config.read().plugins.settings.get(name) {
        Some(toml::Value::Table(table)) => table.clone(),
        _ => toml::Table::new(),
    })
}

/// The OpenAI-compatible endpoint from `[plugins.settings.openai_analyzer]`.
fn openai_endpoint(table: &toml::Table) -> OpenAiEndpoint {
    let or = |value: String, fallback: &str| {
        if value.is_empty() {
            fallback.to_string()
        } else {
            value
        }
    };
    let defaults = OpenAiEndpoint::default();
    OpenAiEndpoint {
        base_url: or(setting(table, "base_url"), &defaults.base_url),
        api_key: setting(table, "api_key"),
        model: or(setting(table, "model"), &defaults.model),
        timeout: setting(table, "timeout")
            .trim()
            .parse()
            .ok()
            .filter(|seconds: &f64| seconds.is_finite() && *seconds > 0.0)
            .unwrap_or(defaults.timeout),
    }
}

/// Look at the plugin folder and switch the built-in plugins to match:
/// alert channels, the motion event log and the extra analyzer provider. Run
/// at startup and after every install, removal, toggle or reload. Nothing
/// needs a restart.
pub fn apply(ctx: &AppContext) {
    let (load, disabled) = {
        let config = ctx.config.read();
        (config.plugins.load_dropins, config.plugins.disabled.clone())
    };
    let active =
        if load { plugins::native_active(&ctx.paths.plugins_dir(), &disabled) } else { Vec::new() };
    let has = |id: &str| active.iter().any(|native| native.id == id);
    let settings = settings(ctx);
    // Plugins come before the built-in channels, last file first, which is
    // the order 1.x called them in.
    let mut channels: Vec<Arc<dyn NotificationChannel>> = Vec::new();
    if has("slack_notifier") {
        channels.push(Arc::new(SlackChannel::new(settings.clone())));
    }
    if has("ntfy_notifier") {
        channels.push(Arc::new(NtfyChannel::new(settings.clone())));
    }
    channels.extend(builtin_channels());
    ctx.alerts.notifications.set_channels(channels);
    ctx.alerts.set_event_log(
        has("event_logger").then(|| EventLogger::new(settings.clone(), ctx.paths.data_dir())),
    );
    ctx.ai.analyzer.set_openai(has("openai_analyzer").then(|| {
        let settings = settings.clone();
        Arc::new(move || openai_endpoint(&settings("openai_analyzer")))
            as tailcam_ai::OpenAiSettings
    }));
    let mut running = ctx.market.active.write();
    if *running != active {
        let names: Vec<&str> = active.iter().map(|native| native.id).collect();
        tracing::info!("built-in plugins running: [{}]", names.join(", "));
    }
    *running = active;
}

impl Market {
    /// The installed plugins this build is running, in file order.
    pub fn active(&self) -> Vec<&'static Native> {
        self.active.read().clone()
    }

    /// The curated registry: `(plugins, error)`. A failed fetch returns the
    /// stale list, if there is one, with the error: the dashboard shows both.
    fn catalog(&self, ctx: &AppContext, force: bool) -> (Vec<MarketPlugin>, String) {
        {
            let cache = self.cache.lock();
            let fresh = cache.fetched.is_some_and(|at| at.elapsed() < CACHE_TTL);
            if let (Some(plugins), true, false) = (&cache.plugins, fresh, force) {
                return (plugins.clone(), cache.error.clone());
            }
        }
        let registry = ctx.config.read().plugins.registry_url.clone();
        let fetched = plugins::fetch_index(&registry, &|url, timeout, limit| {
            download(ctx, url, timeout, limit)
        });
        let mut cache = self.cache.lock();
        match fetched {
            Ok(plugins) => {
                cache.plugins = Some(plugins);
                cache.fetched = Some(Instant::now());
                cache.error.clear();
            }
            Err(error) => cache.error = error,
        }
        (cache.plugins.clone().unwrap_or_default(), cache.error.clone())
    }
}

/// Fetch over the network from a blocking thread. Redirects are followed and
/// proxy settings from the environment apply, as in 1.x.
fn download(
    ctx: &AppContext,
    url: &str,
    timeout: Duration,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let describe = |error: reqwest::Error| {
        let mut message = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            message.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        message
    };
    let http = &ctx.ai.http;
    http.block(async {
        let request = http.downloads.get(url).timeout(timeout);
        let mut response =
            request.send().await.map_err(describe)?.error_for_status().map_err(describe)?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(describe)? {
            body.extend_from_slice(&chunk);
            if body.len() > limit {
                body.truncate(limit + 1);
                break;
            }
        }
        Ok(body)
    })
}

fn installed(ctx: &AppContext, catalog: &[MarketPlugin]) -> Vec<DropIn> {
    let disabled = ctx.config.read().plugins.disabled.clone();
    plugins::dropins(&ctx.paths.plugins_dir(), &disabled, catalog)
}

/// One line for each plugin that is installed and enabled but not running.
fn load_notes(ctx: &AppContext, installed: &[DropIn]) -> Vec<String> {
    if !ctx.config.read().plugins.load_dropins {
        return Vec::new();
    }
    let active = ctx.market.active();
    installed
        .iter()
        .filter(|dropin| dropin.enabled && !active.iter().any(|native| native.id == dropin.id))
        .map(|dropin| format!("{}: {NEEDS_PYTHON}", dropin.file))
        .collect()
}

/// `GET /api/plugins`: what is running, and the providers and channels it
/// contributes. Plugins are listed before what is built in, last file first,
/// as 1.x listed them.
pub fn info(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let active = ctx.market.active();
    let has = |id: &str| active.iter().any(|native| native.id == id);
    let mut entries: Vec<Value> = active
        .iter()
        .rev()
        .map(|native| {
            json!({
                "id": native.id,
                "name": native.name,
                "kind": native.kind,
                "description": native.description,
                "version": native.version,
                "builtin": false,
            })
        })
        .collect();
    entries.extend(plugin_info().iter().map(|plugin| json!(plugin)));
    entries.push(json!({
        "id": "builtin-ollama",
        "name": "Ollama analyzer",
        "kind": "ai",
        "description": "Local vision-model motion analysis via Ollama.",
        "version": "",
        "builtin": true,
    }));
    let mut providers = Vec::new();
    if has("openai_analyzer") {
        providers.push(json!({
            "id": "openai",
            "name": "OpenAI-compatible",
            "description": "Any OpenAI-compatible /v1 vision endpoint (cloud or local).",
        }));
    }
    providers.push(json!({
        "id": "ollama",
        "name": "Ollama (local AI)",
        "description": "Local vision-model motion analysis via Ollama (moondream, llava, …).",
    }));
    let mut channels = Vec::new();
    if has("slack_notifier") {
        channels.push(json!({ "id": "slack", "name": "Slack" }));
    }
    if has("ntfy_notifier") {
        channels.push(json!({ "id": "ntfy", "name": "ntfy" }));
    }
    channels.extend(
        builtin_channels()
            .iter()
            .map(|channel| json!({ "id": channel.id(), "name": channel.name() })),
    );
    let dropins = installed(ctx, &[]);
    Ok(reply(&json!({
        "plugins": entries,
        "analyzer_providers": providers,
        "notification_channels": channels,
        "active_provider": ctx.config.read().ai.provider,
        "errors": load_notes(ctx, &dropins),
    })))
}

fn market_info(ctx: &AppContext, force: bool) -> Value {
    let (catalog, error) = ctx.market.catalog(ctx, force);
    let dropins = installed(ctx, &catalog);
    let active = ctx.market.active();
    let market: Vec<Value> = catalog
        .iter()
        .map(|plugin| {
            let mine = dropins.iter().find(|dropin| dropin.market_id == plugin.id);
            json!({
                "id": plugin.id,
                "name": plugin.name,
                "version": plugin.version,
                "description": plugin.description,
                "author": plugin.author,
                "kinds": plugin.kinds,
                "homepage": plugin.homepage,
                "settings_example": plugin.settings_example,
                "installed": mine.is_some(),
                "installed_version": mine.map_or("", |dropin| dropin.version.as_str()),
                "update_available": mine.is_some_and(|dropin| !dropin.update_available.is_empty()),
            })
        })
        .collect();
    let listed: Vec<Value> = dropins
        .iter()
        .map(|dropin| {
            json!({
                "id": dropin.id,
                "file": dropin.file,
                "version": dropin.version,
                "source": dropin.source,
                "market_id": dropin.market_id,
                "enabled": dropin.enabled,
                // Running means one of the built-in ones; see `apply`.
                "loaded": dropin.enabled && active.iter().any(|native| native.id == dropin.id),
                "update_available": dropin.update_available,
            })
        })
        .collect();
    json!({
        "registry_url": ctx.config.read().plugins.registry_url,
        "error": error,
        "market": market,
        "installed": listed,
        "load_errors": load_notes(ctx, &dropins),
    })
}

/// `GET /api/plugins/market`: the curated registry and this node's drop-ins.
pub fn market(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let refresh = Fields::query(req, &problems).bool_or("refresh", false);
    problems.finish()?;
    Ok(reply(&market_info(ctx, refresh)))
}

/// `POST /api/plugins/market/install`: install one registry plugin, with its
/// checksum verified.
pub fn install(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let id = body.req_str("id", text());
    problems.finish()?;
    let (catalog, error) = ctx.market.catalog(ctx, false);
    let disabled = ctx.config.read().plugins.disabled.clone();
    let fetch = |url: &str, timeout: Duration, limit: usize| download(ctx, url, timeout, limit);
    plugins::install(&catalog, &ctx.paths.plugins_dir(), &disabled, id.trim(), &fetch).map_err(
        // With no registry to look in, the reason it is missing is the answer.
        |reason| ApiError::bad_request(if error.is_empty() { reason } else { error }),
    )?;
    apply(ctx);
    Ok(reply(&market_info(ctx, false)))
}

/// `DELETE /api/plugins/installed/{stem}`: remove a drop-in file.
pub fn uninstall(ctx: &AppContext, req: &Req) -> HandlerResult {
    let stem = req.param("stem");
    let removed =
        plugins::uninstall(&ctx.paths.plugins_dir(), stem).map_err(ApiError::bad_request)?;
    if !removed {
        return Err(ApiError::not_found("plugin not found"));
    }
    {
        let mut config = ctx.config.write();
        if config.plugins.disabled.iter().any(|id| id == stem) {
            config.plugins.disabled.retain(|id| id != stem);
            config.save().map_err(ApiError::internal)?;
        }
    }
    apply(ctx);
    Ok(reply(&market_info(ctx, false)))
}

/// `POST /api/plugins/installed/{stem}/toggle`: enable or disable a plugin.
pub fn toggle(ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    let enabled = body.req_bool("enabled");
    problems.finish()?;
    let stem = req.param("stem").to_string();
    {
        let mut config = ctx.config.write();
        let disabled = &mut config.plugins.disabled;
        let listed = disabled.contains(&stem);
        if enabled && listed {
            disabled.retain(|id| *id != stem);
        } else if !enabled && !listed {
            disabled.push(stem);
        }
        config.save().map_err(ApiError::internal)?;
    }
    apply(ctx);
    Ok(reply(&market_info(ctx, false)))
}

/// `POST /api/plugins/reload`: look at the drop-in folder again.
pub fn reload(ctx: &AppContext, _req: &Req) -> HandlerResult {
    apply(ctx);
    Ok(reply(&market_info(ctx, false)))
}
