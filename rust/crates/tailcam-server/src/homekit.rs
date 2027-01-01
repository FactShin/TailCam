//! The Apple HomeKit bridge: what it should be, and keeping it that way.
//!
//! Ported from the `HomeKitBridge` class in
//! `src/tailcam/integrations/homekit.py` of TailCam 1.11. The bridge itself
//! runs in the Python add-on (`tailcam_addon::HomeKit`); this is the
//! server's side, which is everything but the accessories:
//!
//! - a watch thread that starts the bridge as soon as this computer has a
//!   home network address and a camera, and restarts it when either changes;
//! - the first start, which picks a setup code, a name that says which
//!   computer this is, and a port nobody else is using;
//! - which accessory number belongs to which camera, kept on disk, because a
//!   paired home remembers rooms and automations by those numbers;
//! - the sentence for the owner when the bridge cannot run.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Condvar, Mutex};
use rand::Rng;
use serde_json::{json, Map, Value};
use tailcam_addon::homekit::{
    stream_command, BridgeCamera, BridgePlan, BridgeStatus, CameraState, Readiness,
};
use tailcam_addon::HomeKit;
use tailcam_capture::CameraStatus;
use tailcam_core::config::{AppConfig, HomeKitConfig};
use tailcam_core::{hostinfo, pyjson};
use tailcam_homeassistant::net::{in_container, isolated_container, lan_ip};
use tailcam_notify::{mjpeg_url, selected_cameras, snapshot_url};

use crate::alerts::camera_summaries;
use crate::context::AppContext;

/// How often to look for a new address, a new camera, or a cause that is gone.
const WATCH: Duration = Duration::from_secs(10);
/// How often the bridge hears which cameras are online and moving.
const TELL: Duration = Duration::from_secs(1);
/// How long a "cannot run here" is believed by the watch thread. Finding out
/// starts a Python, and installing one is rare. The settings page asks more
/// often while somebody looks at it, and its answer is shared.
const MISSING_FOR_WATCH: Duration = Duration::from_secs(300);
const MISSING_FOR_PAGE: Duration = Duration::from_secs(30);

const KEPT_OFF: &str = "HomeKit is kept off on this computer by TAILCAM_HOMEKIT=0.";
const NOT_INSTALLED: &str =
    "The HomeKit part of TailCam is not installed. Run: tailcam addon install homekit";
const NO_PYTHON: &str = "HomeKit needs Python 3.9 or newer, and this computer has none. \
                         Install Python, then run: tailcam addon install homekit";
const TOO_OLD: &str = "The HomeKit part of TailCam is out of date: it would let anyone on \
                       your network add your cameras without the setup code. Run: tailcam \
                       addon install homekit";
const NOT_IN_THIS_IMAGE: &str = "This TailCam image was built without Apple Home. Use one \
                                 built without WITH_HOMEKIT=0, or install TailCam \
                                 without Docker.";
const IN_A_CONTAINER: &str = "TailCam runs in a container that your home network can't see. \
                              Start it with host networking (Linux only), or install TailCam \
                              without Docker.";
const NO_NETWORK: &str = "This computer is not on a home network yet. HomeKit starts when it is.";
const NO_CAMERA: &str = "No camera yet. Plug one in and HomeKit starts by itself.";
const ON_A_HUB: &str = "This TailCam has no cameras of its own. Use HomeKit on the computer the \
                        cameras are plugged into.";

/// Setup codes HomeKit refuses as too easy to guess.
const PIN_BLOCKLIST: [&str; 12] = [
    "12345678", "87654321", "00000000", "11111111", "22222222", "33333333", "44444444", "55555555",
    "66666666", "77777777", "88888888", "99999999",
];

/// A well-formed, non-trivial HomeKit setup code (`XXX-XX-XXX`).
pub fn valid_pin(pin: &str) -> bool {
    let bytes = pin.as_bytes();
    let shaped = bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            3 | 6 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    shaped && !PIN_BLOCKLIST.contains(&pin.replace('-', "").as_str())
}

