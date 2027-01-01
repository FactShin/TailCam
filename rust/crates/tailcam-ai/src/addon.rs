//! The seam to the optional Python add-on.
//!
//! Training a model, running a vision-language model and talking to Label
//! Studio need `torch`, `ultralytics`, `transformers` or `label_studio_sdk`.
//! None of those can be part of this build, so each is reached through a
//! small blocking trait, and each trait has a "not installed" implementation
//! that answers exactly what Python 1.x answers when the package is missing.
//!
//! | Trait | Python source | "Not installed" |
//! |---|---|---|
//! | [`TrainingEngine`] | `training/engine.py`, `runner.train_model` | [`NoEngine`] |
//! | [`Labeler`] | `Florence2Backend`, `QwenVLBackend` | [`LabelerNotInstalled`] |
//! | [`Finetuner`] | `finetune_florence`, `finetune_qwen` | [`FinetunerNotInstalled`] |
//! | [`VisionModels`] | where the two above come from | [`NoVisionModels`] |
//! | [`LabelStudio`] | `activelearning/labelstudio.py` | [`NoLabelStudio`] |
//!
//! Nothing here names a Python type: paths, numbers, JSON and the crate's own
//! structs cross the seam, so an implementation can live in a child process.

use std::path::PathBuf;

use serde_json::{Map, Value};
use tailcam_imaging::RgbImage;

use crate::annotations::{from_label_studio_result, FrameAnnotation};
use crate::Detection;

/// Called after each finished epoch with its number, counted from 1. An
/// error means the work must stop: the job ran out of the space it was given.
pub type OnEpoch<'a> = &'a mut dyn FnMut(i64) -> Result<(), String>;
/// Asked between steps; true once someone pressed stop.
pub type ShouldStop<'a> = &'a dyn Fn() -> bool;

// -- the training engine -----------------------------------------------------

/// What a run is logged with when there is no engine to run it.
pub const ENGINE_NOT_INSTALLED: &str =
    "Training engine not installed (pip install 'tailcam[training]').";

/// What `/api/training` reports about the engine.
#[derive(Debug, Clone, PartialEq)]
pub struct EngineInfo {
    pub available: bool,
    pub framework: String,
    pub version: Option<String>,
    /// `cuda`, `mps` or `cpu`; `none` without an engine.
    pub device: String,
}

/// One fine-tune of a YOLO model.
#[derive(Debug, Clone, PartialEq)]
pub struct TrainJob {
    /// A model name the engine knows how to fetch, or a weights file.
    pub base_model: String,
    /// The exported dataset: a folder tree for classification, a folder
    /// holding `data.yaml` for detection.
    pub data_dir: PathBuf,
    pub epochs: i64,
    pub image_size: i64,
    /// Where the engine writes its run; the result is expected under it.
    pub project_dir: PathBuf,
    /// `classification` or `detection`.
    pub task: String,
    /// The job has a fixed space budget and every input is already in place:
    /// the engine must not download anything or cache the dataset.
    pub offline: bool,
}

/// What a finished fine-tune left behind.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Trained {
    /// The weights file, or the checkpoint directory of a vision model.
    pub model_path: PathBuf,
    /// The headline numbers, such as `top1` or `map50`.
    pub metrics: Map<String, Value>,
}

/// The engine that fine-tunes YOLO models (Ultralytics on torch).
pub trait TrainingEngine: Send + Sync {
    fn info(&self) -> EngineInfo;

    /// The accelerator torch would use, whether or not the whole engine is
    /// installed: `cuda`, `mps`, `cpu`, or `none` without torch.
    fn device(&self) -> String;

    /// Fine-tune and return the best weights. Blocks until done or stopped.
    fn train(
        &self,
        job: &TrainJob,
        on_epoch: OnEpoch<'_>,
        should_stop: ShouldStop<'_>,
    ) -> Result<Trained, String>;
}

/// The engine of a build with no training engine.
pub struct NoEngine;

