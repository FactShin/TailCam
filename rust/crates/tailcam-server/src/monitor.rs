//! The background housekeeping loop.
//!
//! Ported from `_notify_monitor_loop` in `src/tailcam/web/context.py`. Every
//! few seconds it notices cameras and fleet nodes going up or down, enforces
//! the retention budget, finalizes recordings whose source went silent,
//! retries stops a storage node has not acknowledged, and looks for a
//! replugged webcam.

use std::collections::HashMap;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::context::AppContext;
use crate::routes::media::delete_media_record;

const INTERVAL: Duration = Duration::from_secs(8);
const PRUNE_EVERY: Duration = Duration::from_secs(300);
const REDISCOVER_EVERY: Duration = Duration::from_secs(30);
/// A storage-node recording whose source stopped delivering frames for this
/// long is finalized, so a dead camera node cannot leave it "recording"
/// forever.
const REMOTE_STALE: Duration = Duration::from_secs(180);
/// How long shutdown waits for a pass in progress.
const JOIN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Signal {
    stop: Mutex<bool>,
    wake: Condvar,
}

/// The running loop, if any.
#[derive(Default)]
pub struct Monitor {
    running: Mutex<Option<(Arc<Signal>, JoinHandle<()>)>>,
}

/// What the loop remembers between passes.
#[derive(Default)]
struct Seen {
    cameras: HashMap<String, &'static str>,
    peers: HashMap<String, bool>,
    last_prune: Option<Instant>,
    last_rediscover: Option<Instant>,
}

impl Monitor {
    pub fn start(&self, ctx: Arc<AppContext>) {
        let mut running = self.running.lock();
        if running.is_some() {
            return;
        }
        let signal = Arc::new(Signal::default());
        let thread = std::thread::Builder::new().name("monitor".to_string()).spawn({
            let signal = signal.clone();
            move || {
                let mut seen = Seen::default();
                loop {
                    pass(&ctx, &mut seen);
                    let mut stop = signal.stop.lock();
                    if !*stop {
                        signal.wake.wait_for(&mut stop, INTERVAL);
                    }
                    if *stop {
                        return;
                    }
                }
            }
        });
        match thread {
            Ok(thread) => *running = Some((signal, thread)),
            Err(error) => tracing::warn!("could not start the monitor: {error}"),
        }
    }

    pub fn stop(&self) {
        let Some((signal, thread)) = self.running.lock().take() else { return };
        *signal.stop.lock() = true;
        signal.wake.notify_all();
        // A pass can be mid-request to a peer; do not hold shutdown for it.
        let deadline = Instant::now() + JOIN_TIMEOUT;
        while !thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if thread.is_finished() {
            let _ = thread.join();
        }
    }
}

fn pass(ctx: &AppContext, seen: &mut Seen) {
    // The first sight of a camera or node only records where it stands, so
    // nothing is announced for a state that was already true at startup.
    for camera in ctx.manager.list() {
        let status = camera.status.as_str();
        let id = camera.descriptor.id;
        if let Some(&previous) = seen.cameras.get(&id) {
            if previous != status {
                ctx.alerts.camera_status(&id, previous, status);
            }
        }
        seen.cameras.insert(id, status);
    }
    for peer in ctx.cluster.cached_peers() {
        if let Some(&previous) = seen.peers.get(&peer.key) {
            if previous != peer.online {
                ctx.alerts.node_status(&peer.key, &peer.host, peer.online);
            }
        }
        seen.peers.insert(peer.key, peer.online);
    }
    if seen.last_prune.is_none_or(|at| at.elapsed() > PRUNE_EVERY) {
        seen.last_prune = Some(Instant::now());
        prune_media(ctx);
        prune_evidence(ctx);
        crate::people::prune_unknown(ctx);
        // Insights of events that are gone go with them.
        if let Err(error) = ctx.store.prune_event_insights() {
            tracing::debug!("could not prune event insights: {error}");
        }
    }
    reap_stale_remote_sessions(ctx);
    crate::homekit::keep_running(ctx);
    ctx.capture.retry_pending_stops(ctx);
    rediscover_if_offline(ctx, seen);
}

