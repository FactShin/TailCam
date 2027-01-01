//! The Apple HomeKit bridge, seen from the server.
//!
//! The bridge itself is HAP-python, running in the add-on's `homekit`
//! service. The server decides everything it needs (which cameras and under
//! which numbers, the setup code, the port, the ffmpeg command for live
//! video) and hands it over as a [`BridgePlan`]. The server also watches over
//! it: this module only starts, stops and asks.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::python;
use crate::service::{AddonError, Launcher, Service};

/// Starting binds a port and announces the bridge on the network; the
/// service itself gives up after twenty seconds and says why.
const START_TIMEOUT: Duration = Duration::from_secs(60);
const ASK_TIMEOUT: Duration = Duration::from_secs(10);

/// The ffmpeg command for each viewer. `{source}`, `{preset}` and
/// `{threads}` are filled in here; the bridge fills in the rest for each
/// stream it negotiates. The first word stands for the program: the bridge
/// runs [`BridgePlan::ffmpeg`] in its place, which may have spaces in its
/// path.
///
/// The x264 preset matters a great deal on a Raspberry Pi 5, which has no
/// hardware H.264 encoder: "ultrafast" keeps a 720p HomeKit stream under one
/// core, where the default pegged the CPU and starved every other camera.
/// Threads are capped so two Home-app viewers cannot starve capture.
///
/// MJPEG carries no times and ffmpeg assumes 25 fps, so a 10 fps camera
/// would play in slow motion; the filter stamps each picture with the time
/// it arrived. The two probe options bring the first picture in under a
/// second instead of five. (All of this holds for ffmpeg 4.2 to 9.0, which
/// differ in what they trust.)
const STREAM_TEMPLATE: &str = "ffmpeg -fflags nobuffer -fpsprobesize 0 -analyzeduration 0 -f \
mpjpeg -i {source} -loglevel error -nostats -an -threads {threads} -vcodec libx264 -preset \
{preset} -tune zerolatency -pix_fmt yuv420p -f rawvideo -vf \
settb=1/1000,setpts=(RTCTIME-RTCSTART)/1000,fps={fps},scale={width}:{height} -b:v \
{v_max_bitrate}k -bufsize {v_max_bitrate}k -payload_type 99 -ssrc {v_ssrc} -f rtp \
-srtp_out_suite AES_CM_128_HMAC_SHA1_80 -srtp_out_params {v_srtp_key} \
srtp://{address}:{v_port}?rtcpport={v_port}&localrtcpport={v_port}&pkt_size=1378";

/// The live-video command for one camera's MJPEG address.
pub fn stream_command(source: &str, preset: &str, threads: usize) -> String {
    STREAM_TEMPLATE
        .replace("{source}", source)
        .replace("{preset}", preset)
        .replace("{threads}", &threads.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeCamera {
    /// The accessory number a paired home knows this camera by.
    pub aid: u32,
    pub id: String,
    pub name: String,
    /// Where the bridge fetches a still from.
    pub snapshot: String,
    /// See [`stream_command`].
    pub stream_cmd: String,
}

/// Everything the bridge is to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgePlan {
    pub port: u16,
    /// The setup code, `XXX-XX-XXX`.
    pub pin: String,
    pub bridge_name: String,
    /// Where pairings are remembered.
    pub persist_file: PathBuf,
    /// The address controllers reach this machine on. The bridge listens
    /// and announces itself there and nowhere else.
    pub address: String,
    /// Four characters that, with the setup code, make the QR code.
    pub setup_id: String,
    /// The ffmpeg to run for live video.
    pub ffmpeg: String,
    pub cameras: Vec<BridgeCamera>,
}

impl BridgePlan {
    fn params(&self) -> Value {
        json!({
            "port": self.port,
            "pin": self.pin,
            "bridge_name": self.bridge_name,
            "persist_file": self.persist_file.to_string_lossy(),
            "address": self.address,
            "setup_id": self.setup_id,
            "ffmpeg": self.ffmpeg,
            "cameras": self.cameras.iter().map(|camera| json!({
                "aid": camera.aid,
                "id": camera.id,
                "name": camera.name,
                "snapshot": camera.snapshot,
                "stream_cmd": camera.stream_cmd,
            })).collect::<Vec<_>>(),
        })
    }
}

/// What the bridge reports about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeStatus {
    pub running: bool,
    pub paired: bool,
    /// The `X-HM://` address a phone scans to pair.
    pub setup_uri: Option<String>,
    /// The same as an SVG QR code.
    pub setup_qr: Option<String>,
}

impl BridgeStatus {
    fn parse(reply: &Value) -> Self {
        let text = |key: &str| reply.get(key).and_then(Value::as_str).map(str::to_string);
        Self {
            running: reply.get("running").and_then(Value::as_bool).unwrap_or(false),
            paired: reply.get("paired").and_then(Value::as_bool).unwrap_or(false),
            setup_uri: text("setup_uri"),
            setup_qr: text("setup_qr"),
        }
    }
}

