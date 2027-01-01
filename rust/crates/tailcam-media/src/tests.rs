//! The producers with a storage policy applied: what each one leaves in the
//! catalog, under which names, and what happens when it may not be kept.
//!
//! These are the expectations `src/tailcam/media/` and
//! `src/tailcam/timelapse/service.py` meet in 1.10: the same kinds, the same
//! metadata keys and the same alias names, because a database passes between
//! the two implementations.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use serde_json::json;
use tailcam_capture::synthetic::SyntheticSource;
use tailcam_capture::{CameraDescriptor, CameraManager, CameraProperties};
use tailcam_core::config::{AppConfig, TimelapseConfig};
use tailcam_core::paths::Paths;
use tailcam_imaging::jpeg;
use tailcam_storage::catalog::ArtifactFilter;
use tailcam_storage::locations::Registration;
use tailcam_storage::models::{Artifact, ArtifactState, ContentKind, RetentionPolicy};
use tailcam_storage::StorageService;
use tailcam_store::Store;

use crate::storage::{self, Details, ProducerWorkspace, StoredImage};
use crate::timelapse::SmoothOptions;
use crate::{
    MediaError, RecordingService, SnapshotService, StartOptions, TimelapseService, TimelapseStart,
};

const CAMERA: &str = "/dev/video0";

struct Node {
    dir: PathBuf,
    paths: Arc<Paths>,
    store: Arc<Store>,
    storage: Arc<StorageService>,
    manager: Arc<CameraManager>,
}

impl Node {
    /// A node with one test-pattern camera of the given size.
    fn new(width: u32, height: u32) -> Self {
        let dir = std::env::temp_dir().join(format!("tailcam-producers-{}", uuid::Uuid::new_v4()));
        let paths = Arc::new(Paths::at(dir.join("config"), dir.join("data")));
        paths.ensure_dirs().unwrap();
        let config = Arc::new(RwLock::new(AppConfig::defaults(paths.config_file())));
        let store = Arc::new(Store::open(paths.database_file()).unwrap());
        let node_id = store.node_id().unwrap();
        let storage = Arc::new(StorageService::new(config, &store, &node_id, None).unwrap());
        let manager = Arc::new(CameraManager::with_sources(
            store.clone(),
            true,
            Arc::new(|| {
                vec![CameraDescriptor {
                    id: CAMERA.into(),
                    name: "Bench".into(),
                    backend: "synthetic".into(),
                }]
            }),
            Arc::new(move |_, props| {
                Box::new(SyntheticSource::new(CameraProperties {
                    width,
                    height,
                    fps: 30,
                    ..props.clone()
                }))
            }),
        ));
        manager.discover(&[]);
        Self { dir, paths, store, storage, manager }
    }

    /// Register a location and apply a policy that keeps everything in it.
    fn apply_policy(&self) -> PathBuf {
        let root = self.location("artifacts", 0);
        let policy = self.storage.get_policy().unwrap();
        self.storage.set_policy(&policy, None).unwrap();
        assert!(self.storage.enabled().unwrap());
        root
    }

    /// Register a location, which becomes the default one.
    fn location(&self, name: &str, quota_bytes: i64) -> PathBuf {
        let root = self.dir.join(name);
        std::fs::create_dir_all(&root).unwrap();
        let options = Registration { quota_bytes, ..Registration::default() };
        self.storage.register_location(&root.display().to_string(), &options).unwrap();
        root
    }

    fn snapshots(&self) -> SnapshotService {
        SnapshotService::new(self.manager.clone(), self.store.clone(), self.paths.clone())
            .with_storage(self.storage.clone())
    }

    fn recorder(&self) -> RecordingService {
        RecordingService::new(self.manager.clone(), self.store.clone(), self.paths.clone())
            .with_storage(self.storage.clone())
    }

    fn timelapses(&self) -> Arc<TimelapseService> {
        TimelapseService::new(
            self.manager.clone(),
            self.store.clone(),
            self.paths.clone(),
            Arc::new(TimelapseConfig::default),
            Some(self.storage.clone()),
        )
    }

    /// Every artifact that has not been deleted, oldest first.
    fn artifacts(&self) -> Vec<Artifact> {
        let filter = ArtifactFilter { limit: 500, ..ArtifactFilter::default() };
        let mut found = self.storage.catalog.list(&filter).unwrap();
        found.retain(|artifact| artifact.state != ArtifactState::Deleted);
        found.sort_by(|a, b| a.created_at.total_cmp(&b.created_at));
        found
    }

