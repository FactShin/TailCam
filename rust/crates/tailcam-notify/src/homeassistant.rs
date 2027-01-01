//! Home Assistant integration.
//!
//! Two complementary paths:
//!
//! 1. **Cameras** — added to HA natively via its built-in *MJPEG IP Camera*
//!    integration, pointed at TailCam's existing stream + snapshot URLs. This
//!    module just generates the ready-to-paste config.
//!
//! 2. **Automations** — optional MQTT discovery that publishes each camera's
//!    motion and connectivity as HA `binary_sensor` entities, so HA
//!    automations can react to TailCam events. Needs a broker.
//!
//! Ported from `src/tailcam/integrations/homeassistant.py`.

use std::collections::HashMap;
use std::net::Ipv6Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rumqttc::{
    AsyncClient, ClientError, Event, EventLoop, LastWill, MqttOptions, Outgoing, Packet, QoS,
    TlsConfiguration, Transport,
};
use serde_json::{json, Value};
use tailcam_core::config::HomeAssistantConfig;
use tokio::sync::Notify;
use tokio::task::{AbortHandle, JoinHandle};

use crate::integrations::{
    mjpeg_url, selected_cameras, slugify, snapshot_url, CameraRef, CameraSummary,
};
use crate::pytext::{json_dumps, strip};

/// Reads the Home Assistant settings as they are right now.
pub type HomeAssistantConfigGetter = Arc<dyn Fn() -> HomeAssistantConfig + Send + Sync>;

/// Lists this node's cameras in discovery order, with their current status.
pub type CameraLister = Arc<dyn Fn() -> Vec<CameraSummary> + Send + Sync>;

// -- camera config generation ----------------------------------------------
/// The URLs HA's MJPEG IP Camera integration needs for one camera.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct HaCameraEntry {
    pub camera_id: String,
    pub name: String,
    pub mjpeg_url: String,
    pub still_image_url: String,
}

/// Per-camera MJPEG + snapshot URLs HA's MJPEG IP Camera integration needs.
/// `base` is [`crate::integrations::public_base_url`].
pub fn camera_entries(base: &str, cameras: &[CameraRef]) -> Vec<HaCameraEntry> {
    cameras
        .iter()
        .map(|camera| HaCameraEntry {
            camera_id: camera.id.clone(),
            name: camera.name.clone(),
            mjpeg_url: mjpeg_url(base, &camera.id),
            still_image_url: snapshot_url(base, &camera.id),
        })
        .collect()
}

/// A `configuration.yaml` snippet adding every camera via the MJPEG platform.
pub fn camera_yaml(entries: &[HaCameraEntry]) -> String {
    if entries.is_empty() {
        return "# No cameras detected yet.\n".to_string();
    }
    let mut lines = vec!["camera:".to_string()];
    for entry in entries {
        lines.push("  - platform: mjpeg".to_string());
        lines.push(format!("    name: \"{} (TailCam)\"", entry.name));
        lines.push(format!("    mjpeg_url: {}", entry.mjpeg_url));
        lines.push(format!("    still_image_url: {}", entry.still_image_url));
    }
    lines.join("\n") + "\n"
}

// -- MQTT discovery ---------------------------------------------------------
/// The MQTT client id this node connects with.
pub fn client_id(node_id: &str) -> String {
    format!("{node_id}-tailcam")
}

/// The topic that says whether this node is online (also its last will).
pub fn availability_topic(node_id: &str) -> String {
    format!("{node_id}/availability")
}

/// The HA device every entity of this node is grouped under.
pub fn device_info(node_id: &str, host: &str) -> Value {
    json!({
        "identifiers": [node_id],
        "name": if host.is_empty() { "TailCam".to_string() } else { format!("TailCam ({host})") },
        "manufacturer": "TailCam",
        "model": "TailCam node",
        "sw_version": tailcam_core::VERSION,
    })
}

/// Build the HA MQTT-discovery config messages (pure; unit-tested).
///
/// Returns `(config_topic, payload)` pairs. One `binary_sensor` per camera
/// for motion (device_class motion) and one for connectivity (device_class
/// connectivity), all grouped under a single HA device.
pub fn discovery_messages(
    node_id: &str,
    prefix: &str,
    cameras: &[CameraRef],
    device: &Value,
    availability_topic: &str,
    publish_motion: bool,
    publish_status: bool,
) -> Vec<(String, Value)> {
    let mut msgs = Vec::new();
    for cam in cameras {
        let slug = &cam.slug;
        if publish_motion {
            msgs.push((
                format!("{prefix}/binary_sensor/{node_id}/{slug}_motion/config"),
                json!({
                    "name": format!("{} Motion", cam.name),
                    "unique_id": format!("{node_id}_{slug}_motion"),
                    "object_id": format!("tailcam_{slug}_motion"),
                    "state_topic": format!("{node_id}/{slug}/motion"),
                    "device_class": "motion",
                    "payload_on": "ON",
                    "payload_off": "OFF",
                    "json_attributes_topic": format!("{node_id}/{slug}/motion/attrs"),
                    "device": device,
                    "availability_topic": availability_topic,
                    "payload_available": "online",
                    "payload_not_available": "offline",
                }),
            ));
        }
        if publish_status {
            msgs.push((
                format!("{prefix}/binary_sensor/{node_id}/{slug}_status/config"),
                json!({
                    "name": format!("{} Online", cam.name),
                    "unique_id": format!("{node_id}_{slug}_status"),
                    "object_id": format!("tailcam_{slug}_status"),
                    "state_topic": format!("{node_id}/{slug}/status"),
                    "device_class": "connectivity",
                    "payload_on": "ON",
                    "payload_off": "OFF",
                    "device": device,
                    "availability_topic": availability_topic,
                    "payload_available": "online",
                    "payload_not_available": "offline",
                }),
            ));
        }
    }
    msgs
}

const KEEPALIVE: Duration = Duration::from_secs(60);
/// Wait before reconnecting: one second, doubling up to two minutes, and
/// back to one second after a successful connect.
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(120);
/// Publishes waiting for the connection thread. Runtime publishes never
/// wait for room here (they are made from motion and monitor threads); if
/// the queue is full the publish fails and is logged.
const REQUEST_QUEUE: usize = 256;
/// How long `stop` gives the broker to take the "offline" message and the
/// disconnect. After that the connection is dropped and the broker
/// publishes the last will, which says the same thing.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// MQTT's own ceiling for one packet, for what this node sends. The client
/// library's default of 10 KB would turn one very long camera name into an
/// endless reconnect loop.
const MAX_OUTGOING_PACKET: usize = 268_435_455;
/// Nothing is subscribed to, so the broker only ever sends acknowledgements.
const MAX_INCOMING_PACKET: usize = 10 * 1024;

