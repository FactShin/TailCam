//! Plugins: what is built in, and the marketplace for drop-in files:
//! `/api/plugins...`.
//!
//! Ported from `src/tailcam/web/routes_api.py`. Drop-in plugins are Python
//! files, installed, listed, enabled and removed with the same checks as
//! 1.x. Who runs one depends on what it is:
//!
//! * The four published ones (ntfy, Slack, the motion event log and the
//!   OpenAI-compatible analyzer) are part of this binary. While the
//!   published file is installed and enabled, the built-in code does its
//!   job, with the same settings.
//! * Anything else is somebody's Python, and runs in the Python add-on's
//!   plugin host: a child process started only when such a plugin is
//!   present. It needs a Python on the machine. Without one the plugin is
//!   kept on disk and the responses say why it is not running.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use serde_json::{json, Value};
use tailcam_addon::plugins::{table_to_json, Inputs};
use tailcam_addon::{HostInputs, PluginHost, Summary};
use tailcam_ai::{OpenAiEndpoint, PluginAnalyzers};
use tailcam_core::plugins::{self, DropIn, MarketPlugin, Native};
use tailcam_notify::plugins::setting;
use tailcam_notify::{
    builtin_channels, plugin_info, EventLogger, NotificationChannel, NtfyChannel, PluginSettings,
    PushChannel, SlackChannel,
};

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::validate::{text, Fields, Problems};

/// Fetch the registry index again at most this often.
const CACHE_TTL: Duration = Duration::from_secs(600);

/// Set to `1` to start the plugin host even with no drop-in files, for
/// plugins installed as Python packages (the `tailcam` entry-point group).
const HOST_ALWAYS: &str = "TAILCAM_PLUGIN_HOST";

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
    /// The Python plugin host. Made on first need, and it starts no process
    /// until it is asked to load something.
    host: OnceLock<Arc<PluginHost>>,
    /// What the host loaded, while it is in use.
    hosted: RwLock<Option<Summary>>,
    /// Why Python plugins are not running, when some should be.
    host_error: RwLock<String>,
}

/// The published plugins that are installed and enabled.
fn native_active(
    config: &tailcam_core::config::AppConfig,
    dir: &std::path::Path,
) -> Vec<&'static Native> {
    if config.plugins.load_dropins {
        plugins::native_active(dir, &config.plugins.disabled)
    } else {
        Vec::new()
    }
}

