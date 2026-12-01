//! The plugin host, seen from the server.
//!
//! Python plugins run in the add-on's `plugins` service. This is the server's
//! end of it: it loads the plugins into the service (again, whenever the
//! service has been restarted), and presents what they contribute as the
//! same things the built-in code provides: alert channels, something to call
//! on every motion event, and analyzer providers.
//!
//! The published marketplace plugins never get here. The server runs its own
//! code for those (`tailcam_core::plugins::NATIVE`) and tells the host to
//! leave their files alone.

use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tailcam_ai::Analysis;
use tailcam_core::config::NotificationsConfig;
use tailcam_imaging::{jpeg, RgbImage};
use tailcam_notify::{
    MotionEventData, NotificationChannel, NotificationEvent, SendError, SendFuture,
};

use crate::service::{AddonError, Launcher, Service};

/// Importing a plugin can pull in large libraries.
const LOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// "Is this channel set up?" is asked while a page loads.
const ASK_TIMEOUT: Duration = Duration::from_secs(5);
/// A channel's own network timeout is ten seconds in every plugin seen so
/// far; this is the backstop behind it.
const SEND_TIMEOUT: Duration = Duration::from_secs(45);
/// Motion events waiting for a slow hook. Past this they are dropped: a
/// stuck plugin must not hold a growing pile of events in memory.
const MOTION_QUEUE: usize = 64;

/// What the host needs from the server each time it loads or calls plugins.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostInputs {
    /// `[plugins.settings]`, as JSON.
    pub settings: Value,
    pub disabled: Vec<String>,
    /// File stems of the published plugins the server runs itself.
    pub native: Vec<String>,
    pub load_dropins: bool,
    pub dropin_dir: PathBuf,
    /// `[ai]`, as JSON: what an analyzer provider is built around.
    pub ai: Value,
}

/// Reads the inputs as they are right now, so a saved setting applies to the
/// next call.
pub type Inputs = Arc<dyn Fn() -> HostInputs + Send + Sync>;

/// An analyzer a plugin offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// What loading the plugins found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    /// One entry per plugin for the Plugins page, in the order 1.x listed
    /// them.
    pub plugins: Vec<Value>,
    /// Alert channels: `(id, name)`.
    pub channels: Vec<(String, String)>,
    pub providers: Vec<Provider>,
    /// How many hooks want to see every motion event.
    pub hooks: usize,
    /// One line per plugin that failed to load.
    pub errors: Vec<String>,
    /// Drop-in file stems that loaded.
    pub loaded: Vec<String>,
}

fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn texts(value: &Value, key: &str) -> Vec<String> {
    let items = value.get(key).and_then(Value::as_array);
    items.into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

fn items<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value.get(key).and_then(Value::as_array).into_iter().flatten()
}

impl Summary {
    fn parse(reply: &Value) -> Self {
        Self {
            plugins: items(reply, "plugins").cloned().collect(),
            channels: items(reply, "channels")
                .map(|channel| (text(channel, "id"), text(channel, "name")))
                .filter(|(id, _)| !id.is_empty())
                .collect(),
            providers: items(reply, "providers")
                .map(|provider| Provider {
                    id: text(provider, "id"),
                    name: text(provider, "name"),
                    description: text(provider, "description"),
                })
                .filter(|provider| !provider.id.is_empty())
                .collect(),
            hooks: items(reply, "hooks").count(),
            errors: texts(reply, "errors"),
            loaded: texts(reply, "loaded"),
        }
    }
}

/// A TOML value as the JSON a plugin's `plugin_settings()` hands out.
pub fn toml_to_json(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(text) => json!(text),
        toml::Value::Integer(number) => json!(number),
        toml::Value::Float(number) => json!(number),
        toml::Value::Boolean(flag) => json!(flag),
        toml::Value::Datetime(when) => json!(when.to_string()),
        toml::Value::Array(items) => Value::Array(items.iter().map(toml_to_json).collect()),
        toml::Value::Table(table) => table_to_json(table),
    }
}

pub fn table_to_json(table: &toml::Table) -> Value {
    Value::Object(table.iter().map(|(key, value)| (key.clone(), toml_to_json(value))).collect())
}

/// Run blocking work from wherever we are. On one of the server's async
/// threads that means telling the runtime first, so other tasks are moved
/// off this thread while it waits.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

