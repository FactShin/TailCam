//! Application configuration backed by a human-editable TOML file.
//!
//! Ported from `src/tailcam/config.py`. App-level settings live here; dynamic,
//! queryable data (camera registry, media index, events) lives in SQLite.
//!
//! The file is a compatibility surface: a node upgraded from Python 1.x must
//! read its existing `config.toml`, and a file this build writes must still be
//! readable by Python. Section names, key names, defaults and the
//! `config_version` migrations are therefore identical.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

use crate::hostinfo;
use crate::node::{self, NodeConfigError, ROLE_NAMES};

/// Bumped when older files need a one-time value migration on load.
/// Version 2: `motion.auto_record` flipped to default-on.
/// Version 3: low-power hosts (Raspberry Pi, under 2 GB) get lighter defaults.
/// Version 4 (1.11): `homekit.enabled` flipped to default-on.
///
/// This build is held to the release on `main`, which writes 3. Version 4 is
/// written and tested below ([`homekit_on_by_default`]) and takes effect the
/// moment this says 4: nothing else needs to change.
pub const CONFIG_VERSION: i64 = 3;

/// What version 4 means for the `[homekit]` section of a file, as it was
/// read from disk by a build that has HomeKit on unless told otherwise.
///
/// HomeKit became part of TailCam and on by default. Older versions wrote
/// `enabled = false` and an empty pin for everyone who never touched it. A
/// saved pin means it was on once and then turned off, and a hand-written
/// file has no pin line at all; both are choices, so they stay off.
pub fn homekit_on_by_default(raw: &toml::Table, version: i64, enabled: bool) -> bool {
    let Some(saved) = raw.get("homekit").and_then(toml::Value::as_table) else {
        return true; // no section at all: the default, which is on
    };
    if !saved.contains_key("enabled") {
        return true; // nothing was said either way
    }
    let never_touched = saved.get("pin").and_then(toml::Value::as_str) == Some("");
    enabled || (version < 4 && never_touched)
}

/// Serializes saves so concurrent settings requests cannot interleave writes.
static SAVE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Error)]
pub enum ConfigError {
    /// The file exists but cannot be used. It is left untouched, and the node
    /// must not start: falling back to defaults would silently turn a hub
    /// into a node that captures, stores and analyzes.
    #[error(
        "Invalid configuration at {path}: {reason}. The file was preserved; fix it with \
         `tailcam config --edit` before restarting. No default workloads were enabled."
    )]
    Invalid { path: PathBuf, reason: String },
    #[error("could not write configuration at {path}: {source}")]
    Write { path: PathBuf, source: std::io::Error },
}

/// TOML integers are accepted where a float is expected (`max_gb = 10`).
fn lenient_f64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Number {
        Float(f64),
        Int(i64),
    }
    Ok(match Number::deserialize(deserializer)? {
        Number::Float(value) => value,
        Number::Int(value) => value as f64,
    })
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeConfig {
    pub name: String,
    pub roles: Vec<String>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self { name: String::new(), roles: strings(&ROLE_NAMES) }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub host: String,
    pub port: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { host: "127.0.0.1".to_string(), port: 8088 }
    }
}

/// Node-wide stream defaults: what a camera uses until it has its own values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamConfig {
    pub default_fps: i64,
    pub jpeg_quality: i64,
    pub max_width: i64,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self { default_fps: 15, jpeg_quality: 80, max_width: 1280 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MotionConfig {
    pub enabled: bool,
    /// 1..100, higher is more sensitive.
    pub sensitivity: i64,
    pub min_area: i64,
    pub sample_fps: i64,
    #[serde(deserialize_with = "lenient_f64")]
    pub cooldown_seconds: f64,
    /// Save a clip for every motion event. On by default: a motion log where
    /// every row says "no clip" surprises people far more than a few MB of
    /// video (retention is the knob for disk pressure).
    pub auto_record: bool,
    #[serde(deserialize_with = "lenient_f64")]
    pub record_tail_seconds: f64,
}

impl Default for MotionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            sensitivity: 50,
            min_area: 800,
            sample_fps: 5,
            cooldown_seconds: 5.0,
            auto_record: true,
            record_tail_seconds: 5.0,
        }
    }
}

