//! The camera registry: discovery, naming, settings, worker lifecycle.
//!
//! Ported from `src/tailcam/camera/manager.py`.
//!
//! Each camera has one settings document, stored as JSON in the database row
//! for that camera. It is the same document 1.x wrote, so an existing install
//! keeps every camera's name, rotation and stream settings. Keys this build
//! does not know are kept and written back unchanged.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tailcam_core::pyjson;
use tailcam_imaging::CameraTransform;
use tailcam_store::{CameraRecord, Store};

use crate::enumerate;
use crate::frame::FrameBuffer;
use crate::source::{
    CameraDescriptor, CameraProperties, Delivering, DeviceCapabilities, FormatPreference,
};
use crate::worker::{CameraState, CameraStatus, CameraWorker, DeviceSettings, SourceFactory};

/// What every viewer of one camera gets. `None` means "use the node-wide
/// default" (`[stream]` in config.toml).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamOverrides {
    pub fps: Option<i64>,
    pub quality: Option<i64>,
    pub max_width: Option<i64>,
}

/// The node-wide stream defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamDefaults {
    pub fps: i64,
    pub quality: i64,
    pub max_width: i64,
}

/// Resolved stream settings for one camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSettings {
    pub fps: i64,
    pub quality: i64,
    pub max_width: i64,
}

impl StreamOverrides {
    pub fn resolve(&self, defaults: StreamDefaults) -> StreamSettings {
        StreamSettings {
            // A stored 0 means "not set" for these two, as in 1.x.
            fps: self.fps.filter(|fps| *fps != 0).unwrap_or(defaults.fps),
            quality: self.quality.filter(|quality| *quality != 0).unwrap_or(defaults.quality),
            // A max width of 0 is a real setting: no limit.
            max_width: self.max_width.unwrap_or(defaults.max_width),
        }
    }
}

/// Motion detection settings of one camera. `None` follows the node-wide
/// default (`[motion]` in config.toml).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MotionOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_area: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_fps: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cooldown_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_record: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_tail_seconds: Option<f64>,
}

/// Object detection settings of one camera. `None` follows the node-wide
/// default (`[detection]` in config.toml).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DetectionOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classes: Option<Vec<String>>,
}

/// Smart-alert settings of one camera. `None` follows the node-wide
/// setting (`[watch]` in config.toml).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchOverrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classes: Option<Vec<String>>,
}

/// Merge `patch` into a section stored as an object: a key that is present
/// replaces the stored value, and null removes it.
fn merge_section<T: Serialize + for<'de> Deserialize<'de> + Default>(
    section: &mut T,
    patch: &Value,
) {
    let Some(patch) = patch.as_object() else { return };
    let Ok(Value::Object(mut stored)) = serde_json::to_value(&*section) else { return };
    for (key, value) in patch {
        if value.is_null() {
            stored.remove(key);
        } else {
            stored.insert(key.clone(), value.clone());
        }
    }
    // A value of the wrong type leaves the section as it was.
    if let Ok(merged) = serde_json::from_value(Value::Object(stored)) {
        *section = merged;
    }
}

struct ManagedCamera {
    descriptor: CameraDescriptor,
    name: String,
    properties: CameraProperties,
    transform: CameraTransform,
    /// Stored so motion detection survives a restart.
    motion_enabled: bool,
    stream: StreamOverrides,
    /// Object detection for this camera: `None` follows the node-wide switch.
    detection_enabled: Option<bool>,
    /// Device controls the user has set (brightness, exposure mode, focus...).
    controls: BTreeMap<String, i64>,
    capture_format: FormatPreference,
    motion: MotionOverrides,
    detection: DetectionOverrides,
    watch: WatchOverrides,
    /// Settings keys written by a newer version; kept as they are.
    extra: Map<String, Value>,
    worker: Option<CameraWorker>,
}

fn lenient_int(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| number.as_f64().map(|f| f as i64)),
        Value::Bool(flag) => Some(i64::from(*flag)),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Python's `bool(value)`.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

impl ManagedCamera {
    fn new(descriptor: CameraDescriptor, name: String) -> Self {
        Self {
            descriptor,
            name,
            properties: CameraProperties::default(),
            transform: CameraTransform::default(),
            motion_enabled: false,
            stream: StreamOverrides::default(),
            detection_enabled: None,
            controls: BTreeMap::new(),
            capture_format: FormatPreference::default(),
            motion: MotionOverrides::default(),
            detection: DetectionOverrides::default(),
            watch: WatchOverrides::default(),
            extra: Map::new(),
            worker: None,
        }
    }