    fn kinds(&self) -> Vec<&'static str> {
        let mut kinds: Vec<_> =
            self.artifacts().iter().map(|artifact| artifact.kind.as_str()).collect();
        kinds.sort_unstable();
        kinds
    }

    /// The variant names recorded for one gallery row or timelapse.
    fn variants(&self, namespace: &str, id: i64) -> Vec<String> {
        let aliases = self.storage.catalog.aliases(namespace, &id.to_string()).unwrap();
        aliases.into_iter().map(|alias| alias.variant).collect()
    }

    fn aliased(&self, namespace: &str, id: i64, variant: &str) -> Artifact {
        let found = self.storage.catalog.resolve_alias(namespace, &id.to_string(), variant);
        found.unwrap().unwrap_or_else(|| panic!("no {namespace}/{id}/{variant}"))
    }

    /// How many workspaces are reserved right now.
    fn workspaces(&self) -> i64 {
        let counted = self.storage.catalog.with(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM storage_reservations WHERE category='workspace'",
                [],
                |row| row.get(0),
            )?)
        });
        counted.unwrap()
    }

    /// The folders of the workspaces on disk.
    fn workspace_dirs(&self) -> Vec<PathBuf> {
        let root = self.paths.data_dir().join("storage-workspace");
        let entries = std::fs::read_dir(root).into_iter().flatten().flatten();
        entries.map(|entry| entry.path()).filter(|path| path.is_dir()).collect()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.manager.stop_all();
        self.storage.close();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Whether a file is inside a folder, whatever links or prefixes the
/// operating system puts in front of either (macOS keeps its temporary
/// folder behind a link; Windows has two spellings of one path).
fn within(file: &str, folder: &Path) -> bool {
    let (file, folder) = (std::fs::canonicalize(file), std::fs::canonicalize(folder));
    matches!((file, folder), (Ok(file), Ok(folder)) if file.starts_with(&folder))
}

fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// How many plain files are anywhere under a folder.
fn files_under(dir: &Path) -> usize {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries
        .map(|entry| entry.path())
        .map(|path| if path.is_dir() { files_under(&path) } else { 1 })
        .sum()
}

/// Delete a timelapse once the thread that last worked on it has let go.
fn delete_when_idle(service: &TimelapseService, id: i64) {
    wait_for("the timelapse to be deletable", || service.delete(id).unwrap().then_some(()));
}

fn refusal(error: &MediaError) -> Option<&'static str> {
    match error {
        MediaError::Storage(error) => error.code(),
        _ => None,
    }
}

fn have_ffmpeg() -> bool {
    let found = crate::ffmpeg::available();
    if !found {
        eprintln!("skipped: ffmpeg is not installed");
    }
    found
}

// -- the workspace -------------------------------------------------------------------

#[test]
fn a_job_is_held_to_its_share_of_the_scratch_budget() {
    let node = Node::new(320, 180);
    node.apply_policy();
    let mut policy = node.storage.get_policy().unwrap();
    policy.workspace_max_bytes = 4000;
    node.storage.set_policy(&policy, None).unwrap();
    let kinds = [ContentKind::Recording, ContentKind::Thumbnail];
    let job = ProducerWorkspace::new(&node.storage, &kinds, CAMERA, None).unwrap();
    // A quarter of the budget each, so four jobs can run at once.
    assert_eq!(job.max_bytes, 1000);
    assert_eq!(job.check(1000).unwrap(), 0);
    assert_eq!(job.check(1001).unwrap_err().code(), Some("workspace_full"));
    let file = job.path().join("nested").join("part.bin");
    job.write(&file, &[7u8; 600]).unwrap();
    assert_eq!(job.check(400).unwrap(), 600);
    assert_eq!(job.write(&file, &[7u8; 600]).unwrap_err().code(), Some("workspace_full"));
    assert_eq!(std::fs::read(&file).unwrap().len(), 600, "a refused write changes nothing");
    assert_eq!(node.workspaces(), 1);
    job.release().unwrap();
    assert_eq!(node.workspaces(), 0);
    assert!(!job.path().exists());
    // A fifth job has no share left to take.
    let jobs: Vec<_> = (0..4)
        .map(|_| ProducerWorkspace::new(&node.storage, &kinds, CAMERA, None).unwrap())
        .collect();
    let fifth = ProducerWorkspace::new(&node.storage, &kinds, CAMERA, None);
    assert_eq!(fifth.err().and_then(|error| error.code()), Some("workspace_full"));
    for job in jobs {
        job.release().unwrap();
    }
}

