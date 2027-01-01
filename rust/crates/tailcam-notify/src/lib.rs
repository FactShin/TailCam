//! Alerts and home automation: the notification service with its built-in
//! channels (Discord, Telegram, generic webhook) and the Home Assistant MQTT
//! publisher.
//!
//! Ported from `src/tailcam/notify/service.py`,
//! `src/tailcam/plugins/builtin/channels.py` (with the channel contract from
//! `plugins/hookspecs.py`), `src/tailcam/integrations/base.py` and
//! `src/tailcam/integrations/homeassistant.py`.
//!
//! Nothing here keeps a copy of the configuration. The settings API changes
//! it while the node runs, so both services are given a getter and read the
//! settings again each time they act.

pub mod channels;
pub mod homeassistant;
pub mod integrations;
pub mod plugins;
pub mod push;
mod pytext;
pub mod service;

pub use channels::{
    builtin_channels, plugin_info, DiscordChannel, NotificationChannel, PluginInfo, SendFuture,
    TelegramChannel, WebhookChannel,
};
pub use homeassistant::{
    availability_topic, camera_entries, camera_yaml, client_id, device_info, discovery_messages,
    CameraLister, HaCameraEntry, HomeAssistantConfigGetter, MqttPublisher,
};
pub use integrations::{
    local_ip, mjpeg_url, public_base_url, selected_cameras, slugify, snapshot_url, CameraRef,
    CameraSummary,
};
pub use plugins::{EventLogger, NtfyChannel, PluginSettings, SlackChannel};
pub use push::{PushChannel, PushSettings};
pub use service::{
    send_discord, send_telegram, send_webhook, JsonMap, MotionEventData, NotificationEvent,
    NotificationService, NotificationsConfigGetter, SendError, TestOutcome,
};
