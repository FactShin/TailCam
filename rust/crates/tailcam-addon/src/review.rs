//! Label Studio, seen from the server.
//!
//! The official SDK is Python, so the calls are made by the add-on's
//! `labelstudio` service. It is a light process, started when the active
//! learning page or a session needs it and put to rest after a minute with
//! nothing asked of it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Value};
use tailcam_ai::addon::{
    completed_from_tasks, CompletedTask, LabelStudio, LabelStudioError, LabelStudioProject,
    LabelStudioSettings,
};
use tailcam_ai::annotations::label_config_xml;

use crate::python;
use crate::service::{AddonError, Launcher, Service};

/// The SDK talks to another server; that can take a while on a slow link.
const CALL_TIMEOUT: Duration = Duration::from_secs(90);
const REST_AFTER: Duration = Duration::from_secs(60);
/// How long "is the SDK installed?" is trusted. The page that asks polls.
const INSTALLED_FOR: Duration = Duration::from_secs(30);
/// What 1.x says when the SDK is missing.
const NOT_INSTALLED: &str =
    "the Label Studio SDK is not installed — pip install 'tailcam[activelearning]'";

pub struct LabelStudioClient {
    service: Arc<Service>,
    launcher: Launcher,
    installed: Mutex<Option<(Instant, bool)>>,
}

impl LabelStudioClient {
    pub fn new(launcher: Launcher) -> Self {
        Self {
            service: Service::resting(
                "labelstudio",
                launcher.clone(),
                Arc::new(|_, _| {}),
                REST_AFTER,
            ),
            launcher,
            installed: Mutex::new(None),
        }
    }

    /// Make a call, after the checks 1.x made in the same order: the URL,
    /// the token, then the SDK.
    fn call(
        &self,
        settings: &LabelStudioSettings,
        method: &str,
        mut params: Value,
    ) -> Result<Value, LabelStudioError> {
        let (url, token) = settings.connection()?;
        if !self.sdk_installed() {
            return Err(LabelStudioError(NOT_INSTALLED.to_string()));
        }
        params["url"] = json!(url);
        params["token"] = json!(token);
        self.service.call(method, params, CALL_TIMEOUT).map_err(|error| match error {
            // The service's refusals are already sentences for a person.
            AddonError::Refused { message, .. } => LabelStudioError(message),
            other => LabelStudioError(format!("Label Studio error: {other}")),
        })
    }
}

impl LabelStudio for LabelStudioClient {
    fn sdk_installed(&self) -> bool {
        let mut installed = self.installed.lock();
        if let Some((at, answer)) = *installed {
            if at.elapsed() < INSTALLED_FOR {
                return answer;
            }
        }
        // Asked of the Python the service would be started with.
        let answer = (self.launcher)()
            .map(|launch| !python::importable(&launch.python, &["label_studio_sdk"]).is_empty())
            .unwrap_or(false);
        *installed = Some((Instant::now(), answer));
        answer
    }

    fn check_connection(&self, settings: &LabelStudioSettings) -> Result<(), LabelStudioError> {
        self.call(settings, "ls.check", json!({})).map(|_| ())
    }

    fn list_projects(
        &self,
        settings: &LabelStudioSettings,
    ) -> Result<Vec<LabelStudioProject>, LabelStudioError> {
        let reply = self.call(settings, "ls.projects", json!({}))?;
        Ok(reply
            .as_array()
            .into_iter()
            .flatten()
            .map(|project| LabelStudioProject {
                id: project.get("id").and_then(Value::as_i64).unwrap_or(0),
                title: project.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
                task_count: project.get("task_count").and_then(Value::as_i64).unwrap_or(0),
            })
            .collect())
    }

    fn ensure_project(
        &self,
        settings: &LabelStudioSettings,
        labels: &[String],
    ) -> Result<i64, LabelStudioError> {
        let params = json!({
            "project_id": settings.project_id,
            "project_name": settings.project_name,
            "label_config": label_config_xml(labels),
        });
        let reply = self.call(settings, "ls.ensure_project", params)?;
        Ok(reply.as_i64().unwrap_or(0))
    }

    fn submit_frame(
        &self,
        settings: &LabelStudioSettings,
        project_id: i64,
        task: &Value,
    ) -> Result<i64, LabelStudioError> {
        let reply =
            self.call(settings, "ls.submit", json!({"project_id": project_id, "task": task}))?;
        Ok(reply.as_i64().unwrap_or(0))
    }

    fn pull_completed(
        &self,
        settings: &LabelStudioSettings,
        project_id: i64,
    ) -> Result<Vec<CompletedTask>, LabelStudioError> {
        let reply = self.call(settings, "ls.tasks", json!({"project_id": project_id}))?;
        Ok(completed_from_tasks(reply.as_array().map(Vec::as_slice).unwrap_or(&[])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::{launch, scratch};

    fn settings(url: &str, token: &str) -> LabelStudioSettings {
        LabelStudioSettings {
            url: url.to_string(),
            token: token.to_string(),
            project_id: 0,
            project_name: "TailCam Active Learning".to_string(),
        }
    }

    #[test]
    fn settings_are_checked_before_the_sdk_and_the_sdk_before_the_network() {
        let dir = scratch("labelstudio");
        let Some(launch) = launch(&dir) else { return };
        let has_sdk = !python::importable(&launch.python, &["label_studio_sdk"]).is_empty();
        let client = LabelStudioClient::new(Arc::new(move || Ok(launch.clone())));
        assert_eq!(client.sdk_installed(), has_sdk);

        let no_url = client.check_connection(&settings("", "tok")).unwrap_err();
        assert_eq!(no_url.0, "Label Studio URL is not set");
        let no_token = client.check_connection(&settings("http://127.0.0.1:1", " ")).unwrap_err();
        assert!(no_token.0.starts_with("Label Studio API token is not set"), "{}", no_token.0);
        assert!(!client.service.running(), "nothing is started to say what is not set");

        // Port 1 on loopback: nothing listens there.
        let nowhere = settings("http://127.0.0.1:1", "tok");
        let refused = client.list_projects(&nowhere).unwrap_err();
        let status = client.status(&nowhere);
        if has_sdk {
            assert!(refused.0.starts_with("cannot reach Label Studio at http://127.0.0.1:1"));
            assert!(status.sdk_installed && status.configured && !status.connected);
        } else {
            assert_eq!(refused.0, NOT_INSTALLED);
            assert_eq!(status.error, "SDK not installed — pip install 'tailcam[activelearning]'");
            assert!(!client.service.running(), "without the SDK no process is started");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