impl TrainingEngine for NoEngine {
    fn info(&self) -> EngineInfo {
        EngineInfo {
            available: false,
            framework: "ultralytics".to_string(),
            version: None,
            device: "none".to_string(),
        }
    }

    fn device(&self) -> String {
        "none".to_string()
    }

    fn train(
        &self,
        _job: &TrainJob,
        _on_epoch: OnEpoch<'_>,
        _should_stop: ShouldStop<'_>,
    ) -> Result<Trained, String> {
        Err(ENGINE_NOT_INSTALLED.to_string())
    }
}

// -- labelers ----------------------------------------------------------------

/// What the dashboard needs to offer a labelling model: whether it can run
/// here and, if not, what would make it work.
#[derive(Debug, Clone, PartialEq)]
pub struct BackendInfo {
    pub id: String,
    pub name: String,
    /// `detector`, `vlm` or `classifier`.
    pub kind: &'static str,
    pub available: bool,
    /// `ready`, or what is missing.
    pub detail: String,
    /// Whether it draws boxes, rather than labelling the whole frame.
    pub boxes: bool,
}

/// A model that can watch frames for an active-learning session.
pub trait Labeler: Send + Sync {
    fn info(&self) -> BackendInfo;

    /// What is in one frame; `None` when inference failed.
    fn predict(&self, image: &RgbImage) -> Option<Vec<Detection>>;

    /// Let go of the model once the session is over.
    fn shutdown(&self) {}
}

/// The vision-language models that can label frames and be fine-tuned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vlm {
    Florence2,
    Qwen,
}

impl Vlm {
    /// The id kept in the settings file and in a model's `base_model`.
    pub fn id(self) -> &'static str {
        match self {
            Vlm::Florence2 => "florence2",
            Vlm::Qwen => "qwen2.5-vl",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        [Vlm::Florence2, Vlm::Qwen].into_iter().find(|model| model.id() == id)
    }

    pub fn name(self) -> &'static str {
        match self {
            Vlm::Florence2 => "Florence-2",
            Vlm::Qwen => "Qwen2.5-VL",
        }
    }

    /// What 1.x says is missing when the model's packages are not installed.
    fn install_hint(self) -> &'static str {
        match self {
            Vlm::Florence2 => {
                "install torch, transformers, timm, einops — pip install 'tailcam[florence2]'"
            }
            Vlm::Qwen => {
                "install torch, transformers, qwen-vl-utils — pip install 'tailcam[qwen-vl]'"
            }
        }
    }
}

/// How a vision model lists itself, and answers, while its packages are
/// missing.
pub struct LabelerNotInstalled(pub Vlm);

impl Labeler for LabelerNotInstalled {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            id: self.0.id().to_string(),
            name: self.0.name().to_string(),
            kind: "vlm",
            available: false,
            detail: self.0.install_hint().to_string(),
            boxes: true,
        }
    }

    fn predict(&self, _image: &RgbImage) -> Option<Vec<Detection>> {
        None
    }
}

// -- fine-tuning a vision model ------------------------------------------------

/// One fine-tune target and whether this machine can train it.
#[derive(Debug, Clone, PartialEq)]
pub struct FinetuneInfo {
    pub id: String,
    pub name: String,
    pub available: bool,
    pub detail: String,
}

/// One fine-tune of a vision model.
#[derive(Debug, Clone, PartialEq)]
pub struct FinetuneJob {
    /// Each image with the text the model should learn to answer for it:
    /// [`to_florence_od_string`] or [`to_qwen_json`].
    ///
    /// [`to_florence_od_string`]: crate::annotations::to_florence_od_string
    /// [`to_qwen_json`]: crate::annotations::to_qwen_json
    pub samples: Vec<(PathBuf, String)>,
    /// Where the checkpoint is saved.
    pub out_dir: PathBuf,
    pub epochs: i64,
}

pub trait Finetuner: Send + Sync {
    fn info(&self) -> FinetuneInfo;