/// Auto-cleanup is opt-in: nothing is deleted unless the user turns it on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RetentionConfig {
    pub enabled: bool,
    #[serde(deserialize_with = "lenient_f64")]
    pub max_gb: f64,
    pub max_age_days: i64,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self { enabled: false, max_gb: 10.0, max_age_days: 30 }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Where recordings, snapshots and thumbnails go. Blank means
    /// `<data-dir>/media`.
    pub media_dir: String,
    /// Record this node's cameras on another node (peer key, hostname or base
    /// URL). Blank means save here.
    pub node: String,
    /// Explicit opt-in preserves legacy content routes until a unified policy
    /// is applied.
    pub unified_enabled: bool,
    pub policy: toml::Table,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TailscaleConfig {
    pub auto_serve: bool,
    /// Tailnet-facing HTTPS port. 8443 keeps TailCam off the root URL so it
    /// does not take over another app served there.
    pub serve_port: u16,
}

impl Default for TailscaleConfig {
    fn default() -> Self {
        Self { auto_serve: true, serve_port: 8443 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeersConfig {
    pub auto_discover: bool,
    #[serde(rename = "static")]
    pub static_peers: Vec<String>,
}

impl Default for PeersConfig {
    fn default() -> Self {
        Self { auto_discover: true, static_peers: Vec::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CamerasConfig {
    /// Camera ids the user removed; discovery skips these so phantom devices
    /// (Raspberry Pi codec and ISP nodes, for example) stay hidden.
    pub hidden: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DetectionConfig {
    pub enabled: bool,
    /// auto | ultralytics | opencv
    pub engine: String,
    pub model: String,
    #[serde(deserialize_with = "lenient_f64")]
    pub confidence: f64,
    /// Only report these labels; empty means every class.
    pub classes: Vec<String>,
    pub overlay_default: bool,
    /// Run detection on another node; blank means this one.
    pub node: String,
}

impl Default for DetectionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            engine: "auto".to_string(),
            model: String::new(),
            confidence: 0.45,
            classes: Vec::new(),
            overlay_default: true,
            node: String::new(),
        }
    }
}

pub const DEFAULT_AI_PROMPT: &str = "You are a security camera analyst. Look at this single frame \
and respond ONLY with JSON: {\"label\": one of [person, animal, vehicle, package, plant, nothing], \
\"confidence\": a number 0-1, \"description\": a short phrase}. No other text.";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    pub enabled: bool,
    pub provider: String,
    pub base_url: String,
    pub model: String,
    #[serde(deserialize_with = "lenient_f64")]
    pub timeout: f64,
    pub prompt: String,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "ollama".to_string(),
            base_url: "http://localhost:11434".to_string(),
            model: "moondream".to_string(),
            timeout: 20.0,
            prompt: DEFAULT_AI_PROMPT.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TimelapseConfig {
    #[serde(deserialize_with = "lenient_f64")]
    pub default_interval_seconds: f64,
    pub default_output_fps: i64,
    pub jpeg_quality: i64,
    /// Safety cap so a forgotten capture cannot fill the disk (0 = unlimited).
    pub max_frames: i64,
    pub auto_smooth: bool,
    pub smooth_target_fps: i64,
    pub smooth_interpolate: bool,
    pub smooth_deflicker: bool,
    /// standard | high | maximum
    pub smooth_quality: String,
    /// ffmpeg | rife
    pub smooth_engine: String,
    pub rife_path: String,
    pub rife_model: String,
    pub analysis_enabled: bool,
    #[serde(deserialize_with = "lenient_f64")]
    pub analysis_cadence_seconds: f64,
}

impl Default for TimelapseConfig {
    fn default() -> Self {
        Self {
            default_interval_seconds: 2.0,
            default_output_fps: 30,
            jpeg_quality: 90,
            max_frames: 0,
            auto_smooth: false,
            smooth_target_fps: 60,
            smooth_interpolate: true,
            smooth_deflicker: true,
            smooth_quality: "high".to_string(),
            smooth_engine: "ffmpeg".to_string(),
            rife_path: String::new(),
            rife_model: "rife-v4.6".to_string(),
            analysis_enabled: false,
            analysis_cadence_seconds: 60.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrainingConfig {
    pub engine: String,
    pub collect_enabled: bool,
    #[serde(deserialize_with = "lenient_f64")]
    pub collect_interval_seconds: f64,
    pub auto_label: bool,
    pub active_dataset_id: i64,
    pub classes: Vec<String>,
    pub base_model: String,
    pub epochs: i64,
    pub image_size: i64,
    pub active_model_id: i64,
    pub detect_base_model: String,
    pub detect_image_size: i64,
    #[serde(deserialize_with = "lenient_f64")]
    pub detect_conf: f64,
}

impl Default for TrainingConfig {
    fn default() -> Self {
        Self {
            engine: "ultralytics".to_string(),
            collect_enabled: false,
            collect_interval_seconds: 30.0,
            auto_label: true,
            active_dataset_id: 0,
            classes: strings(&["person", "animal", "vehicle", "package", "nothing"]),
            base_model: "yolo11n-cls.pt".to_string(),
            epochs: 30,
            image_size: 224,
            active_model_id: 0,
            detect_base_model: "yolo11n.pt".to_string(),
            detect_image_size: 640,
            detect_conf: 0.35,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActiveLearningConfig {
    pub label_studio_url: String,
    pub label_studio_token: String,
    pub project_id: i64,
    pub project_name: String,
    pub labeling_model: String,
    pub finetune_model: String,
    pub source: String,
    #[serde(deserialize_with = "lenient_f64")]
    pub interval_seconds: f64,
    #[serde(deserialize_with = "lenient_f64")]
    pub confidence_threshold: f64,
    pub review_empty_frames: bool,
    pub dataset_id: i64,
    pub max_review_per_session: i64,
}

impl Default for ActiveLearningConfig {
    fn default() -> Self {
        Self {
            label_studio_url: "http://localhost:8080".to_string(),
            label_studio_token: String::new(),
            project_id: 0,
            project_name: "TailCam Active Learning".to_string(),
            labeling_model: "builtin".to_string(),
            finetune_model: "yolo".to_string(),
            source: "cameras".to_string(),
            interval_seconds: 10.0,
            confidence_threshold: 0.60,
            review_empty_frames: false,
            dataset_id: 0,
            max_review_per_session: 200,
        }
    }
}

pub const DEFAULT_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/FactShin/TailCam/main/marketplace/index.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginsConfig {
    pub disabled: Vec<String>,
    pub load_dropins: bool,
    pub registry_url: String,
    /// Per-plugin settings, for example `[plugins.settings.slack]`.
    pub settings: toml::Table,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            disabled: Vec::new(),
            load_dropins: true,
            registry_url: DEFAULT_REGISTRY_URL.to_string(),
            settings: toml::Table::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationsConfig {
    pub enabled: bool,
    pub discord_webhook: String,
    pub telegram_token: String,
    pub telegram_chat_id: String,
    pub webhook_url: String,
    pub notify_motion: bool,
    pub notify_camera_offline: bool,
    pub notify_training: bool,
    #[serde(deserialize_with = "lenient_f64")]
    pub min_confidence: f64,
    pub labels: Vec<String>,
    #[serde(deserialize_with = "lenient_f64")]
    pub cooldown_seconds: f64,
}

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            discord_webhook: String::new(),
            telegram_token: String::new(),
            telegram_chat_id: String::new(),
            webhook_url: String::new(),
            notify_motion: true,
            notify_camera_offline: true,
            notify_training: true,
            min_confidence: 0.0,
            labels: Vec::new(),
            cooldown_seconds: 60.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpConfig {
    pub enabled: bool,
    pub http_enabled: bool,
    pub instructions_profile: String,
    pub max_events: i64,
    pub max_media: i64,
    pub allow_image_content: bool,
    pub require_confirm_for_writes: bool,
    pub require_confirm_for_fleet_writes: bool,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            http_enabled: false,
            instructions_profile: "personal".to_string(),
            max_events: 100,
            max_media: 100,
            allow_image_content: true,
            require_confirm_for_writes: true,
            require_confirm_for_fleet_writes: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HomeKitConfig {
    pub enabled: bool,
    pub bridge_name: String,
    pub pin: String,
    pub port: u16,
    pub cameras: Vec<String>,
    pub ffmpeg: String,
}

impl HomeKitConfig {
    /// `TAILCAM_HOMEKIT=0`: never start a bridge on this computer, whatever
    /// the settings say.
    pub fn kept_off_here() -> bool {
        std::env::var("TAILCAM_HOMEKIT").is_ok_and(|value| {
            matches!(value.trim().to_lowercase().as_str(), "0" | "false" | "no" | "off")
        })
    }
}

impl Default for HomeKitConfig {
    fn default() -> Self {
        Self {
            // On from settings version 4 (1.11).
            enabled: CONFIG_VERSION >= 4,
            bridge_name: "TailCam".to_string(),
            pin: String::new(),
            port: 51826,
            cameras: Vec::new(),
            ffmpeg: "ffmpeg".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HomeAssistantConfig {
    /// Look for Home Assistant on the network without being asked
    /// (new in 1.11; `TAILCAM_HOMEASSISTANT=0` also switches it off).
    /// Written to the file only once it is changed, until the release
    /// this build is held to writes it too.
    #[serde(skip_serializing_if = "HomeAssistantConfig::is_true")]
    pub discover: bool,
    /// Local network port of the camera feed (new in 1.11). It only
    /// listens while Home Assistant fetches pictures through it, and
    /// every request needs a password.
    #[serde(skip_serializing_if = "HomeAssistantConfig::is_usual_feed_port")]
    pub feed_port: u16,
    /// The rest is the optional MQTT way.
    pub enabled: bool,
    pub mqtt_host: String,
    pub mqtt_port: u16,
    pub mqtt_username: String,
    /// Stored in clear text in config.toml (written mode 0600).
    pub mqtt_password: String,
    pub mqtt_tls: bool,
    pub discovery_prefix: String,
    pub node_id: String,
    pub publish_motion: bool,
    pub publish_status: bool,
    #[serde(deserialize_with = "lenient_f64")]
    pub motion_reset_seconds: f64,
}

impl HomeAssistantConfig {
    pub const FEED_PORT: u16 = 8089;

    fn is_true(value: &bool) -> bool {
        *value
    }

    fn is_usual_feed_port(port: &u16) -> bool {
        *port == Self::FEED_PORT
    }
}

impl Default for HomeAssistantConfig {
    fn default() -> Self {
        Self {
            discover: true,
            feed_port: Self::FEED_PORT,
            enabled: false,
            mqtt_host: String::new(),
            mqtt_port: 1883,
            mqtt_username: String::new(),
            mqtt_password: String::new(),
            mqtt_tls: false,
            discovery_prefix: "homeassistant".to_string(),
            node_id: "tailcam".to_string(),
            publish_motion: true,
            publish_status: true,
            motion_reset_seconds: 20.0,
        }
    }
}

/// Where the built-in phone push goes: an ntfy topic.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PushConfig {
    /// The ntfy server; empty means the public one.
    pub server: String,
    /// The topic the phone is subscribed to. Empty switches push off.
    pub topic: String,
    /// An access token, for a server or topic that needs one.
    pub token: String,
    /// The dashboard's address as the phone reaches it, for the link in each
    /// alert. Empty leaves the link out.
    pub link_base: String,
}

/// Smart alerts: new in 2.0, off unless switched on. A node with this off
/// treats motion exactly as 1.x did.
///
/// The section is written to the settings file only once something in it
/// has been changed, so an untouched file stays the one 1.x wrote.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchConfig {
    /// Look at several frames with the local model before saying what a
    /// motion event is, instead of labelling its first frame.
    pub enabled: bool,
    /// What counts as worth an alert. Empty means anything the model names.
    pub classes: Vec<String>,
    /// How many frames must show it.
    pub frames_required: i64,
    /// How long to keep looking before giving up.
    #[serde(deserialize_with = "lenient_f64")]
    pub window_seconds: f64,
    #[serde(deserialize_with = "lenient_f64")]
    pub min_confidence: f64,
    /// Send alerts only for motion the model confirmed.
    pub only_confirmed: bool,
    /// Match faces against the people enrolled on this node.
    pub recognize: bool,
    /// How alike two faces must be to be called the same person (cosine).
    #[serde(deserialize_with = "lenient_f64")]
    pub match_threshold: f64,
    /// How long faces nobody has named are kept.
    pub keep_unknown_days: i64,
    /// Ask the vision model for a sentence about what is happening.
    pub describe: bool,
    /// Send that sentence as a second message when it arrives.
    pub follow_up: bool,
    pub push: PushConfig,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            classes: vec!["person".to_string()],
            frames_required: 2,
            window_seconds: 2.0,
            min_confidence: 0.5,
            only_confirmed: true,
            recognize: false,
            match_threshold: 0.363,
            keep_unknown_days: 7,
            describe: false,
            follow_up: true,
            push: PushConfig::default(),
        }
    }
}

impl WatchConfig {
    fn untouched(&self) -> bool {
        *self == Self::default()
    }
}

/// The whole file. Field order is the order sections are written in.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct AppConfig {
    #[serde(skip)]
    path: PathBuf,
    // Top-level scalars must precede tables in TOML; keep this first.
    config_version: i64,
    pub node: NodeConfig,
    pub server: ServerConfig,
    pub stream: StreamConfig,
    pub motion: MotionConfig,
    pub retention: RetentionConfig,
    pub storage: StorageConfig,
    pub tailscale: TailscaleConfig,
    pub peers: PeersConfig,
    pub cameras: CamerasConfig,
    pub detection: DetectionConfig,
    pub ai: AiConfig,
    pub timelapse: TimelapseConfig,
    pub training: TrainingConfig,
    pub active_learning: ActiveLearningConfig,
    pub plugins: PluginsConfig,
    pub notifications: NotificationsConfig,
    pub homekit: HomeKitConfig,
    pub homeassistant: HomeAssistantConfig,
    pub mcp: McpConfig,
    #[serde(skip_serializing_if = "WatchConfig::untouched")]
    pub watch: WatchConfig,
}

/// Build one section, ignoring unknown keys.
///
/// A config written by a newer TailCam (or hand-edited with a typo) must not
/// reset the entire file to defaults: unknown keys are dropped and known ones
/// kept. A section that is not a table at all falls back to its defaults.
fn section<T>(raw: &toml::Table, key: &str) -> Result<T, String>
where
    T: Default + for<'de> Deserialize<'de>,
{
    match raw.get(key) {
        Some(toml::Value::Table(table)) => toml::Value::Table(table.clone())
            .try_into()
            .map_err(|err: toml::de::Error| format!("[{key}] {}", err.message())),
        _ => Ok(T::default()),
    }
}

impl AppConfig {
    /// Defaults for a brand-new node on this host.
    pub fn defaults(path: impl Into<PathBuf>) -> Self {
        let mut config =
            Self { path: path.into(), config_version: CONFIG_VERSION, ..Default::default() };
        if hostinfo::is_low_power() {
            config.apply_low_power_profile(false);
        }
        config
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lighter defaults for a Raspberry Pi or a host under 2 GB: smaller,
    /// slower streams, gentler motion sampling, and no object-detection model
    /// loaded until asked. With `only_defaults`, a value the user already
    /// changed is left alone. Returns what changed.
    pub fn apply_low_power_profile(&mut self, only_defaults: bool) -> Vec<String> {
        let mut changed = Vec::new();
        let mut set_int = |name: &str, field: &mut i64, old: i64, new: i64| {
            if (!only_defaults || *field == old) && *field != new {
                *field = new;
                changed.push(name.to_string());
            }
        };
        set_int("StreamConfig.default_fps", &mut self.stream.default_fps, 15, 10);
        set_int("StreamConfig.jpeg_quality", &mut self.stream.jpeg_quality, 80, 70);
        set_int("StreamConfig.max_width", &mut self.stream.max_width, 1280, 960);
        set_int("MotionConfig.sample_fps", &mut self.motion.sample_fps, 5, 3);
        if (!only_defaults || self.detection.enabled) && self.detection.enabled {
            self.detection.enabled = false;
            changed.push("DetectionConfig.enabled".to_string());
        }
        changed
    }

    /// Load the file, or defaults when it does not exist yet.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::defaults(path));
        }
        let invalid = |reason: String| ConfigError::Invalid { path: path.to_path_buf(), reason };
        let text = fs::read_to_string(path).map_err(|err| invalid(err.to_string()))?;
        let raw: toml::Table =
            text.parse().map_err(|err: toml::de::Error| invalid(err.to_string()))?;
        Self::from_table(&raw, path).map_err(invalid)
    }

    fn from_table(raw: &toml::Table, path: &Path) -> Result<Self, String> {
        // [node] is the one strict section: a typo there could change which
        // workloads run.
        let node = match raw.get("node") {
            None => NodeConfig::default(),
            Some(toml::Value::Table(table)) => {
                if table.keys().any(|key| key != "name" && key != "roles") {
                    return Err("[node] accepts only name and roles".to_string());
                }
                let name = match table.get("name") {
                    None => String::new(),
                    Some(toml::Value::String(name)) => {
                        node::validate_node_name(name).map_err(|NodeConfigError(msg)| msg)?
                    }
                    Some(_) => {
                        return Err("node.name must be a string of at most 64 characters".into())
                    }
                };
                let roles = match table.get("roles") {
                    None => strings(&ROLE_NAMES),
                    Some(toml::Value::Array(items)) => {
                        let names: Option<Vec<&str>> = items.iter().map(|v| v.as_str()).collect();
                        let names = names.ok_or_else(|| {
                            "node.roles must be a list containing capture, storage, analysis, or \
                             training; use [] for a hub"
                                .to_string()
                        })?;
                        node::validate_roles(&names).map_err(|NodeConfigError(msg)| msg)?
                    }
                    Some(_) => {
                        return Err("node.roles must be a list containing capture, storage, \
                                    analysis, or training; use [] for a hub"
                            .into())
                    }
                };
                NodeConfig { name, roles }
            }
            Some(_) => return Err("[node] accepts only name and roles".to_string()),
        };

        let mut config = Self {
            path: path.to_path_buf(),
            config_version: CONFIG_VERSION,
            node,
            server: section(raw, "server")?,
            stream: section(raw, "stream")?,
            motion: section(raw, "motion")?,
            retention: section(raw, "retention")?,
            storage: section(raw, "storage")?,
            tailscale: section(raw, "tailscale")?,
            peers: section(raw, "peers")?,
            cameras: section(raw, "cameras")?,
            detection: section(raw, "detection")?,
            ai: section(raw, "ai")?,
            timelapse: section(raw, "timelapse")?,
            training: section(raw, "training")?,
            active_learning: section(raw, "active_learning")?,
            plugins: section(raw, "plugins")?,
            notifications: section(raw, "notifications")?,
            homekit: section(raw, "homekit")?,
            homeassistant: section(raw, "homeassistant")?,
            mcp: section(raw, "mcp")?,
            watch: section(raw, "watch")?,
        };

        // One-time value migrations for files written by older versions. A
        // file saved by this version records CONFIG_VERSION, so a value the
        // user sets afterwards is never touched again.
        let version = match raw.get("config_version") {
            Some(toml::Value::Integer(version)) if *version != 0 => *version,
            _ => 1,
        };
        if version < 2 {
            // Older files all carry auto_record = false because that was the
            // default then, not a choice: every motion event showed "no clip".
            config.motion.auto_record = true;
        }
        if version < 3 && hostinfo::is_low_power() {
            let changed = config.apply_low_power_profile(true);
            if !changed.is_empty() {
                tracing::info!("Low-power host: applied lighter defaults ({})", changed.join(", "));
            }
        }
        if CONFIG_VERSION >= 4 {
            config.homekit.enabled = homekit_on_by_default(raw, version, config.homekit.enabled);
        }
        Ok(config)
    }

    pub fn to_toml(&self) -> String {
        // Serializing plain data structures to TOML cannot fail here: every
        // table-valued field is declared after the scalar fields of its section.
        toml::to_string(self).unwrap_or_default()
    }

    /// Write atomically and privately.
    ///
    /// Several settings endpoints can save concurrently; truncating in place
    /// would let two writers leave a torn file that fails to parse on the
    /// next start. Write a temp file in the same directory, flush it to disk,
    /// then rename over the target, under a process-wide lock. The file holds
    /// integration secrets in clear text, so it is created mode 0600.
    pub fn save(&self) -> Result<(), ConfigError> {
        let path = &self.path;
        let fail = |source: std::io::Error| ConfigError::Write { path: path.clone(), source };
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(fail)?;
        let payload = self.to_toml();
        let _guard = SAVE_LOCK.lock();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("config.toml");
        let temp = parent.join(format!(".{name}.{:016x}.tmp", rand::random::<u64>()));
        let result = (|| {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp)?;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, path)
        })();
        if result.is_err() {
            // Never leave a stray temp file behind on failure.
            let _ = fs::remove_file(&temp);
        }
        result.map_err(fail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden() -> toml::Table {
        include_str!("../../../../contract/golden/config.default.toml").parse().unwrap()
    }

    fn standard_defaults() -> AppConfig {
        // The golden file is the standard (not low-power) profile.
        AppConfig { config_version: CONFIG_VERSION, ..Default::default() }
    }

    #[test]
    fn defaults_serialize_to_the_golden_config() {
        let written: toml::Table = standard_defaults().to_toml().parse().unwrap();
        assert_eq!(written, golden());
    }

    #[test]
    fn golden_config_loads_back_to_the_defaults() {
        let loaded = AppConfig::from_table(&golden(), Path::new("")).unwrap();
        assert_eq!(loaded, standard_defaults());
    }

    #[test]
    fn smart_alert_settings_are_written_only_once_changed() {
        // Untouched: the file is the one 1.x writes, with no new section.
        let mut config = standard_defaults();
        assert!(!config.to_toml().contains("[watch"));
        assert_eq!(config.watch.classes, ["person"]);
        assert!(!config.watch.enabled && config.watch.only_confirmed);

        config.watch.enabled = true;
        config.watch.push.topic = "house-alerts".to_string();
        let written: toml::Table = config.to_toml().parse().unwrap();
        assert_eq!(written["watch"]["enabled"], toml::Value::Boolean(true));
        let loaded = AppConfig::from_table(&written, Path::new("")).unwrap();
        assert_eq!(loaded.watch, config.watch);
        assert_eq!(loaded.watch.push.topic, "house-alerts");
        // Everything 1.x wrote is still there, unchanged.
        let mut without = written.clone();
        without.remove("watch");
        assert_eq!(without, golden());
    }

    #[test]
    fn unknown_keys_and_sections_are_dropped() {
        let raw: toml::Table = r#"
            config_version = 3
            [stream]
            default_fps = 11
            mystery = 1
            [from_the_future]
            flag = true
        "#
        .parse()
        .unwrap();
        let config = AppConfig::from_table(&raw, Path::new("")).unwrap();
        assert_eq!(config.stream.default_fps, 11);
        assert_eq!(config.stream.jpeg_quality, 80);
        assert!(!config.to_toml().contains("mystery"));
        assert!(!config.to_toml().contains("from_the_future"));
    }

    #[test]
    fn node_section_is_strict() {
        for text in [
            "[node]\nroles = [\"capture\", \"everything\"]",
            "[node]\nroles = []\npurpose = \"hub\"",
            "[node]\nroles = [\"capture\", \"capture\"]",
            "[node]\nroles = \"capture\"",
            "node = 5",
        ] {
            let raw: toml::Table = text.parse().unwrap();
            assert!(AppConfig::from_table(&raw, Path::new("")).is_err(), "{text}");
        }
        let raw: toml::Table = "[node]\nname = \" Hub \"\nroles = []".parse().unwrap();
        let config = AppConfig::from_table(&raw, Path::new("")).unwrap();
        assert_eq!(config.node.name, "Hub");
        assert!(config.node.roles.is_empty());
    }

    #[test]
    fn files_older_than_version_two_turn_motion_clips_on() {
        let raw: toml::Table = "[motion]\nauto_record = false".parse().unwrap();
        assert!(AppConfig::from_table(&raw, Path::new("")).unwrap().motion.auto_record);
        let raw: toml::Table = "config_version = 3\n[motion]\nauto_record = false".parse().unwrap();
        assert!(!AppConfig::from_table(&raw, Path::new("")).unwrap().motion.auto_record);
    }

    #[test]
    fn updating_to_version_4_turns_homekit_on_once() {
        // The cases 1.11 tests, with what the file says `enabled` is.
        for (saved, was, expected) in [
            ("", false, true),                                       // no [homekit] at all
            ("[homekit]\nenabled = false\npin = \"\"", false, true), // 1.10, never touched
            ("[homekit]\nenabled = false\npin = \"123-45-670\"", false, false), // off after use
            ("[homekit]\nenabled = true\npin = \"123-45-670\"", true, true),
            ("[homekit]\nenabled = false", false, false), // written by hand
            ("[homekit]\nport = 51900", false, true),     // a section that does not say
        ] {
            let raw: toml::Table = format!("config_version = 3\n{saved}").parse().unwrap();
            assert_eq!(homekit_on_by_default(&raw, 3, was), expected, "{saved:?}");
        }
        // Once: a file this version wrote is taken at its word.
        let raw: toml::Table =
            "config_version = 4\n[homekit]\nenabled = false\npin = \"\"".parse().unwrap();
        assert!(!homekit_on_by_default(&raw, 4, false));
        // Until this build writes version 4, nothing is switched on by itself.
        let raw: toml::Table =
            "config_version = 3\n[homekit]\nenabled = false\npin = \"\"".parse().unwrap();
        let loaded = AppConfig::from_table(&raw, Path::new("")).unwrap();
        assert_eq!(loaded.homekit.enabled, CONFIG_VERSION >= 4);
        assert_eq!(HomeKitConfig::default().enabled, CONFIG_VERSION >= 4);
    }

    #[test]
    fn integers_are_accepted_for_float_settings() {
        let raw: toml::Table = "config_version = 3\n[retention]\nmax_gb = 4".parse().unwrap();
        assert_eq!(AppConfig::from_table(&raw, Path::new("")).unwrap().retention.max_gb, 4.0);
    }

    #[test]
    fn low_power_profile_respects_values_the_user_changed() {
        let mut config = standard_defaults();
        config.stream.default_fps = 20;
        let changed = config.apply_low_power_profile(true);
        assert_eq!(config.stream.default_fps, 20);
        assert_eq!(config.stream.jpeg_quality, 70);
        assert_eq!(config.stream.max_width, 960);
        assert_eq!(config.motion.sample_fps, 3);
        assert!(!config.detection.enabled);
        assert!(!changed.contains(&"StreamConfig.default_fps".to_string()));
    }

    #[test]
    fn save_is_private_and_leaves_no_temp_files() {
        let dir = std::env::temp_dir().join(format!("tailcam-config-{:x}", rand::random::<u64>()));
        let path = dir.join("config.toml");
        let mut config = standard_defaults();
        config.path = path.clone();
        config.save().unwrap();
        config.stream.jpeg_quality = 60;
        config.save().unwrap();
        assert_eq!(AppConfig::load(&path).unwrap().stream.jpeg_quality, 60);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_broken_file_is_an_error_and_is_not_rewritten() {
        let dir = std::env::temp_dir().join(format!("tailcam-config-{:x}", rand::random::<u64>()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        fs::write(&path, "config_version = 3\n[node\nroles = [\n").unwrap();
        let error = AppConfig::load(&path).unwrap_err().to_string();
        assert!(error.contains("Invalid configuration"), "{error}");
        assert!(error.contains("No default workloads were enabled"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "config_version = 3\n[node\nroles = [\n");
        fs::remove_dir_all(&dir).unwrap();
    }
}