#[test]
fn a_job_files_what_it_makes_for_its_camera_and_its_origin() {
    let node = Node::new(320, 180);
    let location = node.apply_policy();
    let origin = "6c0f2a50-56a5-4c1c-9d0b-3a1f6a2d9b11";
    let kinds = [ContentKind::TimelapseVideo, ContentKind::Thumbnail];
    let job = ProducerWorkspace::new(&node.storage, &kinds, CAMERA, Some(origin)).unwrap();
    let file = job.path().join("out.mp4");
    job.write(&file, b"not really a video").unwrap();
    let mut metadata = serde_json::Map::new();
    metadata.insert("timelapse_id".into(), 7.into());
    let details = Details { mime_type: Some("video/mp4"), metadata, parent_id: None };
    let video = job.finish(&file, ContentKind::TimelapseVideo, details).unwrap();
    assert_eq!((video.camera_id.as_str(), video.origin_node_id.as_str()), (CAMERA, origin));
    assert_eq!(video.owner_node_id, node.storage.node_id);
    assert_eq!((video.mime_type.as_str(), video.size_bytes), ("video/mp4", 18));
    assert_eq!(serde_json::Value::Object(video.metadata.clone()), json!({"timelapse_id": 7}));
    let details = Details { parent_id: Some(&video.artifact_id), ..Details::default() };
    let thumb = job.put(ContentKind::Thumbnail, b"bytes", details).unwrap();
    assert_eq!(thumb.parent_id.as_deref(), Some(video.artifact_id.as_str()));
    // With no type given, an artifact is a download, never shown in place.
    assert_eq!(thumb.mime_type, "application/octet-stream");
    assert_eq!(thumb.origin_node_id, origin);
    assert!(thumb.metadata.is_empty());
    // The row of a gallery item may name the file, since this node holds it.
    assert!(within(&storage::local_path(&node.storage, &video).unwrap(), &location));
    storage::alias(&node.storage, "timelapse", 7, "video", &video).unwrap();
    assert_eq!(node.variants("timelapse", 7), ["video"]);
    job.release().unwrap();
}

#[test]
fn an_image_and_its_thumbnail_are_admitted_together() {
    let node = Node::new(320, 180);
    node.apply_policy();
    // Room for a small file, but not for what a picture this size may need.
    node.location("small", 4096);
    let metadata = serde_json::Map::new();
    let image = StoredImage {
        kind: ContentKind::Snapshot,
        size: (320, 180),
        jpeg: b"picture",
        thumbnail: b"thumb",
        camera_id: CAMERA,
        metadata: &metadata,
    };
    let refused = storage::store_image(&node.storage, &image, None).unwrap_err();
    assert_eq!(refused.code(), Some("quota_exceeded"));
    assert!(node.artifacts().is_empty(), "nothing is half-stored");
}

// -- snapshots -----------------------------------------------------------------------

