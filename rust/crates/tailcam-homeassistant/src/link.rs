//! The link to Home Assistant: find it, get approved once, keep it up to date.
//!
//! After the approval TailCam adds each camera as an "MJPEG IP Camera" entry
//! and registers one device that carries a motion and an online sensor per
//! camera. Everything TailCam added is remembered in `homeassistant.json`
//! (mode 0600, it holds the approval), and nothing else in Home Assistant is
//! ever changed.
//!
//! The file is the one 1.11 writes, key for key, so a node that moves from
//! 1.11 to this build keeps its approval and recognises its own cameras.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::{Condvar, Mutex};
use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::runtime::Handle;

use crate::client::{exchange_code, send_webhook, Form, HomeAssistant};
use crate::discovery::{find_homes, find_typed, identify, FoundHome};
use crate::net::{
    address_facing, host_of, isolated_container, lan_ip, nearby, own_address, plain_local,
    private_loopback_or_link_local, resolve, same_place,
};
use crate::sensors::{sensor_id, CameraState, SensorSender};
use crate::web::{LinkError, Web};

const TICK: Duration = Duration::from_secs(5);
const SYNC_EVERY: Duration = Duration::from_secs(600);
const ALIVE_EVERY: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(20);
/// After the first, the second and every later search.
const SEARCH_AGAIN: [Duration; 3] =
    [Duration::from_secs(60), Duration::from_secs(300), Duration::from_secs(900)];
const APPROVAL: Duration = Duration::from_secs(600);
pub const CALLBACK: &str = "/api/integrations/homeassistant/callback";
const ENTRIES: &str = "/api/config/config_entries/entry";

/// One of this node's cameras, as Home Assistant is told about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraRef {
    pub id: String,
    pub name: String,
}

/// The camera feed while it listens. See [`Node::start_feed`].
pub trait Feed: Send {
    fn address(&self) -> (Ipv4Addr, u16);
    fn running(&self) -> bool;
    fn stop(&mut self);
}

/// What the link needs to know about the node it runs in, and the one thing
/// it needs done for it: serving the feed.
pub trait Node: Send + Sync + 'static {
    /// Whether this node has cameras of its own (the capture role).
    fn has_capture(&self) -> bool;
    /// This node's cameras, in discovery order. The made-up one that stands
    /// in when no camera is plugged in stays out of people's homes.
    fn cameras(&self) -> Vec<CameraRef>;
    /// Cameras removed from TailCam.
    fn hidden(&self) -> Vec<String>;
    fn online(&self, camera_id: &str) -> bool;
    fn motion_enabled(&self, camera_id: &str) -> bool;
    /// Whether a motion event is going on right now.
    fn motion_active(&self, camera_id: &str) -> bool;
    /// `[homeassistant] discover`: look for it without being asked.
    fn discover(&self) -> bool;
    fn feed_port(&self) -> u16;
    fn motion_reset_seconds(&self) -> f64;
    fn node_id(&self) -> String;
    /// The node's name, or else the computer's.
    fn host_name(&self) -> String;
    fn version(&self) -> String;
    /// `http://127.0.0.1:<port>`, for a Home Assistant on this computer.
    fn local_base_url(&self) -> String;
    /// The https address on the tailnet while Tailscale serves this node.
    fn tailscale_base_url(&self) -> Option<String>;
    /// Other computers on the tailnet that are online, by name.
    fn tailnet(&self) -> Vec<String>;
    /// Whether the MQTT publisher is connected to its broker.
    fn mqtt_connected(&self) -> bool;
    /// Where `homeassistant.json` is kept.
    fn state_file(&self) -> PathBuf;
    /// Start listening on `ip:port` with the live picture and the snapshot
    /// of this node's cameras, for whoever has `password`. The error is a
    /// sentence ready to show.
    fn start_feed(&self, ip: Ipv4Addr, port: u16, password: &str) -> Result<Box<dyn Feed>, String>;
}

/// One way for Home Assistant to fetch this node's pictures.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Route {
    /// `this_computer`, `tailscale` or `local_network`.
    name: &'static str,
    base: String,
}

/// An approval that was started and has not come back yet.
struct Pending {
    url: String,
    client_id: String,
    verifier: String,
    expires: Instant,
}

/// The work with Home Assistant, one job at a time.
struct Work {
    /// `homeassistant.json`.
    state: Map<String, Value>,
    saved: String,
    api: Option<HomeAssistant>,
    feed: Option<Box<dyn Feed>>,
    /// Camera id and name at the last sync.
    synced: Option<Vec<(String, String)>>,
    /// Syncs in a row that found the sensor part not loaded.
    waits: u32,
}

/// What `status()` and the timers read, kept apart from the work so that a
/// question is answered while a job with Home Assistant is going on.
#[derive(Default)]
struct View {
    // Copies of what is remembered.
    linked: bool,
    lost: String,
    home: Map<String, Value>,
    route: String,
    has_records: bool,
    fresh: bool,
    webhook_id: String,
    // Finding.
    found: Vec<FoundHome>,
    searches: usize,
    searching: bool,
    next_search: Option<Instant>,
    find_problem: String,
    // Keeping up to date. `None` means due now.
    next_sync: Option<Instant>,
    next_alive: Option<Instant>,
    /// In a row, talking to Home Assistant.
    failures: u32,
    /// Where it seems to be now, while it does not answer.
    moved: String,
    last_sync: Option<String>,
    problem: String,
    feed_problem: String,
    sensors: bool,
    /// Camera id -> (state, problem).
    cameras_state: HashMap<String, (String, String)>,
}

fn due(at: Option<Instant>) -> bool {
    at.is_none_or(|at| Instant::now() >= at)
}

fn text(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or("")
}

fn flag(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    }
}

/// A random token of `bytes` bytes, as URL-safe text without padding.
fn token(bytes: usize) -> String {
    let raw: Vec<u8> = (0..bytes).map(|_| rand::random::<u8>()).collect();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// A slug safe for an entity id or a user name (lowercase, `a-z0-9_`).
pub fn slugify(value: &str) -> String {
    let mut slug = String::new();
    let mut gap = false;
    for c in value.chars() {
        if c.is_ascii_alphanumeric() {
            if gap && !slug.is_empty() {
                slug.push('_');
            }
            gap = false;
            slug.push(c.to_ascii_lowercase());
        } else {
            gap = true;
        }
    }
    if slug.is_empty() {
        "cam".to_string()
    } else {
        slug
    }
}

/// A camera id as part of an address: everything but the plain characters
/// and the slash is escaped.
fn quoted(camera_id: &str) -> String {
    const KEEP: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'_')
        .remove(b'.')
        .remove(b'-')
        .remove(b'~')
        .remove(b'/');
    percent_encoding::utf8_percent_encode(camera_id, KEEP).to_string()
}

pub fn mjpeg_url(base: &str, camera_id: &str) -> String {
    format!("{base}/stream/{}.mjpg", quoted(camera_id))
}

pub fn snapshot_url(base: &str, camera_id: &str) -> String {
    format!("{base}/stream/{}/snapshot.jpg", quoted(camera_id))
}

const OPEN_IN_BROWSER: &str = "Open the TailCam dashboard in a browser and press Connect there.";

/// The dashboard's own address, as the browser sees it. Home Assistant sends
/// the browser back there, so it must be the address this request came to.
pub fn check_origin(origin: &str, host_header: &str) -> Result<String, LinkError> {
    let refuse = || LinkError::plain(OPEN_IN_BROWSER);
    let (scheme, rest) = origin.split_once("://").ok_or_else(refuse)?;
    let scheme = scheme.to_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(refuse());
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (netloc, after) = rest.split_at(end);
    if netloc.is_empty()
        || netloc.contains('@')
        || !(after.is_empty() || after == "/")
        || netloc.to_lowercase() != host_header.trim().to_lowercase()
    {
        return Err(refuse());
    }
    // The host without its port; an IPv6 address is in brackets.
    let host = match netloc.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(""),
        None => netloc.rsplit_once(':').map_or(netloc, |(host, _)| host),
    };
    if host.is_empty() {
        return Err(refuse());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !private_loopback_or_link_local(ip) {
            // Home Assistant refuses numbers like Tailscale's 100.x.y.z here.
            return Err(LinkError::plain(
                "Home Assistant cannot send you back to this address. Open TailCam by its name \
                 (the one ending in .ts.net) and press Connect there.",
            ));
        }
    }
    Ok(format!("{scheme}://{netloc}"))
}

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "linux" => "Linux",
        "macos" => "Darwin",
        "windows" => "Windows",
        _ => "unknown",
    }
}

