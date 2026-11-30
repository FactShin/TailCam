//! Telling the outside world: notification channels and the Home Assistant
//! MQTT publisher, and the one place every event fans out from.

use std::sync::Arc;

use parking_lot::{Mutex, RwLock};
use tailcam_capture::{CameraManager, CameraStatus};
use tailcam_core::config::AppConfig;
use tailcam_notify::{CameraSummary, MotionEventData, MqttPublisher, NotificationService};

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
}

/// Every camera on this node as the integrations see it, in discovery order.
pub fn camera_summaries(manager: &CameraManager) -> Vec<CameraSummary> {
    manager
        .list()
        .into_iter()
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

    /// A motion event, to notifications and Home Assistant. Safe to call
    /// from a capture thread: neither waits for the network.
    pub fn motion(&self, event: &MotionEventData) {
        self.notifications.notify_motion(event);
        if let Some(mqtt) = self.mqtt() {
            mqtt.publish_motion(&event.camera_id, event.label.as_deref(), event.confidence);
        }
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