/// Delete media beyond the retention budget (size and age). Opt-in: nothing
/// is ever deleted unless the user switched auto-cleanup on.
/// Remove evidence pictures kept as plain files once they are older than
/// media is kept for. Evidence that unified storage holds follows its
/// policy instead.
pub fn prune_evidence(ctx: &AppContext) -> usize {
    let (enabled, days) = {
        let config = ctx.config.read();
        (config.retention.enabled, config.retention.max_age_days)
    };
    if !enabled || days <= 0 {
        return 0;
    }
    let cutoff = tailcam_store::now() - days as f64 * 86_400.0;
    let Ok(old) = ctx.store.evidence_files_before(cutoff) else { return 0 };
    let mut removed = 0;
    for (event_id, path) in old {
        let path = std::path::Path::new(&path);
        // A folder that is not there may only be an unplugged drive: the
        // row is what will find the file again.
        if !path.parent().is_some_and(std::path::Path::is_dir) {
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        if ctx.store.set_event_evidence(event_id, false, "").is_ok() {
            removed += 1;
        }
    }
    removed
}

pub fn prune_media(ctx: &AppContext) -> usize {
    // With unified storage on, retention is each artifact's own setting and
    // the gallery budget below does not apply, on any node.
    match ctx.storage_service.enabled() {
        Ok(true) => {
            if ctx.has_role("storage") {
                if let Err(error) = ctx.storage_service.prune(None, 100) {
                    tracing::debug!("storage retention pass failed: {error}");
                }
            }
            return 0;
        }
        Ok(false) => {}
        Err(error) => {
            tracing::debug!("retention prune failed: {error}");
            return 0;
        }
    }
    let retention = ctx.config.read().retention.clone();
    if !ctx.has_role("storage") || !retention.enabled {
        return 0;
    }
    // If the media location itself is gone (an external drive unmounted), do
    // not prune: removing the rows would orphan the files for when the drive
    // comes back.
    let media_root = ctx.paths.media_dir();
    if !media_root.exists() {
        tracing::warn!(
            "Retention: media dir {} missing (unmounted?) — skipping prune",
            media_root.display()
        );
        return 0;
    }
    let cutoff = tailcam_store::now() - retention.max_age_days as f64 * 86400.0;
    let max_bytes = (retention.max_gb * 1024f64.powi(3)) as i64;
    // The common case is nothing to do; check that before reading the table.
    let oldest = ctx.store.oldest_media_ts().unwrap_or(None);
    let total = ctx.store.total_media_bytes().unwrap_or(0);
    if oldest.is_none_or(|ts| ts >= cutoff) && total <= max_bytes {
        return 0;
    }
    let mut media = match ctx.store.list_media(None, None, 100_000, 0) {
        Ok(media) => media,
        Err(error) => {
            tracing::debug!("retention prune failed: {error}");
            return 0;
        }
    };
    media.sort_by(|a, b| a.created_ts.total_cmp(&b.created_ts));
    // Artifact retention is explicit and counts replicas. The gallery budget
    // never grants permission to delete a family the catalog manages.
    let mut unmanaged = Vec::with_capacity(media.len());
    for record in media {
        match ctx.storage_service.catalog.aliases("media", &record.id.to_string()) {
            Ok(aliases) if aliases.is_empty() => unmanaged.push(record),
            Ok(_) => {}
            Err(error) => {
                tracing::debug!("retention prune failed: {error}");
                return 0;
            }
        }
    }
    let media = unmanaged;

    // None of these is managed by the catalog, so removing one is a matter
    // of its files and its row. One that cannot be removed is kept.
    let delete =
        |record: &tailcam_store::MediaRecord| delete_media_record(ctx, record).unwrap_or(false);
    let mut removed = 0;
    let mut survivors = Vec::with_capacity(media.len());
    for record in media {
        if record.created_ts < cutoff && delete(&record) {
            removed += 1;
        } else {
            survivors.push(record);
        }
    }
    // Oldest first until under budget.
    let mut current: i64 = survivors.iter().map(|record| record.size_bytes).sum();
    for record in &survivors {
        if current <= max_bytes {
            break;
        }
        if delete(record) {
            current -= record.size_bytes;
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!("Retention: pruned {removed} media file(s)");
    }
    removed
}

fn reap_stale_remote_sessions(ctx: &AppContext) {
    let stale = ctx.remote_feeds.stale_keys(REMOTE_STALE);
    if stale.is_empty() {
        return;
    }
    for key in ctx.recorder.session_keys() {
        if key.contains('|') && stale.contains(&key) {
            tracing::warn!(
                "remote recording {key}: no frames for {}s; finalizing",
                REMOTE_STALE.as_secs()
            );
            let _ = ctx.recorder.stop(&key);
        }
    }
    for key in &stale {
        if !ctx.recorder.is_recording(key) {
            ctx.remote_feeds.stop_feed(key);
        }
    }
}

/// On Linux a replugged webcam often comes back on a new device node. While
/// any camera is offline, look again (the scan is a few cheap ioctls) so it
/// shows up without a manual re-scan.
fn rediscover_if_offline(ctx: &AppContext, seen: &mut Seen) {
    if !ctx.has_role("capture")
        || !cfg!(target_os = "linux")
        || tailcam_capture::enumerate::use_synthetic()
    {
        return;
    }
    if seen.last_rediscover.is_some_and(|at| at.elapsed() < REDISCOVER_EVERY) {
        return;
    }
    let before = ctx.manager.list();
    if !before.iter().any(|camera| camera.status.as_str() == "offline") {
        return;
    }
    seen.last_rediscover = Some(Instant::now());
    ctx.rescan_cameras();
    let mut new: Vec<String> = ctx
        .manager
        .ids()
        .into_iter()
        .filter(|id| !before.iter().any(|camera| camera.descriptor.id == *id))
        .collect();
    if !new.is_empty() {
        new.sort();
        tracing::info!("Discovered camera(s) after replug: {}", new.join(", "));
    }
}