fn os_release() -> String {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let release = release.trim();
    if release.is_empty() {
        "unknown".to_string()
    } else {
        release.to_string()
    }
}

/// The text of the file: one space of indentation, as 1.11 writes it.
fn file_text(state: &Map<String, Value>) -> String {
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b" ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    if serde::Serialize::serialize(state, &mut serializer).is_err() {
        return "{}".to_string();
    }
    String::from_utf8(out).unwrap_or_else(|_| "{}".to_string())
}

fn load(path: &Path) -> Map<String, Value> {
    let read = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str::<Value>(&text).ok(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return fresh_state(),
        Err(_) => None,
    };
    match read {
        Some(Value::Object(mut state)) => {
            if !state.get("cameras").is_some_and(Value::is_object) {
                state.insert("cameras".to_string(), json!({}));
            }
            state
        }
        Some(_) => fresh_state(),
        None => {
            tracing::warn!("homeassistant.json is not readable");
            fresh_state()
        }
    }
}

fn fresh_state() -> Map<String, Value> {
    let mut state = Map::new();
    state.insert("cameras".to_string(), json!({}));
    state
}

/// Write the file so that nobody else ever sees it: created for this user
/// only, then moved into place.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let folder = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(folder)?;
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("homeassistant.json");
    let temporary = folder.join(format!(".{name}.{}", token(6)));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let written = options.open(&temporary).and_then(|mut file| {
        file.write_all(text.as_bytes())?;
        file.sync_all()
    });
    let moved = written.and_then(|()| std::fs::rename(&temporary, path));
    if moved.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    moved
}

impl Work {
    fn linked(&self) -> bool {
        !text(self.state.get("refresh_token")).is_empty()
    }

    fn home(&self) -> Map<String, Value> {
        self.state.get("home").and_then(Value::as_object).cloned().unwrap_or_default()
    }

    fn home_url(&self) -> String {
        text(self.home().get("url")).to_string()
    }

    /// What TailCam added, per camera id.
    fn records(&mut self) -> &mut Map<String, Value> {
        if !self.state.get("cameras").is_some_and(Value::is_object) {
            self.state.insert("cameras".to_string(), json!({}));
        }
        self.state.get_mut("cameras").and_then(Value::as_object_mut).expect("just ensured")
    }

    fn records_view(&self) -> Map<String, Value> {
        self.state.get("cameras").and_then(Value::as_object).cloned().unwrap_or_default()
    }

    fn app(&mut self) -> &mut Map<String, Value> {
        if !self.state.get("app").is_some_and(Value::is_object) {
            self.state.insert("app".to_string(), json!({}));
        }
        self.state.get_mut("app").and_then(Value::as_object_mut).expect("just ensured")
    }

    fn route_in_use(&self) -> String {
        self.records_view()
            .values()
            .find(|record| !text(record.get("route")).is_empty() && !flag(record.get("removed")))
            .map(|record| text(record.get("route")).to_string())
            .unwrap_or_default()
    }

    fn uses_feed(&self) -> bool {
        self.records_view().values().any(|record| {
            text(record.get("route")) == "local_network" && !flag(record.get("removed"))
        })
    }
}

struct Inner {
    node: Arc<dyn Node>,
    web: Web,
    work: Mutex<Work>,
    find_lock: Mutex<()>,
    view: Mutex<View>,
    pending: Mutex<Vec<(String, Pending)>>,
    /// Set to wake the link's thread before its next tick.
    wake: Mutex<bool>,
    wake_signal: Condvar,
    stop: AtomicBool,
    /// Whether the link's thread is alive.
    running: Mutex<bool>,
    done: Condvar,
    sender: SensorSender,
}

/// The link. One per node; cheap to clone.
#[derive(Clone)]
pub struct HomeAssistantLink {
    inner: Arc<Inner>,
}

impl HomeAssistantLink {
    pub fn new(node: Arc<dyn Node>, handle: Handle) -> Self {
        let state = load(&node.state_file());
        let inner = Arc::new_cyclic(|me: &Weak<Inner>| {
            let (cameras, post) = (me.clone(), me.clone());
            let reset = node.clone();
            let sender = SensorSender::new(
                Arc::new(move || {
                    cameras.upgrade().map(|me| me.sensor_sources()).unwrap_or_default()
                }),
                Arc::new(move |states: &[Value]| {
                    post.upgrade().is_none_or(|me| me.post_states(states))
                }),
                Arc::new(move || reset.motion_reset_seconds()),
            );
            Inner {
                node,
                web: Web::new(handle),
                work: Mutex::new(Work {
                    state,
                    saved: String::new(),
                    api: None,
                    feed: None,
                    synced: None,
                    waits: 0,
                }),
                find_lock: Mutex::new(()),
                view: Mutex::new(View::default()),
                pending: Mutex::new(Vec::new()),
                wake: Mutex::new(false),
                wake_signal: Condvar::new(),
                stop: AtomicBool::new(false),
                running: Mutex::new(false),
                done: Condvar::new(),
                sender,
            }
        });
        {
            let work = inner.work.lock();
            inner.publish(&work);
        }
        Self { inner }
    }

    /// Start looking, or keeping up to date, if there is anything to do.
    pub fn start(&self) {
        let inner = &self.inner;
        let (linked, has_records) = {
            let view = inner.view.lock();
            (view.linked, view.has_records)
        };
        if inner.node.has_capture() && (inner.search_by_itself() || linked || has_records) {
            Inner::ensure_thread(inner);
        }
    }

    pub fn stop(&self) {
        let inner = &self.inner;
        inner.stop.store(true, Ordering::SeqCst);
        inner.wake_up();
        {
            // A job with Home Assistant may be going on; do not wait it out.
            let mut running = inner.running.lock();
            if *running {
                inner.done.wait_for(&mut running, Duration::from_secs(3));
            }
        }
        inner.sender.stop();
        // Only what is free right now: a job still going on ends by itself.
        if let Some(mut work) = inner.work.try_lock_for(Duration::from_secs(3)) {
            if let Some(mut feed) = work.feed.take() {
                feed.stop();
            }
            work.api = None;
        }
    }

    /// Look for Home Assistant now, or check one address typed by hand.
    pub fn find(&self, deep: bool, url: Option<&str>) {
        self.inner.find(deep, url);
    }

    /// Start an approval. The address of Home Assistant's own approval page.
    pub fn begin_connect(&self, url: &str, origin: &str, host: &str) -> Result<String, LinkError> {
        self.inner.begin_connect(url, origin, host)
    }

    /// The browser came back from the approval page.
    pub fn finish_connect(&self, state: &str, code: &str, error: &str) -> bool {
        Inner::finish_connect(&self.inner, state, code, error)
    }

    /// End the approval; with `remove`, also delete what TailCam added.
    pub fn disconnect(&self, remove: bool) -> Result<(), LinkError> {
        self.inner.disconnect(remove)
    }

    /// Bring Home Assistant up to date now.
    pub fn sync_now(&self, restore: bool) {
        self.inner.sync(restore);
    }

    /// Something moved in front of a camera.
    pub fn motion(&self, camera_id: &str, label: Option<&str>, confidence: Option<f64>) {
        if self.inner.view.lock().sensors {
            self.inner.sender.motion(camera_id, label, confidence);
        }
    }

    pub fn status(&self) -> Value {
        self.inner.status()
    }
}

impl Inner {
    // -- what is remembered ------------------------------------------------
    /// Copy what `status()` and the webhook need out of the remembered state.
    fn publish(&self, work: &Work) {
        let mut view = self.view.lock();
        view.linked = work.linked();
        view.lost = text(work.state.get("lost")).to_string();
        view.home = work.home();
        view.route = work.route_in_use();
        view.has_records = !work.records_view().is_empty();
        view.fresh = flag(work.state.get("fresh"));
        view.webhook_id =
            text(work.state.get("app").and_then(|app| app.get("webhook_id"))).to_string();
    }