#[test]
fn a_snapshot_under_a_policy_is_a_picture_and_its_thumbnail() {
    let node = Node::new(640, 360);
    let snapshots = node.snapshots();
    assert!(!snapshots.unified().unwrap());
    let location = node.apply_policy();
    assert!(snapshots.unified().unwrap());
    assert!(snapshots.capture("missing", "manual").unwrap().is_none());
    let record = snapshots.capture(CAMERA, "manual").unwrap().unwrap();
    assert_eq!((record.media_type.as_str(), record.trigger.as_str()), ("snapshot", "manual"));
    // Nothing is written the 1.x way any more.
    assert_eq!(files_under(&node.paths.media_dir()), 0);
    assert!(within(&record.path, &location), "{}", record.path);
    assert!(within(record.thumbnail.as_deref().unwrap(), &location));
    assert_eq!(node.variants("media", record.id), ["file", "thumbnail"]);

    let picture = node.aliased("media", record.id, "file");
    assert_eq!((picture.kind, picture.mime_type.as_str()), (ContentKind::Snapshot, "image/jpeg"));
    assert_eq!(picture.camera_id, CAMERA);
    assert_eq!(picture.origin_node_id, node.storage.node_id);
    assert_eq!(serde_json::Value::Object(picture.metadata.clone()), json!({"trigger": "manual"}));
    assert_eq!(picture.parent_id, None);
    let bytes = std::fs::read(&record.path).unwrap();
    assert_eq!(jpeg::dimensions(&bytes), Some((640, 360)));
    assert_eq!((record.size_bytes, picture.size_bytes), (bytes.len() as i64, bytes.len() as i64));

    let thumb = node.aliased("media", record.id, "thumbnail");
    assert_eq!(thumb.kind, ContentKind::Thumbnail);
    assert_eq!(thumb.parent_id.as_deref(), Some(picture.artifact_id.as_str()));
    assert_eq!(serde_json::Value::Object(thumb.metadata.clone()), json!({"trigger": "manual"}));
    let small = std::fs::read(record.thumbnail.unwrap()).unwrap();
    assert_eq!(jpeg::dimensions(&small), Some((320, 180)));
}

#[test]
fn a_stored_thumbnail_is_never_larger_than_its_picture() {
    let node = Node::new(160, 90);
    node.apply_policy();
    let record = node.snapshots().capture(CAMERA, "manual").unwrap().unwrap();
    let small = std::fs::read(record.thumbnail.unwrap()).unwrap();
    // The thumbnail file 1.x wrote was always 320 wide, enlarged if need be.
    assert_eq!(jpeg::dimensions(&small), Some((160, 90)));
}

#[test]
fn a_snapshot_that_cannot_be_kept_leaves_no_row() {
    let node = Node::new(320, 180);
    node.apply_policy();
    node.location("small", 4096);
    let refused = node.snapshots().capture(CAMERA, "manual").unwrap_err();
    assert_eq!(refusal(&refused), Some("quota_exceeded"));
    assert_eq!(node.store.count_media().unwrap(), 0);
    assert!(node.artifacts().is_empty());
}

// -- recordings ----------------------------------------------------------------------

#[test]
fn a_recording_under_a_policy_is_filed_from_its_workspace() {
    if !have_ffmpeg() {
        return;
    }
    let node = Node::new(320, 180);
    let location = node.apply_policy();
    let recorder = node.recorder();
    let options = StartOptions { fps: 10, trigger: "motion".into(), ..Default::default() };
    assert!(recorder.start(CAMERA, options).unwrap());
    assert!(!recorder.start(CAMERA, StartOptions { fps: 10, ..Default::default() }).unwrap());
    // The encoder writes into the job's own folder, not the media folder.
    let clip = wait_for("the clip to be opened", || {
        let dir = node.workspace_dirs().into_iter().next()?;
        std::fs::read_dir(dir).ok()?.flatten().map(|entry| entry.path()).next()
    });
    assert_eq!(clip.extension().and_then(|ext| ext.to_str()), Some("mp4"));
    let name = clip.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("dev_video0_"), "{name}");
    assert_eq!(node.workspaces(), 1);
    std::thread::sleep(Duration::from_millis(1500));
    let record = recorder.stop(CAMERA).unwrap().expect("a clip");
    assert_eq!((record.media_type.as_str(), record.trigger.as_str()), ("recording", "motion"));
    assert!(within(&record.path, &location), "{}", record.path);
    assert!(within(record.thumbnail.as_deref().unwrap(), &location));
    assert_eq!(node.variants("media", record.id), ["file", "thumbnail"]);
    assert_eq!(node.kinds(), ["recording", "thumbnail"]);

    let video = node.aliased("media", record.id, "file");
    assert_eq!(video.mime_type, "video/mp4");
    assert_eq!(video.camera_id, CAMERA);
    // In this order: the JSON is compared as text by nothing, but it is
    // written as text into a database both implementations read.
    assert_eq!(video.metadata.keys().collect::<Vec<_>>(), ["trigger", "source_host"]);
    assert_eq!(
        serde_json::Value::Object(video.metadata.clone()),
        json!({"trigger": "motion", "source_host": ""})
    );
    let bytes = std::fs::read(&record.path).unwrap();
    assert_eq!(&bytes[4..8], b"ftyp");
    assert_eq!(record.size_bytes, bytes.len() as i64);
    let thumb = node.aliased("media", record.id, "thumbnail");
    assert_eq!(thumb.parent_id.as_deref(), Some(video.artifact_id.as_str()));
    assert!(thumb.metadata.is_empty());
    assert_eq!(thumb.mime_type, "image/jpeg");
    // The workspace is given back, files and all.
    assert_eq!(node.workspaces(), 0);
    assert!(node.workspace_dirs().is_empty());
    assert_eq!(files_under(&node.paths.media_dir()), 0);
    assert!(recorder.stop(CAMERA).unwrap().is_none());
}