pub struct PluginHost {
    service: Arc<Service>,
    inputs: Inputs,
    /// Which start of the service the plugins were last loaded into, and
    /// what loading found. Held while loading, so two callers never load at
    /// once.
    loaded: Mutex<(u64, Summary)>,
    motion: Mutex<Option<mpsc::SyncSender<MotionEventData>>>,
}

impl PluginHost {
    pub fn new(launcher: Launcher, inputs: Inputs) -> Arc<Self> {
        Arc::new(Self {
            service: Service::new("plugins", launcher, Arc::new(|_, _| {})),
            inputs,
            loaded: Mutex::new((0, Summary::default())),
            motion: Mutex::new(None),
        })
    }

    /// Load every plugin afresh, starting the service if need be.
    pub fn reload(&self) -> Result<Summary, AddonError> {
        let mut loaded = self.loaded.lock();
        self.load_into(&mut loaded)
    }

    fn load_into(&self, loaded: &mut (u64, Summary)) -> Result<Summary, AddonError> {
        let generation = self.service.start()?;
        let inputs = (self.inputs)();
        let reply = self.service.call(
            "plugins.load",
            json!({
                "settings": inputs.settings,
                "disabled": inputs.disabled,
                "native": inputs.native,
                "load_dropins": inputs.load_dropins,
                "dropin_dir": inputs.dropin_dir.to_string_lossy(),
            }),
            LOAD_TIMEOUT,
        )?;
        *loaded = (generation, Summary::parse(&reply));
        Ok(loaded.1.clone())
    }

    /// What the last load found. Empty before the first one.
    pub fn summary(&self) -> Summary {
        self.loaded.lock().1.clone()
    }

    pub fn running(&self) -> bool {
        self.service.running()
    }

    /// Ask the service something, loading the plugins into it first if this
    /// is a child that has not seen them (it was restarted since).
    fn call(
        &self,
        method: &str,
        mut params: Value,
        timeout: Duration,
    ) -> Result<Value, AddonError> {
        {
            let mut loaded = self.loaded.lock();
            if self.service.start()? != loaded.0 {
                self.load_into(&mut loaded)?;
            }
        }
        if let Some(params) = params.as_object_mut() {
            params.insert("settings".to_string(), (self.inputs)().settings);
        }
        self.service.call(method, params, timeout)
    }

    /// The alert channels the plugins contribute.
    pub fn channels(self: &Arc<Self>) -> Vec<Arc<dyn NotificationChannel>> {
        self.summary()
            .channels
            .into_iter()
            .map(|(id, name)| {
                Arc::new(PluginChannel { host: self.clone(), id, name })
                    as Arc<dyn NotificationChannel>
            })
            .collect()
    }

    /// Hand a motion event to the plugins' hooks. Returns at once: the hooks
    /// run on their own thread, in order, and never hold up detection.
    pub fn motion(self: &Arc<Self>, event: &MotionEventData) {
        if self.summary().hooks == 0 {
            return;
        }
        let mut queue = self.motion.lock();
        let sender = queue.get_or_insert_with(|| {
            let (sender, events) = mpsc::sync_channel::<MotionEventData>(MOTION_QUEUE);
            let host = Arc::downgrade(self);
            let spawned =
                std::thread::Builder::new().name("plugin-hooks".into()).spawn(move || {
                    for event in events {
                        let Some(host) = host.upgrade() else { break };
                        host.run_hooks(&event);
                    }
                });
            if let Err(err) = spawned {
                tracing::warn!("could not start the plugin hook thread: {err}");
            }
            sender
        });
        if sender.try_send(event.clone()).is_err() {
            tracing::warn!("plugin hooks are not keeping up; a motion event was not passed on");
        }
    }

    fn run_hooks(&self, event: &MotionEventData) {
        let image = event.image_path.as_ref().map(|path| path.to_string_lossy().into_owned());
        let params = json!({"event": {
            "camera_id": event.camera_id,
            "label": event.label,
            "confidence": event.confidence,
            "description": event.description,
            "event_id": event.event_id,
            "image_path": image,
        }});
        match self.call("hook.motion", params, SEND_TIMEOUT) {
            Ok(reply) => {
                for failure in texts(&reply, "failed") {
                    tracing::warn!("plugin event hook failed: {failure}");
                }
            }
            Err(err) => tracing::warn!("plugin event hooks could not be run: {err}"),
        }
    }