pub fn generate_pin() -> String {
    let mut rng = rand::rng();
    loop {
        let digits: String = (0..8).map(|_| char::from(b'0' + rng.random_range(0..10u8))).collect();
        let pin = format!("{}-{}-{}", &digits[0..3], &digits[3..5], &digits[5..8]);
        if valid_pin(&pin) {
            return pin;
        }
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A name Apple Home accepts: letters, digits, spaces and simple marks, with
/// a letter or digit at both ends. The add-on does the same to every camera
/// name; this one is for the name the bridge is given on its first start.
pub fn homekit_name(name: &str) -> String {
    let mut clean = String::new();
    for c in name.chars() {
        let kept = (is_word(c) && c != '_') || "'&,.-".contains(c);
        if kept {
            clean.push(c);
        } else if !clean.ends_with(' ') {
            clean.push(' ');
        }
    }
    let clean: String = clean.chars().take(64).collect();
    let clean = clean.trim_matches(|c| !is_word(c));
    if clean.is_empty() {
        "Camera".to_string()
    } else {
        clean.to_string()
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |since| since.as_secs_f64())
}

/// A camera as the bridge shows it. Two equal lists need no restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exposed {
    pub aid: u32,
    pub id: String,
    pub name: String,
    /// False for a camera a paired home still has a room for, but which is
    /// not here right now.
    pub present: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Remembered {
    aid: u32,
    name: String,
    seen: f64,
}

/// Which HomeKit accessory number belongs to which camera, kept on disk.
///
/// A paired home remembers rooms, names and automations by these numbers, so
/// a number is never handed to another camera, even after its own is
/// unplugged. The file is the one 1.11 writes, so a home paired there keeps
/// everything here.
pub struct CameraNumbers {
    path: PathBuf,
    pub setup_id: String,
    cameras: Vec<(String, Remembered)>,
}

impl CameraNumbers {
    /// A paired home forgets a camera's room and automations the moment the
    /// bridge stops listing it. Keep listing one that did not come up after
    /// a restart.
    const KEEP_MISSING_SECONDS: f64 = 7.0 * 86400.0;

    pub fn load(path: &Path) -> Self {
        let mut numbers =
            Self { path: path.to_path_buf(), setup_id: String::new(), cameras: Vec::new() };
        match std::fs::read_to_string(path) {
            Ok(text) => {
                if let Err(why) = numbers.read(&text) {
                    tracing::warn!(
                        "HomeKit camera list {} could not be read: {why}",
                        path.display()
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!("HomeKit camera list {} could not be read: {error}", path.display());
            }
        }
        let shaped = numbers.setup_id.len() == 4
            && numbers.setup_id.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase());
        if !shaped {
            const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
            let mut rng = rand::rng();
            numbers.setup_id =
                (0..4).map(|_| char::from(ALPHABET[rng.random_range(0..ALPHABET.len())])).collect();
        }
        numbers
    }

    /// Take over what the file says. A file that is damaged anywhere counts
    /// for nothing, except a setup id that was read before the damage.
    fn read(&mut self, text: &str) -> Result<(), String> {
        let data: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
        let data = data.as_object().ok_or("it is not a list of cameras")?;
        self.setup_id =
            data.get("setup_id").and_then(Value::as_str).unwrap_or_default().to_string();
        let listed = data.get("cameras").and_then(Value::as_object).ok_or("it lists no cameras")?;
        let mut cameras = Vec::new();
        for (id, entry) in listed {
            let aid = match entry.get("aid") {
                Some(Value::Number(number)) => number.as_u64(),
                Some(Value::String(text)) => text.trim().parse().ok(),
                _ => None,
            };
            let aid = aid
                .and_then(|aid| u32::try_from(aid).ok())
                .ok_or_else(|| format!("camera {id} has no number"))?;
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("camera {id} has no name"))?;
            let seen = entry
                .get("seen")
                .and_then(Value::as_f64)
                .ok_or_else(|| format!("camera {id} was never seen"))?;
            cameras.push((id.clone(), Remembered { aid, name: name.to_string(), seen }));
        }
        self.cameras = cameras;
        Ok(())
    }

    fn position(&self, id: &str) -> Option<usize> {
        self.cameras.iter().position(|(known, _)| known == id)
    }

    /// Numbers for the `(id, name)` cameras that are here now, in order.
    pub fn assign(
        &mut self,
        cameras: &[(String, String)],
        paired: bool,
        now: f64,
    ) -> std::io::Result<Vec<Exposed>> {
        let before = self.cameras.len();
        if !paired {
            // No home remembers the numbers of cameras that left.
            self.cameras.retain(|(id, _)| cameras.iter().any(|(here, _)| here == id));
        }
        let mut changed = self.cameras.len() != before;
        let mut exposed = Vec::new();
        for (id, name) in cameras {
            let at = match self.position(id) {
                Some(at) => at,
                None => {
                    // Same numbers, in the same order, that HAP-python handed
                    // out before 1.11.0, so a home paired back then still
                    // matches.
                    let mut used: HashSet<u32> =
                        self.cameras.iter().map(|(_, known)| known.aid).collect();
                    used.extend([1, 7]);
                    let aid = (2..).find(|number| !used.contains(number)).unwrap_or(2);
                    self.cameras
                        .push((id.clone(), Remembered { aid, name: String::new(), seen: 0.0 }));
                    self.cameras.len() - 1
                }
            };
            let entry = &mut self.cameras[at].1;
            if entry.name != *name || (now - entry.seen).abs() > 3600.0 {
                entry.name.clone_from(name);
                entry.seen = now;
                changed = true;
            }
            exposed.push(Exposed {
                aid: entry.aid,
                id: id.clone(),
                name: name.clone(),
                present: true,
            });
        }
        if changed {
            self.save()?;
        }
        Ok(exposed)
    }

    /// Cameras seen in the last week that are not here now.
    pub fn missing(&self, present: &HashSet<&str>, now: f64) -> Vec<Exposed> {
        let oldest = now - Self::KEEP_MISSING_SECONDS;
        self.cameras
            .iter()
            .filter(|(id, known)| !present.contains(id.as_str()) && known.seen > oldest)
            .map(|(id, known)| Exposed {
                aid: known.aid,
                id: id.clone(),
                name: known.name.clone(),
                present: false,
            })
            .collect()
    }

    fn save(&self) -> std::io::Result<()> {
        let cameras: Map<String, Value> = self
            .cameras
            .iter()
            .map(|(id, known)| {
                (id.clone(), json!({ "aid": known.aid, "name": known.name, "seen": known.seen }))
            })
            .collect();
        let text = pyjson::dumps_indent_ascii(
            &json!({ "setup_id": self.setup_id, "cameras": cameras }),
            1,
        );
        let folder = self.path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(folder)?;
        // Written beside it and moved into place, so a power cut leaves the
        // old list or the new one, never half of one.
        let beside =
            folder.join(format!(".homekit.{}.{:08x}", std::process::id(), rand::random::<u32>()));
        let written =
            write_private(&beside, &text).and_then(|()| std::fs::rename(&beside, &self.path));
        if written.is_err() {
            let _ = std::fs::remove_file(&beside);
        }
        written
    }
}

/// For this user only: the file says which cameras a home has.
fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(text.as_bytes())
}

/// Whether another program has the port: one that answers, or one that only
/// holds it. Windows sets whole ranges aside for Hyper-V, where nobody
/// answers either.
fn port_taken(address: Ipv4Addr, port: u16) -> bool {
    let target = SocketAddr::from((address, port));
    TcpStream::connect_timeout(&target, Duration::from_millis(500)).is_ok()
        || TcpListener::bind(target).is_err()
}

fn computer_name(configured: &str) -> String {
    if !configured.is_empty() {
        return configured.to_string();
    }
    tailcam_fleet::hostname().split('.').next().unwrap_or_default().to_string()
}

fn state_file(ctx: &AppContext) -> PathBuf {
    ctx.paths.config_dir().join("homekit.state")
}

fn numbers_file(ctx: &AppContext) -> PathBuf {
    ctx.paths.config_dir().join("homekit-cameras.json")
}

/// Whether the pairing file says a home has added this bridge. For when no
/// bridge is running to ask.
fn paired_on_file(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    let Ok(state) = serde_json::from_str::<Value>(&text) else { return false };
    match state.get("paired_clients") {
        Some(Value::Object(clients)) => !clients.is_empty(),
        Some(Value::Array(clients)) => !clients.is_empty(),
        _ => false,
    }
}

/// A power cut can leave the pairing file empty or cut off. The pairing in it
/// is lost either way, so start without one instead of never again.
fn set_damaged_state_aside(path: &Path) -> std::io::Result<()> {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if serde_json::from_slice::<Value>(&text).is_ok() {
        return Ok(());
    }
    std::fs::rename(path, path.with_file_name("homekit.state.damaged"))?;
    tracing::warn!(
        "The HomeKit pairing was damaged and is lost. Remove TailCam in the Home app, then add \
         it again."
    );
    Ok(())
}

/// Everything the bridge is built from; a change means a restart.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Shape {
    address: Ipv4Addr,
    port: u16,
    pin: String,
    bridge_name: String,
    ffmpeg: String,
    cameras: Vec<Exposed>,
}

