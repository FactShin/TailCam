//! Whose face is it: matching a signature against the people enrolled, and
//! the face models as a service that fetches itself.
//!
//! New in 2.0. The models download the first time they are wanted (pinned by
//! SHA-256, like the built-in detector's), and nothing here ever sends a
//! picture or a signature anywhere.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Mutex, RwLock};
use tailcam_core::config::AppConfig;

use crate::faces::{similarity, Faces, Signature};
use crate::http::Http;
use crate::pinned::{self, PinnedFile, Step};

/// After a failure, retry at most this often.
const RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// One enrolled face: whose it is, and its signature.
#[derive(Debug, Clone)]
pub struct Known {
    pub person_id: i64,
    pub name: String,
    pub signature: Signature,
}

/// Who a face was taken to be.
#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub person_id: i64,
    pub name: String,
    /// How alike the face is to that person's closest enrolled face.
    pub similarity: f32,
}

/// The person whose enrolled faces are most like this one, if any is alike
/// enough. A person is as like the face as their closest enrolled face is:
/// people are enrolled from several angles, and one good match is a match.
pub fn who(signature: &Signature, known: &[Known], threshold: f32) -> Option<Match> {
    let mut best: Option<Match> = None;
    for face in known {
        let alike = similarity(signature, &face.signature);
        if best.as_ref().is_none_or(|kept| alike > kept.similarity) {
            best = Some(Match {
                person_id: face.person_id,
                name: face.name.clone(),
                similarity: alike,
            });
        }
    }
    best.filter(|found| found.similarity >= threshold)
}

/// The two model files and where they come from.
#[derive(Debug, Clone)]
pub struct FaceSources {
    pub finder_file: String,
    pub finder: PinnedFile,
    pub reader_file: String,
    pub reader: PinnedFile,
}

impl FaceSources {
    /// YuNet and SFace from the OpenCV model zoo (MIT and Apache-2.0).
    pub fn builtin() -> Self {
        let zoo = |path: &str| {
            vec![
                format!("https://media.githubusercontent.com/media/opencv/opencv_zoo/main/{path}"),
                format!("https://github.com/opencv/opencv_zoo/raw/main/{path}"),
            ]
        };
        Self {
            finder_file: "face_detection_yunet_2023mar.onnx".to_string(),
            finder: PinnedFile {
                urls: zoo("models/face_detection_yunet/face_detection_yunet_2023mar.onnx"),
                sha256: "8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4"
                    .to_string(),
                label: "the face finder (0.2 MB)".to_string(),
            },
            reader_file: "face_recognition_sface_2021dec.onnx".to_string(),
            reader: PinnedFile {
                urls: zoo("models/face_recognition_sface/face_recognition_sface_2021dec.onnx"),
                sha256: "0ba9fbfa01b5270c96627c4ef784da859931e02f04419c829e83484087c34e79"
                    .to_string(),
                label: "the face reader (37 MB)".to_string(),
            },
        }
    }
}

/// What the face models are doing right now, for the API and dashboard.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceStatus {
    /// `off`, `idle`, `downloading`, `ready` or `error`.
    pub state: String,
    pub percent: f64,
    pub detail: String,
    pub error: String,
}

struct State {
    status: &'static str,
    percent: f64,
    detail: String,
    error: String,
    provisioning: bool,
    last_attempt: Option<Instant>,
}

struct Inner {
    config: Arc<RwLock<AppConfig>>,
    models_dir: PathBuf,
    role_enabled: Box<dyn Fn() -> bool + Send + Sync>,
    http: Http,
    sources: FaceSources,
    state: Mutex<State>,
    faces: RwLock<Option<Arc<Faces>>>,
    /// One picture at a time: the work is CPU-bound, and events on several
    /// cameras should queue rather than fight over the cores.
    working: Mutex<()>,
}

/// The face models, fetched and loaded when first wanted.
#[derive(Clone)]
pub struct FaceService {
    inner: Arc<Inner>,
}

impl FaceService {
    /// `models_dir` is where the two files are kept (`models/faces` under
    /// the data directory).
    pub fn new(
        config: Arc<RwLock<AppConfig>>,
        models_dir: PathBuf,
        http: Http,
        role_enabled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self::with_sources(config, models_dir, http, role_enabled, FaceSources::builtin())
    }

    pub fn with_sources(
        config: Arc<RwLock<AppConfig>>,
        models_dir: PathBuf,
        http: Http,
        role_enabled: impl Fn() -> bool + Send + Sync + 'static,
        sources: FaceSources,
    ) -> Self {
        let state = State {
            status: "idle",
            percent: 0.0,
            detail: String::new(),
            error: String::new(),
            provisioning: false,
            last_attempt: None,
        };
        Self {
            inner: Arc::new(Inner {
                config,
                models_dir,
                role_enabled: Box::new(role_enabled),
                http,
                sources,
                state: Mutex::new(state),
                faces: RwLock::new(None),
                working: Mutex::new(()),
            }),
        }
    }