    /// Label a frame with a plugin's analyzer. Nothing on any failure, as
    /// with every other analyzer.
    pub fn analyze(&self, provider: &str, image: &RgbImage) -> Option<Analysis> {
        let encoded = match jpeg::encode(image, 90) {
            Ok(bytes) => base64::engine::general_purpose::STANDARD.encode(bytes),
            Err(err) => {
                tracing::debug!("could not encode a frame for the plugin analyzer: {err}");
                return None;
            }
        };
        let ai = (self.inputs)().ai;
        // The plugin applies its own timeout; allow for it and a little more.
        let allowed = ai.get("timeout").and_then(Value::as_f64).unwrap_or(30.0).clamp(1.0, 600.0);
        let timeout = Duration::from_secs_f64(allowed + 15.0);
        let params = json!({"id": provider, "ai": ai, "image": encoded});
        match self.call("provider.analyze", params, timeout) {
            Ok(Value::Null) => None,
            Ok(reply) => {
                let label = text(&reply, "label");
                if label.is_empty() {
                    return None;
                }
                let confidence = reply.get("confidence").and_then(Value::as_f64).unwrap_or(0.0);
                Some(Analysis {
                    label,
                    description: text(&reply, "description"),
                    confidence: if confidence.is_nan() { 0.0 } else { confidence.clamp(0.0, 1.0) },
                })
            }
            Err(err) => {
                tracing::warn!("the plugin analyzer {provider} failed: {err}");
                None
            }
        }
    }

    /// Stop the service. The next use starts it again.
    pub fn stop(&self) {
        self.service.stop();
    }
}

/// An alert channel that lives in a Python plugin.
struct PluginChannel {
    host: Arc<PluginHost>,
    id: String,
    name: String,
}

fn settings_json(config: &NotificationsConfig) -> Value {
    serde_json::to_value(config).unwrap_or(Value::Null)
}

impl NotificationChannel for PluginChannel {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn configured(&self, config: &NotificationsConfig) -> bool {
        let params = json!({"id": self.id, "notifications": settings_json(config)});
        let asked = blocking(|| self.host.call("channel.configured", params, ASK_TIMEOUT));
        match asked {
            Ok(answer) => answer.as_bool().unwrap_or(false),
            Err(err) => {
                tracing::debug!("could not ask plugin channel {}: {err}", self.id);
                false
            }
        }
    }