struct MotionTimer {
    id: u64,
    task: AbortHandle,
}

#[derive(Default)]
struct State {
    /// slug -> the pending auto-clear of that camera's motion sensor.
    motion_timers: HashMap<String, MotionTimer>,
    next_timer: u64,
    /// camera_id -> deduped slug, kept in sync with what discovery announced
    /// so runtime publishes hit the same topics HA subscribed to.
    slugs: HashMap<String, String>,
}

struct Shared {
    config: HomeAssistantConfigGetter,
    cameras: CameraLister,
    local_host: String,
    avail_topic: String,
    state: Mutex<State>,
    connected: AtomicBool,
}

impl Shared {
    fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// The cameras with their slugs, and whether each is online.
    fn cameras(&self) -> Vec<(CameraRef, bool)> {
        let listed = (self.cameras)();
        let cams = selected_cameras(&listed, &[]);
        // Refresh the id -> slug map so publish paths use the same (deduped)
        // slugs that discovery announced.
        self.state.lock().slugs =
            cams.iter().map(|cam| (cam.id.clone(), cam.slug.clone())).collect();
        cams.into_iter().zip(listed.iter().map(|camera| camera.online)).collect()
    }

    fn slug_for(&self, camera_id: &str) -> String {
        let known = self.state.lock().slugs.get(camera_id).cloned();
        known.unwrap_or_else(|| slugify(camera_id))
    }

    fn discovery(&self) -> Vec<(String, Value)> {
        let cfg = (self.config)();
        let cameras: Vec<CameraRef> = self.cameras().into_iter().map(|(cam, _)| cam).collect();
        discovery_messages(
            &cfg.node_id,
            &cfg.discovery_prefix,
            &cameras,
            &device_info(&cfg.node_id, &self.local_host),
            &self.avail_topic,
            cfg.publish_motion,
            cfg.publish_status,
        )
    }

    fn clear_motion(&self, slug: &str, timer: u64, client: &AsyncClient) {
        {
            let mut state = self.state.lock();
            if state.motion_timers.get(slug).map(|current| current.id) != Some(timer) {
                return; // superseded by a newer motion event
            }
            state.motion_timers.remove(slug);
        }
        if self.connected() {
            let topic = format!("{}/{slug}/motion", (self.config)().node_id);
            let _ = client.try_publish(topic, QoS::AtMostOnce, true, "OFF");
        }
    }
}

/// A started publisher: the client and the thread that owns its connection.
struct Session {
    client: AsyncClient,
    /// The connection thread's runtime; motion timers run there too.
    runtime: tokio::runtime::Handle,
    stop: Arc<Notify>,
    thread: std::thread::JoinHandle<()>,
}

/// Publishes TailCam motion + connectivity to an MQTT broker for HA.
pub struct MqttPublisher {
    shared: Arc<Shared>,
    session: Mutex<Option<Session>>,
}

impl MqttPublisher {
    /// `config` is read again for every publish, so the motion and status
    /// switches apply at once. The availability topic is fixed here and the
    /// broker address, credentials and client id when [`start`](Self::start)
    /// runs: changing those takes a new publisher.
    pub fn new(
        config: HomeAssistantConfigGetter,
        cameras: CameraLister,
        local_host: impl Into<String>,
    ) -> Self {
        let avail_topic = availability_topic(&config().node_id);
        Self {
            shared: Arc::new(Shared {
                config,
                cameras,
                local_host: local_host.into(),
                avail_topic,
                state: Mutex::new(State::default()),
                connected: AtomicBool::new(false),
            }),
            session: Mutex::new(None),
        }
    }

    /// Whether MQTT support is present. It is built in.
    pub fn available() -> bool {
        true
    }

    /// Whether a broker host is set.
    pub fn configured(&self) -> bool {
        !strip(&(self.shared.config)().mqtt_host).is_empty()
    }

    pub fn connected(&self) -> bool {
        self.session.lock().is_some() && self.shared.connected()
    }

    // -- lifecycle ---------------------------------------------------------
    /// Connect in the background and keep reconnecting. Does nothing when
    /// already started or when no broker host is set.
    pub fn start(&self) {
        let mut session = self.session.lock();
        if session.is_some() {
            return;
        }
        let cfg = (self.shared.config)();
        let host = strip(&cfg.mqtt_host);
        if host.is_empty() || !Self::available() {
            return;
        }
        let options = match connect_options(&cfg, host, &self.shared.avail_topic) {
            Ok(options) => options,
            Err(reason) => {
                tracing::warn!("MQTT connect failed: {reason}");
                return;
            }
        };
        let (client, eventloop) = AsyncClient::new(options, REQUEST_QUEUE);
        let stop = Arc::new(Notify::new());
        let worker = Worker {
            eventloop,
            client: client.clone(),
            shared: self.shared.clone(),
            stop: stop.clone(),
        };
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new().name("ha-mqtt".to_string()).spawn(move || {
            // The connection and the motion timers share this one thread;
            // nothing here ever runs on a capture thread or the web server.
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
            match runtime {
                Ok(runtime) => {
                    let _ = ready_tx.send(Ok(runtime.handle().clone()));
                    runtime.block_on(worker.run());
                }
                Err(err) => {
                    let _ = ready_tx.send(Err(err.to_string()));
                }
            }
        });
        let thread = match spawned {
            Ok(thread) => thread,
            Err(err) => {
                tracing::warn!("MQTT connect failed: {err}");
                return;
            }
        };
        let runtime = match ready_rx.recv() {
            Ok(Ok(runtime)) => runtime,
            Ok(Err(reason)) => {
                tracing::warn!("MQTT connect failed: {reason}");
                return;
            }
            Err(_) => {
                tracing::warn!("MQTT connect failed: the connection thread ended early");
                return;
            }
        };
        *session = Some(Session { client, runtime, stop, thread });
        tracing::info!("MQTT discovery connecting to {}", cfg.mqtt_host);
    }

