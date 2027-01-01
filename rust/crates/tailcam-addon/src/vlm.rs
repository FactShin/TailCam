//! The vision-language models (Florence-2, Qwen2.5-VL), seen from the server.
//!
//! The models run in the add-on's `vlm` service. A labeler here is one open
//! instance there, loaded on its first frame; a fine-tuner runs one job. The
//! service exists only while a labeler is open or a job is running: these
//! models take gigabytes of memory.
//!
//! Whether a model can run at all is answered without starting anything, by
//! asking the add-on's Python which of the model's packages it lacks, and the
//! answer reads exactly as 1.x's did.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::Mutex;
use serde_json::{json, Value};
use tailcam_ai::addon::{
    BackendInfo, Checkpoint, FinetuneInfo, FinetuneJob, Finetuner, Labeler, OnEpoch, ShouldStop,
    Trained, VisionModels, Vlm,
};
use tailcam_ai::Detection;
use tailcam_imaging::{jpeg, RgbImage};

use crate::progress::{Job, Progress};
use crate::python;
use crate::service::{AddonError, Launcher, Service};

/// Loading a model of this size, and its first answer, can take minutes.
const PREDICT_TIMEOUT: Duration = Duration::from_secs(900);
const ASK_TIMEOUT: Duration = Duration::from_secs(180);
const FINETUNE_TIMEOUT: Duration = Duration::from_secs(30 * 24 * 3600);
/// How long "which packages are missing?" is trusted.
const MISSING_FOR: Duration = Duration::from_secs(30);

/// The Python modules a model cannot run without, and how 1.x named them.
fn packages(model: Vlm) -> &'static [(&'static str, &'static str)] {
    match model {
        Vlm::Florence2 => &[
            ("torch", "torch"),
            ("transformers", "transformers"),
            ("timm", "timm"),
            ("einops", "einops"),
        ],
        Vlm::Qwen => &[
            ("torch", "torch"),
            ("transformers", "transformers"),
            ("qwen_vl_utils", "qwen-vl-utils"),
        ],
    }
}

fn extra(model: Vlm) -> &'static str {
    match model {
        Vlm::Florence2 => "florence2",
        Vlm::Qwen => "qwen-vl",
    }
}

/// What 1.x says when some of a model's packages are missing.
fn install_hint(model: Vlm, missing: &[&str]) -> String {
    format!("install {} — pip install 'tailcam[{}]'", missing.join(", "), extra(model))
}

struct Inner {
    service: Arc<Service>,
    launcher: Launcher,
    progress: Progress,
    /// Open labelers and running jobs. The service stops when it reaches 0.
    in_use: AtomicUsize,
    missing: Mutex<Vec<(Vlm, Instant, Vec<&'static str>)>>,
    unsloth: Mutex<Option<(Instant, bool)>>,
}

impl Inner {
    /// The display names of the packages `model` needs and this Python
    /// lacks. With no Python at all, that is all of them.
    fn missing(&self, model: Vlm) -> Vec<&'static str> {
        let mut cached = self.missing.lock();
        if let Some((_, at, answer)) = cached.iter().find(|(which, _, _)| *which == model) {
            if at.elapsed() < MISSING_FOR {
                return answer.clone();
            }
        }
        let wanted = packages(model);
        let modules: Vec<&str> = wanted.iter().map(|(module, _)| *module).collect();
        let present = (self.launcher)()
            .map(|launch| python::importable(&launch.python, &modules))
            .unwrap_or_default();
        let answer: Vec<&'static str> = wanted
            .iter()
            .filter(|(module, _)| !present.iter().any(|have| have == module))
            .map(|(_, shown)| *shown)
            .collect();
        cached.retain(|(which, _, _)| *which != model);
        cached.push((model, Instant::now(), answer.clone()));
        answer
    }

