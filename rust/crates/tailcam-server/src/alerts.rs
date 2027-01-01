//! Telling the outside world: notification channels and the Home Assistant
//! MQTT publisher, and the one place every event fans out from.

use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, RwLock};
use tailcam_addon::PluginHost;
use tailcam_capture::{CameraManager, CameraStatus};
use tailcam_core::config::AppConfig;
use tailcam_notify::{
    CameraSummary, EventLogger, MotionEventData, MqttPublisher, NotificationService,
};

pub struct Alerts {
    pub notifications: NotificationService,
    config: Arc<RwLock<AppConfig>>,
    manager: Arc<CameraManager>,
    local_host: String,
    capture: bool,
    ha_mqtt: Mutex<Option<Arc<MqttPublisher>>>,
    /// Serializes publisher restarts: two concurrent settings saves must not
    /// start two clients with the same client id.
    ha_apply: Mutex<()>,
    /// The motion event log, while that plugin is installed.
    event_log: RwLock<Option<EventLogger>>,
    /// Python plugins with hooks for motion events, while any are loaded.
    plugin_hooks: RwLock<Option<Arc<PluginHost>>>,
    /// The HomeKit bridge and what keeps it running, once anything has
    /// needed it. See `crate::homekit`.
    pub homekit: OnceLock<Arc<crate::homekit::Keeper>>,
    /// The link to Home Assistant, once the node has started. See
    /// `crate::homeassistant`.
    pub homeassistant: OnceLock<tailcam_homeassistant::HomeAssistantLink>,
}

/// Every camera on this node as the integrations see it, in discovery order.
/// The test picture that stands in while no camera is connected is not a
/// camera, so it stays out of people's homes (as in 1.11).
pub fn camera_summaries(manager: &CameraManager) -> Vec<CameraSummary> {
    let made_up = !tailcam_capture::enumerate::use_synthetic();
    manager
        .list()
        .into_iter()
        .filter(|camera| !(made_up && camera.descriptor.backend == "synthetic"))
        .map(|camera| CameraSummary {
            id: camera.descriptor.id,
            name: camera.name,
            online: camera.status == CameraStatus::Online,
        })
        .collect()
}

impl Alerts {
    pub fn new(
        config: &Arc<RwLock<AppConfig>>,
        manager: &Arc<CameraManager>,
        local_host: &str,
        runtime: tokio::runtime::Handle,
        capture: bool,
    ) -> Self {
        let notifications = {
            let config = config.clone();
            NotificationService::new(Arc::new(move || config.read().notifications.clone()), runtime)
        };
        Self {
            notifications,
            config: config.clone(),
            manager: manager.clone(),
            local_host: local_host.to_string(),
            capture,
            ha_mqtt: Mutex::new(None),
            ha_apply: Mutex::new(()),
            event_log: RwLock::new(None),
            plugin_hooks: RwLock::new(None),
            homekit: OnceLock::new(),
            homeassistant: OnceLock::new(),
        }
    }

    fn mqtt(&self) -> Option<Arc<MqttPublisher>> {
        self.ha_mqtt.lock().clone()
    }

    pub fn mqtt_connected(&self) -> bool {
        self.mqtt().is_some_and(|mqtt| mqtt.connected())
    }

    /// Start or stop the MQTT publisher to match the configuration. The only
    /// owner of its lifecycle. Blocks for up to about two seconds while an
    /// old publisher says goodbye, so call it from a blocking thread.
    pub fn apply_homeassistant_config(&self) {
        let _one_at_a_time = self.ha_apply.lock();
        let old = self.ha_mqtt.lock().take();
        if let Some(old) = old {
            old.stop();
        }
        if !self.capture || !self.config.read().homeassistant.enabled {
            return;
        }
        let config = self.config.clone();
        let manager = self.manager.clone();
        let publisher = Arc::new(MqttPublisher::new(
            Arc::new(move || config.read().homeassistant.clone()),
            Arc::new(move || camera_summaries(&manager)),
            self.local_host.clone(),
        ));
        // Does nothing while no broker host is set.
        publisher.start();
        *self.ha_mqtt.lock() = Some(publisher);
    }

    pub fn shutdown(&self) {
        let _one_at_a_time = self.ha_apply.lock();
        let old = self.ha_mqtt.lock().take();
        if let Some(old) = old {
            old.stop();
        }
    }

    /// Point motion events at the Python plugin host, or away from it.
    pub fn set_plugin_hooks(&self, host: Option<Arc<PluginHost>>) {
        *self.plugin_hooks.write() = host;
    }

    /// Switch the motion event log on or off (plugin reload).
    pub fn set_event_log(&self, log: Option<EventLogger>) {
        *self.event_log.write() = log;
    }

    /// A motion event, to notifications, Home Assistant and the event log.
    /// Safe to call from a capture thread: nothing here waits for the
    /// network. True when an alert went out to the notification channels.
    pub fn motion(&self, event: &MotionEventData) -> bool {
        // With smart alerts set to confirmed events only, motion the model
        // looked at and found nothing in raises no alert. Home Assistant,
        // the event log and plugin hooks still hear of every event: they
        // are told what happened, not asked to interrupt anyone.
        let held = event.confirmed == Some(false) && self.config.read().watch.only_confirmed;
        let alerted = !held && self.notifications.notify_motion(event);
        if let Some(mqtt) = self.mqtt() {
            mqtt.publish_motion(&event.camera_id, event.label.as_deref(), event.confidence);
        }
        if let Some(link) = self.homeassistant.get() {
            link.motion(&event.camera_id, event.label.as_deref(), event.confidence);
        }
        // The log sees every event, whatever the notification filters say,
        // and a log that cannot be written never disturbs detection.
        let log = self.event_log.read().clone();
        if let Some(log) = log {
            if let Err(error) = log.on_motion(event) {
                tracing::warn!("the motion event log could not be written: {error}");
            }
        }
        // Queued, not run here: a Python hook may take its time.
        let hooks = self.plugin_hooks.read().clone();
        if let Some(host) = hooks {
            host.motion(event);
        }
        alerted
    }

    /// More about an event that was already alerted: what is happening in
    /// it. Only the notification channels hear of it.
    pub fn follow_up(&self, event: &MotionEventData) -> bool {
        self.notifications.notify_follow_up(event)
    }

    /// A camera changed between online, degraded and offline.
    pub fn camera_status(&self, camera_id: &str, old: &str, new: &str) {
        // The camera's id stands in for its name, as in 1.x.
        self.notifications.notify_camera_status(camera_id, camera_id, Some(old), new);
        if let Some(mqtt) = self.mqtt() {
            mqtt.publish_camera_state(camera_id, new == "online");
        }
    }

    /// A fleet node appeared or dropped off.
    pub fn node_status(&self, key: &str, host: &str, online: bool) {
        self.notifications.notify_node_status(key, host, online);
    }
}