    fn save(&self, work: &mut Work) {
        self.publish(work);
        let text = file_text(&work.state);
        if text == work.saved {
            return; // spare the SD card
        }
        match write_private(&self.node.state_file(), &text) {
            Ok(()) => work.saved = text,
            Err(error) => tracing::warn!("homeassistant.json could not be written: {error}"),
        }
    }

    fn set_camera_state(&self, camera_id: &str, state: &str, problem: &str) {
        self.view
            .lock()
            .cameras_state
            .insert(camera_id.to_string(), (state.to_string(), problem.to_string()));
    }

    // -- life --------------------------------------------------------------
    fn search_by_itself(&self) -> bool {
        let switched_off = std::env::var("TAILCAM_HOMEASSISTANT").is_ok_and(|value| {
            matches!(value.trim().to_lowercase().as_str(), "0" | "false" | "no" | "off")
        });
        self.node.discover() && !switched_off
    }

    fn ensure_thread(me: &Arc<Self>) {
        let mut running = me.running.lock();
        if *running {
            return;
        }
        me.stop.store(false, Ordering::SeqCst);
        let inner = me.clone();
        let started = std::thread::Builder::new().name("ha-link".to_string()).spawn(move || {
            while !inner.stop.load(Ordering::SeqCst) {
                inner.tick();
                let mut wake = inner.wake.lock();
                if !*wake {
                    inner.wake_signal.wait_for(&mut wake, TICK);
                }
                *wake = false;
            }
            *inner.running.lock() = false;
            inner.done.notify_all();
        });
        *running = started.is_ok();
    }

    fn wake_up(&self) {
        *self.wake.lock() = true;
        self.wake_signal.notify_all();
    }

    fn tick(&self) {
        let moved = {
            let mut work = self.work.lock();
            self.tend_feed(&mut work)
        };
        let (linked, failures, next_sync, next_alive, next_search, home_url) = {
            let view = self.view.lock();
            (
                view.linked,
                view.failures,
                view.next_sync,
                view.next_alive,
                view.next_search,
                text(view.home.get("url")).to_string(),
            )
        };
        if linked {
            let mut next_sync = next_sync;
            if failures == 0 && (moved || self.cameras_changed()) {
                self.view.lock().next_sync = None;
                next_sync = None;
            }
            if due(next_sync) {
                self.sync(false);
            } else if failures == 0 && due(next_alive) {
                self.view.lock().next_alive = Some(Instant::now() + ALIVE_EVERY);
                let there = self.web.block(identify(&self.web, &home_url, Duration::from_secs(5)));
                if there.is_none() {
                    self.sync(false);
                }
            }
        } else if self.search_by_itself() && due(next_search) {
            self.find(false, None);
        }
    }

    fn cameras_changed(&self) -> bool {
        let synced = self.work.lock().synced.clone();
        let Some(synced) = synced else {
            return false; // the first sync is due anyway
        };
        let now: Vec<(String, String)> =
            self.node.cameras().into_iter().map(|camera| (camera.id, camera.name)).collect();
        if now != synced {
            return true;
        }
        let waiting: Vec<String> = {
            let view = self.view.lock();
            view.cameras_state
                .iter()
                .filter(|(_, (state, _))| state == "pending")
                .map(|(id, _)| id.clone())
                .collect()
        };
        waiting.iter().any(|id| self.node.online(id))
    }

    // -- finding -----------------------------------------------------------
    fn find(&self, deep: bool, url: Option<&str>) {
        let _one_at_a_time = self.find_lock.lock();
        self.view.lock().searching = true;
        let result = (|| -> Result<(), LinkError> {
            match url.map(str::trim).filter(|url| !url.is_empty()) {
                Some(url) => {
                    let home = find_typed(&self.web, url)?;
                    let mut view = self.view.lock();
                    let mut found = vec![home.clone()];
                    found.extend(
                        view.found
                            .iter()
                            .filter(|known| !same_place(&known.url, &home.url))
                            .cloned(),
                    );
                    view.found = found;
                }
                None => {
                    let mut found = find_homes(&self.web, &self.node.tailnet(), deep);
                    // One search can miss a home. Keep it while it still answers.
                    let before = self.view.lock().found.clone();
                    for old in before {
                        let listed = found
                            .iter()
                            .any(|home| home.id == old.id || same_place(&home.url, &old.url));
                        let answers = || {
                            self.web
                                .block(identify(&self.web, &old.url, Duration::from_secs(3)))
                                .is_some()
                        };
                        if !listed && answers() {
                            found.push(old);
                        }
                    }
                    let mut view = self.view.lock();
                    view.found = found;
                    let after = SEARCH_AGAIN[view.searches.min(SEARCH_AGAIN.len() - 1)];
                    view.searches += 1;
                    view.next_search = Some(Instant::now() + after);
                }
            }
            Ok(())
        })();
        let mut view = self.view.lock();
        view.find_problem = match result {
            Ok(()) => String::new(),
            Err(error) => error.message().to_string(),
        };
        view.searching = false;
    }

    /// Home Assistant may have got another address from the router: offer it.
    ///
    /// Any device on the network can announce itself as this home, so the
    /// approval is never sent there. The person has to approve again.
    fn follow(&self, home: &Map<String, Value>) {
        let (id, url) = (text(home.get("id")), text(home.get("url")));
        if id.is_empty() || !plain_local(url) {
            return;
        }
        self.view.lock().moved.clear();
        for found in find_homes(&self.web, &[], false) {
            if found.id == id && found.url != url && plain_local(&found.url) {
                let mut view = self.view.lock();
                let mut listed = vec![found.clone()];
                listed.extend(view.found.iter().filter(|known| known.url != found.url).cloned());
                view.found = listed;
                view.moved = found.url;
            }
        }
    }