    fn has_unsloth(&self) -> bool {
        let mut cached = self.unsloth.lock();
        if let Some((at, answer)) = *cached {
            if at.elapsed() < MISSING_FOR {
                return answer;
            }
        }
        let answer = (self.launcher)()
            .map(|launch| !python::importable(&launch.python, &["unsloth"]).is_empty())
            .unwrap_or(false);
        *cached = Some((Instant::now(), answer));
        answer
    }

    fn enter(&self) {
        self.in_use.fetch_add(1, Ordering::SeqCst);
    }

    fn leave(&self) {
        if self.in_use.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.service.stop();
        }
    }
}

/// Where the server gets its vision models from.
pub struct AddonVisionModels {
    inner: Arc<Inner>,
}

impl AddonVisionModels {
    pub fn new(launcher: Launcher) -> Self {
        let progress = Progress::default();
        let service = Service::new("vlm", launcher.clone(), progress.notified("vlm.epoch"));
        Self {
            inner: Arc::new(Inner {
                service,
                launcher,
                progress,
                in_use: AtomicUsize::new(0),
                missing: Mutex::new(Vec::new()),
                unsloth: Mutex::new(None),
            }),
        }
    }
}

impl VisionModels for AddonVisionModels {
    fn labeler(&self, model: Vlm, checkpoint: Option<&Checkpoint>) -> Box<dyn Labeler> {
        Box::new(VlmLabeler {
            inner: self.inner.clone(),
            model,
            checkpoint: checkpoint.cloned(),
            open: Mutex::new(None),
        })
    }

    fn finetuner(&self, model: Vlm) -> Box<dyn Finetuner> {
        Box::new(VlmFinetuner { inner: self.inner.clone(), model })
    }
}

/// One instance of a model in the service. Nothing is opened, and nothing
/// loads, until the first frame.
struct VlmLabeler {
    inner: Arc<Inner>,
    model: Vlm,
    checkpoint: Option<Checkpoint>,
    /// Which start of the service the instance was opened in, and its handle.
    open: Mutex<Option<(u64, u64)>>,
}

impl VlmLabeler {
    fn unavailable(&self, detail: String) -> BackendInfo {
        BackendInfo {
            id: self.model.id().to_string(),
            name: self.model.name().to_string(),
            kind: "vlm",
            available: false,
            detail,
            boxes: true,
        }
    }

    /// The instance's handle, opening it if this is the first use or the
    /// service has been restarted since.
    fn handle(&self) -> Result<u64, AddonError> {
        let mut open = self.open.lock();
        let first = open.is_none();
        let generation = self.inner.service.start()?;
        if let Some((opened_in, handle)) = *open {
            if opened_in == generation {
                return Ok(handle);
            }
        }
        let checkpoint = self.checkpoint.as_ref().map(|checkpoint| {
            json!({
                "path": checkpoint.path.to_string_lossy(),
                "cache_dir": checkpoint.cache_dir.to_string_lossy(),
                "local_files_only": checkpoint.local_files_only,
            })
        });
        let params = json!({"model": self.model.id(), "checkpoint": checkpoint});
        let reply = self.inner.service.call("vlm.open", params, ASK_TIMEOUT)?;
        let handle = reply.get("handle").and_then(Value::as_u64).unwrap_or(0);
        if first {
            self.inner.enter();
        }
        *open = Some((generation, handle));
        Ok(handle)
    }

    fn close(&self) {
        let Some((_, handle)) = self.open.lock().take() else { return };
        if self.inner.service.running() {
            let _ = self.inner.service.call("vlm.close", json!({"handle": handle}), ASK_TIMEOUT);
        }
        self.inner.leave();
    }
}