#[derive(Default)]
struct Work {
    /// What the running bridge was built from.
    running: Option<Shape>,
    /// What the bridge was last told about the cameras, and when.
    told: Option<(Instant, Vec<CameraState>)>,
}

#[derive(Default)]
struct Stop {
    stopped: Mutex<bool>,
    wake: Condvar,
}

impl Stop {
    fn set(&self) {
        *self.stopped.lock() = true;
        self.wake.notify_all();
    }

    fn is_set(&self) -> bool {
        *self.stopped.lock()
    }

    /// True once stopped; false when `time` passed first.
    fn wait(&self, time: Duration) -> bool {
        let mut stopped = self.stopped.lock();
        if !*stopped {
            self.wake.wait_for(&mut stopped, time);
        }
        *stopped
    }
}

/// The bridge and what keeps it running. Making one starts nothing.
pub struct Keeper {
    bridge: Arc<HomeKit>,
    /// Held while the bridge is brought in line, which can take a while.
    work: Mutex<Work>,
    /// Why the bridge is not running, for the settings page. Never held long.
    error: Mutex<String>,
    watch: Mutex<Option<Arc<Stop>>>,
}

fn keeper(ctx: &AppContext) -> Arc<Keeper> {
    ctx.alerts
        .homekit
        .get_or_init(|| {
            Arc::new(Keeper {
                bridge: HomeKit::new(tailcam_addon::launcher(ctx.paths.clone(), &["pyhap"])),
                work: Mutex::new(Work::default()),
                error: Mutex::new(String::new()),
                watch: Mutex::new(None),
            })
        })
        .clone()
}

