//! Built-in notification channels: Discord, Telegram, generic webhook.
//!
//! Each wraps the corresponding sender in [`crate::service`]. Any other
//! channel implements the same small interface ([`NotificationChannel`]:
//! `id` / `name` / `configured` / `send`) and is handed to
//! [`crate::NotificationService::set_channels`].
//!
//! Ported from `src/tailcam/plugins/builtin/channels.py` and the channel
//! contract in `src/tailcam/plugins/hookspecs.py`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tailcam_core::config::NotificationsConfig;

use crate::pytext::strip;
use crate::service::{
    send_discord, send_telegram_via, send_webhook, NotificationEvent, SendError, TELEGRAM_API,
};

/// What a channel's `send` returns: the send in progress.
pub type SendFuture<'a> = Pin<Box<dyn Future<Output = Result<(), SendError>> + Send + 'a>>;

/// An alert destination.
pub trait NotificationChannel: Send + Sync {
    fn id(&self) -> &str;

    fn name(&self) -> &str;

    fn configured(&self, config: &NotificationsConfig) -> bool;

    /// Deliver one event. An error (or a panic) marks this channel's send as
    /// failed and never reaches the code that raised the alert.
    fn send<'a>(
        &'a self,
        event: &'a NotificationEvent,
        config: &'a NotificationsConfig,
    ) -> SendFuture<'a>;
}

/// What the Plugins page and CLI show for a plugin.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PluginInfo {
    pub id: String,
    pub name: String,
    /// "ai" | "notification" | "other"
    pub kind: String,
    pub description: String,
    pub version: String,
    pub builtin: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DiscordChannel;

impl NotificationChannel for DiscordChannel {
    fn id(&self) -> &str {
        "discord"
    }

    fn name(&self) -> &str {
        "Discord"
    }

    fn configured(&self, config: &NotificationsConfig) -> bool {
        !strip(&config.discord_webhook).is_empty()
    }

    fn send<'a>(
        &'a self,
        event: &'a NotificationEvent,
        config: &'a NotificationsConfig,
    ) -> SendFuture<'a> {
        Box::pin(send_discord(strip(&config.discord_webhook), event))
    }
}

#[derive(Debug, Clone)]
pub struct TelegramChannel {
    /// Where the Bot API lives. Always the real one outside tests.
    api: String,
}

impl Default for TelegramChannel {
    fn default() -> Self {
        Self { api: TELEGRAM_API.to_string() }
    }
}

impl TelegramChannel {
    #[cfg(test)]
    pub(crate) fn with_api(api: &str) -> Self {
        Self { api: api.to_string() }
    }
}

impl NotificationChannel for TelegramChannel {
    fn id(&self) -> &str {
        "telegram"
    }

    fn name(&self) -> &str {
        "Telegram"
    }

    fn configured(&self, config: &NotificationsConfig) -> bool {
        !strip(&config.telegram_token).is_empty() && !strip(&config.telegram_chat_id).is_empty()
    }

    fn send<'a>(
        &'a self,
        event: &'a NotificationEvent,
        config: &'a NotificationsConfig,
    ) -> SendFuture<'a> {
        Box::pin(send_telegram_via(
            &self.api,
            strip(&config.telegram_token),
            strip(&config.telegram_chat_id),
            event,
        ))
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct WebhookChannel;

impl NotificationChannel for WebhookChannel {
    fn id(&self) -> &str {
        "webhook"
    }

    fn name(&self) -> &str {
        "Generic webhook"
    }

    fn configured(&self, config: &NotificationsConfig) -> bool {
        !strip(&config.webhook_url).is_empty()
    }

    fn send<'a>(
        &'a self,
        event: &'a NotificationEvent,
        config: &'a NotificationsConfig,
    ) -> SendFuture<'a> {
        Box::pin(send_webhook(strip(&config.webhook_url), event))
    }
}

pub fn builtin_channels() -> Vec<Arc<dyn NotificationChannel>> {
    vec![Arc::new(DiscordChannel), Arc::new(TelegramChannel::default()), Arc::new(WebhookChannel)]
}

/// How the built-in channels describe themselves on the Plugins page.
pub fn plugin_info() -> Vec<PluginInfo> {
    vec![PluginInfo {
        id: "builtin-channels".to_string(),
        name: "Built-in alert channels".to_string(),
        kind: "notification".to_string(),
        description: "Discord, Telegram, and generic webhook notification channels.".to_string(),
        version: String::new(),
        builtin: true,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_channels_are_discord_telegram_webhook() {
        let channels = builtin_channels();
        let listed: Vec<(&str, &str)> =
            channels.iter().map(|channel| (channel.id(), channel.name())).collect();
        assert_eq!(
            listed,
            [("discord", "Discord"), ("telegram", "Telegram"), ("webhook", "Generic webhook")]
        );
        let info = plugin_info();
        assert_eq!(info.len(), 1);
        assert_eq!(
            (info[0].id.as_str(), info[0].kind.as_str()),
            ("builtin-channels", "notification")
        );
        assert!(info[0].builtin);
    }

    #[test]
    fn a_channel_is_configured_once_its_settings_are_not_blank() {
        let mut config = NotificationsConfig::default();
        assert!(!DiscordChannel.configured(&config));
        assert!(!TelegramChannel::default().configured(&config));
        assert!(!WebhookChannel.configured(&config));

        config.discord_webhook = "   ".to_string();
        config.webhook_url = "\t\n".to_string();
        assert!(!DiscordChannel.configured(&config), "whitespace is not a webhook");
        assert!(!WebhookChannel.configured(&config));

        config.discord_webhook = " https://discord/x ".to_string();
        config.webhook_url = "https://bot/x".to_string();
        assert!(DiscordChannel.configured(&config));
        assert!(WebhookChannel.configured(&config));

        // Telegram needs both the token and the chat id.
        config.telegram_token = "123:abc".to_string();
        assert!(!TelegramChannel::default().configured(&config));
        config.telegram_chat_id = " ".to_string();
        assert!(!TelegramChannel::default().configured(&config));
        config.telegram_chat_id = "42".to_string();
        assert!(TelegramChannel::default().configured(&config));
    }
}