    /// Publish "offline", disconnect and end the connection thread. Waits
    /// for that (at most a couple of seconds), so that a publisher started
    /// right afterwards with the same client id cannot have its fresh
    /// "online" overwritten by this one's goodbye. Call it from a thread
    /// that may block.
    pub fn stop(&self) {
        self.cancel_timers();
        let session = self.session.lock().take();
        if let Some(session) = session {
            session.stop.notify_one();
            let _ = session.thread.join();
        }
        // A motion event that raced with the stop may have left one behind.
        self.cancel_timers();
        self.shared.connected.store(false, Ordering::SeqCst);
    }

    fn cancel_timers(&self) {
        let mut state = self.shared.state.lock();
        for (_, timer) in state.motion_timers.drain() {
            timer.task.abort();
        }
    }

    /// The client to publish with, while connected.
    fn live(&self) -> Option<(AsyncClient, tokio::runtime::Handle)> {
        let session = self.session.lock();
        let session = session.as_ref()?;
        self.shared.connected().then(|| (session.client.clone(), session.runtime.clone()))
    }

    // -- publishing --------------------------------------------------------
    pub fn publish_motion(&self, camera_id: &str, label: Option<&str>, confidence: Option<f64>) {
        let cfg = (self.shared.config)();
        let Some((client, runtime)) = self.live() else {
            return;
        };
        if !cfg.publish_motion {
            return;
        }
        let slug = self.shared.slug_for(camera_id);
        let attrs = json!({"camera_id": camera_id, "label": label, "confidence": confidence});
        let base = format!("{}/{slug}/motion", cfg.node_id);
        let sent = client
            .try_publish(format!("{base}/attrs"), QoS::AtMostOnce, false, json_dumps(&attrs))
            .and_then(|()| client.try_publish(base, QoS::AtMostOnce, true, "ON"));
        if let Err(err) = sent {
            tracing::debug!("MQTT motion publish failed: {err}");
            return;
        }
        // Auto-clear after the configured window (HA motion sensors are momentary).
        let window =
            Duration::try_from_secs_f64(cfg.motion_reset_seconds.max(1.0)).unwrap_or(Duration::MAX);
        let mut state = self.shared.state.lock();
        if let Some(existing) = state.motion_timers.remove(&slug) {
            existing.task.abort();
        }
        let id = state.next_timer;
        state.next_timer += 1;
        let shared = self.shared.clone();
        let timer_slug = slug.clone();
        // The timer clears only if it is still the registered one — an
        // already-fired predecessor that lost the lock race must not remove
        // this fresh timer and publish OFF right after our ON.
        let task = runtime.spawn(async move {
            tokio::time::sleep(window).await;
            shared.clear_motion(&timer_slug, id, &client);
        });
        state.motion_timers.insert(slug, MotionTimer { id, task: task.abort_handle() });
    }

    pub fn publish_camera_state(&self, camera_id: &str, online: bool) {
        let cfg = (self.shared.config)();
        let Some((client, _)) = self.live() else {
            return;
        };
        if !cfg.publish_status {
            return;
        }
        let topic = format!("{}/{}/status", cfg.node_id, self.shared.slug_for(camera_id));
        let state = if online { "ON" } else { "OFF" };
        if let Err(err) = client.try_publish(topic, QoS::AtLeastOnce, true, state) {
            tracing::debug!("MQTT status publish failed: {err}");
        }
    }
}

impl Drop for MqttPublisher {
    /// A publisher that goes away without `stop` must not leave its
    /// connection thread running.
    fn drop(&mut self) {
        self.stop();
    }
}

fn connect_options(
    cfg: &HomeAssistantConfig,
    host: &str,
    avail_topic: &str,
) -> Result<MqttOptions, String> {
    if cfg.mqtt_port == 0 {
        return Err("Invalid port number.".to_string());
    }
    // An IPv6 address needs brackets to be joined with the port.
    let host =
        if host.parse::<Ipv6Addr>().is_ok() { format!("[{host}]") } else { host.to_string() };
    let mut options = MqttOptions::new(client_id(&cfg.node_id), host, cfg.mqtt_port);
    options.set_keep_alive(KEEPALIVE);
    options.set_max_packet_size(MAX_INCOMING_PACKET, MAX_OUTGOING_PACKET);
    if !cfg.mqtt_username.is_empty() {
        // An empty password is not sent at all: the broker sees a user name
        // without one.
        options.set_credentials(cfg.mqtt_username.clone(), cfg.mqtt_password.clone());
    }
    if cfg.mqtt_tls {
        options.set_transport(Transport::tls_with_config(tls_configuration()?));
    }
    options.set_last_will(LastWill::new(avail_topic, "offline", QoS::AtLeastOnce, true));
    Ok(options)
}

/// TLS that trusts what this machine trusts, so a broker with a certificate
/// from a private CA installed here is accepted.
fn tls_configuration() -> Result<TlsConfiguration, String> {
    let mut roots = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for err in &native.errors {
        tracing::debug!("MQTT TLS: skipping a system certificate: {err}");
    }
    roots.add_parsable_certificates(native.certs);
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| err.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConfiguration::Rustls(Arc::new(config)))
}

fn abort(task: &mut Option<JoinHandle<()>>) {
    if let Some(task) = task.take() {
        task.abort();
    }
}

/// The connection: owned by the "ha-mqtt" thread for as long as the
/// publisher is started.
struct Worker {
    eventloop: EventLoop,
    client: AsyncClient,
    shared: Arc<Shared>,
    stop: Arc<Notify>,
}