    /// Whether this node recognises faces itself: it runs the analysis
    /// role, and recognition is switched on.
    pub fn enabled(&self) -> bool {
        (self.inner.role_enabled)() && self.inner.config.read().watch.recognize
    }

    pub fn status(&self) -> FaceStatus {
        if !self.enabled() {
            let detail = if (self.inner.role_enabled)() { "" } else { "analysis role disabled" };
            return FaceStatus {
                state: "off".to_string(),
                percent: 0.0,
                detail: detail.to_string(),
                error: String::new(),
            };
        }
        let state = self.inner.state.lock();
        FaceStatus {
            state: state.status.to_string(),
            percent: state.percent,
            detail: state.detail.clone(),
            error: state.error.clone(),
        }
    }

    /// Start fetching and loading the models in the background, if needed.
    pub fn ensure_ready(&self) {
        if !self.enabled() {
            return;
        }
        {
            let mut state = self.inner.state.lock();
            if matches!(state.status, "ready" | "downloading") || state.provisioning {
                return;
            }
            let now = Instant::now();
            let recently =
                state.last_attempt.is_some_and(|at| now.duration_since(at) < RETRY_BACKOFF);
            if state.status == "error" && recently {
                return;
            }
            state.last_attempt = Some(now);
            state.status = "downloading";
            state.percent = 0.0;
            state.error.clear();
            state.detail = "preparing the face models".to_string();
            state.provisioning = true;
        }
        let inner = self.inner.clone();
        let spawned = std::thread::Builder::new().name("faces-provision".into()).spawn({
            let inner = inner.clone();
            move || inner.provision()
        });
        if let Err(error) = spawned {
            let mut state = inner.state.lock();
            state.status = "error";
            state.error = error.to_string();
            state.provisioning = false;
        }
    }

    /// Work with the models, one caller at a time. `None` while they are
    /// off, still arriving, or failed; asking starts them arriving.
    pub fn with<T>(&self, work: impl FnOnce(&Faces) -> T) -> Option<T> {
        self.ensure_ready();
        if !self.enabled() {
            return None;
        }
        let faces = self.inner.faces.read().clone()?;
        let _one_at_a_time = self.inner.working.lock();
        Some(work(&faces))
    }

    pub fn ready(&self) -> bool {
        self.enabled() && self.inner.faces.read().is_some()
    }

    /// Drop the loaded models, so recognition switched off costs no memory.
    pub fn release(&self) {
        let mut state = self.inner.state.lock();
        if state.provisioning {
            return;
        }
        if self.inner.faces.write().take().is_some() {
            state.status = "idle";
            state.percent = 0.0;
        }
    }
}

impl Inner {
    fn set(&self, update: impl FnOnce(&mut State)) {
        update(&mut self.state.lock());
    }

    fn provision(&self) {
        match self.load() {
            Ok(faces) => {
                *self.faces.write() = Some(Arc::new(faces));
                self.set(|state| {
                    state.status = "ready";
                    state.percent = 100.0;
                    state.detail.clear();
                    state.provisioning = false;
                });
                tracing::info!("face models ready");
            }
            Err(error) => {
                tracing::warn!("face models could not be made ready: {error}");
                self.set(|state| {
                    state.status = "error";
                    state.error = error;
                    state.detail.clear();
                    state.provisioning = false;
                });
            }
        }
    }

    fn fetch(&self, file: &str, wanted: &PinnedFile) -> Result<Vec<u8>, String> {
        let dest = self.models_dir.join(file);
        pinned::ensure(&self.http, wanted, &dest, &|step| match step {
            Step::Starting => self.set(|state| {
                state.detail = format!("downloading {}", wanted.label);
                state.percent = 0.0;
            }),
            Step::Percent(percent) => self.set(|state| state.percent = percent),
        })?;
        std::fs::read(&dest).map_err(|error| error.to_string())
    }

