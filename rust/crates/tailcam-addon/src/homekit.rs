//! The Apple HomeKit bridge, seen from the server.
//!
//! The bridge itself is HAP-python, running in the add-on's `homekit`
//! service. The server decides everything it needs (which cameras, the setup
//! code, the port, the ffmpeg command for live video) and hands it over as a
//! [`BridgePlan`]; this module keeps the service running to that plan,
//! starting it again with the same plan if the child process ever dies.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::python;
use crate::service::{AddonError, Launcher, Service};

/// Starting binds a port and announces the bridge on the network.
const START_TIMEOUT: Duration = Duration::from_secs(60);
const ASK_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an answer to "is the library installed?" is trusted. The page
/// that asks refreshes every fifteen seconds; installing is rare.
const AVAILABLE_FOR: Duration = Duration::from_secs(30);

/// The ffmpeg command HAP-python runs for each viewer. `{ffmpeg}`,
/// `{source}`, `{preset}` and `{threads}` are filled in here; HAP-python
/// fills in the rest for each stream it negotiates.
///
/// The x264 preset matters a great deal on a Raspberry Pi 5, which has no
/// hardware H.264 encoder: "ultrafast" keeps a 720p HomeKit stream under one
/// core, where the default pegged the CPU and starved every other camera.
/// Threads are capped so two Home-app viewers cannot starve capture.
const STREAM_TEMPLATE: &str = "{ffmpeg} -f mjpeg -i {source} -an -threads {threads} -vcodec \
libx264 -preset {preset} -tune zerolatency -pix_fmt yuv420p -r {fps} -f rawvideo -vf \
scale={width}:{height} -b:v {v_max_bitrate}k -bufsize {v_max_bitrate}k -payload_type 99 -ssrc \
{v_ssrc} -f rtp -srtp_out_suite AES_CM_128_HMAC_SHA1_80 -srtp_out_params {v_srtp_key} \
srtp://{address}:{v_port}?rtcpport={v_port}&localrtcpport={v_port}&pkt_size=1378";

