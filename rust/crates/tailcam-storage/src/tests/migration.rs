//! Reviewed migrations use isolated SQLite and files; no hardware or peer
//! services. Ported from `tests/test_storage_migration.py`.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::params;

use super::{code, Node};
use crate::error::{Error, Result};
use crate::locations::{LocationChange, Registration};
use crate::migration::{indexed_artifact_id, MigrationService, PreviewPlan};
use crate::models::{Artifact, ContentKind, DestinationRef, StorageLocation};
use crate::service::{ArtifactOptions, Event};

struct Fixture {
    node: Node,
    service: Arc<MigrationService>,
    source: StorageLocation,
    target: StorageLocation,
    destination: DestinationRef,
}

fn open(node: &Node) -> Arc<MigrationService> {
    let service = Arc::new(MigrationService::new(node.service.clone(), None).unwrap());
    // Most tests run the real worker loop on the test thread, making
    // persistence boundaries exact.
    service.manual_worker.store(true, Ordering::Relaxed);
    service
}

fn fixture() -> Fixture {
    let node = Node::new("migration");
    let source = node.service.locations.describe(None).unwrap();
    let target = node
        .service
        .register_location(
            node.scratch.path("target").to_str().unwrap(),
            &Registration { create: true, make_default: false, ..Registration::default() },
        )
        .unwrap();
    let destination =
        DestinationRef::new(node.service.node_id.clone(), Some(target.location_id.clone()));
    let service = open(&node);
    Fixture { node, service, source, target, destination }
}

impl Fixture {
    fn add(&self, payload: &[u8]) -> (Artifact, PathBuf) {
        let artifact = self
            .node
            .service
            .put_bytes(ContentKind::Snapshot, payload, None, &ArtifactOptions::default())
            .unwrap();
        let path = self.node.service.resolve(&artifact.artifact_id).unwrap();
        (artifact, path)
    }

    fn preview(&self, remove_source: bool) -> Result<PreviewPlan> {
        self.service.preview(&self.source.location_id, &self.destination, None, remove_source)
    }

    fn state(&self, id: &str) -> String {
        self.service.get(id).unwrap().state
    }

    fn located(&self, artifact: &Artifact) -> Option<String> {
        self.node.service.catalog.get(&artifact.artifact_id).unwrap().unwrap().location_id
    }

    fn sql(&self, statement: &str, values: &[&dyn rusqlite::ToSql]) -> i64 {
        self.node
            .service
            .catalog
            .with(|conn| {
                conn.execute(statement, values)?;
                Ok(conn.last_insert_rowid())
            })
            .unwrap()
    }

    fn timelapse(&self, video: &Path, state: &str) -> i64 {
        self.sql(
            "INSERT INTO timelapses(camera_id,name,state,interval_seconds,output_fps,\
             created_ts,start_ts,frames_dir,video_path) VALUES('cam','fixture',?1,1,30,1,1,'',?2)",
            params![state, video.to_str().unwrap()],
        )
    }
}

const PAYLOAD: &[u8] = b"reviewed payload";