impl Labeler for VlmLabeler {
    fn info(&self) -> BackendInfo {
        let missing = self.inner.missing(self.model);
        if !missing.is_empty() {
            return self.unavailable(install_hint(self.model, &missing));
        }
        // An instance that has been used knows whether it loaded.
        let opened = *self.open.lock();
        if let Some((generation, handle)) = opened {
            let same =
                self.inner.service.running() && self.inner.service.start().ok() == Some(generation);
            if same {
                let asked =
                    self.inner.service.call("vlm.info", json!({"handle": handle}), ASK_TIMEOUT);
                if let Ok(reply) = asked {
                    return BackendInfo {
                        id: self.model.id().to_string(),
                        name: self.model.name().to_string(),
                        kind: "vlm",
                        available: reply.get("available").and_then(Value::as_bool).unwrap_or(false),
                        detail: reply
                            .get("detail")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        boxes: true,
                    };
                }
            }
        }
        BackendInfo {
            id: self.model.id().to_string(),
            name: self.model.name().to_string(),
            kind: "vlm",
            available: true,
            detail: "ready (loads on first frame)".to_string(),
            boxes: true,
        }
    }

    fn predict(&self, image: &RgbImage) -> Option<Vec<Detection>> {
        if !self.inner.missing(self.model).is_empty() {
            return None;
        }
        let encoded = match jpeg::encode(image, 90) {
            Ok(bytes) => base64::engine::general_purpose::STANDARD.encode(bytes),
            Err(error) => {
                tracing::debug!("could not encode a frame for {}: {error}", self.model.name());
                return None;
            }
        };
        let handle = match self.handle() {
            Ok(handle) => handle,
            Err(error) => {
                tracing::warn!("{} could not be opened: {error}", self.model.name());
                return None;
            }
        };
        let params = json!({"handle": handle, "image": encoded});
        let reply = match self.inner.service.call("vlm.predict", params, PREDICT_TIMEOUT) {
            Ok(Value::Null) => return None,
            Ok(reply) => reply,
            Err(error) => {
                tracing::warn!("{} did not answer: {error}", self.model.name());
                return None;
            }
        };
        let number =
            |entry: &Value, key: &str| entry.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        Some(
            reply
                .as_array()?
                .iter()
                .filter_map(|entry| {
                    Some(Detection {
                        label: entry.get("label")?.as_str()?.to_string(),
                        confidence: number(entry, "confidence"),
                        cx: number(entry, "cx"),
                        cy: number(entry, "cy"),
                        w: number(entry, "w"),
                        h: number(entry, "h"),
                    })
                })
                .collect(),
        )
    }

    fn shutdown(&self) {
        self.close();
    }
}

impl Drop for VlmLabeler {
    fn drop(&mut self) {
        self.close();
    }
}

struct VlmFinetuner {
    inner: Arc<Inner>,
    model: Vlm,
}

impl VlmFinetuner {
    fn name(&self) -> &'static str {
        match self.model {
            Vlm::Florence2 => "Florence-2",
            Vlm::Qwen => "Qwen2.5-VL (Unsloth)",
        }
    }

    /// What can be said without starting PyTorch: why fine-tuning cannot
    /// run here, in 1.x's words, or nothing if it might.
    fn obstacle(&self) -> Option<String> {
        match self.model {
            Vlm::Florence2 => {
                let missing = self.inner.missing(self.model);
                (!missing.is_empty()).then(|| install_hint(self.model, &missing))
            }
            // Unsloth needs an NVIDIA GPU, which a Mac never has.
            Vlm::Qwen if cfg!(target_os = "macos") => Some(
                "Unsloth needs an NVIDIA CUDA GPU — not available on macOS. Inference works \
                 here; fine-tune on a Linux CUDA machine."
                    .to_string(),
            ),
            Vlm::Qwen => (!self.inner.has_unsloth())
                .then(|| "install Unsloth on a CUDA machine: pip install unsloth".to_string()),
        }
    }
}

