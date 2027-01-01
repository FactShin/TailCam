//! Motion and online sensors in Home Assistant, without any MQTT broker.
//!
//! Home Assistant lets an app register a device and push sensor states to it.
//! This module only holds the states and sends what changed; the link
//! registers the device and knows its address.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use serde_json::{json, Map, Value};

/// How often camera states are looked at.
const POLL: Duration = Duration::from_secs(1);
/// After Home Assistant did not take an update.
const RETRY: Duration = Duration::from_secs(10);

pub fn sensor_id(camera_id: &str, kind: &str) -> String {
    format!("{camera_id}:{kind}")
}

/// For one camera: whether it is online, whether motion detection is on, and
/// whether something moves right now.
pub type CameraState = (bool, bool, bool);

pub type Cameras = Arc<dyn Fn() -> Vec<(String, CameraState)> + Send + Sync>;
/// Delivers updates and says whether that worked.
pub type Post = Arc<dyn Fn(&[Value]) -> bool + Send + Sync>;
pub type ResetSeconds = Arc<dyn Fn() -> f64 + Send + Sync>;

#[derive(Default)]
struct States {
    /// Sensor id -> what Home Assistant should show, in the order first seen.
    shown: Vec<(String, Value)>,
    changed: BTreeSet<String>,
    /// Camera id -> when its motion ends.
    clear_at: HashMap<String, Instant>,
    stopping: bool,
}

impl States {
    fn get(&self, sensor: &str) -> Option<&Value> {
        self.shown.iter().find(|(id, _)| id == sensor).map(|(_, state)| state)
    }

    fn state(&self, sensor: &str) -> Option<bool> {
        self.get(sensor).and_then(|shown| shown.get("state")).and_then(Value::as_bool)
    }

    /// Set a sensor. With `attributes` they replace the old ones; without,
    /// the old ones stay.
    fn set(&mut self, sensor: &str, state: Option<bool>, attributes: Option<Map<String, Value>>) {
        let old = self.get(sensor);
        let same = old.is_some_and(|old| old.get("state") == Some(&json!(state)));
        if same && attributes.is_none() {
            return;
        }
        let attributes = match attributes {
            Some(attributes) if !attributes.is_empty() => Value::Object(attributes),
            _ => old.and_then(|old| old.get("attributes")).cloned().unwrap_or_else(|| json!({})),
        };
        let shown = json!({
            "type": "binary_sensor",
            "unique_id": sensor,
            "state": state,
            "icon": null,
            "attributes": attributes,
        });
        match self.shown.iter_mut().find(|(id, _)| id == sensor) {
            Some(slot) => slot.1 = shown,
            None => self.shown.push((sensor.to_string(), shown)),
        }
        self.changed.insert(sensor.to_string());
    }
}

struct Inner {
    cameras: Cameras,
    post: Post,
    reset_seconds: ResetSeconds,
    states: Mutex<States>,
    wake: Condvar,
}

impl Inner {
    /// Bring the states up to date with the cameras.
    fn refresh(&self) {
        let cameras = (self.cameras)();
        let mut states = self.states.lock();
        let now = Instant::now();
        for (camera_id, (online, watching, moving)) in &cameras {
            states.set(&sensor_id(camera_id, "online"), Some(*online), None);
            let sensor = sensor_id(camera_id, "motion");
            if states.clear_at.get(camera_id).is_some_and(|ends| *ends > now) {
                continue;
            }
            states.clear_at.remove(camera_id);
            if *moving {
                if states.state(&sensor) != Some(true) {
                    // What it is follows in a moment; the last label is not it.
                    let mut attributes = Map::new();
                    attributes.insert("camera_id".to_string(), json!(camera_id));
                    states.set(&sensor, Some(true), Some(attributes));
                }
            } else {
                // Unknown, not "clear", while nobody watches for motion.
                states.set(&sensor, watching.then_some(false), None);
            }
        }
        let known = |sensor: &str| {
            let camera = sensor.rsplit_once(':').map_or(sensor, |(camera, _)| camera);
            cameras.iter().any(|(id, _)| id == camera)
        };
        let gone: Vec<String> =
            states.shown.iter().map(|(id, _)| id.clone()).filter(|id| !known(id)).collect();
        for sensor in gone {
            states.shown.retain(|(id, _)| *id != sensor);
            states.changed.remove(&sensor);
        }
    }