/// Whether this machine can run a bridge at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// The HAP-python there is lets anyone on the network pair without
    /// the setup code (fixed in 5.2). The bridge refuses to run on it.
    TooOld,
    /// There is a Python, but it has no HAP-python.
    NoLibrary,
    /// There is no Python to run it with.
    NoPython,
}

/// The oldest HAP-python a bridge may run on.
pub const MINIMUM_LIBRARY: (u32, u32) = (5, 2);

/// What the Python at `python` has of HAP-python, without starting
/// anything of it.
pub fn library(python: &std::path::Path) -> Readiness {
    let script = "import importlib.util\n\
                  try:\n\
                  \x20   found = importlib.util.find_spec('pyhap') is not None\n\
                  except Exception:\n\
                  \x20   found = False\n\
                  if not found:\n\
                  \x20   print('none')\n\
                  else:\n\
                  \x20   import pyhap.const as c\n\
                  \x20   print(c.MAJOR_VERSION, c.MINOR_VERSION)\n";
    let mut command = std::process::Command::new(python);
    command
        .arg("-c")
        .arg(script)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let Ok(output) = python::quiet(&mut command).output() else { return Readiness::NoLibrary };
    let said = String::from_utf8_lossy(&output.stdout);
    let mut numbers = said.split_whitespace().map(str::parse::<u32>);
    match (numbers.next(), numbers.next()) {
        (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= MINIMUM_LIBRARY => Readiness::Ready,
        (Some(Ok(_)), Some(Ok(_))) => Readiness::TooOld,
        _ => Readiness::NoLibrary,
    }
}

/// One camera as the server sees it right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraState {
    pub id: String,
    pub online: bool,
    pub moving: bool,
}

pub struct HomeKit {
    service: Arc<Service>,
    launcher: Launcher,
    readiness: Mutex<Option<(Instant, Readiness)>>,
}

impl HomeKit {
    pub fn new(launcher: Launcher) -> Arc<Self> {
        Arc::new(Self {
            service: Service::new("homekit", launcher.clone(), Arc::new(|_, _| {})),
            launcher,
            readiness: Mutex::new(None),
        })
    }

    /// Whether the Python the add-on would use has HAP-python, and one new
    /// enough. Asked of the interpreter. A no is remembered for
    /// `good_for`: finding out starts a Python, and installing is rare.
    pub fn readiness(&self, good_for: Duration) -> Readiness {
        let mut known = self.readiness.lock();
        if let Some((at, answer)) = *known {
            // A yes is kept until a start fails: see `start`.
            if answer == Readiness::Ready || at.elapsed() < good_for {
                return answer;
            }
        }
        // Asked of the very Python the bridge would be started with.
        let answer = match (self.launcher)() {
            Ok(launch) => library(&launch.python),
            Err(_) => Readiness::NoPython,
        };
        *known = Some((Instant::now(), answer));
        answer
    }

    /// Forget the remembered answer to [`HomeKit::readiness`], after
    /// something that may have changed it.
    pub fn recheck(&self) {
        *self.readiness.lock() = None;
    }

    /// Run the bridge to `plan`, replacing whatever was running. On failure
    /// the reason is a sentence for the owner, and nothing is left running.
    pub fn start(&self, plan: &BridgePlan) -> Result<BridgeStatus, String> {
        let started = self
            .service
            .start()
            .and_then(|_| self.service.call("homekit.start", plan.params(), START_TIMEOUT));
        match started {
            Ok(reply) => Ok(BridgeStatus::parse(&reply)),
            Err(error) => {
                // A start that failed for want of the library may succeed
                // once it is installed; ask again next time.
                self.recheck();
                // Nothing to keep a Python process around for.
                self.service.stop();
                Err(match error {
                    AddonError::Refused { message, .. } => message,
                    other => other.to_string(),
                })
            }
        }
    }

    /// Stop the bridge and the Python process with it.
    pub fn stop(&self) {
        self.service.stop();
    }

    /// The bridge's own account of itself. Nothing is started to ask: with
    /// its process gone, the answer is "not running".
    pub fn status(&self) -> BridgeStatus {
        match self.service.ask("homekit.status", json!({}), ASK_TIMEOUT) {
            None => BridgeStatus::default(),
            Some(Ok(reply)) => BridgeStatus::parse(&reply),
            Some(Err(error)) => {
                tracing::debug!("could not ask the HomeKit bridge for its status: {error}");
                BridgeStatus::default()
            }
        }
    }