    /// Fine-tune and save a checkpoint to the job's folder. Blocks until done
    /// or stopped. An error is a message a person can act on.
    fn finetune(
        &self,
        job: &FinetuneJob,
        on_epoch: OnEpoch<'_>,
        should_stop: ShouldStop<'_>,
    ) -> Result<Trained, String>;
}

/// How a fine-tune target lists itself, and fails, while its packages are
/// missing.
pub struct FinetunerNotInstalled(pub Vlm);

impl FinetunerNotInstalled {
    fn detail(&self) -> &'static str {
        match self.0 {
            Vlm::Florence2 => Vlm::Florence2.install_hint(),
            // Unsloth needs an NVIDIA GPU, which a Mac never has, so macOS
            // is told that labelling works rather than what to install.
            Vlm::Qwen if cfg!(target_os = "macos") => {
                "Unsloth needs an NVIDIA CUDA GPU — not available on macOS. \
                 Inference works here; fine-tune on a Linux CUDA machine."
            }
            Vlm::Qwen => "install Unsloth on a CUDA machine: pip install unsloth",
        }
    }
}

impl Finetuner for FinetunerNotInstalled {
    fn info(&self) -> FinetuneInfo {
        FinetuneInfo {
            id: self.0.id().to_string(),
            name: match self.0 {
                Vlm::Florence2 => "Florence-2",
                Vlm::Qwen => "Qwen2.5-VL (Unsloth)",
            }
            .to_string(),
            available: false,
            detail: self.detail().to_string(),
        }
    }

    fn finetune(
        &self,
        _job: &FinetuneJob,
        _on_epoch: OnEpoch<'_>,
        _should_stop: ShouldStop<'_>,
    ) -> Result<Trained, String> {
        Err(format!("{} fine-tuning unavailable: {}", self.0.name(), self.detail()))
    }
}

/// A fine-tuned checkpoint to load in place of the stock model.
#[derive(Debug, Clone, PartialEq)]
pub struct Checkpoint {
    pub path: PathBuf,
    /// Where the model library may keep what it downloads or compiles.
    pub cache_dir: PathBuf,
    /// The checkpoint sits in a workspace with a fixed budget: load it from
    /// local files only and run no code it brings along.
    pub local_files_only: bool,
}

/// Where vision models come from.
pub trait VisionModels: Send + Sync {
    /// A labeler over the stock model, or over a fine-tuned checkpoint of
    /// it. Each call is a new model instance; nothing loads until the first
    /// frame.
    fn labeler(&self, model: Vlm, checkpoint: Option<&Checkpoint>) -> Box<dyn Labeler>;

    fn finetuner(&self, model: Vlm) -> Box<dyn Finetuner>;
}

/// The vision models of a build that has none.
pub struct NoVisionModels;

impl VisionModels for NoVisionModels {
    fn labeler(&self, model: Vlm, _checkpoint: Option<&Checkpoint>) -> Box<dyn Labeler> {
        Box::new(LabelerNotInstalled(model))
    }

    fn finetuner(&self, model: Vlm) -> Box<dyn Finetuner> {
        Box::new(FinetunerNotInstalled(model))
    }
}

// -- Label Studio ------------------------------------------------------------

/// A Label Studio operation failed. The message is safe to show as it is;
/// it never contains the API token.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LabelStudioError(pub String);

/// The `[active_learning]` settings that concern Label Studio, as they are
/// when a call is made.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LabelStudioSettings {
    pub url: String,
    pub token: String,
    /// 0 while no project has been chosen or created.
    pub project_id: i64,
    pub project_name: String,
}

impl LabelStudioSettings {
    pub fn configured(&self) -> bool {
        !self.url.trim().is_empty() && !self.token.trim().is_empty()
    }