    fn run(&self) {
        let mut retry_at = Instant::now();
        loop {
            if self.states.lock().stopping {
                return;
            }
            self.refresh();
            let (batch, shown): (Vec<String>, Vec<Value>) = {
                let mut states = self.states.lock();
                let batch: Vec<String> = if Instant::now() >= retry_at {
                    states.changed.iter().cloned().collect()
                } else {
                    Vec::new()
                };
                let shown = batch.iter().filter_map(|id| states.get(id).cloned()).collect();
                for sensor in &batch {
                    states.changed.remove(sensor);
                }
                (batch, shown)
            };
            if !shown.is_empty() && !(self.post)(&shown) {
                retry_at = Instant::now() + RETRY;
                let mut states = self.states.lock();
                for sensor in batch {
                    if states.get(&sensor).is_some() {
                        states.changed.insert(sensor);
                    }
                }
            }
            let mut states = self.states.lock();
            let now = Instant::now();
            if !states.stopping && !(!states.changed.is_empty() && now >= retry_at) {
                let ends = states.clear_at.values().min().copied().unwrap_or(now + POLL);
                let wait =
                    ends.saturating_duration_since(now).min(POLL).max(Duration::from_millis(50));
                self.wake.wait_for(&mut states, wait);
            }
        }
    }
}