fn files(roots: &[&str]) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for root in roots {
        for entry in std::fs::read_dir(root).unwrap().flatten() {
            if entry.path().is_file() {
                found.push((entry.path(), std::fs::read(entry.path()).unwrap()));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn preview_does_not_copy_move_or_expose_private_manifest() {
    let fixture = fixture();
    let (artifact, source) = fixture.add(PAYLOAD);
    let roots = [fixture.source.path.as_str(), fixture.target.path.as_str()];
    let before = files(&roots);
    let plan = fixture.preview(false).unwrap();
    assert_eq!(files(&roots), before);
    assert!(source.exists());
    assert!(plan.can_start && plan.item_count == 1);
    assert_eq!(plan.items[0].artifact_id, artifact.artifact_id);
    assert_eq!((plan.items[0].action.as_str(), plan.total_bytes), ("copy", PAYLOAD.len() as i64));
    // What a caller sees has no manifest and no mount identities.
    let shown = serde_json::to_value(&plan).unwrap();
    let keys: Vec<&str> = shown.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "preview_id",
            "expires_at",
            "source_location_id",
            "destination",
            "remove_source",
            "item_count",
            "total_bytes",
            "can_start",
            "blockers",
            "items",
        ]
    );
    assert!(!shown.to_string().contains(source.to_str().unwrap()));
    assert!(shown["items"][0].get("reason").is_none());
    assert!(fixture.service.list().unwrap().is_empty());
    // The same location on both sides is not a migration.
    let same = DestinationRef::new(
        fixture.node.service.node_id.clone(),
        Some(fixture.source.location_id.clone()),
    );
    assert_eq!(
        code(fixture.service.preview(&fixture.source.location_id, &same, None, false)),
        "same_location"
    );
    // A filter by kind leaves other content out of the plan.
    let only_recordings = fixture.service.preview(
        &fixture.source.location_id,
        &fixture.destination,
        Some(&[ContentKind::Recording]),
        false,
    );
    let only_recordings = only_recordings.unwrap();
    assert_eq!(only_recordings.item_count, 0);
    assert_eq!(only_recordings.blockers, ["No eligible committed content in this location"]);
}

#[test]
fn default_destination_resolved_and_frozen_in_preview() {
    let fixture = fixture();
    fixture.add(PAYLOAD);
    let make_default = |location: &StorageLocation| {
        fixture
            .node
            .service
            .locations
            .update(
                &location.location_id,
                &LocationChange { make_default: Some(true), ..Default::default() },
            )
            .unwrap();
    };
    make_default(&fixture.target);
    let plan = fixture
        .service
        .preview(
            &fixture.source.location_id,
            &DestinationRef::node(fixture.node.service.node_id.clone()),
            None,
            false,
        )
        .unwrap();
    assert_eq!(plan.destination.location_id.as_deref(), Some(fixture.target.location_id.as_str()));
    // The default changes after review; the plan keeps the reviewed target.
    make_default(&fixture.source);
    fixture.service.start(&plan.preview_id).unwrap();
    fixture.service.run();
    assert_eq!(fixture.state(&plan.preview_id), "completed");
}

#[test]
fn reviewed_copy_and_move_keep_uuid_and_commit_verified_destination() {
    for remove_source in [false, true] {
        let fixture = fixture();
        let (artifact, source) = fixture.add(PAYLOAD);
        let catalog = &fixture.node.service.catalog;
        catalog.alias("media", "12", "file", &artifact.artifact_id).unwrap();
        let plan = fixture.preview(remove_source).unwrap();
        let first = fixture.service.start(&plan.preview_id).unwrap();
        assert_eq!(
            (first.state.as_str(), first.detail.as_str()),
            ("queued", "Reviewed copy queued")
        );
        assert!(first.can_cancel && !first.can_resume);
        // Submitting twice is the same job.
        assert_eq!(
            fixture.service.start(&plan.preview_id).unwrap().migration_id,
            first.migration_id
        );
        fixture.service.run();
        let job = fixture.service.get(&first.migration_id).unwrap();
        assert_eq!((job.state.as_str(), job.completed_items), ("completed", 1));
        assert_eq!(job.bytes_done, PAYLOAD.len() as i64);
        assert!(!job.can_cancel && !job.can_resume);
        let saved = catalog.get(&artifact.artifact_id).unwrap().unwrap();
        assert_eq!(saved.location_id.as_deref(), Some(fixture.target.location_id.as_str()));
        assert_eq!(
            std::fs::read(fixture.node.service.resolve(&saved.artifact_id).unwrap()).unwrap(),
            PAYLOAD
        );
        assert_eq!(source.exists(), !remove_source);
        let aliased = catalog.resolve_alias("media", "12", "file").unwrap().unwrap();
        assert_eq!(aliased.artifact_id, saved.artifact_id);
        assert_eq!(fixture.service.list().unwrap().len(), 1);
        // A completed job stays completed.
        assert_eq!(fixture.service.cancel(&first.migration_id).unwrap().state, "completed");
        assert_eq!(code(fixture.service.resume(&first.migration_id)), "migration_active");
    }
}

#[test]
fn stale_or_expired_preview_never_enqueues() {
    for change in ["bytes", "missing", "expired", "target_mount", "source_mount"] {
        let fixture = fixture();
        let (_, source) = fixture.add(PAYLOAD);
        let plan = fixture.preview(true).unwrap();
        match change {
            "bytes" => std::fs::write(&source, b"replacement bytes").unwrap(),
            "missing" => std::fs::remove_file(&source).unwrap(),
            "expired" => {
                let mut private = fixture.service.load_preview(&plan.preview_id).unwrap();
                private.expires_at = 0.0;
                fixture.service.save_preview(&private).unwrap();
            }
            _ => {
                let root = PathBuf::from(if change == "target_mount" {
                    &fixture.target.path
                } else {
                    &fixture.source.path
                });
                let mut renamed = root.clone().into_os_string();
                renamed.push("-unmounted");
                std::fs::rename(&root, renamed).unwrap();
            }
        }
        let refused = fixture.service.start(&plan.preview_id);
        assert!(matches!(refused, Err(Error::Storage(_))), "{change}: {refused:?}");
        assert!(fixture.service.list().unwrap().is_empty(), "{change}");
    }
    let fixture = fixture();
    assert_eq!(code(fixture.service.start(&uuid::Uuid::new_v4().to_string())), "migration_missing");
    assert_eq!(code(fixture.service.get(&uuid::Uuid::new_v4().to_string())), "migration_missing");
}

#[test]
fn restart_preserves_private_reviewed_plan_and_pauses_queued_work() {
    let fixture = fixture();
    let (_, source) = fixture.add(PAYLOAD);
    let plan = fixture.preview(true).unwrap();
    fixture.service.start(&plan.preview_id).unwrap();
    let restarted = open(&fixture.node);
    let private = restarted.load_job(&plan.preview_id).unwrap();
    assert_eq!(private.manifest[0].path, source.to_str().unwrap());
    assert_eq!(private.source_identity.location_id, fixture.source.location_id);
    assert_eq!(private.target_identity.location_id, fixture.target.location_id);
    // Resumption is explicit: a restart never carries on deleting by itself.
    let paused = restarted.get(&plan.preview_id).unwrap();
    assert_eq!(
        (paused.state.as_str(), paused.detail.as_str()),
        ("paused", "Interrupted; resume the reviewed plan")
    );
    assert!(source.exists());
    restarted.run();
    assert!(source.exists());
    assert_eq!(restarted.resume(&plan.preview_id).unwrap().state, "queued");
    restarted.run();
    assert_eq!(restarted.get(&plan.preview_id).unwrap().state, "completed");
    assert!(!source.exists());
}

#[test]
fn resume_reconciles_a_destination_that_committed_before_progress_was_saved() {
    let fixture = fixture();
    let (artifact, source) = fixture.add(PAYLOAD);
    let plan = fixture.preview(true).unwrap();
    fixture.service.start(&plan.preview_id).unwrap();
    // The transfer completes and removes the source, and then the job fails
    // before recording that the item is done.
    *fixture.service.transfer_hook.lock() = Some(Arc::new(|transfer| {
        transfer()?;
        Err(Error::Io(std::io::Error::other("simulated journal interruption")))
    }));
    fixture.service.run();
    assert!(!source.exists());
    assert_eq!(fixture.located(&artifact), Some(fixture.target.location_id.clone()));
    let failed = fixture.service.get(&plan.preview_id).unwrap();
    assert_eq!((failed.state.as_str(), failed.completed_items), ("failed", 0));
    let restarted = open(&fixture.node);
    restarted.resume(&plan.preview_id).unwrap();
    restarted.run();
    let done = restarted.get(&plan.preview_id).unwrap();
    assert_eq!((done.state.as_str(), done.completed_items), ("completed", 1));
}

#[test]
fn cancel_during_transfer_preserved_and_resume_waits_for_worker() {
    let fixture = fixture();
    fixture.add(b"first");
    fixture.add(b"second");
    let plan = fixture.preview(true).unwrap();
    let (entered, finish) = (Arc::new(Event::default()), Arc::new(Event::default()));
    let (entered_in, finish_in) = (entered.clone(), finish.clone());
    *fixture.service.transfer_hook.lock() = Some(Arc::new(move |transfer| {
        entered_in.set();
        assert!(finish_in.wait(Duration::from_secs(5)));
        transfer()
    }));
    fixture.service.start(&plan.preview_id).unwrap();
    let service = fixture.service.clone();
    let worker = std::thread::spawn(move || service.run());
    assert!(entered.wait(Duration::from_secs(5)));
    let cancelled = fixture.service.cancel(&plan.preview_id).unwrap();
    assert_eq!(cancelled.state, "cancelled");
    assert!(!cancelled.can_resume);
    assert_eq!(code(fixture.service.resume(&plan.preview_id)), "migration_active");
    finish.set();
    worker.join().unwrap();
    // The file in flight finished and was recorded; the cancellation stood.
    let stopped = fixture.service.get(&plan.preview_id).unwrap();
    assert_eq!((stopped.state.as_str(), stopped.completed_items), ("cancelled", 1));
    assert!(stopped.can_resume);
    fixture.service.resume(&plan.preview_id).unwrap();
    fixture.service.run();
    assert_eq!(fixture.service.get(&plan.preview_id).unwrap().completed_items, 2);
}

#[test]
fn a_started_job_runs_on_its_own_worker() {
    let fixture = fixture();
    fixture.add(PAYLOAD);
    let plan = fixture.preview(false).unwrap();
    fixture.service.manual_worker.store(false, Ordering::Relaxed);
    fixture.service.start(&plan.preview_id).unwrap();
    // Generous, and one each: a loaded CI machine can take seconds to start
    // a thread and sync a file, and the second worker must not inherit what
    // is left of the first one's time.
    let patience = Duration::from_secs(60);
    let deadline = std::time::Instant::now() + patience;
    while fixture.state(&plan.preview_id) != "completed" {
        assert!(std::time::Instant::now() < deadline, "worker did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The worker retired; a later job gets a new one.
    fixture.add(b"another");
    let next = fixture.preview(false).unwrap();
    fixture.service.start(&next.preview_id).unwrap();
    let deadline = std::time::Instant::now() + patience;
    while fixture.state(&next.preview_id) != "completed" {
        assert!(std::time::Instant::now() < deadline, "second worker did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
    fixture.service.shutdown();
}

#[test]
fn unexpected_transfer_exception_is_durable_and_sanitized() {
    let fixture = fixture();
    let (_, source) = fixture.add(PAYLOAD);
    let plan = fixture.preview(true).unwrap();
    fixture.service.start(&plan.preview_id).unwrap();
    *fixture.service.transfer_hook.lock() = Some(Arc::new(|_| {
        Err(Error::Internal("https://secret:token@private.example/internal-path".to_string()))
    }));
    fixture.service.run();
    let job = fixture.service.get(&plan.preview_id).unwrap();
    assert!(job.state == "failed" && job.can_resume);
    let stored =
        serde_json::to_string(&fixture.service.load_job(&plan.preview_id).unwrap()).unwrap();
    assert!(!stored.contains("token") && !stored.contains("private.example"));
    assert_eq!(std::fs::read(&source).unwrap(), PAYLOAD);
    // A panic inside the transfer is recorded the same way.
    *fixture.service.transfer_hook.lock() = Some(Arc::new(|_| panic!("simulated bug")));
    fixture.service.resume(&plan.preview_id).unwrap();
    fixture.service.run();
    assert_eq!(fixture.state(&plan.preview_id), "failed");
    assert!(fixture.service.get(&plan.preview_id).unwrap().can_resume);
}

#[test]
fn active_producer_is_excluded_even_when_already_aliased() {
    let fixture = fixture();
    let (artifact, source) = fixture.add(PAYLOAD);
    let identifier = fixture.timelapse(&source, "capturing");
    let catalog = &fixture.node.service.catalog;
    catalog.alias("timelapse", &identifier.to_string(), "video", &artifact.artifact_id).unwrap();
    let plan = fixture.preview(false).unwrap();
    assert!(plan.item_count == 0 && !plan.can_start);
    assert!(plan.items.iter().any(|item| item.reason.as_deref() == Some("active output")));
    assert!(source.exists());
}

#[test]
fn producer_becoming_active_after_preview_blocks_start() {
    let fixture = fixture();
    let (artifact, source) = fixture.add(PAYLOAD);
    let identifier = fixture.timelapse(&source, "completed");
    let catalog = &fixture.node.service.catalog;
    catalog.alias("timelapse", &identifier.to_string(), "video", &artifact.artifact_id).unwrap();
    let plan = fixture.preview(false).unwrap();
    fixture.sql("UPDATE timelapses SET state='encoding' WHERE id=?1", params![identifier]);
    assert_eq!(code(fixture.service.start(&plan.preview_id)), "preview_stale");
    assert!(source.exists());
    assert!(fixture.service.list().unwrap().is_empty());
}

#[test]
fn legacy_index_uses_real_store_columns_and_does_not_move_files() {
    let fixture = fixture();
    let root = PathBuf::from(&fixture.source.path);
    let files: Vec<PathBuf> = (0..10).map(|i| root.join(format!("legacy-{i}.jpg"))).collect();
    for path in &files {
        std::fs::write(path, b"legacy").unwrap();
    }
    let frames = root.join("frames");
    std::fs::create_dir(&frames).unwrap();
    std::fs::write(frames.join("000001.jpg"), b"frame").unwrap();
    std::fs::write(frames.join("notes.txt"), b"not a frame").unwrap();
    let text = |index: usize| files[index].to_str().unwrap().to_string();
    fixture.sql(
        "INSERT INTO media(camera_id,media_type,path,thumbnail,created_ts) VALUES('cam','snapshot',?1,?2,1)",
        params![text(0), text(1)],
    );
    let timelapse = fixture.sql(
        "INSERT INTO timelapses(camera_id,name,state,interval_seconds,output_fps,\
         created_ts,start_ts,frames_dir,video_path,smooth_path,thumb_path) \
         VALUES('cam','fixture','completed',1,30,1,1,?1,?2,?3,?4)",
        params![frames.to_str().unwrap(), text(2), text(3), text(4)],
    );
    fixture.sql(
        "INSERT INTO dataset_samples(dataset_id,path,thumb,created_ts) VALUES(1,?1,?2,1)",
        params![text(5), text(6)],
    );
    fixture.sql(
        "INSERT INTO motion_events(camera_id,start_ts,end_ts,thumb_path) VALUES('cam',1,2,?1)",
        params![text(7)],
    );
    fixture.sql(
        "INSERT INTO models(name,path,created_ts,active) VALUES('fixture',?1,1,0)",
        params![text(8)],
    );
    let plan = fixture.preview(false).unwrap();
    assert_eq!(plan.item_count, 10);
    assert!(files.iter().all(|path| path.exists()));
    let kinds: Vec<&str> = plan.items.iter().map(|item| item.kind.as_str()).collect();
    for kind in [
        "snapshot",
        "thumbnail",
        "timelapse_video",
        "timelapse_smooth",
        "timelapse_frame",
        "training_sample",
        "analysis_evidence",
        "model_output",
    ] {
        assert!(kinds.contains(&kind), "{kind}");
    }
    // Each file is catalogued in place, under the id Python derives for it,
    // and the old names resolve to it.
    let catalog = &fixture.node.service.catalog;
    let frame = catalog
        .resolve_alias("timelapse", &timelapse.to_string(), "frame/000001")
        .unwrap()
        .unwrap();
    assert_eq!(
        frame.artifact_id,
        indexed_artifact_id(
            &fixture.node.service.node_id,
            "timelapse",
            &timelapse.to_string(),
            "frame/000001"
        )
    );
    assert_eq!(
        (frame.kind, frame.mime_type.as_str(), frame.created_at),
        (ContentKind::TimelapseFrame, "image/jpeg", 1.0)
    );
    assert_eq!(frame.metadata["legacy_variant"], "frame/000001");
    assert_eq!(
        fixture.node.service.resolve(&frame.artifact_id).unwrap(),
        frames.join("000001.jpg")
    );
    let model = catalog.resolve_alias("model", "1", "file").unwrap().unwrap();
    assert_eq!(model.mime_type, "image/jpeg"); // the fixture's "model" is a .jpg
                                               // Indexing again finds everything already catalogued.
    assert_eq!(fixture.preview(false).unwrap().item_count, 10);
}

#[cfg(unix)]
#[test]
fn symlink_sources_are_excluded_without_touching_external_bytes() {
    for nested in [false, true] {
        let fixture = fixture();
        let (artifact, source) = fixture.add(PAYLOAD);
        let outside = fixture.node.scratch.path("outside");
        std::fs::create_dir(&outside).unwrap();
        let replacement = outside.join(source.file_name().unwrap());
        std::fs::write(&replacement, b"external private bytes").unwrap();
        if nested {
            let folder = PathBuf::from(&fixture.source.path).join("link");
            std::os::unix::fs::symlink(&outside, &folder).unwrap();
            let through_link = folder.join(source.file_name().unwrap());
            fixture
                .node
                .service
                .catalog
                .save(&artifact, Some(through_link.to_str().unwrap()), None)
                .unwrap();
        } else {
            std::fs::remove_file(&source).unwrap();
            std::os::unix::fs::symlink(&replacement, &source).unwrap();
        }
        let plan = fixture.preview(true).unwrap();
        assert!(plan.item_count == 0 && !plan.can_start, "nested={nested}");
        assert_eq!(plan.items[0].reason.as_deref(), Some("file changed or unavailable"));
        assert_eq!(std::fs::read(&replacement).unwrap(), b"external private bytes");
    }
}

#[test]
fn missing_mount_preview_never_recreates_source() {
    let fixture = fixture();
    fixture.add(PAYLOAD);
    let root = PathBuf::from(&fixture.source.path);
    std::fs::rename(&root, root.with_file_name("detached-source")).unwrap();
    assert_eq!(code(fixture.preview(false)), "mount_missing");
    assert!(!root.exists());
}

#[test]
fn move_cleans_only_the_reviewed_source_and_retains_other_replicas() {
    let fixture = fixture();
    let (artifact, original) = fixture.add(PAYLOAD);
    let storage = &fixture.node.service;
    // Copy B -> A, then review moving A -> C. B was never approved for cleanup.
    let copied = storage
        .transfer_artifact(&artifact.artifact_id, &fixture.destination, false, None)
        .unwrap();
    let source_a = storage.resolve(&copied.artifact_id).unwrap();
    let third = storage
        .register_location(
            fixture.node.scratch.path("third").to_str().unwrap(),
            &Registration { create: true, make_default: false, ..Registration::default() },
        )
        .unwrap();
    let plan = fixture
        .service
        .preview(
            &fixture.target.location_id,
            &DestinationRef::new(storage.node_id.clone(), Some(third.location_id.clone())),
            None,
            true,
        )
        .unwrap();
    fixture.service.start(&plan.preview_id).unwrap();
    fixture.service.run();
    assert_eq!(fixture.state(&plan.preview_id), "completed");
    assert!(!source_a.exists());
    assert_eq!(std::fs::read(&original).unwrap(), PAYLOAD);
    assert_eq!(std::fs::read(storage.resolve(&artifact.artifact_id).unwrap()).unwrap(), PAYLOAD);
}

#[test]
fn shutdown_between_files_pauses_without_claiming_completion() {
    let fixture = fixture();
    fixture.add(b"first");
    fixture.add(b"second");
    let plan = fixture.preview(true).unwrap();
    let service = Arc::downgrade(&fixture.service);
    *fixture.service.transfer_hook.lock() = Some(Arc::new(move |transfer| {
        let result = transfer();
        if let Some(service) = service.upgrade() {
            service.stop.set();
        }
        result
    }));
    fixture.service.start(&plan.preview_id).unwrap();
    fixture.service.run();
    let job = fixture.service.get(&plan.preview_id).unwrap();
    assert_eq!((job.state.as_str(), job.completed_items), ("paused", 1));
    assert_eq!(job.detail, "Stopped between files; verified copies are preserved");
    assert!(job.can_resume);
}

#[test]
fn changed_owner_after_preview_requires_a_new_plan() {
    let fixture = fixture();
    let (artifact, source) = fixture.add(PAYLOAD);
    let plan = fixture.preview(true).unwrap();
    // A different operation moved ownership after this preview was reviewed.
    fixture
        .node
        .service
        .transfer_artifact(&artifact.artifact_id, &fixture.destination, false, None)
        .unwrap();
    assert_eq!(code(fixture.service.start(&plan.preview_id)), "preview_stale");
    assert!(source.exists());
}

#[test]
fn unverified_destination_result_never_marks_migration_complete() {
    let fixture = fixture();
    let (artifact, source) = fixture.add(PAYLOAD);
    let plan = fixture.preview(true).unwrap();
    fixture.service.start(&plan.preview_id).unwrap();
    // The "transfer" hands back the artifact where it was.
    *fixture.service.transfer_hook.lock() = Some(Arc::new(move |_| Ok(artifact.clone())));
    fixture.service.run();
    let job = fixture.service.get(&plan.preview_id).unwrap();
    assert_eq!((job.state.as_str(), job.completed_items), ("failed", 0));
    assert!(source.exists());
}