/// The configured ffmpeg if it can be found, else the one recordings and
/// timelapses use: a service rarely has a package manager's folder on its
/// path.
fn ffmpeg(config: &HomeKitConfig) -> String {
    let configured = match config.ffmpeg.trim() {
        "" => "ffmpeg",
        name => name,
    };
    if let Some(found) = tailcam_core::proc::which(configured) {
        return found.to_string_lossy().into_owned();
    }
    if configured != "ffmpeg" && Path::new(configured).is_file() {
        return configured.to_string();
    }
    match tailcam_media::ffmpeg::path() {
        Some(path) => path.to_string_lossy().into_owned(),
        None => config.ffmpeg.clone(),
    }
}

fn ffmpeg_present(config: &HomeKitConfig) -> bool {
    let configured = match config.ffmpeg.trim() {
        "" => "ffmpeg",
        name => name,
    };
    tailcam_core::proc::which(configured).is_some() || tailcam_media::ffmpeg::available()
}

/// The cameras the bridge shows: the ones that are here, and, for a paired
/// home, the ones it still has a room for.
fn cameras(ctx: &AppContext, paired: bool) -> Result<Vec<Exposed>, String> {
    let (selected, hidden) = {
        let config = ctx.config.read();
        (config.homekit.cameras.clone(), config.cameras.hidden.clone())
    };
    let here: Vec<(String, String)> = selected_cameras(&camera_summaries(&ctx.manager), &selected)
        .into_iter()
        .map(|camera| (camera.id, camera.name))
        .collect();
    let file = numbers_file(ctx);
    let mut numbers = CameraNumbers::load(&file);
    let now = now();
    let mut exposed = numbers
        .assign(&here, paired, now)
        .map_err(|error| format!("Could not save {}: {error}", file.display()))?;
    if paired {
        let present: HashSet<&str> = here.iter().map(|(id, _)| id.as_str()).collect();
        exposed.extend(numbers.missing(&present, now).into_iter().filter(|camera| {
            !hidden.contains(&camera.id) && (selected.is_empty() || selected.contains(&camera.id))
        }));
    }
    Ok(exposed)
}

/// Why the bridge can't run right now, as a sentence for the owner. Empty
/// when it can.
fn why_not(ctx: &AppContext, keeper: &Keeper, paired: bool) -> Result<&'static str, String> {
    if HomeKitConfig::kept_off_here() {
        return Ok(KEPT_OFF);
    }
    match keeper.bridge.readiness(MISSING_FOR_WATCH) {
        Readiness::Ready => {}
        Readiness::TooOld => return Ok(TOO_OLD),
        // Nobody installs anything inside a container: the image has it
        // or it does not.
        Readiness::NoLibrary | Readiness::NoPython if in_container() => {
            return Ok(NOT_IN_THIS_IMAGE)
        }
        Readiness::NoLibrary => return Ok(NOT_INSTALLED),
        Readiness::NoPython => return Ok(NO_PYTHON),
    }
    if isolated_container() {
        return Ok(IN_A_CONTAINER);
    }
    if lan_ip().is_none() {
        return Ok(NO_NETWORK);
    }
    if cameras(ctx, paired)?.is_empty() {
        return Ok(NO_CAMERA);
    }
    Ok("")
}

/// HomeKit never ran here: pick a setup code, a name that says which computer
/// this is, and a port that no other program (Homebridge likes the same one)
/// is using.
fn first_start(ctx: &AppContext, address: Ipv4Addr, paired: bool) -> Result<(), String> {
    let (mut homekit, computer) = {
        let config = ctx.config.read();
        (config.homekit.clone(), computer_name(&config.node.name))
    };
    homekit.pin = generate_pin();
    if homekit.bridge_name == HomeKitConfig::default().bridge_name && !paired {
        homekit.bridge_name = homekit_name(&format!("TailCam {computer}"));
    }
    let wanted = u32::from(homekit.port);
    homekit.port = (wanted..(wanted + 20).min(65536))
        .filter_map(|port| u16::try_from(port).ok())
        .find(|port| !port_taken(address, *port))
        .unwrap_or(homekit.port);
    // Saved into the file as it is now. This run's own settings can be older
    // than it, or come from options that were meant for this run only.
    let mut saved = AppConfig::load(ctx.paths.config_file()).map_err(|error| error.to_string())?;
    saved.homekit.pin.clone_from(&homekit.pin);
    saved.homekit.bridge_name.clone_from(&homekit.bridge_name);
    saved.homekit.port = homekit.port;
    saved.save().map_err(|error| error.to_string())?;
    let mut config = ctx.config.write();
    config.homekit.pin = homekit.pin;
    config.homekit.bridge_name = homekit.bridge_name;
    config.homekit.port = homekit.port;
    Ok(())
}