#[test]
fn a_recording_for_a_peer_needs_that_peer_s_node_id() {
    if !have_ffmpeg() {
        return;
    }
    let node = Node::new(320, 180);
    node.apply_policy();
    let recorder = node.recorder();
    let buffer = node.manager.get_buffer(CAMERA).unwrap();
    let for_peer = |origin_node_id: Option<&str>| StartOptions {
        fps: 10,
        buffer: Some(buffer.clone()),
        media_camera_id: Some(CAMERA.into()),
        source_host: "cam.tail1.ts.net".into(),
        origin_node_id: origin_node_id.map(str::to_string),
        ..Default::default()
    };
    // A name is not an identity: the policy places content by node id.
    for missing in [None, Some("")] {
        let refused = recorder.start("cam|/dev/video0", for_peer(missing)).unwrap_err();
        assert_eq!(refusal(&refused), Some("source_identity_unavailable"));
    }
    assert!(!recorder.is_recording("cam|/dev/video0"));
    let origin = "6c0f2a50-56a5-4c1c-9d0b-3a1f6a2d9b11";
    assert!(recorder.start("cam|/dev/video0", for_peer(Some(origin))).unwrap());
    std::thread::sleep(Duration::from_millis(1200));
    let record = recorder.stop("cam|/dev/video0").unwrap().expect("a clip");
    assert_eq!(
        (record.camera_id.as_str(), record.source_host.as_str()),
        (CAMERA, "cam.tail1.ts.net")
    );
    for artifact in node.artifacts() {
        assert_eq!(artifact.origin_node_id, origin, "{:?}", artifact.kind);
        assert_eq!(artifact.owner_node_id, node.storage.node_id);
        assert_eq!(artifact.camera_id, CAMERA);
    }
    let video = node.aliased("media", record.id, "file");
    assert_eq!(video.metadata["source_host"], "cam.tail1.ts.net");
}

#[test]
fn a_recording_that_may_not_use_scratch_space_is_refused_before_it_starts() {
    let node = Node::new(320, 180);
    node.apply_policy();
    let mut policy = node.storage.get_policy().unwrap();
    policy.workspace_max_bytes = 0;
    node.storage.set_policy(&policy, None).unwrap();
    let recorder = node.recorder();
    let refused =
        recorder.start(CAMERA, StartOptions { fps: 10, ..Default::default() }).unwrap_err();
    assert_eq!(refusal(&refused), Some("workspace_forbidden"));
    assert!(!recorder.is_recording(CAMERA));
    assert_eq!(node.workspaces(), 0);
}

#[test]
fn a_recording_that_outgrows_its_workspace_stops_writing() {
    if !have_ffmpeg() {
        return;
    }
    let node = Node::new(320, 180);
    node.apply_policy();
    let mut policy = node.storage.get_policy().unwrap();
    // A share smaller than one uncompressed frame: the first is refused.
    policy.workspace_max_bytes = 4 * 100_000;
    node.storage.set_policy(&policy, None).unwrap();
    let recorder = node.recorder();
    assert!(recorder.start(CAMERA, StartOptions { fps: 10, ..Default::default() }).unwrap());
    let reason = wait_for("the session to say why it stopped", || {
        Some(recorder.session_error(CAMERA)).filter(|error| !error.is_empty())
    });
    assert_eq!(reason, "The job's temporary workspace budget is exhausted");
    // Nothing playable was written, so there is no clip and nothing is kept.
    assert!(recorder.stop(CAMERA).unwrap().is_none());
    assert_eq!(node.workspaces(), 0);
    assert_eq!(node.store.count_media().unwrap(), 0);
    assert!(node.artifacts().is_empty());
}

