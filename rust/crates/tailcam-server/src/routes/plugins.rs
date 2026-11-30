//! Plugins: what is built in, and the marketplace for drop-in files:
//! `/api/plugins...`.
//!
//! Ported from `src/tailcam/web/routes_api.py`. Drop-in plugins are Python
//! files. This build installs, lists, enables and removes them with the same
//! checks as 1.x, but does not run them: that is the job of the Python
//! plugin host, and until it is there the responses say so.

use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};
use tailcam_core::plugins::{self, DropIn, MarketPlugin};
use tailcam_notify::{builtin_channels, plugin_info};

use crate::api::{json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::validate::{text, Fields, Problems};

/// Fetch the registry index again at most this often.
const CACHE_TTL: Duration = Duration::from_secs(600);

const NOT_RUN: &str = "This build installs and lists Python plugins but does not run them yet. \
                       The files are kept for the Python plugin host.";

#[derive(Default)]
struct Cache {
    plugins: Option<Vec<MarketPlugin>>,
    fetched: Option<Instant>,
    error: String,
}

/// The registry as last fetched.
#[derive(Default)]
pub struct Market {
    cache: Mutex<Cache>,
}

impl Market {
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

/// Why installed plugins are not running, when some would be.
fn load_notes(ctx: &AppContext, installed: &[DropIn]) -> Vec<&'static str> {
    let wanted = ctx.config.read().plugins.load_dropins && installed.iter().any(|p| p.enabled);
    if wanted {
        vec![NOT_RUN]
    } else {
        Vec::new()
    }
}

/// `GET /api/plugins`: what is built in, and the providers and channels it
/// contributes.
pub fn info(ctx: &AppContext, _req: &Req) -> HandlerResult {
    let mut entries = vec![json!({
        "id": "builtin-ollama",
        "name": "Ollama analyzer",
        "kind": "ai",
        "description": "Local vision-model motion analysis via Ollama.",
        "version": "",
        "builtin": true,
    })];
    entries.extend(plugin_info().iter().map(|plugin| json!(plugin)));
    let channels: Vec<Value> = builtin_channels()
        .iter()
        .map(|channel| json!({ "id": channel.id(), "name": channel.name() }))
        .collect();
    let dropins = installed(ctx, &[]);
    Ok(reply(&json!({
        "plugins": entries,
        "analyzer_providers": [{
            "id": "ollama",
            "name": "Ollama (local AI)",
            "description": "Local vision-model motion analysis via Ollama (moondream, llava, …).",
        }],
        "notification_channels": channels,
        "active_provider": ctx.config.read().ai.provider,
        "errors": load_notes(ctx, &dropins),
    })))
}

fn market_info(ctx: &AppContext, force: bool) -> Value {
    let (catalog, error) = ctx.market.catalog(ctx, force);
    let dropins = installed(ctx, &catalog);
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
                // Nothing is loaded: this build does not run Python plugins.
                "loaded": false,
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
    Ok(reply(&market_info(ctx, false)))
}

/// `POST /api/plugins/reload`: look at the drop-in folder again.
pub fn reload(ctx: &AppContext, _req: &Req) -> HandlerResult {
    Ok(reply(&market_info(ctx, false)))
}