fn shape(ctx: &AppContext, address: Ipv4Addr, paired: bool) -> Result<Shape, String> {
    let cameras = cameras(ctx, paired)?;
    let config = ctx.config.read().homekit.clone();
    Ok(Shape {
        address,
        port: config.port,
        pin: config.pin,
        bridge_name: config.bridge_name,
        ffmpeg: config.ffmpeg,
        cameras,
    })
}

fn start_bridge(ctx: &AppContext, keeper: &Keeper, shape: &Shape) -> Result<(), String> {
    let persist = state_file(ctx);
    let prepared = std::fs::create_dir_all(ctx.paths.config_dir())
        .and_then(|()| set_damaged_state_aside(&persist));
    prepared.map_err(|error| format!("{}: {error}", persist.display()))?;
    let (config, port) = {
        let config = ctx.config.read();
        (config.homekit.clone(), config.server.port)
    };
    // The bridge reads this server's own streams over loopback.
    let base = format!("http://127.0.0.1:{port}");
    // A Home tile needs neither full rate nor full size; fewer, smaller
    // JPEGs keep the source and the transcode cheap. The camera's own
    // stream settings still cap both.
    let (fps, width) = if hostinfo::is_low_power() { (10, 960) } else { (15, 1280) };
    let cameras = shape
        .cameras
        .iter()
        .map(|camera| {
            let source = format!("{}?fps={fps}&w={width}", mjpeg_url(&base, &camera.id));
            BridgeCamera {
                aid: camera.aid,
                id: camera.id.clone(),
                name: camera.name.clone(),
                snapshot: snapshot_url(&base, &camera.id),
                stream_cmd: stream_command(
                    &source,
                    hostinfo::x264_preset(),
                    hostinfo::encode_threads(),
                ),
            }
        })
        .collect();
    let plan = BridgePlan {
        port: shape.port,
        pin: shape.pin.clone(),
        bridge_name: shape.bridge_name.clone(),
        persist_file: persist,
        address: shape.address.to_string(),
        setup_id: CameraNumbers::load(&numbers_file(ctx)).setup_id,
        ffmpeg: ffmpeg(&config),
        cameras,
    };
    keeper.bridge.start(&plan)?;
    tracing::info!(
        "HomeKit bridge '{}' started on {}:{} with {} camera(s)",
        plan.bridge_name,
        plan.address,
        plan.port,
        plan.cameras.len()
    );
    Ok(())
}

fn stop_bridge(keeper: &Keeper, work: &mut Work) {
    work.running = None;
    work.told = None;
    keeper.bridge.stop();
}

/// Tell the bridge which of its cameras are online and which see movement:
/// when that changed, and now and then regardless.
fn tell(ctx: &AppContext, keeper: &Keeper, work: &mut Work) {
    let Some(shape) = &work.running else { return };
    let states: Vec<CameraState> = shape
        .cameras
        .iter()
        .map(|camera| {
            let online = ctx.manager.status(&camera.id) != CameraStatus::Offline;
            CameraState {
                id: camera.id.clone(),
                online,
                moving: online && ctx.motion_active(&camera.id),
            }
        })
        .collect();
    let same = work.told.as_ref().is_some_and(|(at, told)| *told == states && at.elapsed() < WATCH);
    if !same {
        keeper.bridge.follow(&states);
        work.told = Some((Instant::now(), states));
    }
}

/// `Ok(None)`: the bridge runs as it should already. `Ok(Some(problem))`: it
/// was brought in line; `problem` is why it is not running, or empty.
fn bring_in_line(
    ctx: &AppContext,
    keeper: &Keeper,
    work: &mut Work,
) -> Result<Option<&'static str>, String> {
    let live = keeper.bridge.status();
    let paired = if live.running { live.paired } else { paired_on_file(&state_file(ctx)) };
    let problem = why_not(ctx, keeper, paired)?;
    let wanted = match lan_ip() {
        Some(address) if problem.is_empty() => {
            if !valid_pin(&ctx.config.read().homekit.pin) {
                first_start(ctx, address, paired)?;
            }
            Some(shape(ctx, address, paired)?)
        }
        _ => None,
    };
    if live.running && wanted == work.running {
        return Ok(None);
    }
    match wanted {
        Some(shape) => {
            // The service replaces its own bridge; its Python stays.
            work.running = None;
            work.told = None;
            start_bridge(ctx, keeper, &shape)?;
            work.running = Some(shape);
            tell(ctx, keeper, work);
            Ok(Some(""))
        }
        None => {
            stop_bridge(keeper, work);
            Ok(Some(if problem.is_empty() { NO_NETWORK } else { problem }))
        }
    }
}