#[test]
fn a_clip_whose_destination_filled_up_is_kept_in_its_workspace() {
    if !have_ffmpeg() {
        return;
    }
    let node = Node::new(320, 180);
    node.apply_policy();
    // Nothing is known to be too big when recording starts.
    node.location("small", 1000);
    let recorder = node.recorder();
    assert!(recorder.start(CAMERA, StartOptions { fps: 10, ..Default::default() }).unwrap());
    std::thread::sleep(Duration::from_millis(1200));
    let refused = recorder.stop(CAMERA).unwrap_err();
    assert_eq!(refusal(&refused), Some("quota_exceeded"));
    assert!(!recorder.is_recording(CAMERA));
    assert_eq!(node.store.count_media().unwrap(), 0);
    // The footage is not thrown away: the clip and its reservation stay.
    assert_eq!(node.workspaces(), 1);
    let kept: Vec<_> = node
        .workspace_dirs()
        .into_iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|entry| entry.path())
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(&std::fs::read(&kept[0]).unwrap()[4..8], b"ftyp");
}

// -- timelapses ----------------------------------------------------------------------

fn quick(max_frames: i64) -> TimelapseStart {
    TimelapseStart {
        interval_seconds: Some(0.1),
        output_fps: Some(10),
        max_frames: Some(max_frames),
        auto_smooth: Some(false),
        ..Default::default()
    }
}

fn state_of(service: &TimelapseService, id: i64) -> String {
    service.get(id).unwrap().state
}

#[test]
fn a_timelapse_under_a_policy_is_frames_a_video_and_a_thumbnail() {
    if !have_ffmpeg() {
        return;
    }
    let node = Node::new(320, 180);
    let location = node.apply_policy();
    let service = node.timelapses();
    let started = service.start(CAMERA, quick(3)).unwrap().unwrap();
    let id = started.id;
    // The stills are captured into the job's own folder.
    let workspace = node.paths.data_dir().join("storage-workspace");
    assert!(within(&started.frames_dir, &workspace), "{}", started.frames_dir);
    assert!(!node.paths.timelapse_dir().join(id.to_string()).exists());
    wait_for("the capture to finish and encode", || {
        (state_of(&service, id) == "complete").then_some(())
    });
    let done = service.get(id).unwrap();
    assert_eq!((done.frames_captured, done.width, done.height), (3, 320, 180));
    assert!(within(done.video_path.as_deref().unwrap(), &location));
    assert!(within(done.thumb_path.as_deref().unwrap(), &location));
    assert_eq!(
        node.variants("timelapse", id),
        ["frame/000000", "frame/000001", "frame/000002", "thumbnail", "video"]
    );
    let frame = node.aliased("timelapse", id, "frame/000001");
    assert_eq!((frame.kind, frame.mime_type.as_str()), (ContentKind::TimelapseFrame, "image/jpeg"));
    assert_eq!(frame.metadata.keys().collect::<Vec<_>>(), ["timelapse_id", "frame_index"]);
    assert_eq!(
        serde_json::Value::Object(frame.metadata.clone()),
        json!({"timelapse_id": id, "frame_index": 1})
    );
    let video = node.aliased("timelapse", id, "video");
    assert_eq!((video.kind, video.mime_type.as_str()), (ContentKind::TimelapseVideo, "video/mp4"));
    assert_eq!(serde_json::Value::Object(video.metadata.clone()), json!({"timelapse_id": id}));
    assert_eq!(done.size_bytes, video.size_bytes);
    let thumb = node.aliased("timelapse", id, "thumbnail");
    assert_eq!(thumb.parent_id.as_deref(), Some(video.artifact_id.as_str()));
    assert!(thumb.metadata.is_empty());
    // Encoding is over, so the workspace is given back. The stills live on
    // in the catalog.
    wait_for("the workspace to be released", || (node.workspaces() == 0).then_some(()));
    assert!(!Path::new(&done.frames_dir).exists());

    // Smoothing fetches the stills back from the catalog into a new job.
    let options = SmoothOptions {
        target_fps: Some(20),
        interpolate: Some(false),
        quality: Some("standard".into()),
        ..Default::default()
    };
    assert_eq!(service.smooth(id, options).unwrap().unwrap().smooth_state, "processing");
    wait_for("smoothing", || (service.get(id).unwrap().smooth_state != "processing").then_some(()));
    let smoothed = service.get(id).unwrap();
    assert_eq!(smoothed.smooth_state, "complete");
    assert!(within(smoothed.smooth_path.as_deref().unwrap(), &location));
    let smooth = node.aliased("timelapse", id, "smooth");
    assert_eq!(smooth.kind, ContentKind::TimelapseSmooth);
    assert_eq!(smoothed.smooth_size_bytes, smooth.size_bytes);
    wait_for("the workspace to be released", || (node.workspaces() == 0).then_some(()));

    // Encoding again replaces what the names point at.
    assert_eq!(service.encode(id).unwrap().unwrap().state, "encoding");
    wait_for("the second encode", || (state_of(&service, id) == "complete").then_some(()));
    assert_ne!(node.aliased("timelapse", id, "video").artifact_id, video.artifact_id);
    wait_for("the workspace to be released", || (node.workspaces() == 0).then_some(()));

    // Deleting goes through the catalog.
    assert!(service.delete(id).unwrap());
    assert!(node.store.get_timelapse(id).unwrap().is_none());
    assert_eq!(node.aliased("timelapse", id, "frame/000000").state, ArtifactState::Deleted);
    assert_eq!(node.aliased("timelapse", id, "video").state, ArtifactState::Deleted);
    assert!(!service.delete(id).unwrap());
}