    // -- approval ----------------------------------------------------------
    fn begin_connect(&self, url: &str, origin: &str, host: &str) -> Result<String, LinkError> {
        self.node_has_capture()?;
        let origin = check_origin(origin, host)?;
        let typed = url.trim_end_matches('/');
        let found = match self.web.block(identify(&self.web, typed, Duration::from_secs(5))) {
            Some(found) => found,
            None => find_typed(&self.web, url)?.url,
        };
        let providers = self.web.block(async {
            let response = self
                .web
                .direct
                .get(format!("{found}/auth/providers"))
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .ok()?;
            let status = response.status();
            Some((status, response.text().await.unwrap_or_default()))
        });
        let Some((status, body)) = providers else {
            return Err(LinkError::plain("Home Assistant stopped answering. Try again."));
        };
        if status == StatusCode::BAD_REQUEST && body.contains("onboarding_required") {
            return Err(LinkError::plain(format!(
                "Home Assistant is not set up yet. Open {found} and create your account there, \
                 then press Connect again."
            )));
        }
        let now = Instant::now();
        let (state, verifier) = (token(32), token(64));
        let client_id = format!("{origin}/");
        {
            let mut pending = self.pending.lock();
            pending.retain(|(_, waiting)| waiting.expires > now);
            while pending.len() >= 10 {
                pending.remove(0);
            }
            pending.push((
                state.clone(),
                Pending {
                    url: found.clone(),
                    client_id: client_id.clone(),
                    verifier: verifier.clone(),
                    expires: now + APPROVAL,
                },
            ));
        }
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(verifier.as_bytes()));
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", &format!("{origin}{CALLBACK}"))
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .finish();
        Ok(format!("{found}/auth/authorize?{query}"))
    }

    fn node_has_capture(&self) -> Result<(), LinkError> {
        // The route refuses first, with the role's own answer; this is the
        // same rule for any other caller.
        if self.node.has_capture() {
            Ok(())
        } else {
            Err(LinkError::plain(NO_CAMERAS))
        }
    }

    fn finish_connect(me: &Arc<Self>, state: &str, code: &str, error: &str) -> bool {
        let pending = {
            let mut pending = me.pending.lock();
            pending.iter().position(|(key, _)| key == state).map(|index| pending.remove(index).1)
        };
        let Some(pending) = pending.filter(|pending| pending.expires >= Instant::now()) else {
            let mut view = me.view.lock();
            if !view.linked {
                view.find_problem = "That approval is too old. Press Connect again.".to_string();
            }
            return false;
        };
        if !error.is_empty() || code.is_empty() {
            me.view.lock().find_problem =
                "Home Assistant was not approved. Press Connect to try again.".to_string();
            return false;
        }
        let tokens =
            match exchange_code(&me.web, &pending.url, &pending.client_id, code, &pending.verifier)
            {
                Ok(tokens) => tokens,
                Err(error) => {
                    me.view.lock().find_problem = error.message().to_string();
                    return false;
                }
            };
        {
            let mut work = me.work.lock();
            if work.linked() {
                me.revoke(&mut work);
            }
            work.api = None;
            let known = me.view.lock().found.iter().find(|found| found.url == pending.url).cloned();
            let old = work.home();
            let same = text(old.get("url")) == pending.url;
            let kept = |key: &str, otherwise: &str| {
                if same {
                    text(old.get(key)).to_string()
                } else {
                    otherwise.to_string()
                }
            };
            let home = match &known {
                Some(known) => json!({
                    "id": known.id, "name": known.name, "url": pending.url,
                    "version": known.version,
                }),
                None => json!({
                    "id": kept("id", ""),
                    "name": if same { kept("name", "") } else { "Home Assistant".to_string() },
                    "url": pending.url,
                    "version": "",
                }),
            };
            work.state.insert("refresh_token".to_string(), tokens["refresh_token"].clone());
            work.state.insert("client_id".to_string(), json!(pending.client_id));
            work.state.insert("lost".to_string(), json!(""));
            work.state.insert("fresh".to_string(), json!(true));
            work.state.insert("home".to_string(), home);
            me.save(&mut work);
            work.synced = None;
            let mut view = me.view.lock();
            view.find_problem.clear();
            view.problem.clear();
            view.last_sync = None;
            view.cameras_state.clear();
            view.failures = 0;
            view.moved.clear();
            view.next_sync = None;
        }
        tracing::info!("Home Assistant approved TailCam");
        Self::ensure_thread(me);
        me.wake_up();
        true
    }

    fn disconnect(&self, remove: bool) -> Result<(), LinkError> {
        {
            let mut work = self.work.lock();
            let mut note = String::new();
            if remove && work.linked() {
                self.remove_everything(&mut work)?;
            } else if remove && !text(work.state.get("lost")).is_empty() {
                return Err(LinkError::plain(
                    "Home Assistant no longer accepts TailCam, so nothing can be removed there. \
                     Press Connect to approve it again, then disconnect.",
                ));
            }
            if work.linked() {
                self.sender.stop();
                if !self.revoke(&mut work) {
                    note = "Home Assistant did not answer, so it still lists this approval. You \
                            can delete it there, in your profile under Security."
                        .to_string();
                }
            }
            if remove {
                work.state = fresh_state();
                let _ = std::fs::remove_file(self.node.state_file());
                work.saved.clear();
                self.publish(&work);
            } else {
                // Keep the notes: the cameras stay in Home Assistant, still
                // need the feed, and are recognised if it is connected again.
                work.state.insert("refresh_token".to_string(), json!(""));
                work.state.insert("lost".to_string(), json!(""));
                self.save(&mut work);
            }
            work.api = None;
            work.synced = None;
            {
                let mut view = self.view.lock();
                view.sensors = false;
                view.problem.clear();
                view.find_problem = note;
                view.last_sync = None;
                view.cameras_state.clear();
                view.next_search = None;
            }
            self.tend_feed(&mut work);
        }
        self.wake_up();
        Ok(())
    }

    fn remove_everything(&self, work: &mut Work) -> Result<(), LinkError> {
        let mut mine: Vec<String> = work
            .records_view()
            .values()
            .map(|record| text(record.get("entry_id")).to_string())
            .filter(|entry| !entry.is_empty())
            .collect();
        let app = text(work.state.get("app").and_then(|app| app.get("entry_id"))).to_string();
        if !app.is_empty() {
            mine.push(app);
        }
        let mut api = self.signed_in(work);
        let result = (|| -> Result<(), LinkError> {
            let there: HashSet<String> = api
                .get(ENTRIES)?
                .as_array()
                .into_iter()
                .flatten()
                .map(|entry| text(entry.get("entry_id")).to_string())
                .collect();
            for entry_id in &mine {
                if there.contains(entry_id) {
                    api.delete_entry(entry_id)?;
                }
            }
            Ok(())
        })();
        api.close_socket();
        work.api = Some(api);
        result.map_err(|error| match error {
            LinkError::Unreachable(_) => LinkError::plain(
                "Home Assistant is not answering, so TailCam cannot remove its cameras there. \
                 Try again when it is running.",
            ),
            other => other,
        })
    }

    fn revoke(&self, work: &mut Work) -> bool {
        let mut api = self.signed_in(work);
        let revoked = api.revoke().is_ok();
        work.api = Some(api);
        revoked
    }

    /// The signed-in connection, taken out of `work` for the length of a job.
    fn signed_in(&self, work: &mut Work) -> HomeAssistant {
        work.api.take().unwrap_or_else(|| {
            HomeAssistant::new(
                self.web.clone(),
                &work.home_url(),
                text(work.state.get("client_id")),
                text(work.state.get("refresh_token")),
            )
        })
    }

    // -- keeping Home Assistant up to date ---------------------------------
    fn sync(&self, restore: bool) {
        let mut work = self.work.lock();
        if !work.linked() {
            return;
        }
        let mut wait = SYNC_EVERY;
        let mut api = self.signed_in(&mut work);
        let result = self.sync_with(&mut work, &mut api, restore);
        api.close_socket();
        work.api = Some(api);
        let failures = match result {
            Ok(ready) => {
                work.waits = if ready.is_none() { work.waits + 1 } else { 0 };
                let mut view = self.view.lock();
                view.failures = 0;
                view.moved.clear();
                view.problem.clear();
                if (1..=12).contains(&work.waits) {
                    wait = Duration::from_secs(10);
                } else if work.waits > 0 {
                    view.problem = "The cameras are in Home Assistant, but the motion sensors \
                                    are not: its mobile_app integration is off. It is part of \
                                    default_config in configuration.yaml."
                        .to_string();
                }
                view.last_sync =
                    Some(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S+00:00").to_string());
                view.next_alive = Some(Instant::now() + ALIVE_EVERY);
                0
            }
            Err(LinkError::NeedsApproval(message)) => {
                tracing::warn!("Home Assistant needs a new approval");
                self.view.lock().sensors = false;
                work.api = None;
                work.state.insert("refresh_token".to_string(), json!(""));
                work.state.insert("lost".to_string(), json!(message));
                self.publish(&work);
                self.sender.stop();
                self.view.lock().failures
            }
            Err(error) => {
                let mut view = self.view.lock();
                view.failures += 1;
                view.problem = error.message().to_string();
                wait = RETRY;
                if view.failures == 1 {
                    tracing::info!("Home Assistant is not reachable; retrying quietly");
                }
                view.failures
            }
        };
        self.view.lock().next_sync = Some(Instant::now() + wait);
        self.save(&mut work);
        self.tend_feed(&mut work);
        if failures > 0 && failures % 6 == 0 {
            let home = work.home();
            drop(work);
            self.follow(&home);
        }
    }

    /// `None` when something is not ready and should be tried again soon.
    fn sync_with(
        &self,
        work: &mut Work,
        api: &mut HomeAssistant,
        restore: bool,
    ) -> Result<Option<bool>, LinkError> {
        let config = api.get("/api/config")?;
        if config.get("state").and_then(Value::as_str).unwrap_or("RUNNING") != "RUNNING" {
            return Err(LinkError::Unreachable(
                "Home Assistant is still starting. TailCam keeps trying.".to_string(),
            ));
        }
        let mut home = work.home();
        let name = text(config.get("location_name"));
        home.insert(
            "name".to_string(),
            json!(if name.is_empty() { "Home Assistant" } else { name }),
        );
        home.insert("version".to_string(), json!(text(config.get("version"))));
        work.state.insert("home".to_string(), Value::Object(home));
        let user = api.command("auth/current_user", json!({}))?;
        if user.get("is_admin").and_then(Value::as_bool) != Some(true) {
            let _ = api.revoke();
            return Err(LinkError::NeedsApproval(
                "That Home Assistant account is not an administrator. Press Connect and sign in \
                 with an administrator account."
                    .to_string(),
            ));
        }
        let entries = entries_by_id(&api.get(ENTRIES)?);
        if flag(work.state.get("fresh")) {
            let mut mine: Vec<String> = work
                .records_view()
                .values()
                .map(|record| text(record.get("entry_id")).to_string())
                .collect();
            mine.push(text(work.state.get("app").and_then(|app| app.get("entry_id"))).to_string());
            if !mine.iter().any(|entry| entries.contains_key(entry)) {
                // Another home, or everything was deleted there: start over.
                work.state.insert("cameras".to_string(), json!({}));
                work.app().clear();
            }
            work.state.insert("fresh".to_string(), json!(false));
            self.publish(work);
        }
        self.sync_cameras(work, api, &entries, restore)?;
        let ready = self.sync_sensors(work, api, &entries, restore)?;
        self.view.lock().sensors = ready == Some(true);
        work.synced =
            Some(self.node.cameras().into_iter().map(|camera| (camera.id, camera.name)).collect());
        Ok(ready)
    }

    fn sync_cameras(
        &self,
        work: &mut Work,
        api: &mut HomeAssistant,
        entries: &HashMap<String, Value>,
        restore: bool,
    ) -> Result<(), LinkError> {
        let hidden = self.node.hidden();
        let gone: Vec<String> =
            work.records_view().keys().filter(|id| hidden.contains(id)).cloned().collect();
        for camera_id in gone {
            // Deleted in TailCam: delete the entry TailCam made for it.
            let entry_id =
                text(work.records_view().get(&camera_id).and_then(|r| r.get("entry_id")))
                    .to_string();
            if entries.contains_key(&entry_id) {
                api.delete_entry(&entry_id)?;
            }
            work.records().remove(&camera_id);
        }
        let listed = api.command("config/entity_registry/list", json!({}))?;
        let entities: HashMap<String, Value> = listed
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entity| text(entity.get("platform")) == "mjpeg")
            .map(|entity| (text(entity.get("config_entry_id")).to_string(), entity.clone()))
            .collect();
        // Addresses Home Assistant could not open just now.
        let mut unreachable: HashSet<String> = HashSet::new();
        for camera in self.node.cameras() {
            let mut record =
                work.records_view().get(&camera.id).and_then(Value::as_object).cloned();
            if let Some(known) = &record {
                let entry_id = text(known.get("entry_id"));
                let deleted_there = !entry_id.is_empty() && !entries.contains_key(entry_id);
                if flag(known.get("removed")) || deleted_there {
                    if !restore {
                        // Someone deleted it in Home Assistant. Leave it that way.
                        if let Some(Value::Object(kept)) = work.records().get_mut(&camera.id) {
                            kept.insert("removed".to_string(), json!(true));
                        }
                        self.set_camera_state(&camera.id, "removed", "");
                        continue;
                    }
                    record = None;
                } else if restore && entry_id.is_empty() {
                    record = None;
                }
            }
            if record.is_none() {
                // So it is still added if it is off right now.
                work.records().remove(&camera.id);
            }
            let outcome = (|| -> Result<bool, LinkError> {
                let mut record = match record {
                    Some(record) => record,
                    None => {
                        if !self.node.online(&camera.id) {
                            self.set_camera_state(
                                &camera.id,
                                "pending",
                                "This camera is off. It is added when it is back.",
                            );
                            return Ok(false);
                        }
                        let added = self.add_camera(work, api, &camera, &mut unreachable)?;
                        work.records().insert(camera.id.clone(), Value::Object(added.clone()));
                        self.save(work);
                        added
                    }
                };
                let entry_id = text(record.get("entry_id")).to_string();
                let disabled =
                    entries.get(&entry_id).is_some_and(|entry| flag(entry.get("disabled_by")));
                if !entry_id.is_empty()
                    && entries.contains_key(&entry_id)
                    && self.node.online(&camera.id)
                    && !disabled
                    && !shows_picture(api, entities.get(&entry_id))?
                {
                    self.repoint_camera(work, api, &camera, &mut record, &mut unreachable)?;
                }
                let named = self.name_camera(api, &camera, &mut record);
                work.records().insert(camera.id.clone(), Value::Object(record));
                named.map(|()| true)
            })();
            match outcome {
                Ok(true) => self.set_camera_state(&camera.id, "added", ""),
                Ok(false) => {}
                Err(error @ (LinkError::NeedsApproval(_) | LinkError::Unreachable(_))) => {
                    return Err(error)
                }
                Err(error) => self.set_camera_state(&camera.id, "failed", error.message()),
            }
        }
        Ok(())
    }

    fn add_camera(
        &self,
        work: &mut Work,
        api: &mut HomeAssistant,
        camera: &CameraRef,
        unreachable: &mut HashSet<String>,
    ) -> Result<Map<String, Value>, LinkError> {
        let form = api.open_form("mjpeg", false)?;
        let (route, result) = match self.submit(work, api, &form, camera, unreachable) {
            Ok(done) => done,
            Err(error) => {
                api.drop_form(&form.path);
                return Err(error);
            }
        };
        let mut record = Map::new();
        record.insert("entry_id".to_string(), json!(""));
        record.insert("route".to_string(), json!(route.name));
        record.insert("base".to_string(), json!(route.base));
        if text(result.get("type")) != "abort" {
            let entry_id = text(result.pointer("/result/entry_id")).to_string();
            record.insert("entry_id".to_string(), json!(entry_id));
            return Ok(record);
        }
        // Home Assistant already has an entry with this very address.
        record.insert("name".to_string(), json!(camera.name));
        if route.name == "local_network" {
            // Only TailCam knows the feed's password, so an earlier install
            // made that entry, and it still has the password from back then.
            let entry_id = self.entry_for(api, &mjpeg_url(&route.base, &camera.id))?;
            record.insert("entry_id".to_string(), json!(entry_id));
            record.insert("entity_named".to_string(), json!(true));
            self.repoint_camera(work, api, camera, &mut record, unreachable)?;
        }
        // Without an entry_id: the person added it by hand.
        Ok(record)
    }

    fn entry_for(&self, api: &mut HomeAssistant, url: &str) -> Result<String, LinkError> {
        // The router can give one TailCam computer's old address to another,
        // and camera ids are alike on both, so the entry also has to carry
        // this computer's name.
        let mut name = String::new();
        let entries = api.get(ENTRIES)?;
        for entry in entries.as_array().into_iter().flatten() {
            if text(entry.get("domain")) != "mjpeg" {
                continue;
            }
            let entry_id = text(entry.get("entry_id"));
            let has = api.options(entry_id)?;
            if text(has.get("mjpeg_url")) == url {
                if text(has.get("username")) == self.feed_user() {
                    return Ok(entry_id.to_string());
                }
                name = format!(", \"{}\"", text(entry.get("title")));
            }
        }
        Err(LinkError::plain(format!(
            "Home Assistant already has a camera with this computer's address{name}. If it is an \
             old one, delete it there, under Settings, Devices & services, MJPEG IP Camera. \
             Then try again."
        )))
    }

    fn repoint_camera(
        &self,
        work: &mut Work,
        api: &mut HomeAssistant,
        camera: &CameraRef,
        record: &mut Map<String, Value>,
        unreachable: &mut HashSet<String>,
    ) -> Result<(), LinkError> {
        let form = api.open_form(text(record.get("entry_id")), true)?;
        match self.submit(work, api, &form, camera, unreachable) {
            Ok((route, _)) => {
                record.insert("route".to_string(), json!(route.name));
                record.insert("base".to_string(), json!(route.base));
                Ok(())
            }
            Err(error) => {
                api.drop_form(&form.path);
                Err(error)
            }
        }
    }

    /// Offer the camera's address over each route until Home Assistant, which
    /// fetches the picture before it accepts, says yes.
    fn submit(
        &self,
        work: &mut Work,
        api: &mut HomeAssistant,
        form: &Form,
        camera: &CameraRef,
        unreachable: &mut HashSet<String>,
    ) -> Result<(Route, Value), LinkError> {
        let mut trouble = String::new();
        for route in self.routes(work) {
            if unreachable.contains(&route.base) {
                continue;
            }
            let local = route.name == "local_network";
            if local {
                if let Err(error) = self.start_feed(work) {
                    trouble = error.message().to_string();
                    continue;
                }
            }
            let (username, password) = if local {
                (self.feed_user(), self.feed_password(work))
            } else {
                (String::new(), String::new())
            };
            // The form for a new camera asks for its name as well; the one
            // that changes a camera does not take one.
            let answers = json!({
                "name": camera.name,
                "mjpeg_url": mjpeg_url(&route.base, &camera.id),
                "still_image_url": snapshot_url(&route.base, &camera.id),
                "username": username,
                "password": password,
                "verify_ssl": true,
            });
            let result = api.submit_form(form, answers.as_object().unwrap_or(&Map::new()))?;
            if matches!(text(result.get("type")), "create_entry" | "abort") {
                return Ok((route, result));
            }
            let errors =
                result.get("errors").and_then(Value::as_object).cloned().unwrap_or_default();
            if errors.values().any(|error| error == "already_configured") {
                return Err(LinkError::plain(
                    "Another entry in Home Assistant already shows this camera.",
                ));
            }
            if errors.contains_key("still_image_url") {
                return Err(LinkError::plain(
                    "This camera gives no picture right now. TailCam tries again.",
                ));
            }
            unreachable.insert(route.base);
        }
        if !trouble.is_empty() {
            return Err(LinkError::plain(trouble));
        }
        if isolated_container() {
            return Err(LinkError::plain(
                "Home Assistant cannot reach TailCam inside its container. Start the container \
                 with host networking, then try again.",
            ));
        }
        Err(LinkError::plain(
            "Home Assistant cannot reach this computer to get the picture. Run \
             `tailcam network-setup` on this computer, then try again.",
        ))
    }

    /// Give the entry the camera's name, and the first time a short entity
    /// id. A name someone changes in Home Assistant is kept.
    fn name_camera(
        &self,
        api: &mut HomeAssistant,
        camera: &CameraRef,
        record: &mut Map<String, Value>,
    ) -> Result<(), LinkError> {
        let entry_id = text(record.get("entry_id")).to_string();
        if entry_id.is_empty() {
            return Ok(());
        }
        if text(record.get("name")) != camera.name {
            api.command(
                "config_entries/update",
                json!({ "entry_id": entry_id, "title": camera.name }),
            )?;
            record.insert("name".to_string(), json!(camera.name));
        }
        if flag(record.get("entity_named")) {
            return Ok(());
        }
        let entities = api.command("config/entity_registry/list", json!({}))?;
        let entities: Vec<&Value> = entities.as_array().into_iter().flatten().collect();
        let Some(entity) =
            entities.iter().find(|entity| text(entity.get("config_entry_id")) == entry_id)
        else {
            return Ok(());
        };
        // Home Assistant names the entity after the name the form gave it,
        // so it is often right already; its own id does not count as taken.
        let current = text(entity.get("entity_id"));
        let taken: HashSet<&str> = entities
            .iter()
            .map(|entity| text(entity.get("entity_id")))
            .filter(|id| *id != current)
            .collect();
        let base = format!("camera.{}", slugify(&camera.name));
        let new_id = std::iter::once(base.clone())
            .chain((2..200).map(|n| format!("{base}_{n}")))
            .find(|candidate| !taken.contains(candidate.as_str()))
            .filter(|new_id| new_id != current);
        if let Some(new_id) = new_id {
            let renamed = api.command(
                "config/entity_registry/update",
                json!({ "entity_id": current, "new_entity_id": new_id }),
            );
            match renamed {
                Ok(_) => {}
                Err(LinkError::Command(message)) => {
                    tracing::debug!("naming the entity in Home Assistant: {message}");
                }
                Err(other) => return Err(other),
            }
        }
        record.insert("entity_named".to_string(), json!(true));
        Ok(())
    }

    // -- how Home Assistant reaches the pictures ---------------------------
    /// Best first; the one already in use comes before all others.
    fn routes(&self, work: &Work) -> Vec<Route> {
        let mut routes = Vec::new();
        let home = resolve(&host_of(&work.home_url()));
        if home.is_some_and(own_address) {
            routes.push(Route { name: "this_computer", base: self.node.local_base_url() });
        }
        if let Some(base) =
            self.node.tailscale_base_url().filter(|base| base.starts_with("https://"))
        {
            routes.push(Route { name: "tailscale", base });
        }
        if let Some(ip) = self.feed_ip(work) {
            let base = format!("http://{ip}:{}", self.node.feed_port());
            routes.push(Route { name: "local_network", base });
        }
        let in_use = work.route_in_use();
        routes.sort_by_key(|route| route.name != in_use);
        routes
    }

    fn feed_ip(&self, work: &Work) -> Option<Ipv4Addr> {
        let facing = resolve(&host_of(&work.home_url())).and_then(address_facing);
        match facing {
            Some(ip) if nearby(IpAddr::V4(ip)) && !ip.is_loopback() => Some(ip),
            _ => lan_ip(),
        }
    }

    fn device_name(&self) -> String {
        let host = self.node.host_name();
        let host = host.split('.').next().unwrap_or("");
        format!("TailCam {host}").trim().to_string()
    }

    fn feed_user(&self) -> String {
        slugify(&self.device_name())
    }

    fn feed_password(&self, work: &mut Work) -> String {
        if text(work.state.get("feed_password")).is_empty() {
            work.state.insert("feed_password".to_string(), json!(token(32)));
            self.save(work);
        }
        text(work.state.get("feed_password")).to_string()
    }

    /// Have the feed listen on the right address. True when that changed.
    fn start_feed(&self, work: &mut Work) -> Result<bool, LinkError> {
        let port = self.node.feed_port();
        let Some(ip) = self.feed_ip(work) else {
            return Err(LinkError::plain(
                "This computer has no local network address to share the cameras on.",
            ));
        };
        if work.feed.as_ref().is_some_and(|feed| feed.running() && feed.address() == (ip, port)) {
            return Ok(false);
        }
        let before = work.feed.take().map(|mut feed| {
            feed.stop();
            feed.address().0
        });
        let password = self.feed_password(work);
        let feed = self.node.start_feed(ip, port, &password).map_err(LinkError::plain)?;
        work.feed = Some(feed);
        Ok(before.is_some_and(|before| before != ip))
    }

    /// Run the feed exactly while cameras in Home Assistant use it, on this
    /// computer's current address. True when that address changed.
    fn tend_feed(&self, work: &mut Work) -> bool {
        let (mut moved, mut problem) = (false, String::new());
        if work.uses_feed() {
            if self.feed_ip(work).is_none() {
                return false; // no network right now; look again on the next tick
            }
            match self.start_feed(work) {
                Ok(changed) => moved = changed,
                Err(error) => problem = error.message().to_string(),
            }
        } else if let Some(mut feed) = work.feed.take() {
            feed.stop();
        }
        let mut view = self.view.lock();
        if problem != view.feed_problem {
            view.feed_problem = problem.clone();
            if problem.is_empty() {
                view.next_sync = None; // it works again: check the cameras now
            } else {
                tracing::warn!("{problem}");
            }
        }
        moved
    }

    // -- sensors -----------------------------------------------------------
    fn sensor_sources(&self) -> Vec<(String, CameraState)> {
        self.node
            .cameras()
            .into_iter()
            .map(|camera| {
                let state = (
                    self.node.online(&camera.id),
                    self.node.motion_enabled(&camera.id),
                    self.node.motion_active(&camera.id),
                );
                (camera.id, state)
            })
            .collect()
    }

    /// The answer, or nothing when Home Assistant did not take it (it
    /// answers an empty 200 while the part that listens is still loading).
    fn webhook(&self, kind: &str, data: &Value) -> Option<Value> {
        let (url, webhook_id, fresh) = {
            let view = self.view.lock();
            (text(view.home.get("url")).to_string(), view.webhook_id.clone(), view.fresh)
        };
        // Whoever knows the id can control the home it belongs to. After an
        // approval it waits until that home has shown to be the same one.
        if webhook_id.is_empty() || url.is_empty() || fresh {
            return None;
        }
        let (status, body) = send_webhook(&self.web, &url, &webhook_id, kind, data)?;
        if status == StatusCode::GONE {
            // The device was deleted in Home Assistant.
            self.view.lock().next_sync = None;
        }
        body.filter(|body| match body {
            Value::Null => false,
            Value::Object(map) => !map.is_empty(),
            Value::Array(list) => !list.is_empty(),
            _ => true,
        })
    }

    fn post_states(&self, states: &[Value]) -> bool {
        let (linked, failures) = {
            let view = self.view.lock();
            (view.linked, view.failures)
        };
        if !linked || (self.stop.load(Ordering::SeqCst) && failures > 0) {
            return true; // nobody to tell; do not hold up a restart
        }
        if self.webhook("update_sensor_states", &Value::Array(states.to_vec())).is_some() {
            return true;
        }
        if failures == 0 {
            // Find out now whether Home Assistant is there.
            self.view.lock().next_alive = None;
            self.wake_up();
        }
        false
    }

    /// `Some(true)`: the sensors are there. `Some(false)`: not wanted.
    /// `None`: try again soon.
    fn sync_sensors(
        &self,
        work: &mut Work,
        api: &mut HomeAssistant,
        entries: &HashMap<String, Value>,
        restore: bool,
    ) -> Result<Option<bool>, LinkError> {
        let app_entry = text(work.app().get("entry_id")).to_string();
        if !app_entry.is_empty() && !entries.contains_key(&app_entry) {
            work.app().insert("removed".to_string(), json!(true));
        }
        if flag(work.app().get("removed")) && restore {
            work.app().clear();
        }
        let app_entry = text(work.app().get("entry_id")).to_string();
        let disabled = entries.get(&app_entry).is_some_and(|entry| flag(entry.get("disabled_by")));
        let no_webhook = text(work.app().get("webhook_id")).is_empty();
        let mqtt_covers = self.node.mqtt_connected()
            && entries.values().any(|entry| {
                text(entry.get("domain")) == "mqtt" && text(entry.get("state")) == "loaded"
            });
        if flag(work.app().get("removed")) || disabled || (no_webhook && mqtt_covers) {
            self.sender.stop();
            return Ok(Some(false));
        }
        if no_webhook && !self.register_device(work, api)? {
            return Ok(None);
        }
        if text(work.app().get("entry_id")).is_empty() && !self.finish_device(work, api)? {
            return Ok(None);
        }
        if !work.app().get("sensors").is_some_and(Value::is_object) {
            work.app().insert("sensors".to_string(), json!({}));
        }
        let registered = |work: &mut Work| -> Map<String, Value> {
            work.app().get("sensors").and_then(Value::as_object).cloned().unwrap_or_default()
        };
        let hidden = self.node.hidden();
        for camera_id in registered(work).keys().filter(|id| hidden.contains(id)) {
            self.delete_sensors(work, api, camera_id)?;
            if let Some(Value::Object(sensors)) = work.app().get_mut("sensors") {
                sensors.remove(camera_id);
            }
        }
        self.sender.refresh();
        for camera in self.node.cameras() {
            let before = text(registered(work).get(&camera.id)).to_string();
            if before == camera.name && !restore {
                continue;
            }
            for (kind, device_class) in [("motion", "motion"), ("online", "connectivity")] {
                let sensor = sensor_id(&camera.id, kind);
                let taken = self.webhook(
                    "register_sensor",
                    &json!({
                        "name": format!("{} {kind}", camera.name),
                        "type": "binary_sensor",
                        "unique_id": sensor,
                        "device_class": device_class,
                        "icon": null,
                        "state": self.sender.state(&sensor),
                        "attributes": { "camera_id": camera.id },
                    }),
                );
                if taken.is_none() {
                    return Ok(None);
                }
            }
            if !before.is_empty() && before != camera.name {
                self.rename_sensors(api, &app_entry, &camera, &before)?;
            }
            if let Some(Value::Object(sensors)) = work.app().get_mut("sensors") {
                sensors.insert(camera.id.clone(), json!(camera.name));
            }
        }
        self.sender.start();
        self.sender.resend();
        Ok(Some(true))
    }

    /// Home Assistant goes on showing a sensor under the name it was first
    /// registered with, whatever it is registered as later. So the sensors of
    /// a renamed camera are renamed where their owner would do it, and only
    /// where the name is still TailCam's: one chosen in Home Assistant is kept.
    fn rename_sensors(
        &self,
        api: &mut HomeAssistant,
        app_entry: &str,
        camera: &CameraRef,
        before: &str,
    ) -> Result<(), LinkError> {
        let entities = api.command("config/entity_registry/list", json!({}))?;
        let device = self.device_name();
        for kind in ["motion", "online"] {
            let ending = format!("_{}", sensor_id(&camera.id, kind));
            let sensor = entities.as_array().into_iter().flatten().find(|entity| {
                text(entity.get("platform")) == "mobile_app"
                    && (app_entry.is_empty() || text(entity.get("config_entry_id")) == app_entry)
                    && text(entity.get("unique_id")).ends_with(&ending)
            });
            let Some(sensor) = sensor else { continue };
            let chosen = text(sensor.get("name"));
            if !chosen.is_empty() && chosen != format!("{device} {before} {kind}") {
                continue;
            }
            let renamed = api.command(
                "config/entity_registry/update",
                json!({
                    "entity_id": text(sensor.get("entity_id")),
                    "name": format!("{device} {} {kind}", camera.name),
                }),
            );
            match renamed {
                Ok(_) => {}
                Err(LinkError::Command(message)) => {
                    tracing::debug!("renaming a sensor in Home Assistant: {message}");
                }
                Err(other) => return Err(other),
            }
        }
        Ok(())
    }

    fn register_device(&self, work: &mut Work, api: &mut HomeAssistant) -> Result<bool, LinkError> {
        let (status, body) = api.request(
            Method::POST,
            "/api/mobile_app/registrations",
            Some(&json!({
                "app_id": "tailcam",
                "app_name": "TailCam",
                "app_version": self.node.version(),
                "device_id": self.node.node_id(),
                "device_name": self.device_name(),
                "manufacturer": "TailCam",
                "model": "TailCam",
                "os_name": os_name(),
                // Called optional by Home Assistant, but it fails without it.
                "os_version": os_release(),
                "supports_encryption": false,
            })),
            Duration::from_secs(30),
        )?;
        if status != StatusCode::CREATED {
            return Ok(false); // not loaded yet: up to a minute after a start
        }
        let answer: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let webhook_id = text(answer.get("webhook_id")).to_string();
        if webhook_id.is_empty() {
            return Ok(false);
        }
        work.app().insert("webhook_id".to_string(), json!(webhook_id));
        self.save(work);
        Ok(true)
    }

    /// Learn which entry is TailCam's device, and switch off the phone part:
    /// Home Assistant gives every app a location tracker and hangs it on the
    /// person who approved. A camera computer has no use for either.
    fn finish_device(&self, work: &mut Work, api: &mut HomeAssistant) -> Result<bool, LinkError> {
        let Some(config) = self.webhook("get_config", &json!({})) else { return Ok(false) };
        let devices = api.command("config/device_registry/list", json!({}))?;
        let device_id = text(config.get("hass_device_id"));
        let Some(device) = devices
            .as_array()
            .into_iter()
            .flatten()
            .find(|device| !device_id.is_empty() && text(device.get("id")) == device_id)
        else {
            return Ok(false);
        };
        let entry_id = text(device.pointer("/config_entries/0")).to_string();
        work.app().insert("entry_id".to_string(), json!(entry_id));
        let mut home = work.home();
        let instance = text(config.get("instance_id"));
        if !instance.is_empty() {
            home.insert("id".to_string(), json!(instance));
        }
        work.state.insert("home".to_string(), Value::Object(home));
        self.save(work);
        let switched_off = (|| -> Result<(), LinkError> {
            let entities = api.command("config/entity_registry/list", json!({}))?;
            let tracker = entities
                .as_array()
                .into_iter()
                .flatten()
                .find(|entity| {
                    text(entity.get("config_entry_id")) == entry_id
                        && text(entity.get("entity_id")).starts_with("device_tracker.")
                })
                .map(|entity| text(entity.get("entity_id")).to_string());
            let Some(tracker) = tracker else { return Ok(()) };
            api.command(
                "config/entity_registry/update",
                json!({ "entity_id": tracker, "disabled_by": "user" }),
            )?;
            let persons = api.command("person/list", json!({}))?;
            for person in persons.get("storage").and_then(Value::as_array).into_iter().flatten() {
                let trackers: Vec<&str> = person
                    .get("device_trackers")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                if trackers.contains(&tracker.as_str()) {
                    let kept: Vec<&str> =
                        trackers.into_iter().filter(|other| *other != tracker).collect();
                    api.command(
                        "person/update",
                        json!({ "person_id": text(person.get("id")), "device_trackers": kept }),
                    )?;
                }
            }
            Ok(())
        })();
        match switched_off {
            Ok(()) => {}
            Err(LinkError::Command(message)) => {
                tracing::debug!("switching off the location tracker: {message}");
            }
            Err(other) => return Err(other),
        }
        Ok(true)
    }

    fn delete_sensors(
        &self,
        work: &mut Work,
        api: &mut HomeAssistant,
        camera_id: &str,
    ) -> Result<(), LinkError> {
        let webhook_id = text(work.app().get("webhook_id")).to_string();
        let entry_id = text(work.app().get("entry_id")).to_string();
        let mine: Vec<String> = ["motion", "online"]
            .iter()
            .map(|kind| format!("{webhook_id}_{}", sensor_id(camera_id, kind)))
            .collect();
        let entities = api.command("config/entity_registry/list", json!({}))?;
        for entity in entities.as_array().into_iter().flatten() {
            if text(entity.get("config_entry_id")) == entry_id
                && mine.iter().any(|id| id == text(entity.get("unique_id")))
            {
                api.command(
                    "config/entity_registry/remove",
                    json!({ "entity_id": text(entity.get("entity_id")) }),
                )?;
            }
        }
        Ok(())
    }

    // -- status ------------------------------------------------------------
    fn status(&self) -> Value {
        let view = self.view.lock();
        let mut problem = view.find_problem.clone();
        let thread_alive = *self.running.lock();
        let by_itself = self.search_by_itself();
        let state = if !self.node.has_capture() {
            problem = NO_CAMERAS.to_string();
            "not_found"
        } else if view.linked {
            if view.failures > 0 {
                problem = view.problem.clone();
                if !view.moved.is_empty() {
                    problem = format!(
                        "Home Assistant seems to have a new address: {}. If that is right, press \
                         Connect next to it and approve TailCam again.",
                        view.moved
                    );
                }
                "unreachable"
            } else {
                for candidate in [&view.feed_problem, &view.problem] {
                    if !candidate.is_empty() {
                        problem = candidate.clone();
                        break;
                    }
                }
                if view.last_sync.is_some() {
                    "connected"
                } else {
                    "connecting"
                }
            }
        } else if !view.lost.is_empty() {
            if problem.is_empty() {
                problem = view.lost.clone();
            }
            "needs_approval"
        } else if !view.found.is_empty() {
            "found"
        } else if view.searching || (thread_alive && view.searches == 0 && by_itself) {
            "searching"
        } else {
            if problem.is_empty() && isolated_container() {
                problem = "TailCam runs in a container that cannot see your home network. Type \
                           Home Assistant's address."
                    .to_string();
            }
            "not_found"
        };
        let shown = view.linked || !view.lost.is_empty();
        let home = if shown && !view.home.is_empty() {
            json!({
                "name": text(view.home.get("name")),
                "url": text(view.home.get("url")),
                "version": text(view.home.get("version")),
            })
        } else {
            Value::Null
        };
        let cameras: Vec<Value> = if view.linked {
            self.node
                .cameras()
                .into_iter()
                .map(|camera| {
                    let (state, problem) = view
                        .cameras_state
                        .get(&camera.id)
                        .cloned()
                        .unwrap_or_else(|| ("pending".to_string(), String::new()));
                    json!({
                        "camera_id": camera.id, "name": camera.name,
                        "state": state, "problem": problem,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        json!({
            "state": state,
            "auto_search": by_itself,
            "found": view.found.iter().map(FoundHome::json).collect::<Vec<_>>(),
            "home": home,
            "problem": problem,
            "route": if shown { view.route.clone() } else { String::new() },
            "feed_port": self.node.feed_port(),
            "sensors": view.linked && view.sensors,
            "last_sync": view.last_sync,
            "cameras": cameras,
        })
    }
}

const NO_CAMERAS: &str = "This TailCam has no cameras of its own. Connect Home Assistant on the \
                          computer the cameras are plugged into.";

fn entries_by_id(entries: &Value) -> HashMap<String, Value> {
    entries
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| (text(entry.get("entry_id")).to_string(), entry.clone()))
        .collect()
}

/// Whether Home Assistant gets this camera's picture right now.
fn shows_picture(api: &mut HomeAssistant, entity: Option<&Value>) -> Result<bool, LinkError> {
    let Some(entity) = entity.filter(|entity| !flag(entity.get("disabled_by"))) else {
        return Ok(true); // switched off in Home Assistant; not ours to judge
    };
    let path = format!("/api/camera_proxy/{}", text(entity.get("entity_id")));
    let (status, body) = api.request(Method::GET, &path, None, Duration::from_secs(20))?;
    Ok(status == StatusCode::NOT_FOUND || body.starts_with(b"\xff\xd8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_origin_must_be_the_address_the_request_came_to() {
        let host = "127.0.0.1:8088";
        assert_eq!(check_origin("http://127.0.0.1:8088", host).unwrap(), "http://127.0.0.1:8088");
        assert_eq!(check_origin("http://127.0.0.1:8088/", host).unwrap(), "http://127.0.0.1:8088");
        assert_eq!(
            check_origin("https://Cam.tail1.ts.net", " cam.tail1.ts.net ").unwrap(),
            "https://Cam.tail1.ts.net"
        );
        assert_eq!(check_origin("http://[::1]:8088", "[::1]:8088").unwrap(), "http://[::1]:8088");
        for refused in [
            "http://evil.example",
            "http://localhost:8088",
            "http://127.0.0.1:8088/somewhere",
            "http://127.0.0.1:8088?x=1",
            "http://127.0.0.1:8088#x",
            "http://user@127.0.0.1:8088",
            "ftp://127.0.0.1:8088",
            "127.0.0.1:8088",
            "",
        ] {
            assert_eq!(
                check_origin(refused, host),
                Err(LinkError::plain(OPEN_IN_BROWSER)),
                "{refused:?}"
            );
        }
        // A number Home Assistant would refuse to send a browser back to.
        let tailnet = check_origin("http://100.101.102.103:8088", "100.101.102.103:8088");
        assert!(tailnet.unwrap_err().message().contains("the one ending in .ts.net"));
        assert!(check_origin("http://8.8.8.8", "8.8.8.8").is_err());
        assert!(check_origin("http://192.168.1.20:8088", "192.168.1.20:8088").is_ok());
    }

    #[test]
    fn camera_addresses_escape_what_an_address_cannot_carry() {
        assert_eq!(
            mjpeg_url("http://127.0.0.1:8088", "/dev/video0"),
            "http://127.0.0.1:8088/stream//dev/video0.mjpg"
        );
        assert_eq!(
            snapshot_url("http://h", "usb cam#1"),
            "http://h/stream/usb%20cam%231/snapshot.jpg"
        );
        assert_eq!(slugify("TailCam front-hall"), "tailcam_front_hall");
        assert_eq!(slugify("  Porch!! Cam  "), "porch_cam");
        assert_eq!(slugify("!!!"), "cam");
    }

    #[test]
    fn the_file_is_written_as_1_11_writes_it_and_for_this_user_only() {
        let dir =
            std::env::temp_dir().join(format!("tailcam-ha-{}-{}", std::process::id(), token(4)));
        let path = dir.join("homeassistant.json");
        assert_eq!(load(&path), fresh_state());
        let mut state = fresh_state();
        state.insert("refresh_token".to_string(), json!("secret"));
        state.insert("home".to_string(), json!({"id": "", "name": "My Home"}));
        let text = file_text(&state);
        assert_eq!(
            text,
            "{\n \"cameras\": {},\n \"refresh_token\": \"secret\",\n \"home\": {\n  \"id\": \"\",\n  \"name\": \"My Home\"\n }\n}"
        );
        write_private(&path, &text).unwrap();
        assert_eq!(load(&path), state);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Nothing is left behind beside it.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        // A file that is not what it should be is started over, with its cameras key.
        std::fs::write(&path, "[1, 2]").unwrap();
        assert_eq!(load(&path), fresh_state());
        std::fs::write(&path, "{\"refresh_token\": \"x\"}").unwrap();
        assert_eq!(load(&path).get("cameras"), Some(&json!({})));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tokens_are_long_and_never_the_same() {
        assert_eq!(token(32).len(), 43);
        assert_eq!(token(64).len(), 86);
        assert_ne!(token(32), token(32));
        assert!(token(32).chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }
}