/// Bring the bridge in line with the settings, network and cameras.
fn sync(ctx: &AppContext, keeper: &Keeper, stop: Option<&Stop>) {
    let mut work = keeper.work.lock();
    if stop.is_some_and(Stop::is_set) {
        return; // stopped while waiting for the lock
    }
    let problem = match bring_in_line(ctx, keeper, &mut work) {
        Ok(None) => return,
        Ok(Some(problem)) => problem.to_string(),
        Err(problem) => {
            stop_bridge(keeper, &mut work);
            problem
        }
    };
    let mut error = keeper.error.lock();
    if !problem.is_empty() && problem != *error {
        tracing::warn!("HomeKit is not running. {problem}");
    }
    *error = problem;
}

fn watch(ctx: &AppContext, keeper: &Keeper, stop: &Stop) {
    while !stop.is_set() {
        sync(ctx, keeper, Some(stop));
        let next = Instant::now() + WATCH;
        while Instant::now() < next {
            if stop.wait(TELL) {
                return;
            }
            // Not while a settings change has the bridge: it tells it itself.
            if let Some(mut work) = keeper.work.try_lock() {
                tell(ctx, keeper, &mut work);
            }
        }
    }
}

fn wanted(ctx: &AppContext) -> bool {
    ctx.has_role("capture") && ctx.config.read().homekit.enabled
}

/// Keep the bridge running from now on. Returns at once; the network may not
/// be up yet when the service starts.
pub fn start(ctx: &AppContext) {
    if !wanted(ctx) {
        return;
    }
    let keeper = keeper(ctx);
    let mut watching = keeper.watch.lock();
    if watching.is_some() {
        return;
    }
    if HomeKitConfig::kept_off_here() {
        drop(watching);
        sync(ctx, &keeper, None); // only notes the reason for Settings
        return;
    }
    let Some(me) = ctx.arc() else { return };
    let stop = Arc::new(Stop::default());
    let (theirs, watcher) = (stop.clone(), keeper.clone());
    let spawned = std::thread::Builder::new()
        .name("homekit-watch".to_string())
        .spawn(move || watch(&me, &watcher, &theirs));
    match spawned {
        Ok(_) => *watching = Some(stop),
        Err(error) => tracing::warn!("HomeKit could not be watched over: {error}"),
    }
}

/// Stop the bridge and stop watching over it.
pub fn stop(ctx: &AppContext) {
    let Some(keeper) = ctx.alerts.homekit.get() else { return };
    if let Some(stop) = keeper.watch.lock().take() {
        stop.set();
    }
    // A watch thread that was waiting for this lock sees it was stopped.
    let mut work = keeper.work.lock();
    stop_bridge(keeper, &mut work);
    keeper.error.lock().clear();
}

/// Stop, and start again to the settings as they are now. Blocks while the
/// bridge starts, so that whoever changed a setting sees what came of it.
pub fn restart(ctx: &AppContext) {
    stop(ctx);
    if wanted(ctx) {
        let keeper = keeper(ctx);
        // Somebody asked, perhaps right after installing what was missing.
        keeper.bridge.recheck();
        sync(ctx, &keeper, None);
        start(ctx);
    }
}

/// Forget every paired controller, then run the bridge again if it is on.
pub fn reset_pairing(ctx: &AppContext) {
    stop(ctx);
    for path in [state_file(ctx), numbers_file(ctx)] {
        if let Err(error) = std::fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::debug!("HomeKit state unlink: {error}");
            }
        }
    }
    restart(ctx);
}

pub fn shutdown(ctx: &AppContext) {
    stop(ctx);
}