    /// Tell the bridge which cameras are online and which see movement, so
    /// the Home app can say so. Nothing is started to tell.
    pub fn follow(&self, cameras: &[CameraState]) {
        let states: serde_json::Map<String, Value> = cameras
            .iter()
            .map(|camera| (camera.id.clone(), json!([camera.online, camera.moving])))
            .collect();
        if let Some(Err(error)) =
            self.service.ask("homekit.follow", json!({ "cameras": states }), ASK_TIMEOUT)
        {
            tracing::debug!("could not tell the HomeKit bridge about the cameras: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::{launch, scratch};
    use std::path::Path;

    #[test]
    fn the_stream_command_is_the_one_1_11_gave_hap_python() {
        let command =
            stream_command("http://127.0.0.1:8088/stream/cam0?fps=15&w=1280", "veryfast", 2);
        assert_eq!(
            command,
            "ffmpeg -fflags nobuffer -fpsprobesize 0 -analyzeduration 0 -f mpjpeg -i \
             http://127.0.0.1:8088/stream/cam0?fps=15&w=1280 -loglevel error -nostats -an \
             -threads 2 -vcodec libx264 -preset veryfast -tune zerolatency -pix_fmt yuv420p -f \
             rawvideo -vf \
             settb=1/1000,setpts=(RTCTIME-RTCSTART)/1000,fps={fps},scale={width}:{height} -b:v \
             {v_max_bitrate}k -bufsize {v_max_bitrate}k -payload_type 99 -ssrc {v_ssrc} -f rtp \
             -srtp_out_suite AES_CM_128_HMAC_SHA1_80 -srtp_out_params {v_srtp_key} \
             srtp://{address}:{v_port}?rtcpport={v_port}&localrtcpport={v_port}&pkt_size=1378"
        );
        // The bridge splits it at spaces, so nothing in it may hold one.
        assert!(command.split(' ').all(|word| !word.is_empty()));
    }

    fn plan(dir: &Path) -> BridgePlan {
        BridgePlan {
            port: 51826,
            pin: "031-45-154".to_string(),
            bridge_name: "TailCam".to_string(),
            persist_file: dir.join("homekit.state"),
            address: "127.0.0.1".to_string(),
            setup_id: "AB12".to_string(),
            ffmpeg: "/opt/my tools/ffmpeg".to_string(),
            cameras: vec![BridgeCamera {
                aid: 2,
                id: "/dev/video0".to_string(),
                name: "Front door".to_string(),
                snapshot: "http://127.0.0.1:1/snapshot.jpg".to_string(),
                stream_cmd: stream_command("http://127.0.0.1:1/stream", "veryfast", 2),
            }],
        }
    }

    #[test]
    fn the_plan_reaches_the_service_as_plain_values() {
        let dir = Path::new("state");
        let params = plan(dir).params();
        assert_eq!(params["port"], 51826);
        assert_eq!(params["pin"], "031-45-154");
        assert_eq!(params["setup_id"], "AB12");
        assert_eq!(params["ffmpeg"], "/opt/my tools/ffmpeg");
        assert_eq!(params["persist_file"], dir.join("homekit.state").to_string_lossy().as_ref());
        assert_eq!(params["cameras"][0]["aid"], 2);
        assert_eq!(params["cameras"][0]["id"], "/dev/video0");
        assert_eq!(params["cameras"][0]["name"], "Front door");
        assert!(params["cameras"][0]["stream_cmd"]
            .as_str()
            .unwrap()
            .starts_with("ffmpeg -fflags nobuffer"));
    }

    #[test]
    fn a_bridge_nobody_asked_for_is_not_running_and_starts_nothing() {
        let dir = scratch("homekit-idle");
        let Some(launch) = launch(&dir) else { return };
        let homekit = HomeKit::new(Arc::new(move || Ok(launch.clone())));
        assert_eq!(homekit.status(), BridgeStatus::default());
        homekit.follow(&[CameraState { id: "cam0".to_string(), online: true, moving: true }]);
        assert!(!homekit.service.running(), "asking must not start a Python process");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn what_is_missing_is_told_apart() {
        let nothing = HomeKit::new(Arc::new(|| Err("no Python".to_string())));
        assert_eq!(nothing.readiness(Duration::from_secs(30)), Readiness::NoPython);
        let dir = scratch("homekit-ready");
        let Some(launch) = launch(&dir) else { return };
        let has_library = !python::importable(&launch.python, &["pyhap"]).is_empty();
        let expected = library(&launch.python);
        if has_library {
            assert!(matches!(expected, Readiness::Ready | Readiness::TooOld), "{expected:?}");
        } else {
            assert_eq!(expected, Readiness::NoLibrary);
        }
        let homekit = HomeKit::new(Arc::new(move || Ok(launch.clone())));
        assert_eq!(homekit.readiness(Duration::from_secs(30)), expected);
        // Something that is not a Python has no library either.
        assert_eq!(library(Path::new("/nonexistent/python")), Readiness::NoLibrary);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn without_the_library_a_start_fails_with_what_to_do() {
        let dir = scratch("homekit-missing");
        let Some(launch) = launch(&dir) else { return };
        let has_library = !python::importable(&launch.python, &["pyhap"]).is_empty();
        let homekit = HomeKit::new(Arc::new(move || Ok(launch.clone())));
        if has_library {
            // This machine could really run a bridge. That is tested where
            // one is wanted: rust/addon/tests and conformance/test_homekit.py.
            return;
        }
        assert_eq!(
            homekit.start(&plan(&dir)).unwrap_err(),
            "The HomeKit part of TailCam is not installed. Run: tailcam addon install homekit"
        );
        assert!(!homekit.service.running(), "no Python is kept for a bridge that cannot run");
        assert_eq!(homekit.status(), BridgeStatus::default());
        let _ = std::fs::remove_dir_all(dir);
    }
}