#[test]
fn an_interrupted_timelapse_is_encoded_from_its_cataloged_frames() {
    if !have_ffmpeg() {
        return;
    }
    let node = Node::new(320, 180);
    let location = node.apply_policy();
    let id = {
        let service = node.timelapses();
        let id = service.start(CAMERA, quick(0)).unwrap().unwrap().id;
        wait_for("frames", || (service.get(id).unwrap().frames_captured >= 3).then_some(()));
        // The server stops with the capture running.
        service.shutdown();
        id
    };
    node.store.interrupt_active_timelapses().unwrap();
    // A new run of the server knows nothing of the job that captured them.
    let service = node.timelapses();
    assert_eq!(state_of(&service, id), "interrupted");
    let captured = node.variants("timelapse", id).len();
    assert!(captured >= 3);
    assert_eq!(service.encode(id).unwrap().unwrap().state, "encoding");
    wait_for("the encode", || (state_of(&service, id) == "complete").then_some(()));
    let done = service.get(id).unwrap();
    assert_eq!(done.frames_captured, captured as i64);
    assert!(within(done.video_path.as_deref().unwrap(), &location));
    wait_for("the encode's workspace to be released", || {
        (!Path::new(&done.frames_dir).exists()).then_some(())
    });
    // A capture that is never encoded still has its workspace on record:
    // the row names it, and deleting the timelapse gives it back.
    let other = service.start(CAMERA, quick(0)).unwrap().unwrap().id;
    wait_for("frames", || (service.get(other).unwrap().frames_captured >= 1).then_some(()));
    service.shutdown();
    let service = node.timelapses();
    let before = node.workspaces();
    let kept = PathBuf::from(service.get(other).unwrap().frames_dir);
    assert!(kept.is_dir());
    assert!(service.delete(other).unwrap());
    assert_eq!(node.workspaces(), before - 1);
    assert!(!kept.exists());
    assert!(service.delete(id).unwrap());
}

#[test]
fn a_timelapse_from_before_the_policy_is_encoded_in_a_workspace() {
    if !have_ffmpeg() {
        return;
    }
    let node = Node::new(320, 180);
    let service = node.timelapses();
    let id = service.start(CAMERA, quick(3)).unwrap().unwrap().id;
    wait_for("the capture to finish and encode", || {
        (state_of(&service, id) == "complete").then_some(())
    });
    let plain = service.get(id).unwrap();
    let frames = PathBuf::from(&plain.frames_dir);
    assert!(within(&plain.frames_dir, &node.paths.timelapse_dir()));
    assert!(node.variants("timelapse", id).is_empty());

    let location = node.apply_policy();
    // The server is started again with the policy in force.
    let service = node.timelapses();
    assert_eq!(service.encode(id).unwrap().unwrap().state, "encoding");
    wait_for("the encode", || (state_of(&service, id) == "complete").then_some(()));
    // The new video is an artifact; the old stills are not, and are copied
    // into the job rather than encoded where they lie.
    assert_eq!(node.variants("timelapse", id), ["thumbnail", "video"]);
    assert!(within(service.get(id).unwrap().video_path.as_deref().unwrap(), &location));
    assert_eq!(std::fs::read_dir(&frames).unwrap().count(), 3, "the stills are left alone");
    wait_for("the workspace to be released", || (node.workspaces() == 0).then_some(()));
}