/// The bridge as the Integrations page shows it.
pub fn status(ctx: &AppContext) -> Value {
    let config: HomeKitConfig = ctx.config.read().homekit.clone();
    let cameras: Vec<Value> = selected_cameras(&camera_summaries(&ctx.manager), &[])
        .into_iter()
        .map(|camera| json!({ "id": camera.id, "name": camera.name }))
        .collect();
    let keeper = keeper(ctx);
    // Whether the library is there is asked even while HomeKit is off: the
    // dashboard says so beside the switch. Asking starts no bridge.
    let available = keeper.bridge.readiness(MISSING_FOR_PAGE) == Readiness::Ready;
    let live: BridgeStatus = keeper.bridge.status();
    let paired = if live.running { live.paired } else { paired_on_file(&state_file(ctx)) };
    let error =
        if ctx.has_role("capture") { keeper.error.lock().clone() } else { ON_A_HUB.to_string() };
    json!({
        "enabled": config.enabled,
        "available": available,
        "ffmpeg_present": ffmpeg_present(&config),
        "running": live.running,
        "paired": paired,
        "pin": if valid_pin(&config.pin) { config.pin.as_str() } else { "" },
        "setup_uri": live.setup_uri,
        "setup_qr": live.setup_qr,
        "bridge_name": config.bridge_name,
        "port": config.port,
        "error": error,
        "selected": config.cameras,
        "cameras": cameras,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tailcam-homekit-{name}-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn cams(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(id, name)| (id.to_string(), name.to_string())).collect()
    }

    fn aids(exposed: &[Exposed]) -> Vec<u32> {
        exposed.iter().map(|camera| camera.aid).collect()
    }

    #[test]
    fn setup_codes_must_be_well_formed_and_not_trivial() {
        assert!(valid_pin("031-45-154"));
        for bad in ["", "03145154", "031-45-15", "031-4a-154", "123-45-678", "000-00-000"] {
            assert!(!valid_pin(bad), "{bad}");
        }
        for _ in 0..50 {
            assert!(valid_pin(&generate_pin()));
        }
    }

    #[test]
    fn names_are_ones_apple_home_accepts() {
        for (name, expected) in [
            ("Front Door", "Front Door"),
            ("  Jane's cam (USB #2) ", "Jane's cam USB 2"),
            ("Türkamera_1", "Türkamera 1"),
            ("!!!", "Camera"),
            ("TailCam attic-pi", "TailCam attic-pi"),
            ("TailCam pi.local", "TailCam pi.local"),
            ("a\tb\n c", "a b c"),
        ] {
            assert_eq!(homekit_name(name), expected, "{name:?}");
        }
        assert_eq!(homekit_name(&"x".repeat(80)).chars().count(), 64);
    }

    #[test]
    fn camera_numbers_never_move() {
        let dir = scratch("numbers");
        let file = dir.join("homekit-cameras.json");
        let all: Vec<(String, String)> =
            (0..7).map(|i| (format!("cam{i}"), format!("Camera {i}"))).collect();
        let exposed = CameraNumbers::load(&file).assign(&all, false, now()).unwrap();
        // What HAP-python handed out before 1.11.0: 1 is the bridge and 7 is
        // skipped.
        assert_eq!(aids(&exposed), [2, 3, 4, 5, 6, 8, 9]);

        let mut numbers = CameraNumbers::load(&file);
        // The others are unplugged.
        let left = numbers.assign(&[all[4].clone(), all[0].clone()], true, now()).unwrap();
        assert_eq!(
            left.iter().map(|c| (c.id.as_str(), c.aid)).collect::<Vec<_>>(),
            [("cam4", 6), ("cam0", 2)]
        );
        let present = HashSet::from(["cam4", "cam0"]);
        let missing: HashSet<String> =
            numbers.missing(&present, now()).into_iter().map(|camera| camera.id).collect();
        let expected: HashSet<String> = [1, 2, 3, 5, 6].iter().map(|i| format!("cam{i}")).collect();
        assert_eq!(missing, expected);
        assert!(numbers.missing(&present, now()).iter().all(|camera| !camera.present));
        // Not the number of a camera that may return.
        let new =
            numbers.assign(&[all[0].clone(), ("new".into(), "New".into())], true, now()).unwrap();
        assert_eq!(aids(&new), [2, 10]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Nothing is left beside it.
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["homekit-cameras.json"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_camera_that_stays_away_is_dropped_after_a_week() {
        let dir = scratch("week");
        let mut numbers = CameraNumbers::load(&dir.join("n.json"));
        let start = now();
        numbers.assign(&cams(&[("a", "A"), ("b", "B")]), true, start).unwrap();
        let later = start + 8.0 * 86400.0;
        numbers.assign(&cams(&[("a", "A")]), true, later).unwrap();
        assert!(numbers.missing(&HashSet::from(["a"]), later).is_empty());
        // And it still has its number.
        assert_eq!(aids(&numbers.assign(&cams(&[("b", "B")]), true, later).unwrap()), [3]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nobody_remembers_the_numbers_of_an_unpaired_bridge() {
        let dir = scratch("unpaired");
        let mut numbers = CameraNumbers::load(&dir.join("n.json"));
        numbers.assign(&cams(&[("a", "A"), ("b", "B")]), false, now()).unwrap();
        let next = numbers.assign(&cams(&[("b", "B"), ("c", "C")]), false, now()).unwrap();
        assert_eq!(aids(&next), [3, 2]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_number_file_starts_again() {
        let dir = scratch("damaged");
        for damaged in ["", "[]", r#"{"cameras": {"a": {"aid": "x"}}}"#, r#"{"setup_id": "AB12"}"#]
        {
            let file = dir.join("n.json");
            std::fs::write(&file, damaged).unwrap();
            let mut numbers = CameraNumbers::load(&file);
            assert_eq!(aids(&numbers.assign(&cams(&[("a", "A")]), true, now()).unwrap()), [2]);
        }
        // A setup id read before the damage is kept: it is half of the QR code.
        let file = dir.join("kept.json");
        std::fs::write(&file, r#"{"setup_id": "AB12", "cameras": 5}"#).unwrap();
        assert_eq!(CameraNumbers::load(&file).setup_id, "AB12");
        // One that is not four capitals or digits is replaced.
        std::fs::write(&file, r#"{"setup_id": "ab12", "cameras": {}}"#).unwrap();
        let made = CameraNumbers::load(&file).setup_id;
        assert!(made.len() == 4 && made != "ab12", "{made}");
        assert!(made.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_uppercase()), "{made}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_number_file_is_the_one_1_11_writes_and_reads() {
        let dir = scratch("format");
        let file = dir.join("homekit-cameras.json");
        // As written by 1.11 (json.dumps with indent=1).
        let theirs = "{\n \"setup_id\": \"7K2Q\",\n \"cameras\": {\n  \"/dev/video0\": {\n   \
                      \"aid\": 2,\n   \"name\": \"T\\u00fcr\",\n   \"seen\": 1767225600.25\n  \
                      },\n  \"usb-cam\": {\n   \"aid\": 3,\n   \"name\": \"Garage\",\n   \
                      \"seen\": 1767225601.5\n  }\n }\n}";
        std::fs::write(&file, theirs).unwrap();
        let mut numbers = CameraNumbers::load(&file);
        assert_eq!(numbers.setup_id, "7K2Q");
        let exposed = numbers
            .assign(&cams(&[("usb-cam", "Garage"), ("/dev/video0", "Tür")]), true, 1767225700.0)
            .unwrap();
        assert_eq!(aids(&exposed), [3, 2]);
        // Nothing changed within the hour, so nothing was written.
        assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
        // A new name is written, in the same form and order.
        numbers
            .assign(&cams(&[("usb-cam", "Garage"), ("/dev/video0", "Tor")]), true, 1767225700.0)
            .unwrap();
        let ours = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            ours,
            theirs.replace("T\\u00fcr", "Tor").replace("1767225600.25", "1767225700.0")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_port_somebody_has_is_taken_whether_or_not_they_answer() {
        let loopback = Ipv4Addr::LOCALHOST;
        let listening = TcpListener::bind((loopback, 0)).unwrap();
        let port = listening.local_addr().unwrap().port();
        assert!(port_taken(loopback, port));
        drop(listening);
        assert!(!port_taken(loopback, port));
    }

    #[test]
    fn a_damaged_pairing_file_is_set_aside_and_a_good_one_is_read() {
        let dir = scratch("pairing");
        let file = dir.join("homekit.state");
        assert!(!paired_on_file(&file));
        set_damaged_state_aside(&file).unwrap(); // nothing there: nothing to do
        std::fs::write(&file, r#"{"mac": "AA:BB", "paired_clients": {}}"#).unwrap();
        assert!(!paired_on_file(&file));
        std::fs::write(&file, r#"{"mac": "AA:BB", "paired_clients": {"id": "00"}}"#).unwrap();
        assert!(paired_on_file(&file));
        set_damaged_state_aside(&file).unwrap();
        assert!(file.exists(), "a good file stays");
        for damaged in ["", r#"{"mac":"#] {
            std::fs::write(&file, damaged).unwrap();
            assert!(!paired_on_file(&file));
            set_damaged_state_aside(&file).unwrap();
            assert!(!file.exists());
            assert_eq!(
                std::fs::read_to_string(dir.join("homekit.state.damaged")).unwrap(),
                damaged
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_add_on_and_the_server_refuse_an_old_library_in_the_same_words() {
        // The add-on says it when asked to start on one; the server says it
        // without starting anything.
        let service = include_str!("../../../addon/tailcam_addon/homekit_service.py");
        let at = service.find("TOO_OLD = (").expect("the add-on's sentence");
        let theirs: String = service[at..]
            .lines()
            .skip(1)
            .take_while(|line| line.trim() != ")")
            .map(|line| line.trim().trim_matches('"'))
            .collect();
        assert_eq!(theirs, TOO_OLD);
        assert!(service.contains(&format!("NOT_INSTALLED = \"{NOT_INSTALLED}\"")));
    }

    #[test]
    fn the_computer_is_called_what_its_owner_called_it() {
        assert_eq!(computer_name("attic-pi"), "attic-pi");
        let own = computer_name("");
        assert!(!own.is_empty() && !own.contains('.'), "{own}");
    }
}