    fn send<'a>(
        &'a self,
        event: &'a NotificationEvent,
        config: &'a NotificationsConfig,
    ) -> SendFuture<'a> {
        let image = event.image_path.as_ref().map(|path| path.to_string_lossy().into_owned());
        let params = json!({
            "id": self.id,
            "notifications": settings_json(config),
            "event": {
                "kind": event.kind,
                "title": event.title,
                "body": event.body,
                "severity": event.severity,
                "image_path": image,
                "data": event.data,
            },
        });
        let host = self.host.clone();
        Box::pin(async move {
            let sent = tokio::task::spawn_blocking(move || {
                host.call("channel.send", params, SEND_TIMEOUT)
            })
            .await;
            match sent {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(err)) => Err(SendError::Other(err.to_string())),
                Err(err) => Err(SendError::Other(err.to_string())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::{launch, scratch};
    use std::path::Path;
    use std::time::Instant;

    /// A plugin as someone would have written it for 1.x: one of each thing
    /// a plugin can contribute, the old imports, and a stray `print`.
    const MINE: &str = r#"
import json
from tailcam import paths
from tailcam.plugins.sdk import PluginInfo, get_logger, hookimpl, plugin_settings

log = get_logger("plugin.mine")
print("a stray print at import time")


class FileChannel:
    id = "file"
    name = "File channel"

    def configured(self, config):
        return bool(plugin_settings("mine").get("path")) and config.enabled

    def send(self, event, config):
        record = {"title": event.title, "body": event.body, "severity": event.severity,
                  "kind": event.kind, "data": event.data, "cooldown": config.cooldown_seconds}
        with open(plugin_settings("mine")["path"], "a") as fh:
            fh.write(json.dumps(record) + "\n")


class Hook:
    id = "mine_hook"
    name = "Mine"

    def on_motion(self, event):
        (paths.data_dir() / "hook.txt").write_text(f"{event.camera_id}:{event.label}:{event.event_id}")


class Fixed:
    def __init__(self, config):
        self._config = config

    @property
    def enabled(self):
        return bool(self._config.enabled)

    def analyze(self, image):
        from tailcam.ai.analyzer import Analysis
        height, width = image.shape[:2]
        return Analysis(label="frame", description=f"{width}x{height} {self._config.model}", confidence=0.5)


class Provider:
    id = "fixed"
    name = "Fixed"
    description = "Reports the frame size."

    def build(self, config):
        return Fixed(config)


@hookimpl
def tailcam_notification_channels():
    return [FileChannel()]


@hookimpl
def tailcam_event_hooks():
    return [Hook()]


@hookimpl
def tailcam_analyzer_providers():
    return [Provider()]


@hookimpl
def tailcam_plugin_info():
    return [PluginInfo(id="mine", name="Mine", kind="other", description="test", version="0.1")]
"#;

    struct Rig {
        dir: PathBuf,
        host: Arc<PluginHost>,
        inputs: Arc<Mutex<HostInputs>>,
    }

    /// A host over a scratch plugins folder, or `None` on a machine with no
    /// Python at all.
    fn rig(tag: &str) -> Option<Rig> {
        let dir = scratch(tag);
        let mut launch = launch(&dir)?;
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        launch.env.push((
            "TAILCAM_ADDON_PATHS".to_string(),
            json!({"data_dir": data.to_string_lossy()}).to_string(),
        ));
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("mine.py"), MINE).unwrap();
        std::fs::write(plugins.join("broken.py"), "raise RuntimeError('broken on purpose')\n")
            .unwrap();
        // Stands for a published plugin the server runs itself.
        std::fs::write(plugins.join("ntfy_notifier.py"), "raise SystemExit('must not load')\n")
            .unwrap();
        std::fs::write(plugins.join("off.py"), "raise SystemExit('disabled')\n").unwrap();
        let inputs = Arc::new(Mutex::new(HostInputs {
            settings: json!({"mine": {"path": dir.join("out.jsonl").to_string_lossy()}}),
            disabled: vec!["off".to_string()],
            native: vec!["ntfy_notifier".to_string()],
            load_dropins: true,
            dropin_dir: plugins,
            ai: json!({"enabled": true, "model": "m1", "timeout": 5.0}),
        }));
        let read = inputs.clone();
        let host = PluginHost::new(
            Arc::new(move || Ok(launch.clone())),
            Arc::new(move || read.lock().clone()),
        );
        Some(Rig { dir, host, inputs })
    }

    fn wait_for(path: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Ok(text) = std::fs::read_to_string(path) {
                if !text.is_empty() {
                    return text;
                }
            }
            assert!(Instant::now() < deadline, "{} never appeared", path.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn plugins_are_loaded_and_described() {
        let Some(rig) = rig("describe") else { return };
        assert_eq!(rig.host.summary(), Summary::default());
        let summary = rig.host.reload().unwrap();
        assert_eq!(summary.loaded, ["mine"]);
        assert_eq!(summary.channels, [("file".to_string(), "File channel".to_string())]);
        assert_eq!(summary.providers.len(), 1);
        assert_eq!(summary.providers[0].description, "Reports the frame size.");
        assert_eq!(summary.hooks, 1);
        assert_eq!(
            summary.plugins,
            [json!({"id": "mine", "name": "Mine", "kind": "other", "description": "test",
                    "version": "0.1", "builtin": false})]
        );
        // The broken one is reported; the native and disabled ones were
        // never run (either would have ended the service).
        assert_eq!(summary.errors, ["broken.py: broken on purpose"]);
        assert!(rig.host.running());
        assert_eq!(rig.host.summary(), summary);
        rig.host.stop();
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    #[test]
    fn a_plugin_channel_sends_like_a_built_in_one() {
        let Some(rig) = rig("channel") else { return };
        rig.host.reload().unwrap();
        let channels = rig.host.channels();
        assert_eq!(channels.len(), 1);
        let channel = channels[0].clone();
        assert_eq!((channel.id(), channel.name()), ("file", "File channel"));

        let on = NotificationsConfig { enabled: true, ..NotificationsConfig::default() };
        let off = NotificationsConfig { enabled: false, ..NotificationsConfig::default() };
        assert!(channel.configured(&on));
        assert!(!channel.configured(&off), "the plugin reads the settings it is given");

        let mut data = serde_json::Map::new();
        data.insert("camera_id".to_string(), json!("cam0"));
        let event = NotificationEvent {
            kind: "motion".to_string(),
            title: "Person · cam0".to_string(),
            body: "person (90%)".to_string(),
            severity: "warning".to_string(),
            data,
            ..NotificationEvent::default()
        };
        let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        runtime.block_on(channel.send(&event, &on)).unwrap();
        let written = wait_for(&rig.dir.join("out.jsonl"));
        let record: Value = serde_json::from_str(written.trim()).unwrap();
        assert_eq!(
            record,
            json!({"title": "Person · cam0", "body": "person (90%)", "severity": "warning",
                   "kind": "motion", "data": {"camera_id": "cam0"},
                   "cooldown": on.cooldown_seconds})
        );

        // A setting saved after loading applies to the next call, and a
        // plugin that raises is a failed send with its reason.
        rig.inputs.lock().settings = json!({});
        assert!(!channel.configured(&on));
        let failed = runtime.block_on(channel.send(&event, &on)).unwrap_err();
        assert_eq!(failed.to_string(), "KeyError: 'path'");
        rig.host.stop();
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    #[test]
    fn hooks_see_motion_and_survive_a_restart_of_the_service() {
        let Some(rig) = rig("hooks") else { return };
        // Nothing is loaded yet, so there is nobody to tell.
        rig.host.motion(&MotionEventData { camera_id: "early".into(), ..Default::default() });
        rig.host.reload().unwrap();
        let event = MotionEventData {
            camera_id: "cam0".to_string(),
            label: Some("dog".to_string()),
            event_id: Some(7),
            ..Default::default()
        };
        rig.host.motion(&event);
        let hook_file = rig.dir.join("data").join("hook.txt");
        assert_eq!(wait_for(&hook_file), "cam0:dog:7");

        // Stop the service behind the host's back; the next event starts it
        // again and the plugins are loaded into the new child first.
        rig.host.stop();
        std::fs::remove_file(&hook_file).unwrap();
        rig.host.motion(&MotionEventData { camera_id: "cam1".into(), ..Default::default() });
        assert_eq!(wait_for(&hook_file), "cam1:None:None");
        rig.host.stop();
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    #[test]
    fn a_plugin_analyzer_labels_a_frame_when_its_libraries_are_there() {
        let Some(rig) = rig("analyze") else { return };
        rig.host.reload().unwrap();
        let image = RgbImage { width: 64, height: 48, data: vec![40; 64 * 48 * 3] };
        match rig.host.analyze("fixed", &image) {
            // This Python has numpy and an image library.
            Some(analysis) => {
                assert_eq!(analysis.label, "frame");
                assert_eq!(analysis.description, "64x48 m1");
                assert_eq!(analysis.confidence, 0.5);
                // The provider keeps the settings object it was built with;
                // it is refreshed, so the master switch stays live.
                rig.inputs.lock().ai = json!({"enabled": false, "model": "m1"});
                assert_eq!(rig.host.analyze("fixed", &image), None);
            }
            // A bare Python: the refusal is logged and there is no label.
            None => assert!(rig.host.running()),
        }
        assert_eq!(rig.host.analyze("no-such-provider", &image), None);
        rig.host.stop();
        let _ = std::fs::remove_dir_all(&rig.dir);
    }

    #[test]
    fn settings_tables_become_plain_json() {
        let table: toml::Table = toml::from_str(
            "name = \"x\"\ncount = 3\nratio = 0.5\non = true\nlist = [1, \"two\"]\n\
             when = 2024-05-01T10:00:00Z\n[nested]\nkey = \"v\"",
        )
        .unwrap();
        assert_eq!(
            table_to_json(&table),
            json!({"name": "x", "count": 3, "ratio": 0.5, "on": true, "list": [1, "two"],
                   "when": "2024-05-01T10:00:00Z", "nested": {"key": "v"}})
        );
    }
}