    /// The server address and token to connect with, or what is missing.
    /// Every call checks this before anything else, the SDK included.
    pub fn connection(&self) -> Result<(&str, &str), LabelStudioError> {
        if self.url.trim().is_empty() {
            return Err(LabelStudioError("Label Studio URL is not set".to_string()));
        }
        if self.token.trim().is_empty() {
            return Err(LabelStudioError(
                "Label Studio API token is not set — copy it from \
                 Account & Settings → Access Token in Label Studio"
                    .to_string(),
            ));
        }
        Ok((self.url.trim(), self.token.trim()))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LabelStudioStatus {
    pub sdk_installed: bool,
    /// Both a URL and a token are set.
    pub configured: bool,
    pub connected: bool,
    pub url: String,
    pub project_id: i64,
    pub project_name: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LabelStudioProject {
    pub id: i64,
    pub title: String,
    pub task_count: i64,
}

/// A task a person has annotated.
#[derive(Debug, Clone, PartialEq)]
pub struct CompletedTask {
    pub task_id: i64,
    /// `data.meta.tailcam_image_path`: what the task is matched back to its
    /// sample by, whatever the task id is.
    pub image_path: String,
    pub annotations: Vec<FrameAnnotation>,
}

/// Label Studio, through its official SDK.
pub trait LabelStudio: Send + Sync {
    fn sdk_installed(&self) -> bool;

    /// Fails when the server is unreachable or refuses the token.
    fn check_connection(&self, settings: &LabelStudioSettings) -> Result<(), LabelStudioError>;

    fn list_projects(
        &self,
        settings: &LabelStudioSettings,
    ) -> Result<Vec<LabelStudioProject>, LabelStudioError>;

    /// The id of the project to send frames to: the configured one once it
    /// is confirmed to exist, else the one with the configured name, else a
    /// new project offering `labels` (see [`label_config_xml`]). The caller
    /// keeps the id in the settings.
    ///
    /// [`label_config_xml`]: crate::annotations::label_config_xml
    fn ensure_project(
        &self,
        settings: &LabelStudioSettings,
        labels: &[String],
    ) -> Result<i64, LabelStudioError>;

    /// Import one task built by [`to_label_studio_task`]. The id of the new
    /// task, or 0 when the server did not report one.
    ///
    /// [`to_label_studio_task`]: crate::annotations::to_label_studio_task
    fn submit_frame(
        &self,
        settings: &LabelStudioSettings,
        project_id: i64,
        task: &Value,
    ) -> Result<i64, LabelStudioError>;

    /// Every task of the project that has at least one annotation a person
    /// made (see [`completed_from_tasks`]).
    fn pull_completed(
        &self,
        settings: &LabelStudioSettings,
        project_id: i64,
    ) -> Result<Vec<CompletedTask>, LabelStudioError>;

    /// Whether Label Studio can be used right now, and if not, why.
    fn status(&self, settings: &LabelStudioSettings) -> LabelStudioStatus {
        let mut status = LabelStudioStatus {
            sdk_installed: self.sdk_installed(),
            configured: settings.configured(),
            connected: false,
            url: settings.url.clone(),
            project_id: settings.project_id,
            project_name: settings.project_name.clone(),
            error: String::new(),
        };
        if !status.sdk_installed {
            status.error = "SDK not installed — pip install 'tailcam[activelearning]'".to_string();
        } else if !status.configured {
            status.error = "set the Label Studio URL and API token".to_string();
        } else {
            match self.check_connection(settings) {
                Ok(()) => status.connected = true,
                Err(error) => status.error = error.0,
            }
        }
        status
    }
}

/// Label Studio in a build without its SDK: every call says what to set, or
/// that the SDK is missing.
pub struct NoLabelStudio;

impl NoLabelStudio {
    fn refuse<T>(settings: &LabelStudioSettings) -> Result<T, LabelStudioError> {
        settings.connection()?;
        Err(LabelStudioError(
            "the Label Studio SDK is not installed — pip install 'tailcam[activelearning]'"
                .to_string(),
        ))
    }
}

impl LabelStudio for NoLabelStudio {
    fn sdk_installed(&self) -> bool {
        false
    }

    fn check_connection(&self, settings: &LabelStudioSettings) -> Result<(), LabelStudioError> {
        Self::refuse(settings)
    }

    fn list_projects(
        &self,
        settings: &LabelStudioSettings,
    ) -> Result<Vec<LabelStudioProject>, LabelStudioError> {
        Self::refuse(settings)
    }

    fn ensure_project(
        &self,
        settings: &LabelStudioSettings,
        _labels: &[String],
    ) -> Result<i64, LabelStudioError> {
        Self::refuse(settings)
    }

    fn submit_frame(
        &self,
        settings: &LabelStudioSettings,
        _project_id: i64,
        _task: &Value,
    ) -> Result<i64, LabelStudioError> {
        Self::refuse(settings)
    }

    fn pull_completed(
        &self,
        settings: &LabelStudioSettings,
        _project_id: i64,
    ) -> Result<Vec<CompletedTask>, LabelStudioError> {
        Self::refuse(settings)
    }
}

/// The annotated tasks among `tasks`, each a task as the Label Studio API
/// returns it. A task counts once a person has drawn at least one box on it;
/// annotations they cancelled (skipped) do not.
pub fn completed_from_tasks(tasks: &[Value]) -> Vec<CompletedTask> {
    let mut completed = Vec::new();
    for task in tasks {
        let image_path = task
            .pointer("/data/meta/tailcam_image_path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut regions = Vec::new();
        let annotations = task.get("annotations").and_then(Value::as_array);
        for annotation in annotations.into_iter().flatten() {
            if annotation.get("was_cancelled").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(result) = annotation.get("result").and_then(Value::as_array) {
                regions.extend(from_label_studio_result(result));
            }
        }
        if !regions.is_empty() && !image_path.is_empty() {
            completed.push(CompletedTask {
                task_id: task.get("id").and_then(Value::as_i64).unwrap_or(0),
                image_path,
                annotations: regions,
            });
        }
    }
    completed
}

/// Turn an SDK or network failure into something a person can act on.
/// `text` is the failure as the SDK words it and `status` the HTTP status it
/// carried, if any. The result never includes the token.
pub fn friendly_error(text: &str, status: Option<u16>, url: &str) -> String {
    if matches!(status, Some(401 | 403)) || text.contains("401") || text.contains("Unauthorized") {
        return "API token rejected — copy a fresh token from Label Studio Account & Settings"
            .to_string();
    }
    if status == Some(404) || text.contains("404") {
        return "not found — check the project id and Label Studio version".to_string();
    }
    if ["Connect", "connect", "refused", "timed out"].iter().any(|word| text.contains(word)) {
        return format!(
            "cannot reach Label Studio at {url} — is the server running? \
             Start it with: label-studio start"
        );
    }
    format!("Label Studio error: {}", text.chars().take(300).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn without_an_engine_training_says_what_to_install() {
        let info = NoEngine.info();
        assert_eq!(
            (info.available, info.framework.as_str(), info.version, info.device.as_str()),
            (false, "ultralytics", None, "none")
        );
        assert_eq!(NoEngine.device(), "none");
        let job = TrainJob {
            base_model: "yolo11n.pt".to_string(),
            data_dir: PathBuf::from("data"),
            epochs: 1,
            image_size: 640,
            project_dir: PathBuf::from("run"),
            task: "detection".to_string(),
            offline: false,
        };
        let refused = NoEngine.train(&job, &mut |_| Ok(()), &|| false);
        assert_eq!(
            refused.unwrap_err(),
            "Training engine not installed (pip install 'tailcam[training]')."
        );
    }

    #[test]
    fn missing_vision_models_list_themselves_as_1x_does() {
        let image = RgbImage::new(2, 2);
        let florence = NoVisionModels.labeler(Vlm::Florence2, None);
        let info = florence.info();
        assert_eq!(
            (info.id.as_str(), info.name.as_str(), info.kind),
            ("florence2", "Florence-2", "vlm")
        );
        assert!(!info.available && info.boxes);
        assert_eq!(
            info.detail,
            "install torch, transformers, timm, einops — pip install 'tailcam[florence2]'"
        );
        assert_eq!(florence.predict(&image), None);
        let qwen = NoVisionModels.labeler(Vlm::Qwen, None).info();
        assert_eq!((qwen.id.as_str(), qwen.name.as_str()), ("qwen2.5-vl", "Qwen2.5-VL"));
        assert_eq!(
            qwen.detail,
            "install torch, transformers, qwen-vl-utils — pip install 'tailcam[qwen-vl]'"
        );
        assert_eq!(Vlm::from_id("qwen2.5-vl"), Some(Vlm::Qwen));
        assert_eq!(Vlm::from_id("yolo"), None);
    }

    #[test]
    fn missing_fine_tuners_list_themselves_and_refuse() {
        let job = FinetuneJob { samples: Vec::new(), out_dir: PathBuf::from("out"), epochs: 1 };
        let florence = NoVisionModels.finetuner(Vlm::Florence2);
        assert_eq!(
            florence.info(),
            FinetuneInfo {
                id: "florence2".to_string(),
                name: "Florence-2".to_string(),
                available: false,
                detail:
                    "install torch, transformers, timm, einops — pip install 'tailcam[florence2]'"
                        .to_string(),
            }
        );
        assert_eq!(
            florence.finetune(&job, &mut |_| Ok(()), &|| false).unwrap_err(),
            "Florence-2 fine-tuning unavailable: install torch, transformers, timm, einops \
             — pip install 'tailcam[florence2]'"
        );
        let qwen = NoVisionModels.finetuner(Vlm::Qwen);
        assert_eq!(qwen.info().name, "Qwen2.5-VL (Unsloth)");
        let detail = qwen.info().detail;
        if cfg!(target_os = "macos") {
            assert!(detail.starts_with("Unsloth needs an NVIDIA CUDA GPU"), "{detail}");
        } else {
            assert_eq!(detail, "install Unsloth on a CUDA machine: pip install unsloth");
        }
        assert_eq!(
            qwen.finetune(&job, &mut |_| Ok(()), &|| false).unwrap_err(),
            format!("Qwen2.5-VL fine-tuning unavailable: {detail}")
        );
    }

    fn settings(url: &str, token: &str) -> LabelStudioSettings {
        LabelStudioSettings {
            url: url.to_string(),
            token: token.to_string(),
            project_id: 7,
            project_name: "Mine".to_string(),
        }
    }

    #[test]
    fn without_the_sdk_label_studio_says_what_is_missing_first() {
        let no_url = NoLabelStudio.check_connection(&settings("  ", "tok")).unwrap_err();
        assert_eq!(no_url.0, "Label Studio URL is not set");
        let no_token = NoLabelStudio.list_projects(&settings("http://ls", " ")).unwrap_err();
        assert_eq!(
            no_token.0,
            "Label Studio API token is not set — copy it from Account & Settings → Access Token \
             in Label Studio"
        );
        let ready = settings(" http://ls ", " tok ");
        assert_eq!(ready.connection().unwrap(), ("http://ls", "tok"));
        let no_sdk =
            "the Label Studio SDK is not installed — pip install 'tailcam[activelearning]'";
        assert_eq!(NoLabelStudio.ensure_project(&ready, &[]).unwrap_err().0, no_sdk);
        assert_eq!(NoLabelStudio.submit_frame(&ready, 7, &json!({})).unwrap_err().0, no_sdk);
        assert_eq!(NoLabelStudio.pull_completed(&ready, 7).unwrap_err().0, no_sdk);
    }

    #[test]
    fn the_status_names_the_first_thing_in_the_way() {
        let status = NoLabelStudio.status(&settings("http://ls", ""));
        assert_eq!(
            status,
            LabelStudioStatus {
                sdk_installed: false,
                configured: false,
                connected: false,
                url: "http://ls".to_string(),
                project_id: 7,
                project_name: "Mine".to_string(),
                error: "SDK not installed — pip install 'tailcam[activelearning]'".to_string(),
            }
        );
        assert!(NoLabelStudio.status(&settings("http://ls", "tok")).configured);

        /// An installed SDK whose server may or may not answer.
        struct Installed(Result<(), &'static str>);
        impl LabelStudio for Installed {
            fn sdk_installed(&self) -> bool {
                true
            }
            fn check_connection(&self, _: &LabelStudioSettings) -> Result<(), LabelStudioError> {
                self.0.map_err(|error| LabelStudioError(error.to_string()))
            }
            fn list_projects(
                &self,
                _: &LabelStudioSettings,
            ) -> Result<Vec<LabelStudioProject>, LabelStudioError> {
                Ok(Vec::new())
            }
            fn ensure_project(
                &self,
                _: &LabelStudioSettings,
                _: &[String],
            ) -> Result<i64, LabelStudioError> {
                Ok(1)
            }
            fn submit_frame(
                &self,
                _: &LabelStudioSettings,
                _: i64,
                _: &Value,
            ) -> Result<i64, LabelStudioError> {
                Ok(0)
            }
            fn pull_completed(
                &self,
                _: &LabelStudioSettings,
                _: i64,
            ) -> Result<Vec<CompletedTask>, LabelStudioError> {
                Ok(Vec::new())
            }
        }
        let unset = Installed(Ok(())).status(&settings("", "tok"));
        assert_eq!(unset.error, "set the Label Studio URL and API token");
        let up = Installed(Ok(())).status(&settings("http://ls", "tok"));
        assert!(up.connected && up.error.is_empty());
        let down = Installed(Err("API token rejected")).status(&settings("http://ls", "tok"));
        assert!(!down.connected);
        assert_eq!(down.error, "API token rejected");
    }

    #[test]
    fn annotated_tasks_are_picked_out_of_a_project() {
        let rectangle = json!({
            "type": "rectanglelabels",
            "value": {"x": 10, "y": 20, "width": 30, "height": 40, "rectanglelabels": ["cat"]},
        });
        let tasks = json!([
            {"id": 5, "data": {"meta": {"tailcam_image_path": "/f/a.jpg"}},
             "annotations": [{"was_cancelled": true, "result": [rectangle]},
                             {"was_cancelled": false, "result": [rectangle, rectangle]}]},
            // Skipped by the reviewer, never annotated, or not one of ours.
            {"id": 6, "data": {"meta": {"tailcam_image_path": "/f/b.jpg"}},
             "annotations": [{"was_cancelled": true, "result": [rectangle]}]},
            {"id": 7, "data": {"meta": {"tailcam_image_path": "/f/c.jpg"}}, "annotations": []},
            {"id": 8, "data": {"image": "x"}, "annotations": [{"result": [rectangle]}]},
            {"data": {"meta": {"tailcam_image_path": "tailcam-sample:9"}},
             "annotations": [{"result": [rectangle]}]},
        ]);
        let completed = completed_from_tasks(tasks.as_array().unwrap());
        let summary: Vec<(i64, &str, usize)> = completed
            .iter()
            .map(|task| (task.task_id, task.image_path.as_str(), task.annotations.len()))
            .collect();
        assert_eq!(summary, [(5, "/f/a.jpg", 2), (0, "tailcam-sample:9", 1)]);
    }

    #[test]
    fn failures_are_worded_for_a_person() {
        let url = "http://ls:8080";
        assert!(friendly_error("boom", Some(401), url).starts_with("API token rejected"));
        assert!(friendly_error("401 Unauthorized", None, url).starts_with("API token rejected"));
        assert!(friendly_error("status 404", None, url).starts_with("not found"));
        assert_eq!(
            friendly_error("Connection refused", None, url),
            "cannot reach Label Studio at http://ls:8080 — is the server running? \
             Start it with: label-studio start"
        );
        let long = "x".repeat(400);
        assert_eq!(friendly_error(&long, None, url).len(), "Label Studio error: ".len() + 300);
    }
}