/// Holds what each sensor should show and sends what changed.
pub struct SensorSender {
    inner: Arc<Inner>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl SensorSender {
    pub fn new(cameras: Cameras, post: Post, reset_seconds: ResetSeconds) -> Self {
        Self {
            inner: Arc::new(Inner {
                cameras,
                post,
                reset_seconds,
                states: Mutex::new(States::default()),
                wake: Condvar::new(),
            }),
            thread: Mutex::new(None),
        }
    }

    pub fn start(&self) {
        let mut thread = self.thread.lock();
        if thread.is_none() {
            self.inner.states.lock().stopping = false;
            let inner = self.inner.clone();
            *thread = std::thread::Builder::new()
                .name("ha-sensors".to_string())
                .spawn(move || inner.run())
                .ok();
        }
    }

    /// Say the cameras are gone (best effort), then stop.
    pub fn stop(&self) {
        let Some(thread) = self.thread.lock().take() else { return };
        {
            let mut states = self.inner.states.lock();
            states.stopping = true;
            self.inner.wake.notify_all();
        }
        let _ = thread.join();
        let batch: Vec<Value> = {
            let mut states = self.inner.states.lock();
            let sensors: Vec<String> = states.shown.iter().map(|(id, _)| id.clone()).collect();
            for sensor in sensors {
                // Motion becomes unknown; "online" becomes off.
                let gone = if sensor.ends_with(":motion") { None } else { Some(false) };
                states.set(&sensor, gone, None);
            }
            states.shown.iter().map(|(_, shown)| shown.clone()).collect()
        };
        if !batch.is_empty() {
            (self.inner.post)(&batch);
        }
    }

    /// What moved. Keeps the sensor on for the configured time from now.
    pub fn motion(&self, camera_id: &str, label: Option<&str>, confidence: Option<f64>) {
        let keep = Duration::from_secs_f64((self.inner.reset_seconds)().max(1.0));
        let mut states = self.inner.states.lock();
        states.clear_at.insert(camera_id.to_string(), Instant::now() + keep);
        let mut attributes = Map::new();
        attributes.insert("camera_id".to_string(), json!(camera_id));
        attributes.insert("label".to_string(), json!(label));
        attributes.insert("confidence".to_string(), json!(confidence));
        states.set(&sensor_id(camera_id, "motion"), Some(true), Some(attributes));
        self.inner.wake.notify_all();
    }

    pub fn state(&self, sensor: &str) -> Option<bool> {
        self.inner.states.lock().state(sensor)
    }

    /// Send everything again; Home Assistant may have missed something.
    pub fn resend(&self) {
        let mut states = self.inner.states.lock();
        let all: Vec<String> = states.shown.iter().map(|(id, _)| id.clone()).collect();
        states.changed.extend(all);
        self.inner.wake.notify_all();
    }

    /// Bring the states up to date with the cameras.
    pub fn refresh(&self) {
        self.inner.refresh();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Posted = Arc<Mutex<Vec<Vec<Value>>>>;

    fn sender(
        cameras: Arc<Mutex<Vec<(String, CameraState)>>>,
        accept: Arc<Mutex<bool>>,
    ) -> (SensorSender, Posted) {
        let posted: Posted = Arc::default();
        let sink = posted.clone();
        let sender = SensorSender::new(
            Arc::new(move || cameras.lock().clone()),
            Arc::new(move |states: &[Value]| {
                sink.lock().push(states.to_vec());
                *accept.lock()
            }),
            Arc::new(|| 1.0),
        );
        (sender, posted)
    }

    fn latest(posted: &Posted, sensor: &str) -> Option<Value> {
        posted.lock().iter().flatten().rfind(|state| state["unique_id"] == sensor).cloned()
    }

    fn wait_for(what: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !what() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn states_follow_the_cameras_and_motion_ends_by_itself() {
        let cameras = Arc::new(Mutex::new(vec![("cam".to_string(), (true, false, false))]));
        let (sender, posted) = sender(cameras.clone(), Arc::new(Mutex::new(true)));
        sender.refresh();
        // Nobody watches for motion: unknown, not "clear". Online: on.
        assert_eq!(sender.state("cam:motion"), None);
        assert_eq!(sender.state("cam:online"), Some(true));
        sender.start();
        wait_for(|| latest(&posted, "cam:online").is_some());
        assert_eq!(
            latest(&posted, "cam:online").unwrap(),
            json!({"type": "binary_sensor", "unique_id": "cam:online", "state": true,
                   "icon": null, "attributes": {}})
        );

        // Something moved, and what it was is said with it.
        cameras.lock()[0].1 = (true, true, false);
        sender.motion("cam", Some("person"), Some(0.9));
        wait_for(|| latest(&posted, "cam:motion").is_some_and(|s| s["state"] == true));
        assert_eq!(
            latest(&posted, "cam:motion").unwrap()["attributes"],
            json!({"camera_id": "cam", "label": "person", "confidence": 0.9})
        );
        // After the configured second it is clear again, and keeps its attributes.
        wait_for(|| latest(&posted, "cam:motion").is_some_and(|s| s["state"] == false));
        assert_eq!(latest(&posted, "cam:motion").unwrap()["attributes"]["label"], "person");

        // Stopping says the cameras are gone.
        sender.stop();
        assert_eq!(latest(&posted, "cam:online").unwrap()["state"], false);
        assert_eq!(latest(&posted, "cam:motion").unwrap()["state"], Value::Null);
    }

    #[test]
    fn everything_is_sent_again_on_request_and_a_removed_camera_is_forgotten() {
        let cameras = Arc::new(Mutex::new(vec![
            ("a".to_string(), (true, true, false)),
            ("b".to_string(), (false, true, false)),
        ]));
        let (sender, posted) = sender(cameras.clone(), Arc::new(Mutex::new(true)));
        sender.start();
        wait_for(|| !posted.lock().is_empty());
        // Two cameras, a motion and an online sensor each, in one message.
        assert_eq!(posted.lock()[0].len(), 4);
        assert_eq!(latest(&posted, "b:online").unwrap()["state"], false);
        assert_eq!(latest(&posted, "a:motion").unwrap()["state"], false);
        // Nothing changed, so nothing more is sent, until it is asked for.
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(posted.lock().len(), 1);
        sender.resend();
        wait_for(|| posted.lock().len() == 2);
        assert_eq!(posted.lock()[1].len(), 4);
        cameras.lock().retain(|(id, _)| id == "a");
        sender.refresh();
        assert_eq!(sender.state("b:online"), None);
        assert_eq!(sender.state("a:online"), Some(true));
        sender.stop();
    }

    #[test]
    fn what_home_assistant_did_not_take_is_kept_for_the_next_try() {
        let cameras = Arc::new(Mutex::new(vec![("a".to_string(), (true, false, false))]));
        let (sender, posted) = sender(cameras, Arc::new(Mutex::new(false)));
        sender.start();
        wait_for(|| !posted.lock().is_empty());
        // Refused. Stopping sends the last word anyway: the cameras are gone.
        sender.stop();
        let last = posted.lock().last().cloned().unwrap();
        assert_eq!(last.len(), 2);
        assert!(last
            .iter()
            .any(|state| state["unique_id"] == "a:online" && state["state"] == false));
    }
}