    fn load(&self) -> Result<Faces, String> {
        let finder = self.fetch(&self.sources.finder_file, &self.sources.finder)?;
        let reader = self.fetch(&self.sources.reader_file, &self.sources.reader)?;
        self.set(|state| state.detail = "loading the face models".to_string());
        // Loading doubles as validation: files that pass the checksum but do
        // not load are deleted, so the next attempt starts clean.
        Faces::load(&finder, &reader).map_err(|error| {
            for file in [&self.sources.finder_file, &self.sources.reader_file] {
                let _ = std::fs::remove_file(self.models_dir.join(file));
            }
            format!("the downloaded face models failed to load: {error}")
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::darknet::tests::{tiny_weights, TINY};
    use crate::faces::SIGNATURE_LEN;
    use crate::pinned::hex;

    fn signature(direction: usize, lean: f32) -> Signature {
        let mut values = [0.0f32; SIGNATURE_LEN];
        values[direction] = 1.0;
        values[(direction + 1) % SIGNATURE_LEN] = lean;
        let length = values.iter().map(|v| v * v).sum::<f32>().sqrt();
        values.map(|v| v / length)
    }

    fn known(person_id: i64, name: &str, direction: usize, lean: f32) -> Known {
        Known { person_id, name: name.to_string(), signature: signature(direction, lean) }
    }

    #[test]
    fn a_face_is_the_person_whose_closest_enrolled_face_it_is_most_like() {
        let enrolled = [
            known(1, "Ada", 0, 0.0),
            // Ada again, from another angle.
            known(1, "Ada", 10, 0.0),
            known(2, "Grace", 20, 0.0),
        ];
        // Close to Ada's second face.
        let seen = who(&signature(10, 0.3), &enrolled, 0.363).unwrap();
        assert_eq!((seen.person_id, seen.name.as_str()), (1, "Ada"));
        assert!(seen.similarity > 0.9);
        let seen = who(&signature(20, 0.1), &enrolled, 0.363).unwrap();
        assert_eq!(seen.name, "Grace");
        // Like nobody enrolled: unknown, not the least unlike.
        assert_eq!(who(&signature(50, 0.0), &enrolled, 0.363), None);
        // Nobody enrolled at all.
        assert_eq!(who(&signature(0, 0.0), &[], 0.363), None);
        // The line can be moved.
        assert!(who(&signature(10, 2.0), &enrolled, 0.363).is_some());
        assert!(who(&signature(10, 2.0), &enrolled, 0.9).is_none());
    }

    /// Serves `body` to every request; counts them.
    fn serve(body: Vec<u8>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/model.onnx", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counted.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                    line.clear();
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        (address, hits)
    }

    struct Rig {
        runtime: tokio::runtime::Runtime,
        dir: PathBuf,
        config: Arc<RwLock<AppConfig>>,
    }

    impl Rig {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "tailcam-faces-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let mut config = AppConfig::defaults(dir.join("config.toml"));
            config.watch.recognize = true;
            Self {
                runtime: tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap(),
                dir,
                config: Arc::new(RwLock::new(config)),
            }
        }

        fn service(&self, url: &str, sha256: &str) -> FaceService {
            let file = |name: &str| PinnedFile {
                urls: vec![url.to_string()],
                sha256: sha256.to_string(),
                label: name.to_string(),
            };
            FaceService::with_sources(
                self.config.clone(),
                self.dir.join("faces"),
                Http::new(self.runtime.handle().clone()),
                || true,
                FaceSources {
                    finder_file: "finder.onnx".to_string(),
                    finder: file("the face finder"),
                    reader_file: "reader.onnx".to_string(),
                    reader: file("the face reader"),
                },
            )
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn settle(service: &FaceService) -> FaceStatus {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let status = service.status();
            if status.state != "downloading" || Instant::now() > deadline {
                return status;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Any network the engine can load stands in for the real models here.
    fn a_model() -> Vec<u8> {
        crate::darknet::to_onnx(TINY, &tiny_weights()).unwrap().onnx
    }

    #[test]
    fn the_models_fetch_themselves_once_and_are_then_ready() {
        let rig = Rig::new();
        let model = a_model();
        let (url, hits) = serve(model.clone());
        let service = rig.service(&url, &hex(&Sha256::digest(&model)));
        assert_eq!(service.status().state, "idle");
        // Asking starts the download; there is nothing to work with yet.
        assert!(service.with(|_| ()).is_none() || service.ready());
        assert_eq!(settle(&service).state, "ready");
        assert!(service.ready());
        assert_eq!(service.with(|_| 7), Some(7));
        assert_eq!(hits.load(Ordering::SeqCst), 2, "one download per file");

        // A second service finds the verified files and downloads nothing.
        let again = rig.service(&url, &hex(&Sha256::digest(&model)));
        again.ensure_ready();
        assert_eq!(settle(&again).state, "ready");
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        // Released, they cost nothing; switched off, they are never loaded.
        service.release();
        assert_eq!(service.status().state, "idle");
        rig.config.write().watch.recognize = false;
        assert_eq!(service.status().state, "off");
        assert!(service.with(|_| ()).is_none());
    }

    #[test]
    fn a_file_that_fails_its_checksum_or_does_not_load_is_never_used() {
        let rig = Rig::new();
        let (url, _) = serve(a_model());
        let service = rig.service(&url, &"0".repeat(64));
        service.ensure_ready();
        let status = settle(&service);
        assert_eq!(status.state, "error");
        assert!(status.error.contains("does not match its published checksum"), "{status:?}");
        assert!(!rig.dir.join("faces").join("finder.onnx").exists());

        // The right checksum for a file that is not a model at all.
        let junk = b"not a model".to_vec();
        let (url, _) = serve(junk.clone());
        let service = rig.service(&url, &hex(&Sha256::digest(&junk)));
        service.ensure_ready();
        let status = settle(&service);
        assert_eq!(status.state, "error");
        assert!(status.error.contains("failed to load"), "{status:?}");
        assert!(!rig.dir.join("faces").join("finder.onnx").exists());
        assert!(service.with(|_| ()).is_none());
    }
}