#[test]
fn a_timelapse_started_before_the_policy_finishes_as_plain_files() {
    if !have_ffmpeg() {
        return;
    }
    let node = Node::new(320, 180);
    let service = node.timelapses();
    let id = service.start(CAMERA, quick(0)).unwrap().unwrap().id;
    wait_for("frames", || (service.get(id).unwrap().frames_captured >= 2).then_some(()));
    node.apply_policy();
    assert_eq!(service.stop(id).unwrap().unwrap().state, "encoding");
    wait_for("the encode", || (state_of(&service, id) == "complete").then_some(()));
    let done = service.get(id).unwrap();
    assert!(within(done.video_path.as_deref().unwrap(), &node.paths.timelapse_dir()));
    assert!(node.artifacts().is_empty());
    delete_when_idle(&service, id);
}

#[test]
fn a_capture_whose_frames_cannot_be_kept_gives_up() {
    let node = Node::new(320, 180);
    node.apply_policy();
    // A workspace is admitted without a size; each frame is then refused.
    node.location("small", 1000);
    let service = node.timelapses();
    let id = service.start(CAMERA, quick(0)).unwrap().unwrap().id;
    wait_for("the capture to give up", || (state_of(&service, id) == "error").then_some(()));
    assert_eq!(service.get(id).unwrap().frames_captured, 0);
    assert!(node.variants("timelapse", id).is_empty(), "no frame was kept");
    delete_when_idle(&service, id);
    assert_eq!(node.workspaces(), 0);
}

#[test]
fn a_timelapse_for_a_peer_needs_that_peer_s_node_id() {
    let node = Node::new(320, 180);
    node.apply_policy();
    let service = node.timelapses();
    let for_peer = |origin_node_id: Option<&str>| TimelapseStart {
        source_host: "cam".into(),
        buffer: node.manager.get_buffer(CAMERA),
        origin_node_id: origin_node_id.map(str::to_string),
        ..quick(2)
    };
    let refused = service.start(CAMERA, for_peer(None)).unwrap_err();
    assert_eq!(refusal(&refused), Some("source_identity_unavailable"));
    assert!(node.store.list_timelapses(None, 10, 0).unwrap().is_empty());
    let origin = "6c0f2a50-56a5-4c1c-9d0b-3a1f6a2d9b11";
    let id = service.start(CAMERA, for_peer(Some(origin))).unwrap().unwrap().id;
    wait_for("a frame", || (!node.variants("timelapse", id).is_empty()).then_some(()));
    assert_eq!(node.aliased("timelapse", id, "frame/000000").origin_node_id, origin);
    wait_for("the capture to end", || (state_of(&service, id) != "capturing").then_some(()));
    wait_for("the encode to end", || (state_of(&service, id) != "encoding").then_some(()));
    delete_when_idle(&service, id);
}

#[test]
fn a_protected_timelapse_is_not_deleted() {
    if !have_ffmpeg() {
        return;
    }
    let node = Node::new(320, 180);
    node.apply_policy();
    let service = node.timelapses();
    let id = service.start(CAMERA, quick(2)).unwrap().unwrap().id;
    wait_for("the capture to finish and encode", || {
        (state_of(&service, id) == "complete").then_some(())
    });
    wait_for("the workspace to be released", || (node.workspaces() == 0).then_some(()));
    let video = node.aliased("timelapse", id, "video");
    let protect = RetentionPolicy { protect: true, ..RetentionPolicy::default() };
    node.storage.set_retention(&video.artifact_id, &protect).unwrap();
    // Nothing of it goes while one part may not: the row stays, and so does
    // every artifact.
    assert!(!service.delete(id).unwrap());
    assert!(node.store.get_timelapse(id).unwrap().is_some());
    assert_eq!(node.aliased("timelapse", id, "frame/000000").state, ArtifactState::Committed);
    node.storage.set_retention(&video.artifact_id, &RetentionPolicy::default()).unwrap();
    assert!(service.delete(id).unwrap());
}