/// The live-video command for one camera's MJPEG address.
pub fn stream_command(source: &str, ffmpeg: &str, preset: &str, threads: usize) -> String {
    STREAM_TEMPLATE
        .replace("{ffmpeg}", ffmpeg)
        .replace("{source}", source)
        .replace("{preset}", preset)
        .replace("{threads}", &threads.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeCamera {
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
    /// The address controllers reach this machine on.
    pub address: String,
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
            "cameras": self.cameras.iter().map(|camera| json!({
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

#[derive(Default)]
struct State {
    /// What the bridge should be, while it should be anything.
    plan: Option<BridgePlan>,
    /// Which start of the service that plan was last given to.
    given_to: u64,
    /// Why the last start failed, in the bridge's own words.
    error: String,
    available: Option<(Instant, bool)>,
}

pub struct HomeKit {
    service: Arc<Service>,
    launcher: Launcher,
    state: Mutex<State>,
}

impl HomeKit {
    pub fn new(launcher: Launcher) -> Arc<Self> {
        Arc::new(Self {
            service: Service::new("homekit", launcher.clone(), Arc::new(|_, _| {})),
            launcher,
            state: Mutex::new(State::default()),
        })
    }

    /// Whether the Python the add-on would use has HAP-python. Asked of the
    /// interpreter, without importing anything, and remembered for a while.
    pub fn available(&self) -> bool {
        let mut state = self.state.lock();
        if let Some((at, answer)) = state.available {
            if at.elapsed() < AVAILABLE_FOR {
                return answer;
            }
        }
        // Asked of the very Python the bridge would be started with.
        let answer = (self.launcher)()
            .map(|launch| !python::importable(&launch.python, &["pyhap"]).is_empty())
            .unwrap_or(false);
        state.available = Some((Instant::now(), answer));
        answer
    }

    /// Forget the remembered answer to [`HomeKit::available`], after
    /// something that may have changed it.
    pub fn recheck(&self) {
        self.state.lock().available = None;
    }

    /// Why the last start failed; empty when it did not.
    pub fn error(&self) -> String {
        self.state.lock().error.clone()
    }

    /// Whether a bridge is wanted right now.
    pub fn wanted(&self) -> bool {
        self.state.lock().plan.is_some()
    }

    fn give(&self, state: &mut State) -> Result<BridgeStatus, AddonError> {
        let Some(plan) = state.plan.clone() else { return Ok(BridgeStatus::default()) };
        let generation = self.service.start()?;
        let reply = self.service.call("homekit.start", plan.params(), START_TIMEOUT)?;
        state.given_to = generation;
        Ok(BridgeStatus::parse(&reply))
    }

    /// Run the bridge to `plan`, replacing whatever was running. A failure
    /// is remembered for [`HomeKit::error`], and the plan is kept: the next
    /// [`HomeKit::keep_running`] tries again.
    pub fn start(&self, plan: BridgePlan) -> BridgeStatus {
        let mut state = self.state.lock();
        state.plan = Some(plan);
        match self.give(&mut state) {
            Ok(status) => {
                state.error.clear();
                status
            }
            Err(error) => {
                tracing::warn!("HomeKit bridge failed to start: {error}");
                state.error = error.to_string();
                // A start that failed for want of the library may succeed
                // once it is installed; ask again next time.
                state.available = None;
                BridgeStatus::default()
            }
        }
    }

    /// Stop the bridge and the Python process with it.
    pub fn stop(&self) {
        let mut state = self.state.lock();
        state.plan = None;
        state.given_to = 0;
        state.error.clear();
        drop(state);
        self.service.stop();
    }

    /// The bridge's own account of itself. Nothing is started to ask: with
    /// no bridge wanted, or its process gone, the answer is "not running".
    pub fn status(&self) -> BridgeStatus {
        if !self.wanted() || !self.service.running() {
            return BridgeStatus::default();
        }
        match self.service.call("homekit.status", json!({}), ASK_TIMEOUT) {
            Ok(reply) => BridgeStatus::parse(&reply),
            Err(error) => {
                tracing::debug!("could not ask the HomeKit bridge for its status: {error}");
                BridgeStatus::default()
            }
        }
    }

    /// Bring the bridge back if its process has died. Cheap when all is
    /// well, so it can be called from the housekeeping loop.
    pub fn keep_running(&self) {
        let mut state = self.state.lock();
        if state.plan.is_none() {
            return;
        }
        let same_child = self.service.running() && state.given_to != 0;
        if same_child && state.error.is_empty() {
            return;
        }
        match self.give(&mut state) {
            Ok(_) => {
                state.error.clear();
                tracing::info!("the HomeKit bridge is running again");
            }
            Err(error) => state.error = error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::{launch, scratch};
    use std::path::Path;

    #[test]
    fn the_stream_command_is_the_one_1x_gave_hap_python() {
        let command = stream_command(
            "http://127.0.0.1:8088/stream/cam0?fps=15&w=1280",
            "ffmpeg",
            "veryfast",
            2,
        );
        assert_eq!(
            command,
            "ffmpeg -f mjpeg -i http://127.0.0.1:8088/stream/cam0?fps=15&w=1280 -an -threads 2 \
             -vcodec libx264 -preset veryfast -tune zerolatency -pix_fmt yuv420p -r {fps} -f \
             rawvideo -vf scale={width}:{height} -b:v {v_max_bitrate}k -bufsize {v_max_bitrate}k \
             -payload_type 99 -ssrc {v_ssrc} -f rtp -srtp_out_suite AES_CM_128_HMAC_SHA1_80 \
             -srtp_out_params {v_srtp_key} \
             srtp://{address}:{v_port}?rtcpport={v_port}&localrtcpport={v_port}&pkt_size=1378"
        );
    }

    fn plan(dir: &Path) -> BridgePlan {
        BridgePlan {
            port: 51826,
            pin: "031-45-154".to_string(),
            bridge_name: "TailCam".to_string(),
            persist_file: dir.join("homekit.state"),
            address: "127.0.0.1".to_string(),
            cameras: vec![BridgeCamera {
                name: "Front door".to_string(),
                snapshot: "http://127.0.0.1:1/snapshot.jpg".to_string(),
                stream_cmd: stream_command("http://127.0.0.1:1/stream", "ffmpeg", "veryfast", 2),
            }],
        }
    }

    #[test]
    fn the_plan_reaches_the_service_as_plain_values() {
        let dir = Path::new("state");
        let params = plan(dir).params();
        assert_eq!(params["port"], 51826);
        assert_eq!(params["pin"], "031-45-154");
        assert_eq!(params["persist_file"], dir.join("homekit.state").to_string_lossy().as_ref());
        assert_eq!(params["cameras"][0]["name"], "Front door");
        assert!(params["cameras"][0]["stream_cmd"]
            .as_str()
            .unwrap()
            .starts_with("ffmpeg -f mjpeg"));
    }

    #[test]
    fn a_bridge_nobody_asked_for_is_not_running_and_starts_nothing() {
        let dir = scratch("homekit-idle");
        let Some(launch) = launch(&dir) else { return };
        let homekit = HomeKit::new(Arc::new(move || Ok(launch.clone())));
        assert_eq!(homekit.status(), BridgeStatus::default());
        homekit.keep_running();
        assert!(!homekit.wanted());
        assert!(!homekit.service.running(), "asking must not start a Python process");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn without_the_library_a_start_fails_with_what_to_do() {
        let dir = scratch("homekit-missing");
        let Some(launch) = launch(&dir) else { return };
        let has_library = !python::importable(&launch.python, &["pyhap"]).is_empty();
        let homekit = HomeKit::new(Arc::new(move || Ok(launch.clone())));
        if has_library {
            // This machine could really run a bridge; binding ports and
            // announcing one is not something a unit test should do.
            return;
        }
        let status = homekit.start(plan(&dir));
        assert_eq!(status, BridgeStatus::default());
        assert_eq!(
            homekit.error(),
            "HAP-python is not installed. Run: tailcam addon install homekit"
        );
        // Still wanted: installing the library and waiting is enough.
        assert!(homekit.wanted());
        homekit.stop();
        assert!(!homekit.wanted());
        assert_eq!(homekit.error(), "");
        let _ = std::fs::remove_dir_all(dir);
    }
}