    fn device_settings(&self) -> DeviceSettings {
        DeviceSettings { format: self.capture_format, controls: self.controls.clone() }
    }

    fn settings(&self) -> Value {
        let mut document = json!({
            "properties": self.properties,
            "transform": {
                "rotation": self.transform.rotation,
                "flip_h": self.transform.flip_h,
                "flip_v": self.transform.flip_v,
            },
            "motion_enabled": self.motion_enabled,
            "stream": {
                "fps": self.stream.fps,
                "quality": self.stream.quality,
                "max_width": self.stream.max_width,
            },
            "detection_enabled": self.detection_enabled,
        });
        if let Value::Object(map) = &mut document {
            // The sections 1.x did not have are written only once they hold
            // something, so a camera nobody has tuned keeps the exact
            // document 1.x wrote.
            if !self.controls.is_empty() {
                map.insert("controls".to_string(), json!(self.controls));
            }
            if self.capture_format != FormatPreference::default() {
                map.insert("capture_format".to_string(), json!(self.capture_format.as_str()));
            }
            if self.motion != MotionOverrides::default() {
                map.insert("motion".to_string(), json!(self.motion));
            }
            if self.detection != DetectionOverrides::default() {
                map.insert("detection".to_string(), json!(self.detection));
            }
            if self.watch != WatchOverrides::default() {
                map.insert("watch".to_string(), json!(self.watch));
            }
            for (key, value) in &self.extra {
                map.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
        document
    }

    /// Merge a (possibly partial) settings document. Sections that are
    /// present replace what is stored; within `stream`, only the keys that
    /// are present change, and null clears an override.
    fn load(&mut self, data: &Value) {
        let Some(data) = data.as_object() else { return };
        for (key, value) in data {
            match key.as_str() {
                "properties" => {
                    if let Ok(properties) = serde_json::from_value(value.clone()) {
                        self.properties = properties;
                    }
                }
                "transform" => {
                    self.transform = CameraTransform {
                        rotation: value.get("rotation").and_then(lenient_int).unwrap_or(0) as i32,
                        flip_h: value.get("flip_h").is_some_and(truthy),
                        flip_v: value.get("flip_v").is_some_and(truthy),
                    };
                }
                "motion_enabled" => self.motion_enabled = truthy(value),
                "stream" => {
                    let Some(stream) = value.as_object() else { continue };
                    for (name, slot) in [
                        ("fps", &mut self.stream.fps),
                        ("quality", &mut self.stream.quality),
                        ("max_width", &mut self.stream.max_width),
                    ] {
                        if let Some(value) = stream.get(name) {
                            *slot = if value.is_null() { None } else { lenient_int(value) };
                        }
                    }
                }
                "detection_enabled" => {
                    self.detection_enabled =
                        if value.is_null() { None } else { Some(truthy(value)) };
                }
                "controls" => {
                    let Some(controls) = value.as_object() else { continue };
                    for (name, value) in controls {
                        match lenient_int(value) {
                            Some(value) => self.controls.insert(name.clone(), value),
                            None => self.controls.remove(name),
                        };
                    }
                }
                "capture_format" => {
                    self.capture_format =
                        value.as_str().and_then(FormatPreference::parse).unwrap_or_default();
                }
                "motion" => merge_section(&mut self.motion, value),
                "detection" => merge_section(&mut self.detection, value),
                "watch" => merge_section(&mut self.watch, value),
                _ => {
                    self.extra.insert(key.clone(), value.clone());
                }
            }
        }
    }

    fn state(&self) -> Option<CameraState> {
        self.worker.as_ref().map(CameraWorker::state)
    }

    fn snapshot(&self) -> CameraSnapshot {
        let state = self.state();
        CameraSnapshot {
            descriptor: self.descriptor.clone(),
            name: self.name.clone(),
            properties: self.properties.clone(),
            transform: self.transform,
            motion_enabled: self.motion_enabled,
            stream: self.stream,
            detection_enabled: self.detection_enabled,
            controls: self.controls.clone(),
            capture_format: self.capture_format,
            motion: self.motion.clone(),
            detection: self.detection.clone(),
            watch: self.watch.clone(),
            status: state.as_ref().map_or(CameraStatus::Offline, |state| state.status),
            fps: state.as_ref().map_or(0.0, |state| state.fps),
            delivering: state.as_ref().and_then(|state| state.delivering.clone()),
            last_error: state.and_then(|state| state.last_error),
        }
    }
}

/// A point-in-time copy of everything known about one camera.
#[derive(Debug, Clone)]
pub struct CameraSnapshot {
    pub descriptor: CameraDescriptor,
    pub name: String,
    pub properties: CameraProperties,
    pub transform: CameraTransform,
    pub motion_enabled: bool,
    pub stream: StreamOverrides,
    pub detection_enabled: Option<bool>,
    pub controls: BTreeMap<String, i64>,
    pub capture_format: FormatPreference,
    pub motion: MotionOverrides,
    pub detection: DetectionOverrides,
    pub watch: WatchOverrides,
    pub status: CameraStatus,
    pub fps: f64,
    /// The format and size the device is delivering, while it is open.
    pub delivering: Option<Delivering>,
    pub last_error: Option<String>,
}

pub type Discovery = Arc<dyn Fn() -> Vec<CameraDescriptor> + Send + Sync>;

pub struct CameraManager {
    store: Arc<Store>,
    /// Role changes take effect on restart. Decided once, so a stream request
    /// cannot lazily reopen a camera on a node started without capture.
    capture_enabled: bool,
    /// In discovery order.
    cameras: Mutex<Vec<ManagedCamera>>,
    discovery: Discovery,
    factory: SourceFactory,
}

impl CameraManager {
    pub fn new(store: Arc<Store>, capture_enabled: bool) -> Self {
        Self::with_sources(
            store,
            capture_enabled,
            Arc::new(enumerate::discover),
            Arc::new(|descriptor, props| enumerate::create_source(descriptor, props)),
        )
    }

    pub fn with_sources(
        store: Arc<Store>,
        capture_enabled: bool,
        discovery: Discovery,
        factory: SourceFactory,
    ) -> Self {
        Self { store, capture_enabled, cameras: Mutex::new(Vec::new()), discovery, factory }
    }

    fn persist(&self, camera: &ManagedCamera) {
        let record = CameraRecord {
            id: camera.descriptor.id.clone(),
            name: camera.name.clone(),
            backend: camera.descriptor.backend.clone(),
            settings_json: pyjson::dumps(&camera.settings()),
            last_seen: tailcam_store::now(),
        };
        if let Err(err) = self.store.upsert_camera(&record) {
            tracing::warn!("could not save camera {}: {err}", record.id);
        }
    }

    fn save_settings(&self, camera: &ManagedCamera) {
        if let Err(err) = self.store.set_camera_settings(&camera.descriptor.id, &camera.settings())
        {
            tracing::warn!("could not save settings for camera {}: {err}", camera.descriptor.id);
        }
    }

    /// Re-run discovery and merge with stored names and settings. `hidden`
    /// lists camera ids the user removed; they are skipped.
    pub fn discover(&self, hidden: &[String]) -> Vec<CameraSnapshot> {
        if !self.capture_enabled {
            return Vec::new();
        }
        // Opening devices can take seconds: do it before taking the lock.
        let found = (self.discovery)();
        let mut cameras = self.cameras.lock();
        for descriptor in found {
            if hidden.contains(&descriptor.id) {
                continue;
            }
            if let Some(existing) =
                cameras.iter_mut().find(|cam| cam.descriptor.id == descriptor.id)
            {
                existing.descriptor = descriptor;
                continue;
            }
            let record = self.store.get_camera(&descriptor.id).ok().flatten();
            let name = record
                .as_ref()
                .map_or_else(|| descriptor.name.clone(), |record| record.name.clone());
            let mut camera = ManagedCamera::new(descriptor, name);
            if let Some(stored) =
                record.and_then(|record| serde_json::from_str::<Value>(&record.settings_json).ok())
            {
                camera.load(&stored);
            }
            self.persist(&camera);
            cameras.push(camera);
        }
        cameras.iter().map(ManagedCamera::snapshot).collect()
    }

    pub fn list(&self) -> Vec<CameraSnapshot> {
        if !self.capture_enabled {
            return Vec::new();
        }
        self.cameras.lock().iter().map(ManagedCamera::snapshot).collect()
    }

    pub fn get(&self, camera_id: &str) -> Option<CameraSnapshot> {
        if !self.capture_enabled {
            return None;
        }
        self.cameras
            .lock()
            .iter()
            .find(|cam| cam.descriptor.id == camera_id)
            .map(ManagedCamera::snapshot)
    }

    pub fn ids(&self) -> Vec<String> {
        self.list().into_iter().map(|cam| cam.descriptor.id).collect()
    }

    /// The camera's frame buffer, starting its capture worker if needed.
    pub fn get_buffer(&self, camera_id: &str) -> Option<Arc<FrameBuffer>> {
        if !self.capture_enabled {
            return None;
        }
        let mut cameras = self.cameras.lock();
        let camera = cameras.iter_mut().find(|cam| cam.descriptor.id == camera_id)?;
        if !camera.worker.as_ref().is_some_and(CameraWorker::running) {
            let mut worker = CameraWorker::new(
                camera.descriptor.clone(),
                camera.properties.clone(),
                camera.transform,
                self.factory.clone(),
            );
            worker.set_device_settings(camera.device_settings());
            worker.start();
            camera.worker = Some(worker);
        }
        camera.worker.as_ref().map(CameraWorker::buffer)
    }

    /// Start a capture worker for every known camera.
    ///
    /// Workers must run for the camera list to report real status. Without
    /// this the dashboard deadlocks: it will not request a stream from an
    /// "offline" camera, but only a stream request would start the worker
    /// that brings it online.
    pub fn start_all(&self) {
        for id in self.ids() {
            self.get_buffer(&id);
        }
    }

    /// Stop and re-create a camera's capture worker (recover a stuck feed).
    pub fn restart(&self, camera_id: &str) -> bool {
        if !self.capture_enabled {
            return false;
        }
        let worker = {
            let mut cameras = self.cameras.lock();
            let Some(camera) = cameras.iter_mut().find(|cam| cam.descriptor.id == camera_id) else {
                return false;
            };
            camera.worker.take()
        };
        // Join the capture thread outside the lock: every camera-list poll
        // and new stream takes it, and a stuck driver read holds the join
        // for seconds.
        if let Some(mut worker) = worker {
            worker.stop();
        }
        self.get_buffer(camera_id);
        true
    }

    /// Forget a camera: stop it and drop its registry entry and database row.
    /// The caller also records it as hidden so discovery skips it.
    pub fn remove(&self, camera_id: &str) -> bool {
        let removed = {
            let mut cameras = self.cameras.lock();
            let index = cameras.iter().position(|cam| cam.descriptor.id == camera_id);
            index.map(|index| cameras.remove(index))
        };
        if let Err(err) = self.store.delete_camera(camera_id) {
            tracing::warn!("could not delete camera {camera_id}: {err}");
        }
        match removed {
            Some(mut camera) => {
                if let Some(worker) = camera.worker.as_mut() {
                    worker.stop();
                }
                true
            }
            None => false,
        }
    }

    pub fn status(&self, camera_id: &str) -> CameraStatus {
        self.get(camera_id).map_or(CameraStatus::Offline, |cam| cam.status)
    }

    pub fn rename(&self, camera_id: &str, name: &str) -> bool {
        let mut cameras = self.cameras.lock();
        let Some(camera) = cameras.iter_mut().find(|cam| cam.descriptor.id == camera_id) else {
            return false;
        };
        camera.name = name.to_string();
        if let Err(err) = self.store.set_camera_name(camera_id, name) {
            tracing::warn!("could not rename camera {camera_id}: {err}");
        }
        true
    }

    /// Remember the motion toggle for this camera (restored at startup).
    pub fn set_motion_enabled(&self, camera_id: &str, enabled: bool) {
        let mut cameras = self.cameras.lock();
        let Some(camera) = cameras.iter_mut().find(|cam| cam.descriptor.id == camera_id) else {
            return;
        };
        if camera.motion_enabled != enabled {
            camera.motion_enabled = enabled;
            self.save_settings(camera);
        }
    }

    pub fn motion_enabled_ids(&self) -> Vec<String> {
        self.cameras
            .lock()
            .iter()
            .filter(|cam| cam.motion_enabled)
            .map(|cam| cam.descriptor.id.clone())
            .collect()
    }

    /// Merge a partial settings document, save it, and apply it to the
    /// running camera.
    pub fn update_settings(&self, camera_id: &str, settings: &Value) -> bool {
        let mut cameras = self.cameras.lock();
        let Some(camera) = cameras.iter_mut().find(|cam| cam.descriptor.id == camera_id) else {
            return false;
        };
        camera.load(settings);
        self.save_settings(camera);
        if let Some(worker) = camera.worker.as_ref().filter(|worker| worker.running()) {
            for (name, value) in camera.properties.values() {
                worker.set_property(name, value);
            }
            worker.set_transform(camera.transform);
            worker.set_device_settings(camera.device_settings());
        }
        true
    }

    /// What the camera's device offers: formats, sizes, and its controls
    /// with their present values. `None` if the device cannot be asked.
    pub fn capabilities(&self, camera_id: &str) -> Option<DeviceCapabilities> {
        let (descriptor, controls, reported) = {
            let cameras = self.cameras.lock();
            let camera = cameras.iter().find(|cam| cam.descriptor.id == camera_id)?;
            let reported = camera.state().and_then(|state| state.capabilities);
            (camera.descriptor.clone(), camera.controls.clone(), reported)
        };
        // Asking a device can take a moment: not under the lock. A device
        // that can only be asked through its open handle reported what it
        // offers when it was opened.
        enumerate::capabilities(&descriptor, &controls)
            .or_else(|| reported.map(|offered| (*offered).clone()))
    }

    /// Stop overriding a device control and put the device back to
    /// `default`, the value its driver reports as its own.
    pub fn reset_control(&self, camera_id: &str, name: &str, default: i64) -> bool {
        let mut cameras = self.cameras.lock();
        let Some(camera) = cameras.iter_mut().find(|cam| cam.descriptor.id == camera_id) else {
            return false;
        };
        camera.controls.remove(name);
        self.save_settings(camera);
        if let Some(worker) = camera.worker.as_ref().filter(|worker| worker.running()) {
            worker.set_device_settings(camera.device_settings());
            worker.apply_control_once(name.to_string(), default);
        }
        true
    }

    /// The whole settings document of a camera.
    pub fn settings(&self, camera_id: &str) -> Option<Value> {
        self.cameras
            .lock()
            .iter()
            .find(|cam| cam.descriptor.id == camera_id)
            .map(ManagedCamera::settings)
    }

    pub fn stop_all(&self) {
        let workers: Vec<CameraWorker> =
            self.cameras.lock().iter_mut().filter_map(|cam| cam.worker.take()).collect();
        for mut worker in workers {
            worker.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synthetic::SyntheticSource;
    use std::time::{Duration, Instant};

    fn store() -> (Arc<Store>, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("tailcam-manager-{}.db", uuid::Uuid::new_v4()));
        (Arc::new(Store::open(&path).unwrap()), path)
    }

    fn cleanup(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn manager(store: Arc<Store>, ids: &'static [&'static str]) -> CameraManager {
        CameraManager::with_sources(
            store,
            true,
            Arc::new(move || {
                ids.iter()
                    .map(|id| CameraDescriptor {
                        id: id.to_string(),
                        name: format!("Camera {id}"),
                        backend: "synthetic".into(),
                    })
                    .collect()
            }),
            Arc::new(|_, props| {
                Box::new(SyntheticSource::new(CameraProperties { fps: 200, ..props.clone() }))
            }),
        )
    }

    fn wait_online(manager: &CameraManager, id: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while manager.status(id) != CameraStatus::Online {
            assert!(Instant::now() < deadline, "camera never came online");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn discovery_registers_cameras_and_skips_hidden_ones() {
        let (store, path) = store();
        let manager = manager(store.clone(), &["/dev/video0", "/dev/video2"]);
        let found = manager.discover(&["/dev/video2".to_string()]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Camera /dev/video0");
        assert_eq!(found[0].status, CameraStatus::Offline);
        // Discovering again adds nothing; un-hiding adds the second.
        assert_eq!(manager.discover(&[]).len(), 2);
        assert_eq!(manager.discover(&[]).len(), 2);
        assert_eq!(store.list_cameras().unwrap().len(), 2);
        cleanup(&path);
    }

    #[test]
    fn the_settings_document_is_the_python_one() {
        let (store, path) = store();
        let manager = manager(store.clone(), &["cam"]);
        manager.discover(&[]);
        let stored = store.get_camera("cam").unwrap().unwrap().settings_json;
        assert_eq!(
            stored,
            "{\"properties\": {\"width\": 1280, \"height\": 720, \"fps\": 30, \"brightness\": null, \
             \"contrast\": null, \"saturation\": null}, \"transform\": {\"rotation\": 0, \"flip_h\": false, \
             \"flip_v\": false}, \"motion_enabled\": false, \"stream\": {\"fps\": null, \"quality\": null, \
             \"max_width\": null}, \"detection_enabled\": null}"
        );
        cleanup(&path);
    }

    #[test]
    fn settings_merge_persist_and_reload() {
        let (store, path) = store();
        {
            let manager = manager(store.clone(), &["cam"]);
            manager.discover(&[]);
            assert!(manager.rename("cam", "Garage"));
            assert!(
                manager.update_settings("cam", &json!({"stream": {"fps": 7, "max_width": 640}}))
            );
            assert!(manager.update_settings("cam", &json!({"stream": {"quality": 60}})));
            assert!(manager.update_settings("cam", &json!({"stream": {"fps": null}})));
            assert!(manager.update_settings(
                "cam",
                &json!({"transform": {"rotation": 180, "flip_h": true, "flip_v": false},
                        "detection_enabled": false, "zones": [1, 2]})
            ));
            manager.set_motion_enabled("cam", true);
            assert!(!manager.update_settings("missing", &json!({})));
        }
        let manager = manager(store.clone(), &["cam"]);
        let cameras = manager.discover(&[]);
        let camera = &cameras[0];
        assert_eq!(camera.name, "Garage");
        assert_eq!(
            camera.stream,
            StreamOverrides { fps: None, quality: Some(60), max_width: Some(640) }
        );
        assert_eq!(
            camera.transform,
            CameraTransform { rotation: 180, flip_h: true, flip_v: false }
        );
        assert_eq!(camera.detection_enabled, Some(false));
        assert_eq!(manager.motion_enabled_ids(), ["cam"]);
        // A key from a newer version survives the round trip.
        assert_eq!(manager.settings("cam").unwrap()["zones"], json!([1, 2]));
        cleanup(&path);
    }

    #[test]
    fn device_and_analysis_settings_are_kept_per_camera() {
        let (store, path) = store();
        let cameras = manager(store.clone(), &["a"]);
        cameras.discover(&[]);
        let untouched = cameras.settings("a").unwrap();
        assert!(!untouched.as_object().unwrap().contains_key("controls"));

        cameras.update_settings(
            "a",
            &json!({
                "controls": {"brightness": 30, "moving_square": 0},
                "capture_format": "raw",
                "motion": {"sensitivity": 80, "auto_record": false},
                "detection": {"confidence": 0.6, "classes": ["person", "dog"]},
                "watch": {"enabled": true, "classes": ["person"]},
            }),
        );
        // A partial update changes only what it names; null clears.
        cameras.update_settings(
            "a",
            &json!({"controls": {"moving_square": null}, "motion": {"auto_record": null, "min_area": 300}}),
        );
        cameras.update_settings("a", &json!({"watch": {"classes": null}}));
        let camera = cameras.get("a").unwrap();
        assert_eq!(camera.watch, WatchOverrides { enabled: Some(true), classes: None });
        assert_eq!(camera.controls, BTreeMap::from([("brightness".to_string(), 30)]));
        assert_eq!(camera.capture_format, FormatPreference::Raw);
        assert_eq!(
            camera.motion,
            MotionOverrides { sensitivity: Some(80), min_area: Some(300), ..Default::default() }
        );
        assert_eq!(camera.detection.confidence, Some(0.6));
        assert_eq!(
            camera.detection.classes.as_deref(),
            Some(&["person".to_string(), "dog".to_string()][..])
        );
        // A value of the wrong type is ignored, not stored.
        cameras.update_settings("a", &json!({"motion": {"sensitivity": "loud"}}));
        assert_eq!(cameras.get("a").unwrap().motion.sensitivity, Some(80));

        // All of it survives a restart.
        let again = manager(store, &["a"]);
        again.discover(&[]);
        let reloaded = again.get("a").unwrap();
        assert_eq!(reloaded.controls, camera.controls);
        assert_eq!(reloaded.capture_format, FormatPreference::Raw);
        assert_eq!(reloaded.motion, camera.motion);
        assert_eq!(reloaded.detection, camera.detection);
        cleanup(&path);
    }

    #[test]
    fn controls_reach_the_device_and_can_be_reset() {
        let (store, path) = store();
        let cameras = manager(store, &["a"]);
        cameras.discover(&[]);
        let buffer = cameras.get_buffer("a").unwrap();
        wait_online(&cameras, "a");
        let brightest = |buffer: &FrameBuffer| {
            let frame = buffer.await_latest(None, Duration::from_secs(5)).unwrap();
            // The top-left pixel of the pattern has no red and no green.
            frame.rgb().unwrap().data[0]
        };
        assert_eq!(brightest(&buffer), 0);

        cameras.update_settings("a", &json!({"controls": {"brightness": 50}}));
        let deadline = Instant::now() + Duration::from_secs(5);
        while brightest(&buffer) != 50 {
            assert!(Instant::now() < deadline, "the control never reached the device");
            std::thread::sleep(Duration::from_millis(5));
        }
        let offered = cameras.capabilities("a").unwrap();
        let brightness = offered.controls.iter().find(|c| c.name == "brightness").unwrap();
        assert_eq!((brightness.value, brightness.default), (Some(50), 0));
        assert_eq!(cameras.get("a").unwrap().delivering.unwrap().format, "RGB3");

        // A restart opens the device again with the stored controls.
        cameras.restart("a");
        let buffer = cameras.get_buffer("a").unwrap();
        wait_online(&cameras, "a");
        assert_eq!(brightest(&buffer), 50);

        assert!(cameras.reset_control("a", "brightness", 0));
        let deadline = Instant::now() + Duration::from_secs(5);
        while brightest(&buffer) != 0 {
            assert!(Instant::now() < deadline, "the control was never reset");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cameras.get("a").unwrap().controls.is_empty());
        assert!(cameras.capabilities("missing").is_none());
        cameras.stop_all();
        cleanup(&path);
    }

    #[test]
    fn stream_settings_fall_back_to_the_node_defaults() {
        let defaults = StreamDefaults { fps: 15, quality: 80, max_width: 1280 };
        assert_eq!(
            StreamOverrides::default().resolve(defaults),
            StreamSettings { fps: 15, quality: 80, max_width: 1280 }
        );
        let overrides = StreamOverrides { fps: Some(5), quality: Some(0), max_width: Some(0) };
        assert_eq!(
            overrides.resolve(defaults),
            StreamSettings { fps: 5, quality: 80, max_width: 0 }
        );
    }

    #[test]
    fn workers_start_restart_and_stop() {
        let (store, path) = store();
        let manager = manager(store, &["cam"]);
        manager.discover(&[]);
        assert!(manager.get_buffer("nope").is_none());
        manager.start_all();
        wait_online(&manager, "cam");
        let before = manager.get_buffer("cam").unwrap();
        assert!(manager.restart("cam"));
        assert!(before.is_closed(), "the old buffer closes so consumers move on");
        let after = manager.get_buffer("cam").unwrap();
        assert!(!after.is_closed());
        wait_online(&manager, "cam");
        assert!(manager.update_settings(
            "cam",
            &json!({"transform": {"rotation": 90, "flip_h": false, "flip_v": false}})
        ));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let frame = after.await_latest(None, Duration::from_secs(1)).unwrap();
            if (frame.width, frame.height) == (720, 1280) {
                break;
            }
            assert!(Instant::now() < deadline);
        }
        assert!(manager.remove("cam"));
        assert!(after.is_closed());
        assert!(manager.list().is_empty());
        assert!(!manager.remove("cam"));
        manager.stop_all();
        cleanup(&path);
    }

    #[test]
    fn a_node_without_the_capture_role_has_no_cameras() {
        let (store, path) = store();
        let manager = CameraManager::with_sources(
            store.clone(),
            false,
            Arc::new(|| panic!("discovery must not run without the capture role")),
            Arc::new(|_, props| Box::new(SyntheticSource::new(props.clone()))),
        );
        assert!(manager.discover(&[]).is_empty());
        assert!(manager.list().is_empty());
        assert!(manager.get_buffer("cam").is_none());
        assert!(!manager.restart("cam"));
        manager.start_all();
        assert!(store.list_cameras().unwrap().is_empty());
        cleanup(&path);
    }
}