fn host(ctx: &AppContext) -> Arc<PluginHost> {
    let made = ctx.market.host.get_or_init(|| {
        let (config, paths) = (ctx.config.clone(), ctx.paths.clone());
        let inputs: Inputs = Arc::new(move || {
            let config = config.read();
            let dir = paths.plugins_dir();
            HostInputs {
                settings: table_to_json(&config.plugins.settings),
                disabled: config.plugins.disabled.clone(),
                // The host leaves these files alone: the server runs them.
                native: native_active(&config, &dir).iter().map(|n| n.id.to_string()).collect(),
                load_dropins: config.plugins.load_dropins,
                dropin_dir: dir,
                ai: serde_json::to_value(&config.ai).unwrap_or(Value::Null),
            }
        });
        // Any Python will do for plugins, so one from the path is accepted.
        PluginHost::new(tailcam_addon::launcher(ctx.paths.clone(), &[]), inputs)
    });
    made.clone()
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

/// Look at the plugin folder and bring what is running into line with it:
/// alert channels, the motion event log, hooks and analyzer providers,
/// whether built in or from the Python plugin host. Run at startup and after
/// every install, removal, toggle or reload. Nothing needs a restart.
///
/// Blocks while the plugin host starts and imports plugins, so call it from
/// a blocking thread.
pub fn apply(ctx: &AppContext) {
    let dir = ctx.paths.plugins_dir();
    let (load, active) = {
        let config = ctx.config.read();
        (config.plugins.load_dropins, native_active(&config, &dir))
    };
    let has = |id: &str| active.iter().any(|native| native.id == id);

    // Python plugins: everything enabled that the server does not run itself.
    let python =
        load && installed(ctx, &[]).iter().any(|dropin| dropin.enabled && !has(&dropin.id));
    let (hosted, host_error) = if python || std::env::var(HOST_ALWAYS).as_deref() == Ok("1") {
        match host(ctx).reload() {
            Ok(summary) => (Some(summary), String::new()),
            Err(error) => {
                tracing::warn!("Python plugins are not running: {error}");
                (None, error.to_string())
            }
        }
    } else {
        // Nothing for it to do: do not keep a Python process around.
        if let Some(host) = ctx.market.host.get() {
            host.stop();
        }
        (None, String::new())
    };

    let settings = settings(ctx);
    // Plugins come before the built-in channels, as in 1.x: Python ones,
    // then the published ones last file first.
    let mut channels: Vec<Arc<dyn NotificationChannel>> = Vec::new();
    if hosted.is_some() {
        channels.extend(host(ctx).channels());
    }
    if has("slack_notifier") {
        channels.push(Arc::new(SlackChannel::new(settings.clone())));
    }
    if has("ntfy_notifier") {
        channels.push(Arc::new(NtfyChannel::new(settings.clone())));
    }
    // The phone push that is part of the program, set up under smart alerts.
    channels.push(Arc::new(PushChannel::new({
        let config = ctx.config.clone();
        Arc::new(move || config.read().watch.push.clone())
    })));
    channels.extend(builtin_channels());
    ctx.alerts.notifications.set_channels(channels);
    ctx.alerts.set_event_log(
        has("event_logger").then(|| EventLogger::new(settings.clone(), ctx.paths.data_dir())),
    );
    let hooks = hosted.as_ref().is_some_and(|summary| summary.hooks > 0);
    ctx.alerts.set_plugin_hooks(hooks.then(|| host(ctx)));

    ctx.ai.analyzer.set_openai(has("openai_analyzer").then(|| {
        let settings = settings.clone();
        Arc::new(move || openai_endpoint(&settings("openai_analyzer")))
            as tailcam_ai::OpenAiSettings
    }));
    let providers: Vec<String> = hosted
        .iter()
        .flat_map(|summary| summary.providers.iter().map(|provider| provider.id.clone()))
        .collect();
    ctx.ai.analyzer.set_plugins((!providers.is_empty()).then(|| {
        let host = host(ctx);
        PluginAnalyzers {
            ids: providers,
            run: Arc::new(move |provider, image| host.analyze(provider, image)),
        }
    }));

    *ctx.market.hosted.write() = hosted;
    *ctx.market.host_error.write() = host_error;
    let mut running = ctx.market.active.write();
    if *running != active {
        let names: Vec<&str> = active.iter().map(|native| native.id).collect();
        tracing::info!("built-in plugins running: [{}]", names.join(", "));
    }
    *running = active;
}

impl Market {
    /// The published plugins this build is running itself, in file order.
    pub fn active(&self) -> Vec<&'static Native> {
        self.active.read().clone()
    }

    /// What the Python plugin host has loaded, while it is in use.
    pub fn hosted(&self) -> Option<Summary> {
        self.hosted.read().clone()
    }

    /// Stop the plugin host's process, when the server is going down.
    pub fn shutdown(&self) {
        if let Some(host) = self.host.get() {
            host.stop();
        }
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

/// One line for each plugin that should be running and is not.
fn load_notes(ctx: &AppContext, installed: &[DropIn]) -> Vec<String> {
    if !ctx.config.read().plugins.load_dropins {
        return Vec::new();
    }
    // The host says for itself which files failed, and why.
    if let Some(hosted) = ctx.market.hosted() {
        return hosted.errors;
    }
    let reason = ctx.market.host_error.read().clone();
    let active = ctx.market.active();
    installed
        .iter()
        .filter(|dropin| dropin.enabled && !active.iter().any(|native| native.id == dropin.id))
        .map(|dropin| format!("{}: a Python plugin, which is not running. {reason}", dropin.file))
        .collect()
}

/// `GET /api/plugins`: what is running, and the providers and channels it
/// contributes. Plugins are listed before what is built in, as 1.x listed
/// them: Python ones, then the published ones last file first.
pub fn info(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let active = ctx.market.active();
    let hosted = ctx.market.hosted().unwrap_or_default();
    let has = |id: &str| active.iter().any(|native| native.id == id);
    let mut entries: Vec<Value> = hosted.plugins.clone();
    entries.extend(active.iter().rev().map(|native| {
        json!({
            "id": native.id,
            "name": native.name,
            "kind": native.kind,
            "description": native.description,
            "version": native.version,
            "builtin": false,
        })
    }));
    entries.extend(plugin_info().iter().map(|plugin| json!(plugin)));
    entries.push(json!({
        "id": "builtin-ollama",
        "name": "Ollama analyzer",
        "kind": "ai",
        "description": "Local vision-model motion analysis via Ollama.",
        "version": "",
        "builtin": true,
    }));
    let mut providers: Vec<Value> = hosted
        .providers
        .iter()
        .map(|provider| {
            json!({
                "id": provider.id, "name": provider.name, "description": provider.description,
            })
        })
        .collect();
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
    let mut channels: Vec<Value> =
        hosted.channels.iter().map(|(id, name)| json!({ "id": id, "name": name })).collect();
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
    let hosted = ctx.market.hosted().unwrap_or_default();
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
                // Run by the server itself, or loaded by the Python host.
                "loaded": dropin.enabled
                    && (active.iter().any(|native| native.id == dropin.id)
                        || hosted.loaded.contains(&dropin.id)),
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