impl Worker {
    async fn run(mut self) {
        let mut reconnect_delay: Option<Duration> = None;
        let mut announcing: Option<JoinHandle<()>> = None;
        // Set once `stop` was called on a live connection: when to give up
        // waiting for the goodbye to go out.
        let mut leaving: Option<tokio::time::Instant> = None;
        loop {
            let polled = match leaving {
                Some(deadline) => {
                    match tokio::time::timeout_at(deadline, self.eventloop.poll()).await {
                        Ok(polled) => polled,
                        Err(_) => break,
                    }
                }
                None => tokio::select! {
                    biased;
                    () = self.stop.notified() => {
                        abort(&mut announcing);
                        if !self.shared.connected() || !self.say_goodbye() {
                            break;
                        }
                        leaving = Some(tokio::time::Instant::now() + STOP_GRACE);
                        continue;
                    }
                    polled = self.eventloop.poll() => polled,
                },
            };
            match polled {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    reconnect_delay = None;
                    self.shared.connected.store(true, Ordering::SeqCst);
                    abort(&mut announcing);
                    let announce = on_connect(self.shared.clone(), self.client.clone());
                    announcing = Some(tokio::spawn(announce));
                }
                Ok(Event::Outgoing(Outgoing::Disconnect)) => {
                    self.await_close(leaving).await;
                    break;
                }
                Ok(_) => {}
                Err(err) => {
                    self.shared.connected.store(false, Ordering::SeqCst);
                    abort(&mut announcing);
                    if leaving.is_some() {
                        break;
                    }
                    tracing::debug!("MQTT connection failed, retrying: {err}");
                    let delay = reconnect_delay
                        .map_or(RECONNECT_MIN, |last| last.saturating_mul(2).min(RECONNECT_MAX));
                    reconnect_delay = Some(delay);
                    tokio::select! {
                        () = self.stop.notified() => break,
                        () = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
        abort(&mut announcing);
        self.shared.connected.store(false, Ordering::SeqCst);
    }

    /// The disconnect is on the wire: let the broker close the connection.
    ///
    /// Closing first would be closing a socket with unread data on it (the
    /// acknowledgement of "offline"), which resets the connection. A reset
    /// can reach the broker ahead of the disconnect it has not read yet, and
    /// then it publishes the last will as if this node had died.
    async fn await_close(&mut self, leaving: Option<tokio::time::Instant>) {
        let deadline = leaving.unwrap_or_else(|| tokio::time::Instant::now() + STOP_GRACE);
        let Some(network) = self.eventloop.network.as_mut() else {
            return;
        };
        let closed = async { while network.read().await.is_ok() {} };
        let _ = tokio::time::timeout_at(deadline, closed).await;
    }

    /// Queue availability "offline" and then a clean disconnect, in that
    /// order. False when the disconnect could not even be queued.
    fn say_goodbye(&self) -> bool {
        let _ =
            self.client.try_publish(&self.shared.avail_topic, QoS::AtLeastOnce, true, "offline");
        self.client.try_disconnect().is_ok()
    }
}

/// What is published every time the broker accepts a connection, the first
/// one and every reconnect.
async fn on_connect(shared: Arc<Shared>, client: AsyncClient) {
    let publish = |topic: String, payload: String| {
        let client = client.clone();
        async move { client.publish(topic, QoS::AtLeastOnce, true, payload).await }
    };
    let announce = async {
        publish(shared.avail_topic.clone(), "online".to_string()).await?;
        for (topic, payload) in shared.discovery() {
            publish(topic, json_dumps(&payload)).await?;
        }
        // Seed connectivity state from current camera status.
        let node_id = (shared.config)().node_id;
        for (cam, online) in shared.cameras() {
            let state = if online { "ON" } else { "OFF" };
            publish(format!("{node_id}/{}/status", cam.slug), state.to_string()).await?;
            // Seed motion OFF only when there is no active motion window —
            // this runs again on every reconnect, and blindly publishing
            // OFF would clobber a live retained ON.
            let motion_active = shared.state.lock().motion_timers.contains_key(&cam.slug);
            if !motion_active {
                publish(format!("{node_id}/{}/motion", cam.slug), "OFF".to_string()).await?;
            }
        }
        Ok::<(), ClientError>(())
    };
    match announce.await {
        Ok(()) => tracing::info!("MQTT discovery published (Success)"),
        // Never let a failed publish end the connection thread.
        Err(err) => tracing::debug!("MQTT on_connect publish failed: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::time::Instant;

    use bytes::BytesMut;
    use parking_lot::Condvar;
    use rumqttc::{ConnAck, ConnectReturnCode, Login, PubAck};

    fn refs(cameras: &[(&str, &str, &str)]) -> Vec<CameraRef> {
        cameras
            .iter()
            .map(|(id, name, slug)| CameraRef {
                id: id.to_string(),
                name: name.to_string(),
                slug: slug.to_string(),
            })
            .collect()
    }

    // -- pure ----------------------------------------------------------------
    #[test]
    fn discovery_messages_cover_motion_and_status() {
        let cameras = refs(&[("cam0", "Front Door", "cam0"), ("cam1", "Garage", "cam1")]);
        let msgs = discovery_messages(
            "tailcam",
            "homeassistant",
            &cameras,
            &device_info("tailcam", "100.64.0.1"),
            "tailcam/availability",
            true,
            true,
        );
        let topics: Vec<&str> = msgs.iter().map(|(topic, _)| topic.as_str()).collect();
        assert!(topics.contains(&"homeassistant/binary_sensor/tailcam/cam0_motion/config"));
        assert!(topics.contains(&"homeassistant/binary_sensor/tailcam/cam1_status/config"));
        let payload = |topic: &str| &msgs.iter().find(|(t, _)| t == topic).unwrap().1;
        let motion = payload("homeassistant/binary_sensor/tailcam/cam0_motion/config");
        assert_eq!(motion["device_class"], "motion");
        assert_eq!(motion["state_topic"], "tailcam/cam0/motion");
        assert_eq!(motion["availability_topic"], "tailcam/availability");
        let status = payload("homeassistant/binary_sensor/tailcam/cam0_status/config");
        assert_eq!(status["device_class"], "connectivity");
    }

    #[test]
    fn discovery_respects_toggles() {
        let cameras = refs(&[("c", "C", "c")]);
        let only_status = discovery_messages("t", "p", &cameras, &json!({}), "t/a", false, true);
        assert_eq!(only_status.len(), 1);
        assert!(only_status.iter().all(|(topic, _)| topic.contains("_status/")));
        let only_motion = discovery_messages("t", "p", &cameras, &json!({}), "t/a", true, false);
        assert!(only_motion.iter().all(|(topic, _)| topic.contains("_motion/")));
        assert!(discovery_messages("t", "p", &cameras, &json!({}), "t/a", false, false).is_empty());
    }

    #[test]
    fn mqtt_is_always_available() {
        assert!(MqttPublisher::available());
    }

    /// The same inputs `contract/dump.py` (`mqtt_discovery`) feeds the Python
    /// code, rebuilt into the same document, compared byte for byte.
    #[test]
    fn discovery_matches_the_golden_file() {
        let golden = include_str!("../../../../contract/golden/mqtt_discovery.json");
        let golden = golden.replace("\r\n", "\n");

        let (node_id, host) = ("tailcam", "garage-pi.tailnet.ts.net");
        let cameras: Vec<CameraRef> =
            [("/dev/video0", "Front Door"), ("synthetic-0", "Synthetic Camera")]
                .into_iter()
                .map(|(id, name)| CameraRef {
                    id: id.to_string(),
                    name: name.to_string(),
                    slug: slugify(id),
                })
                .collect();
        let mut messages = discovery_messages(
            node_id,
            "homeassistant",
            &cameras,
            &device_info(node_id, host),
            &availability_topic(node_id),
            true,
            true,
        );
        for (_, payload) in &mut messages {
            // sw_version tracks the release; it is checked against /api/system instead.
            assert_eq!(payload["device"]["sw_version"], tailcam_core::VERSION);
            payload["device"]["sw_version"] = json!("{VERSION}");
        }
        let document = json!({
            "inputs": {
                "node_id": node_id,
                "host": host,
                "discovery_prefix": "homeassistant",
                "cameras": cameras
                    .iter()
                    .map(|c| json!({"id": c.id, "name": c.name, "slug": c.slug}))
                    .collect::<Vec<_>>(),
                "client_id": client_id(node_id),
                "availability_topic": availability_topic(node_id),
            },
            "messages": messages
                .iter()
                .map(|(topic, payload)| json!({"topic": topic, "payload": payload}))
                .collect::<Vec<_>>(),
        });
        // Python wrote the file with `json.dumps(indent=2, ensure_ascii=False)`,
        // which is serde_json's pretty format; key order is part of the check.
        assert_eq!(serde_json::to_string_pretty(&document).unwrap() + "\n", golden);

        // What goes on the wire is `json.dumps(payload)`: one line, spaced.
        let golden: Value = serde_json::from_str(&golden).unwrap();
        for ((_, payload), expected) in messages.iter().zip(golden["messages"].as_array().unwrap())
        {
            assert_eq!(json_dumps(payload), json_dumps(&expected["payload"]));
        }
        assert_eq!(
            json_dumps(&messages[1].1),
            concat!(
                r#"{"name": "Front Door Online", "unique_id": "tailcam_dev_video0_status", "#,
                r#""object_id": "tailcam_dev_video0_status", "state_topic": "tailcam/dev_video0/status", "#,
                r#""device_class": "connectivity", "payload_on": "ON", "payload_off": "OFF", "#,
                r#""device": {"identifiers": ["tailcam"], "name": "TailCam (garage-pi.tailnet.ts.net)", "#,
                r#""manufacturer": "TailCam", "model": "TailCam node", "sw_version": "{VERSION}"}, "#,
                r#""availability_topic": "tailcam/availability", "payload_available": "online", "#,
                r#""payload_not_available": "offline"}"#
            )
        );
    }

    #[test]
    fn device_and_wire_payloads_match_python() {
        let version = tailcam_core::VERSION;
        assert_eq!(
            json_dumps(&device_info("tailcam", "")),
            format!(
                r#"{{"identifiers": ["tailcam"], "name": "TailCam", "manufacturer": "TailCam", "model": "TailCam node", "sw_version": "{version}"}}"#
            )
        );
        // A camera name outside ASCII goes out escaped, as `json.dumps` does it.
        let cameras = refs(&[("cam é", "Café \"Été\" \u{7f} 🎉", "cam")]);
        let msgs = discovery_messages(
            "tailcam",
            "homeassistant",
            &cameras,
            &json!({}),
            "tailcam/availability",
            true,
            false,
        );
        assert_eq!(msgs[0].0, "homeassistant/binary_sensor/tailcam/cam_motion/config");
        let name = "\"Caf\\u00e9 \\\"\\u00c9t\\u00e9\\\" \\u007f \\ud83c\\udf89 Motion\"";
        assert!(json_dumps(&msgs[0].1)
            .starts_with(&format!("{{\"name\": {name}, \"unique_id\": \"tailcam_cam_motion\", ")));
    }

    #[test]
    fn camera_yaml_lists_every_camera() {
        assert_eq!(camera_yaml(&[]), "# No cameras detected yet.\n");
        let cameras =
            refs(&[("/dev/video0", "Front Door", "dev_video0"), ("c", "Garage \"2\"", "c")]);
        let entries = camera_entries("http://h:8088", &cameras);
        assert_eq!(entries[0].camera_id, "/dev/video0");
        assert_eq!(entries[0].mjpeg_url, "http://h:8088/stream//dev/video0.mjpg");
        assert_eq!(entries[0].still_image_url, "http://h:8088/stream//dev/video0/snapshot.jpg");
        // The Python function's output for the same entries, quotes and all.
        assert_eq!(
            camera_yaml(&entries),
            "camera:\n  - platform: mjpeg\n    name: \"Front Door (TailCam)\"\n    \
             mjpeg_url: http://h:8088/stream//dev/video0.mjpg\n    \
             still_image_url: http://h:8088/stream//dev/video0/snapshot.jpg\n  \
             - platform: mjpeg\n    name: \"Garage \"2\" (TailCam)\"\n    \
             mjpeg_url: http://h:8088/stream/c.mjpg\n    \
             still_image_url: http://h:8088/stream/c/snapshot.jpg\n"
        );
    }

    #[test]
    fn connection_settings_follow_the_config() {
        let mut cfg = HomeAssistantConfig { mqtt_host: "broker".to_string(), ..Default::default() };
        let options = connect_options(&cfg, "broker", "tailcam/availability").unwrap();
        assert_eq!(options.client_id(), "tailcam-tailcam");
        assert_eq!(options.broker_address(), ("broker".to_string(), 1883));
        assert_eq!(options.keep_alive(), Duration::from_secs(60));
        assert!(options.clean_session());
        assert!(options.credentials().is_none());
        assert!(matches!(options.transport(), Transport::Tcp));
        assert_eq!(
            options.last_will(),
            Some(LastWill::new("tailcam/availability", "offline", QoS::AtLeastOnce, true))
        );

        cfg.node_id = "garage".to_string();
        cfg.mqtt_port = 8883;
        cfg.mqtt_username = "ha".to_string();
        cfg.mqtt_password = "secret".to_string();
        cfg.mqtt_tls = true;
        let options = connect_options(&cfg, "::1", "garage/availability").unwrap();
        assert_eq!(options.client_id(), "garage-tailcam");
        assert_eq!(options.broker_address(), ("[::1]".to_string(), 8883));
        assert_eq!(options.credentials(), Some(Login::new("ha", "secret")));
        assert!(matches!(options.transport(), Transport::Tls(_)));

        cfg.mqtt_port = 0;
        assert!(connect_options(&cfg, "broker", "garage/availability").is_err());
    }

    // -- against a broker ----------------------------------------------------
    type Log = Arc<(Mutex<Vec<Packet>>, Condvar)>;

    /// Just enough of a broker: accepts every connection, acknowledges what
    /// needs acknowledging and remembers every packet it was sent.
    struct Broker {
        address: SocketAddr,
        log: Log,
        connections: Arc<Mutex<Vec<TcpStream>>>,
        /// While set, every CONNECT is refused as a bad login.
        refusing: Arc<AtomicBool>,
    }

    impl Broker {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let log: Log = Arc::default();
            let connections: Arc<Mutex<Vec<TcpStream>>> = Arc::default();
            let refusing: Arc<AtomicBool> = Arc::default();
            let (seen, open, refuse) = (log.clone(), connections.clone(), refusing.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    open.lock().push(stream.try_clone().unwrap());
                    let (seen, refuse) = (seen.clone(), refuse.clone());
                    std::thread::spawn(move || serve(stream, &seen, &refuse));
                }
            });
            Self { address, log, connections, refusing }
        }

        /// Wait until the packets seen so far satisfy `done`.
        fn wait(&self, what: &str, done: impl Fn(&[Packet]) -> bool) -> Vec<Packet> {
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut log = self.log.0.lock();
            while !done(&log) {
                if self.log.1.wait_until(&mut log, deadline).timed_out() {
                    panic!("timed out waiting for {what}; saw {:#?}", *log);
                }
            }
            log.clone()
        }

        fn seen(&self) -> Vec<Packet> {
            self.log.0.lock().clone()
        }

        /// Cut every open connection, as a broker restart would.
        fn drop_connections(&self) {
            for stream in self.connections.lock().drain(..) {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
    }

    fn serve(mut stream: TcpStream, log: &Log, refusing: &AtomicBool) {
        const LIMIT: usize = 1 << 20;
        let mut buffer = BytesMut::new();
        let mut chunk = [0u8; 4096];
        loop {
            match Packet::read(&mut buffer, LIMIT) {
                Ok(packet) => {
                    let refused =
                        matches!(packet, Packet::Connect(_)) && refusing.load(Ordering::SeqCst);
                    let reply = match &packet {
                        Packet::Connect(_) if refused => Some(Packet::ConnAck(ConnAck::new(
                            ConnectReturnCode::BadUserNamePassword,
                            false,
                        ))),
                        Packet::Connect(_) => {
                            Some(Packet::ConnAck(ConnAck::new(ConnectReturnCode::Success, false)))
                        }
                        Packet::Publish(publish) if publish.qos == QoS::AtLeastOnce => {
                            Some(Packet::PubAck(PubAck::new(publish.pkid)))
                        }
                        Packet::PingReq => Some(Packet::PingResp),
                        _ => None,
                    };
                    // A broker closes the connection after a DISCONNECT, and
                    // after refusing a CONNECT.
                    let last = refused || matches!(packet, Packet::Disconnect);
                    log.0.lock().push(packet);
                    log.1.notify_all();
                    if let Some(reply) = reply {
                        let mut out = BytesMut::new();
                        reply.write(&mut out, LIMIT).unwrap();
                        if stream.write_all(&out).is_err() {
                            return;
                        }
                    }
                    if last {
                        let _ = stream.shutdown(Shutdown::Both);
                        return;
                    }
                }
                Err(rumqttc::mqttbytes::Error::InsufficientBytes(_)) => {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                }
                Err(err) => panic!("the client sent something that is not MQTT: {err}"),
            }
        }
    }

    /// (topic, payload, QoS, retain) of every publish, in order.
    fn publishes(packets: &[Packet]) -> Vec<(String, String, u8, bool)> {
        packets
            .iter()
            .filter_map(|packet| match packet {
                Packet::Publish(publish) => Some((
                    publish.topic.clone(),
                    String::from_utf8_lossy(&publish.payload).into_owned(),
                    publish.qos as u8,
                    publish.retain,
                )),
                _ => None,
            })
            .collect()
    }

    fn sent(topic: &str, payload: &str, qos: u8, retain: bool) -> (String, String, u8, bool) {
        (topic.to_string(), payload.to_string(), qos, retain)
    }

    fn camera(id: &str, name: &str, online: bool) -> CameraSummary {
        CameraSummary { id: id.to_string(), name: name.to_string(), online }
    }

    struct Node {
        config: Arc<Mutex<HomeAssistantConfig>>,
        cameras: Arc<Mutex<Vec<CameraSummary>>>,
        publisher: MqttPublisher,
    }

    /// A publisher wired the way the server wires it: settings and cameras
    /// are read through getters, so the test can change both underneath it.
    fn node(broker: &Broker, cameras: Vec<CameraSummary>) -> Node {
        let config = Arc::new(Mutex::new(HomeAssistantConfig {
            enabled: true,
            mqtt_host: format!(" {} ", broker.address.ip()),
            mqtt_port: broker.address.port(),
            // Below the one-second floor, so the floor is what the tests see.
            motion_reset_seconds: 0.2,
            ..HomeAssistantConfig::default()
        }));
        let cameras = Arc::new(Mutex::new(cameras));
        let (read_config, read_cameras) = (config.clone(), cameras.clone());
        let publisher = MqttPublisher::new(
            Arc::new(move || read_config.lock().clone()),
            Arc::new(move || read_cameras.lock().clone()),
            "garage-pi.tailnet.ts.net",
        );
        Node { config, cameras, publisher }
    }

    fn two_cameras() -> Vec<CameraSummary> {
        vec![camera("/dev/video0", "Front Door", true), camera("synthetic-0", "", false)]
    }

    /// Start and wait for the announcement of `count` publishes to finish.
    fn started(broker: &Broker, node: &Node, count: usize) -> Vec<Packet> {
        node.publisher.start();
        broker.wait("the announcement", |log| publishes(log).len() >= count)
    }

    #[test]
    fn connecting_announces_availability_discovery_and_current_state() {
        let broker = Broker::start();
        let node = node(&broker, two_cameras());
        assert!(node.publisher.configured());
        assert!(!node.publisher.connected());
        // availability + 4 discovery messages + (status, motion) per camera
        let packets = started(&broker, &node, 9);
        assert!(node.publisher.connected());

        let Packet::Connect(connect) = &packets[0] else {
            panic!("expected CONNECT first, got {:?}", packets[0]);
        };
        assert_eq!(connect.client_id, "tailcam-tailcam");
        assert_eq!(connect.keep_alive, 60);
        assert!(connect.clean_session);
        assert_eq!(connect.login, None);
        assert_eq!(
            connect.last_will,
            Some(LastWill::new("tailcam/availability", "offline", QoS::AtLeastOnce, true))
        );

        let published = publishes(&packets);
        assert_eq!(published[0], sent("tailcam/availability", "online", 1, true));
        let cameras = refs(&[
            ("/dev/video0", "Front Door", "dev_video0"),
            ("synthetic-0", "synthetic-0", "synthetic_0"),
        ]);
        let discovery = discovery_messages(
            "tailcam",
            "homeassistant",
            &cameras,
            &device_info("tailcam", "garage-pi.tailnet.ts.net"),
            "tailcam/availability",
            true,
            true,
        );
        assert_eq!(discovery.len(), 4);
        for (index, (topic, payload)) in discovery.iter().enumerate() {
            assert_eq!(published[1 + index], sent(topic, &json_dumps(payload), 1, true));
        }
        assert_eq!(
            published[5..],
            [
                sent("tailcam/dev_video0/status", "ON", 1, true),
                sent("tailcam/dev_video0/motion", "OFF", 1, true),
                sent("tailcam/synthetic_0/status", "OFF", 1, true),
                sent("tailcam/synthetic_0/motion", "OFF", 1, true),
            ]
        );

        // Stopping says goodbye properly: "offline", then DISCONNECT.
        node.publisher.stop();
        assert!(!node.publisher.connected());
        let packets = broker.wait("the goodbye", |log| log.last() == Some(&Packet::Disconnect));
        assert_eq!(packets.iter().filter(|p| matches!(p, Packet::Connect(_))).count(), 1);
        assert_eq!(
            publishes(&packets).last(),
            Some(&sent("tailcam/availability", "offline", 1, true))
        );
        assert_eq!(publishes(&packets).len(), 10);
        // Publishing after the stop goes nowhere and does not fail.
        node.publisher.publish_motion("/dev/video0", Some("person"), Some(0.9));
        node.publisher.publish_camera_state("/dev/video0", false);
        node.publisher.stop();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(broker.seen().len(), packets.len());
    }

    #[test]
    fn the_switches_decide_what_is_announced_but_not_what_is_seeded() {
        let broker = Broker::start();
        let node = node(&broker, vec![camera("cam0", "Front", true)]);
        {
            let mut config = node.config.lock();
            config.publish_motion = false;
            config.node_id = "garage".to_string();
            config.discovery_prefix = "ha".to_string();
            config.mqtt_username = "ha".to_string();
            config.mqtt_password = "secret".to_string();
        }
        let packets = started(&broker, &node, 4);
        let Packet::Connect(connect) = &packets[0] else {
            panic!("expected CONNECT first, got {:?}", packets[0]);
        };
        assert_eq!(connect.client_id, "garage-tailcam");
        assert_eq!(connect.login, Some(Login::new("ha", "secret")));
        let published = publishes(&packets);
        // The availability topic was fixed when the publisher was made.
        assert_eq!(published[0], sent("tailcam/availability", "online", 1, true));
        assert_eq!(published[1].0, "ha/binary_sensor/garage/cam0_status/config");
        // With motion switched off no motion entity is announced, yet its
        // state topic is still seeded: that is what the Python code does.
        assert_eq!(
            published[2..],
            [sent("garage/cam0/status", "ON", 1, true), sent("garage/cam0/motion", "OFF", 1, true)]
        );

        // The switches are read live.
        node.publisher.publish_motion("cam0", Some("person"), Some(0.9));
        node.config.lock().publish_status = false;
        node.publisher.publish_camera_state("cam0", false);
        node.config.lock().publish_status = true;
        node.publisher.publish_camera_state("cam0", false);
        let packets = broker.wait("the status change", |log| publishes(log).len() >= 5);
        assert_eq!(publishes(&packets)[4..], [sent("garage/cam0/status", "OFF", 1, true)]);
        node.publisher.stop();
    }

    #[test]
    fn motion_turns_on_with_attributes_and_clears_itself() {
        let broker = Broker::start();
        let node = node(&broker, two_cameras());
        started(&broker, &node, 9);

        let fired = Instant::now();
        node.publisher.publish_motion("/dev/video0", Some("person"), Some(0.9));
        let packets = broker.wait("motion ON", |log| publishes(log).len() >= 11);
        assert_eq!(
            publishes(&packets)[9..],
            [
                sent(
                    "tailcam/dev_video0/motion/attrs",
                    r#"{"camera_id": "/dev/video0", "label": "person", "confidence": 0.9}"#,
                    0,
                    false
                ),
                sent("tailcam/dev_video0/motion", "ON", 0, true),
            ]
        );
        let packets = broker.wait("motion OFF", |log| publishes(log).len() >= 12);
        // The window is never shorter than a second, whatever is configured.
        assert!(fired.elapsed() >= Duration::from_secs(1), "{:?}", fired.elapsed());
        assert_eq!(publishes(&packets)[11], sent("tailcam/dev_video0/motion", "OFF", 0, true));

        // A camera discovery never listed gets a slug made from its id.
        node.publisher.publish_motion("Side Gate", None, None);
        let packets = broker.wait("the unlisted camera", |log| publishes(log).len() >= 14);
        assert_eq!(
            publishes(&packets)[12..],
            [
                sent(
                    "tailcam/side_gate/motion/attrs",
                    r#"{"camera_id": "Side Gate", "label": null, "confidence": null}"#,
                    0,
                    false
                ),
                sent("tailcam/side_gate/motion", "ON", 0, true),
            ]
        );
        node.publisher.stop();
    }

    #[test]
    fn a_newer_motion_event_restarts_the_window() {
        let broker = Broker::start();
        let node = node(&broker, two_cameras());
        node.config.lock().motion_reset_seconds = 2.0;
        started(&broker, &node, 9);

        node.publisher.publish_motion("/dev/video0", Some("person"), Some(0.9));
        std::thread::sleep(Duration::from_millis(300));
        let second = Instant::now();
        node.publisher.publish_motion("/dev/video0", Some("person"), Some(0.8));
        // Two ONs with attributes, then exactly one OFF, a full window after
        // the second event.
        let packets = broker.wait("motion OFF", |log| publishes(log).len() >= 14);
        assert!(second.elapsed() >= Duration::from_secs(2), "{:?}", second.elapsed());
        let states: Vec<String> = publishes(&packets)[9..]
            .iter()
            .filter(|(topic, ..)| topic == "tailcam/dev_video0/motion")
            .map(|(_, payload, ..)| payload.clone())
            .collect();
        assert_eq!(states, ["ON", "ON", "OFF"]);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(publishes(&broker.seen()).len(), 14, "the superseded timer stayed quiet");
        node.publisher.stop();
    }

    #[test]
    fn a_refused_login_is_retried_until_it_is_accepted() {
        let broker = Broker::start();
        broker.refusing.store(true, Ordering::SeqCst);
        let node = node(&broker, vec![camera("cam0", "Front", true)]);
        node.config.lock().mqtt_username = "ha".to_string();
        node.publisher.start();
        let packets = broker.wait("the refused attempt", |log| !log.is_empty());
        let first_attempt = Instant::now();
        let Packet::Connect(connect) = &packets[0] else {
            panic!("expected CONNECT first, got {:?}", packets[0]);
        };
        // A user name without a password: no password field is sent.
        assert_eq!(connect.login, Some(Login::new("ha", "")));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!node.publisher.connected());
        node.publisher.publish_camera_state("cam0", false);
        assert_eq!(broker.seen().len(), 1, "nothing is published on a refused connection");

        // The password is fixed on the broker; the next attempt (a second
        // after the first) goes through and everything is announced. The
        // wait is measured from the first attempt, with room for a slow
        // machine to have noticed that attempt late: the point is that the
        // retry is not immediate.
        broker.refusing.store(false, Ordering::SeqCst);
        let packets = broker.wait("the announcement", |log| publishes(log).len() >= 4);
        let waited = first_attempt.elapsed();
        assert!(waited >= Duration::from_millis(500), "{waited:?}");
        assert!(node.publisher.connected());
        assert_eq!(packets.iter().filter(|p| matches!(p, Packet::Connect(_))).count(), 2);
        assert_eq!(publishes(&packets)[0], sent("tailcam/availability", "online", 1, true));
        node.publisher.stop();
    }

    #[test]
    fn a_reconnect_announces_again_without_clobbering_live_motion() {
        let broker = Broker::start();
        let node = node(&broker, two_cameras());
        node.config.lock().motion_reset_seconds = 30.0;
        started(&broker, &node, 9);

        node.publisher.publish_motion("/dev/video0", Some("person"), Some(0.9));
        broker.wait("motion ON", |log| publishes(log).len() >= 11);
        // The second camera goes away and a new one with a colliding slug
        // appears before the broker restarts.
        *node.cameras.lock() =
            vec![camera("/dev/video0", "Front Door", false), camera("dev video0", "Twin", true)];
        broker.drop_connections();
        // Second CONNECT, then availability + 4 discovery + 3 state seeds.
        let packets = broker.wait("the second announcement", |log| publishes(log).len() >= 19);
        assert!(node.publisher.connected());
        let connects = packets.iter().filter(|p| matches!(p, Packet::Connect(_))).count();
        assert_eq!(connects, 2);
        let again = &publishes(&packets)[11..];
        assert_eq!(again[0], sent("tailcam/availability", "online", 1, true));
        assert_eq!(again[3].0, "homeassistant/binary_sensor/tailcam/dev_video0_2_motion/config");
        assert_eq!(
            again[5..],
            [
                // No motion OFF for the camera whose motion window is open.
                sent("tailcam/dev_video0/status", "OFF", 1, true),
                sent("tailcam/dev_video0_2/status", "ON", 1, true),
                sent("tailcam/dev_video0_2/motion", "OFF", 1, true),
            ]
        );

        // Runtime publishes use the slug discovery announced for the camera.
        node.publisher.publish_camera_state("dev video0", false);
        let packets = broker.wait("the twin's status", |log| publishes(log).len() >= 20);
        assert_eq!(publishes(&packets)[19], sent("tailcam/dev_video0_2/status", "OFF", 1, true));
        node.publisher.stop();
        // The open motion window ended with the stop: the last things said
        // are "offline" and the disconnect, and no late OFF follows.
        let packets = broker.wait("the goodbye", |log| log.last() == Some(&Packet::Disconnect));
        assert_eq!(
            publishes(&packets).last(),
            Some(&sent("tailcam/availability", "offline", 1, true))
        );
        assert_eq!(publishes(&packets).len(), 21);
    }

    #[test]
    fn nothing_starts_without_a_broker_host() {
        let broker = Broker::start();
        let node = node(&broker, two_cameras());
        node.config.lock().mqtt_host = "  ".to_string();
        assert!(!node.publisher.configured());
        node.publisher.start();
        assert!(!node.publisher.connected());
        node.publisher.publish_motion("/dev/video0", None, None);
        node.publisher.stop();
        assert!(broker.seen().is_empty());
    }

    #[test]
    fn stop_does_not_wait_for_a_broker_that_is_not_there() {
        // A port nothing listens on: every attempt is refused at once.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let config = HomeAssistantConfig {
            mqtt_host: address.ip().to_string(),
            mqtt_port: address.port(),
            ..HomeAssistantConfig::default()
        };
        let publisher =
            MqttPublisher::new(Arc::new(move || config.clone()), Arc::new(Vec::new), "host");
        publisher.start();
        publisher.start(); // already started: no second thread
        std::thread::sleep(Duration::from_millis(200));
        assert!(!publisher.connected());
        publisher.publish_camera_state("cam0", true);
        let stopping = Instant::now();
        publisher.stop();
        assert!(stopping.elapsed() < Duration::from_secs(1), "{:?}", stopping.elapsed());
        // Dropping a publisher that was never stopped ends its thread too.
        publisher.start();
        drop(publisher);
    }
}