impl Finetuner for VlmFinetuner {
    fn info(&self) -> FinetuneInfo {
        let info = |available: bool, detail: String| FinetuneInfo {
            id: self.model.id().to_string(),
            name: self.name().to_string(),
            available,
            detail,
        };
        if let Some(obstacle) = self.obstacle() {
            return info(false, obstacle);
        }
        // The rest depends on the accelerator, which only PyTorch can say.
        self.inner.enter();
        let asked = self.inner.service.call(
            "vlm.finetune_info",
            json!({"model": self.model.id()}),
            ASK_TIMEOUT,
        );
        self.inner.leave();
        match asked {
            Ok(reply) => info(
                reply.get("available").and_then(Value::as_bool).unwrap_or(false),
                reply.get("detail").and_then(Value::as_str).unwrap_or("").to_string(),
            ),
            Err(error) => info(false, error.to_string()),
        }
    }

    fn finetune(
        &self,
        job: &FinetuneJob,
        on_epoch: OnEpoch<'_>,
        should_stop: ShouldStop<'_>,
    ) -> Result<Trained, String> {
        if let Some(obstacle) = self.obstacle() {
            return Err(format!("{} fine-tuning unavailable: {obstacle}", self.model.name()));
        }
        let samples: Vec<Value> = job
            .samples
            .iter()
            .map(|(path, answer)| json!([path.to_string_lossy(), answer]))
            .collect();
        let params = json!({
            "model": self.model.id(),
            "samples": samples,
            "out_dir": job.out_dir.to_string_lossy(),
            "epochs": job.epochs,
        });
        self.inner.enter();
        let what = Job { method: "vlm.finetune", stop: "vlm.stop", timeout: FINETUNE_TIMEOUT };
        let reply =
            self.inner.progress.run(&self.inner.service, what, params, on_epoch, should_stop);
        self.inner.leave();
        let reply = reply?;
        let model_path = reply
            .get("model_path")
            .and_then(Value::as_str)
            .ok_or_else(|| "the fine-tune did not say where the checkpoint is".to_string())?;
        Ok(Trained {
            model_path: PathBuf::from(model_path),
            metrics: reply.get("metrics").and_then(Value::as_object).cloned().unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::tests::{launch, scratch};
    use tailcam_ai::addon::{FinetunerNotInstalled, LabelerNotInstalled};

    #[test]
    fn hints_name_only_what_is_missing() {
        assert_eq!(
            install_hint(Vlm::Florence2, &["timm", "einops"]),
            "install timm, einops — pip install 'tailcam[florence2]'"
        );
        assert_eq!(
            install_hint(Vlm::Qwen, &["qwen-vl-utils"]),
            "install qwen-vl-utils — pip install 'tailcam[qwen-vl]'"
        );
    }

    /// With none of a model's packages in the add-on's Python, everything
    /// reads exactly as the "not installed" stand-ins do, and nothing is
    /// started to say so.
    #[test]
    fn without_the_packages_the_models_answer_as_1x_did() {
        let dir = scratch("vlm");
        let Some(launch) = launch(&dir) else { return };
        let bare =
            python::importable(&launch.python, &["torch", "transformers", "unsloth"]).is_empty();
        let models = AddonVisionModels::new(Arc::new(move || Ok(launch.clone())));
        if !bare {
            // This machine could really load a model; that is not something
            // a unit test should download.
            return;
        }
        for model in [Vlm::Florence2, Vlm::Qwen] {
            let labeler = models.labeler(model, None);
            assert_eq!(labeler.info(), LabelerNotInstalled(model).info());
            let frame = RgbImage { width: 8, height: 8, data: vec![0; 192] };
            assert_eq!(labeler.predict(&frame), None);
            labeler.shutdown();

            let finetuner = models.finetuner(model);
            assert_eq!(finetuner.info(), FinetunerNotInstalled(model).info());
            let job = FinetuneJob { samples: Vec::new(), out_dir: dir.join("out"), epochs: 1 };
            let refused = finetuner.finetune(&job, &mut |_| Ok(()), &|| false);
            let expected = FinetunerNotInstalled(model).finetune(&job, &mut |_| Ok(()), &|| false);
            assert_eq!(refused, expected);
        }
        assert!(!models.inner.service.running(), "nothing is started to say what is missing");
        let _ = std::fs::remove_dir_all(dir);
    }
}
