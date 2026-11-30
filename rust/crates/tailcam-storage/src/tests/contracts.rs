//! Storage policy, catalog and physical admission without cameras or network
//! services. Ported from `tests/test_storage_contracts.py`.

use std::path::Path;
use std::sync::Arc;

use uuid::Uuid;

use super::{code, object_files, Node};
use crate::catalog::ArtifactFilter;
use crate::locations::{LocationChange, Registration, MARKER};
use crate::models::{
    Artifact, ArtifactState, ContentKind, DestinationRef, LocationState, RetentionPolicy, Validate,
};
use crate::service::{AdmitOptions, ArtifactOptions};
use crate::transfers::sha256_hex;
use serde_json::json;

fn options() -> ArtifactOptions {
    ArtifactOptions::default()
}

fn put(node: &Node, kind: ContentKind, data: &[u8]) -> Artifact {
    node.service.put_bytes(kind, data, None, &options()).unwrap()
}

fn register(node: &Node, name: &str, make_default: bool) -> crate::models::StorageLocation {
    node.service
        .register_location(
            node.scratch.path(name).to_str().unwrap(),
            &Registration { create: true, make_default, ..Registration::default() },
        )
        .unwrap()
}

#[test]
fn explicit_policy_enable_revision_and_restart() {
    let node = Node::new("policy");
    assert!(!node.service.enabled().unwrap());
    let initial = node.service.get_policy().unwrap();
    let selected = node.service.set_policy(&initial, Some(1)).unwrap();
    assert_eq!(selected.revision, 2);
    assert!(node.service.enabled().unwrap());
    assert_eq!(code(node.service.set_policy(&initial, Some(1))), "policy_changed");
    // The in-memory configuration follows, without nulls.
    {
        let config = node.config.read();
        assert!(config.storage.unified_enabled);
        assert_eq!(config.storage.policy["revision"].as_integer(), Some(2));
        assert!(!config.storage.policy.contains_key("secondary_destination"));
    }
    // A node with a default configuration finds the applied policy in its database.
    let fresh = Arc::new(parking_lot::RwLock::new(tailcam_core::config::AppConfig::defaults(
        node.scratch.path("config.toml"),
    )));
    let restarted = super::open_service(&node.scratch, &fresh, None);
    assert!(restarted.enabled().unwrap());
    assert_eq!(restarted.get_policy().unwrap(), selected);
}

#[test]
fn a_policy_in_the_configuration_is_used_until_one_is_applied() {
    let node = Node::new("policy-config");
    let mut wanted = node.service.get_policy().unwrap();
    wanted.workspace_max_bytes = 4096;
    node.config.write().storage.policy = wanted.to_toml().unwrap();
    assert_eq!(node.service.get_policy().unwrap().workspace_max_bytes, 4096);
    assert!(!node.service.enabled().unwrap());
    node.config.write().storage.unified_enabled = true;
    assert!(node.service.enabled().unwrap());
}

#[test]
fn every_content_kind_is_committed_and_addressable() {
    for &kind in ContentKind::ALL {
        let node = Node::new("kinds");
        let artifact = node
            .service
            .put_bytes(
                kind,
                b"payload",
                None,
                &ArtifactOptions { camera_id: "cam".into(), ..options() },
            )
            .unwrap();
        assert_eq!(artifact.kind, kind);
        assert_eq!(artifact.state, ArtifactState::Committed);
        assert_eq!(artifact.owner_node_id, node.service.node_id);
        assert_eq!(artifact.sha256, sha256_hex(b"payload"));
        assert_eq!(
            std::fs::read(node.service.resolve(&artifact.artifact_id).unwrap()).unwrap(),
            b"payload"
        );
        let listed = node
            .service
            .catalog
            .list(&ArtifactFilter {
                kind: Some(kind),
                camera_id: Some("cam"),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(listed.len(), 1);
    }
}

#[test]
fn location_default_changes_preserve_existing_bytes_and_frozen_plan() {
    let node = Node::new("frozen");
    let first = node.service.locations.get(None).unwrap();
    let plan = node.service.admit(ContentKind::Snapshot, &AdmitOptions::default()).unwrap();
    let artifact = put(&node, ContentKind::Snapshot, b"old");
    let second = register(&node, "second", true);
    assert_ne!(first.location_id, second.location_id);
    assert_eq!(
        std::fs::read(node.service.resolve(&artifact.artifact_id).unwrap()).unwrap(),
        b"old"
    );
    let frozen =
        node.service.put_bytes(ContentKind::Snapshot, b"frozen", Some(&plan), &options()).unwrap();
    assert_eq!(frozen.location_id.as_deref(), Some(first.location_id.as_str()));
    let new = put(&node, ContentKind::Snapshot, b"new");
    assert_eq!(new.location_id.as_deref(), Some(second.location_id.as_str()));
}

#[test]
fn missing_root_cannot_be_recreated_by_status_admission_or_registration() {
    let node = Node::new("missing");
    let root = node.media();
    std::fs::rename(&root, root.with_file_name("unmounted")).unwrap();
    assert_eq!(node.service.locations.describe(None).unwrap().state, LocationState::Missing);
    assert!(node.service.admit(ContentKind::Snapshot, &AdmitOptions::default()).is_err());
    assert!(!root.exists());
    let again = node.service.register_location(
        root.to_str().unwrap(),
        &Registration { create: true, ..Registration::default() },
    );
    assert_eq!(code(again), "mount_missing");
    assert!(!root.exists());
}

#[test]
fn replacement_root_and_copied_marker_still_rejected() {
    let node = Node::new("replaced");
    let root = node.media();
    let moved = root.with_file_name("original-drive");
    std::fs::rename(&root, &moved).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::copy(moved.join(MARKER), root.join(MARKER)).unwrap();
    assert_eq!(node.service.locations.describe(None).unwrap().state, LocationState::Changed);
    assert!(node
        .service
        .put_bytes(ContentKind::Snapshot, b"must not land on boot disk", None, &options())
        .is_err());
    let left: Vec<_> = std::fs::read_dir(&root).unwrap().flatten().map(|e| e.file_name()).collect();
    assert_eq!(left, vec![std::ffi::OsString::from(MARKER)]);
}

#[test]
fn a_marker_is_written_once_and_identifies_the_root() {
    let node = Node::new("marker");
    let location = node.service.locations.get(None).unwrap();
    let marker = std::fs::read_to_string(node.media().join(MARKER)).unwrap();
    // Byte for byte what Python's `json.dumps` writes.
    assert_eq!(
        marker,
        format!(
            "{{\"location_id\": \"{}\", \"node_id\": \"{}\", \"token\": \"{}\"}}",
            location.location_id, location.node_id, location.marker
        )
    );
    // Registering the same root again changes nothing about its identity.
    let again = register(&node, "media", true);
    assert_eq!(
        (again.location_id, again.marker),
        (location.location_id.clone(), location.marker.clone())
    );
    // A relative path, a negative limit and an over-long label are refused.
    let refuse = |path: &str, options: &Registration<'_>| {
        code(node.service.register_location(path, options))
    };
    assert_eq!(refuse("media", &Registration::default()), "invalid_location");
    let root = node.media();
    let root = root.to_str().unwrap();
    assert_eq!(
        refuse(root, &Registration { quota_bytes: -1, ..Registration::default() }),
        "invalid_location"
    );
    let long = "x".repeat(129);
    assert_eq!(
        refuse(root, &Registration { label: &long, ..Registration::default() }),
        "invalid_location"
    );
    // A marker that is a link, or belongs to another node, is not adopted.
    let other = node.scratch.path("other");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(
        other.join(MARKER),
        marker.replace(&location.node_id, &Uuid::new_v4().to_string()),
    )
    .unwrap();
    assert_eq!(refuse(other.to_str().unwrap(), &Registration::default()), "mount_changed");
    // A drive this node registered before is recognised at a new path by its marker.
    let moved = node.scratch.path("remounted");
    std::fs::rename(node.media(), &moved).unwrap();
    let remounted =
        node.service.register_location(moved.to_str().unwrap(), &Registration::default()).unwrap();
    assert_eq!(remounted.location_id, location.location_id);
    assert_eq!(remounted.state, LocationState::Ready);
}

#[test]
fn quota_and_reserve_are_write_admission() {
    let node = Node::new("quota");
    let location = node.default_location();
    let update = |change: LocationChange<'_>| node.service.update_location(&location, &change);
    update(LocationChange { quota_bytes: Some(5), ..Default::default() }).unwrap();
    put(&node, ContentKind::Snapshot, b"12345");
    assert_eq!(
        code(node.service.put_bytes(ContentKind::Snapshot, b"x", None, &options())),
        "quota_exceeded"
    );
    assert_eq!(
        code(update(LocationChange { quota_bytes: Some(4), ..Default::default() })),
        "quota_exceeded"
    );
    node.service.locations.set_disk_free(|_| Ok(10));
    update(LocationChange { quota_bytes: Some(0), reserve_bytes: Some(8), ..Default::default() })
        .unwrap();
    assert!(node.service.put_bytes(ContentKind::Snapshot, b"123", None, &options()).is_err());
    assert_eq!(
        code(update(LocationChange { reserve_bytes: Some(11), ..Default::default() })),
        "reserve_exceeded"
    );
    // Limits near the top of the range do not overflow the arithmetic.
    node.service.locations.set_disk_free(|_| Ok(i64::MAX as u64));
    update(LocationChange {
        quota_bytes: Some(i64::MAX),
        reserve_bytes: Some(0),
        ..Default::default()
    })
    .unwrap();
    let huge = AdmitOptions { expected_bytes: 1 << 62, ..Default::default() };
    assert_eq!(code(node.service.admit(ContentKind::Recording, &huge)), "artifact_too_large");
}

#[test]
fn concurrent_quota_reservations_do_not_overcommit() {
    let node = Node::new("concurrent");
    let location = node.default_location();
    node.service
        .update_location(&location, &LocationChange { quota_bytes: Some(10), ..Default::default() })
        .unwrap();
    let admitted: Vec<bool> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    node.service
                        .locations
                        .reserve(&Uuid::new_v4().to_string(), &location, 6, "test")
                        .is_ok()
                })
            })
            .collect();
        workers.into_iter().map(|worker| worker.join().unwrap()).collect()
    });
    assert_eq!(admitted.iter().filter(|ok| **ok).count(), 1);
    assert_eq!(node.service.locations.describe(None).unwrap().reserved_bytes, 6);
    // The same token again is the same reservation; a different size is a conflict.
    let token = Uuid::new_v4().to_string();
    node.service.locations.reserve(&token, &location, 1, "test").unwrap();
    node.service.locations.reserve(&token, &location, 1, "test").unwrap();
    assert_eq!(
        code(node.service.locations.reserve(&token, &location, 2, "test")),
        "reservation_conflict"
    );
    assert_eq!(code(node.service.locations.reserve("t", &location, -1, "test")), "invalid_size");
}

#[test]
fn workspace_budget_restart_and_zero_local_preflight() {
    let node = Node::new("workspace");
    let mut policy = node.service.get_policy().unwrap();
    policy.workspace_max_bytes = 10;
    node.service.set_policy(&policy, None).unwrap();
    let lease = node
        .service
        .workspace(ContentKind::ModelOutput, 6, &AdmitOptions::default(), None)
        .unwrap();
    std::fs::write(lease.path.join("weights.pt"), b"123456").unwrap();
    assert_eq!(lease.check().unwrap(), 6);
    // The budget is in the database, so a restart still knows it is spent.
    let restarted = node.restarted();
    assert!(restarted.workspace(ContentKind::Export, 6, &AdmitOptions::default(), None).is_err());
    lease.release(true).unwrap();
    policy.zero_local_media = true;
    policy.default_destination = DestinationRef::node(Uuid::new_v4().to_string());
    node.service.set_policy(&policy, None).unwrap();
    let before = tree(&node.scratch.0);
    assert!(node
        .service
        .workspace(ContentKind::ModelOutput, 1, &AdmitOptions::default(), None)
        .is_err());
    assert_eq!(tree(&node.scratch.0), before);
}

fn tree(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap().flatten() {
            let path = entry.path();
            let name = path.to_string_lossy().into_owned();
            // SQLite's own side files come and go.
            if name.ends_with("-wal") || name.ends_with("-shm") {
                continue;
            }
            if path.is_dir() {
                pending.push(path);
            }
            found.push(name);
        }
    }
    found.sort();
    found
}

#[test]
fn workspace_overflow_and_failed_context_retains_recovery_state() {
    let node = Node::new("overflow");
    let lease = node
        .service
        .workspace(ContentKind::ModelOutput, 2, &AdmitOptions::default(), None)
        .unwrap();
    let outcome = lease.run(|lease| {
        std::fs::write(lease.path.join("weights"), b"123")?;
        lease.check()
    });
    assert_eq!(code(outcome), "workspace_full");
    assert!(lease.path.exists());
    let reserved = |node: &Node| {
        node.service.locations.describe(Some(&lease.location_id)).unwrap().reserved_bytes
    };
    assert_eq!(reserved(&node), 2);
    // Files that stay must keep their reservation.
    assert_eq!(code(lease.release(false)), "workspace_not_empty");
    lease.release(true).unwrap();
    assert_eq!(reserved(&node), 0);
    assert_eq!(code(lease.check()), "workspace_closed");
    lease.release(true).unwrap(); // releasing twice is harmless
}

#[cfg(unix)]
#[test]
fn a_link_in_a_workspace_is_refused() {
    let node = Node::new("workspace-link");
    let lease = node
        .service
        .workspace(ContentKind::ModelOutput, 100, &AdmitOptions::default(), None)
        .unwrap();
    std::fs::create_dir(lease.path.join("nested")).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", lease.path.join("nested").join("escape")).unwrap();
    assert_eq!(code(lease.check()), "unsafe_workspace");
}

#[test]
fn restarted_workspace_cleanup_releases_only_recorded_reservation() {
    let node = Node::new("cleanup");
    let mut policy = node.service.get_policy().unwrap();
    policy.workspace_max_bytes = 8;
    node.service.set_policy(&policy, None).unwrap();
    let lease = node
        .service
        .workspace(ContentKind::TimelapseFrame, 8, &AdmitOptions::default(), None)
        .unwrap();
    std::fs::write(lease.path.join("frame.jpg"), b"frame").unwrap();
    let other = node.scratch.path("unowned");
    std::fs::create_dir(&other).unwrap();
    std::fs::write(other.join("keep"), "keep").unwrap();
    let restarted = node.restarted();
    assert!(!restarted.release_workspace(&other).unwrap());
    assert_eq!(std::fs::read_to_string(other.join("keep")).unwrap(), "keep");
    assert!(restarted.release_workspace(&lease.path).unwrap());
    assert!(!lease.path.exists());
    assert_eq!(restarted.locations.describe(Some(&lease.location_id)).unwrap().reserved_bytes, 0);
    assert!(!restarted.release_workspace(&lease.path).unwrap());
    let again = restarted
        .workspace(ContentKind::TimelapseFrame, 8, &AdmitOptions::default(), None)
        .unwrap();
    again.run(|_| Ok(())).unwrap();
}

#[test]
fn workspace_cleanup_failure_preserves_reservation() {
    let node = Node::new("cleanup-failure");
    let lease = node
        .service
        .workspace(ContentKind::TimelapseFrame, 8, &AdmitOptions::default(), None)
        .unwrap();
    // Something that cannot be removed as a directory tree sits at the path.
    std::fs::remove_dir(&lease.path).unwrap();
    std::fs::write(&lease.path, b"frame").unwrap();
    let failure = node.service.release_workspace(&lease.path);
    let Err(crate::Error::Storage(refusal)) = &failure else { panic!("{failure:?}") };
    assert_eq!((refusal.code, refusal.status_code), ("workspace_cleanup_failed", 503));
    assert!(!refusal.detail.contains(lease.path.to_str().unwrap()));
    assert_eq!(
        node.service.locations.describe(Some(&lease.location_id)).unwrap().reserved_bytes,
        8
    );
    assert_eq!(std::fs::read(&lease.path).unwrap(), b"frame");
    std::fs::remove_file(&lease.path).unwrap();
    assert!(node.service.release_workspace(&lease.path).unwrap());
}

#[test]
fn workspace_cleanup_rejects_replacement_mount() {
    let node = Node::new("cleanup-mount");
    let lease = node
        .service
        .workspace(ContentKind::TimelapseFrame, 8, &AdmitOptions::default(), None)
        .unwrap();
    let root = lease.path.parent().unwrap().to_path_buf();
    let original = root.with_file_name("original-workspace");
    std::fs::rename(&root, &original).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::copy(original.join(MARKER), root.join(MARKER)).unwrap();
    let replacement = root.join(lease.path.file_name().unwrap());
    std::fs::create_dir(&replacement).unwrap();
    std::fs::write(replacement.join("keep"), "unrelated").unwrap();
    assert!(node.service.release_workspace(&lease.path).is_err());
    // The reservation is still recorded, and the stranger's file untouched.
    let reserved: i64 = node
        .service
        .catalog
        .with(|conn| {
            Ok(conn.query_row(
                "SELECT COALESCE(SUM(bytes),0) FROM storage_reservations",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(reserved, 8);
    assert_eq!(std::fs::read_to_string(replacement.join("keep")).unwrap(), "unrelated");
}

#[test]
fn sibling_admissions_share_explicit_policy_snapshot() {
    let node = Node::new("snapshot");
    let mut original = node.service.get_policy().unwrap();
    original.workspace_max_bytes = 100;
    original.retention.max_age_seconds = 10;
    let mut snapshot = node.service.set_policy(&original, None).unwrap();
    let with_snapshot = |snapshot: &crate::models::StoragePolicy, kind| {
        node.service
            .admit(kind, &AdmitOptions { policy_snapshot: Some(snapshot), ..Default::default() })
            .unwrap()
    };
    let first = with_snapshot(&snapshot, ContentKind::TrainingSample);
    let mut changed = node.service.get_policy().unwrap();
    changed.workspace_max_bytes = 200;
    changed.retention.max_age_seconds = 20;
    node.service.set_policy(&changed, None).unwrap();
    let second = with_snapshot(&snapshot, ContentKind::Annotation);
    assert_eq!(
        (first.policy_revision, second.policy_revision),
        (snapshot.revision, snapshot.revision)
    );
    assert_eq!((first.workspace_max_bytes, second.workspace_max_bytes), (100, 100));
    assert_eq!((first.retention.max_age_seconds, second.retention.max_age_seconds), (10, 10));
    snapshot.retention.max_age_seconds = 30;
    assert_eq!(second.retention.max_age_seconds, 10);
    let current = node.service.admit(ContentKind::Annotation, &AdmitOptions::default()).unwrap();
    assert_eq!(current.workspace_max_bytes, 200);
}

#[test]
fn legacy_aliases_and_migration_to_new_root() {
    let node = Node::new("legacy");
    let legacy = node.media().join("old.jpg");
    std::fs::write(&legacy, b"older picture").unwrap();
    let adopt = || {
        node.service
            .adopt_existing(&legacy, ContentKind::Snapshot, "media", "1", "", &options())
            .unwrap()
    };
    let artifact = adopt();
    assert_eq!(adopt(), artifact);
    // The id is `uuid5(node_id, "legacy:media:1:")`, as Python derives it.
    assert_eq!(
        artifact.artifact_id,
        crate::service::legacy_artifact_id(&node.service.node_id, "media", "1", "").unwrap()
    );
    let other = register(&node, "second", true);
    let moved = node
        .service
        .transfer_artifact(
            &artifact.artifact_id,
            &DestinationRef::new(node.service.node_id.clone(), Some(other.location_id.clone())),
            true,
            None,
        )
        .unwrap();
    assert!(!legacy.exists());
    assert_eq!(
        std::fs::read(node.service.resolve(&moved.artifact_id).unwrap()).unwrap(),
        b"older picture"
    );
    let aliased = node.service.catalog.resolve_alias("media", "1", "").unwrap().unwrap();
    assert_eq!(aliased.artifact_id, artifact.artifact_id);
    assert_eq!(aliased.location_id.as_deref(), Some(other.location_id.as_str()));
}

#[test]
fn both_legacy_id_schemes_match_python() {
    // uuid5(UUID(node), "legacy:media:14:thumbnail") and
    // uuid5(NAMESPACE_URL, "tailcam:<node>:media:14:thumbnail"), from CPython.
    let node = "0f7c1b9e-52a4-4d1b-9c3e-7a6f2e8d4b10";
    assert_eq!(
        crate::service::legacy_artifact_id(node, "media", "14", "thumbnail").unwrap(),
        "e3026368-f871-567c-be65-71d2f9726fbe"
    );
    assert_eq!(
        crate::migration::indexed_artifact_id(node, "media", "14", "thumbnail"),
        "e419b63f-e693-5fa0-a649-4746fae39c4e"
    );
    assert_eq!(
        crate::service::legacy_artifact_id(node, "media", "1", "").unwrap(),
        "d188a921-f381-5874-bc2b-4529c7ed5132"
    );
}

#[test]
fn delete_preserves_catalog_if_drive_missing_and_filters_tombstones() {
    let node = Node::new("delete");
    let artifact = put(&node, ContentKind::Snapshot, b"one");
    let root = node.media();
    let moved = root.with_file_name("gone");
    std::fs::rename(&root, &moved).unwrap();
    assert!(node.service.delete(&artifact.artifact_id).is_err());
    let state =
        |node: &Node| node.service.catalog.get(&artifact.artifact_id).unwrap().unwrap().state;
    assert_eq!(state(&node), ArtifactState::Committed);
    std::fs::rename(&moved, &root).unwrap();
    assert!(node.service.delete(&artifact.artifact_id).unwrap());
    assert!(object_files(&root).is_empty());
    let list = |state| {
        node.service
            .catalog
            .list(&ArtifactFilter {
                kind: Some(ContentKind::Snapshot),
                state,
                ..Default::default()
            })
            .unwrap()
    };
    assert!(list(None).is_empty());
    assert_eq!(list(Some(ArtifactState::Deleted)).len(), 1);
    // Nothing left to delete, and the id cannot be reused.
    assert!(!node.service.delete(&artifact.artifact_id).unwrap());
    let reuse = ArtifactOptions { artifact_id: Some(artifact.artifact_id.clone()), ..options() };
    assert_eq!(
        code(node.service.put_bytes(ContentKind::Snapshot, b"one", None, &reuse)),
        "artifact_deleted"
    );
}

fn foreign_artifact(owner: &str) -> Artifact {
    Artifact::validate(&json!({
        "artifact_id": Uuid::new_v4().to_string(), "owner_node_id": owner, "origin_node_id": owner,
        "kind": "snapshot", "size_bytes": 1, "sha256": sha256_hex(b"x"),
        "created_at": 100.0, "updated_at": 100.0,
        "requested_destination": {"node_id": owner}, "policy_revision": 1,
    }))
    .unwrap()
}

#[test]
fn foreign_catalog_no_feedback_and_conflicting_owner_refused() {
    let node = Node::new("foreign");
    let catalog = &node.service.catalog;
    let (owner, wrong) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
    let artifact = foreign_artifact(&owner);
    catalog.import_artifacts(&owner, std::slice::from_ref(&artifact)).unwrap();
    catalog.mark_owner_offline(&owner).unwrap();
    // A peer's records are never republished on this node's own feed.
    assert!(catalog.changes(0, 100).unwrap().artifacts.is_empty());
    let cached = |id: &str| catalog.get(id).unwrap().unwrap();
    assert_eq!(cached(&artifact.artifact_id).owner_online, Some(false));
    let mut hijack = artifact.clone();
    hijack.owner_node_id = wrong.clone();
    hijack.updated_at = 101.0;
    assert_eq!(code(catalog.import_artifacts(&wrong, &[hijack])), "owner_conflict");
    assert_eq!(cached(&artifact.artifact_id).owner_node_id, owner);
    catalog.mark_owner_online(&owner).unwrap();
    assert_eq!(cached(&artifact.artifact_id).owner_online, Some(true));
    assert!(catalog.changes(0, 100).unwrap().artifacts.is_empty());
    // A peer may not change what an artifact is, nor speak as this node.
    let mut altered = artifact.clone();
    altered.sha256 = sha256_hex(b"y");
    assert_eq!(code(catalog.import_artifacts(&owner, &[altered])), "artifact_conflict");
    assert_eq!(
        code(catalog.import_artifacts(&node.service.node_id, std::slice::from_ref(&artifact))),
        "owner_mismatch"
    );
    // An older record does not overwrite a newer one.
    let mut older = artifact.clone();
    older.updated_at = 50.0;
    older.camera_id = "stale".to_string();
    catalog.import_artifacts(&owner, &[older]).unwrap();
    assert_eq!(cached(&artifact.artifact_id).camera_id, "");
    let too_many = vec![json!({}); 1001];
    assert_eq!(code(catalog.import_index(&owner, &too_many)), "page_too_large");
}

#[test]
fn catalog_pages_aliases_and_change_cursor() {
    let node = Node::new("catalog");
    let catalog = &node.service.catalog;
    let first = put(&node, ContentKind::Snapshot, b"first");
    let second = put(&node, ContentKind::Recording, b"second");
    let page =
        |limit, offset| catalog.list(&ArtifactFilter { limit, offset, ..Default::default() });
    assert_eq!(page(50, 0).unwrap().len(), 2);
    assert_eq!(page(1, 1).unwrap().len(), 1);
    for (limit, offset) in [(0, 0), (1001, 0), (1, -1)] {
        assert_eq!(code(page(limit, offset)), "invalid_page");
    }
    // Each save of an owned artifact is one entry on the feed, in order.
    let changes = catalog.changes(0, 100).unwrap();
    assert!(changes.cursor >= 2);
    let ids: Vec<String> = changes
        .artifacts
        .iter()
        .map(|raw| Artifact::from_json(raw.get()).unwrap().artifact_id)
        .collect();
    assert!(ids.contains(&first.artifact_id) && ids.contains(&second.artifact_id));
    let later = catalog.changes(changes.cursor, 100).unwrap();
    assert!(later.artifacts.is_empty());
    assert_eq!(later.cursor, changes.cursor);
    for (after, limit) in [(-1, 1), (0, 0), (0, 1001)] {
        assert_eq!(code(catalog.changes(after, limit)), "invalid_page");
    }
    catalog.alias("media", "7", "file", &first.artifact_id).unwrap();
    catalog.alias("media", "7", "thumbnail", &second.artifact_id).unwrap();
    let variants: Vec<String> =
        catalog.aliases("media", "7").unwrap().into_iter().map(|alias| alias.variant).collect();
    assert_eq!(variants, ["file", "thumbnail"]);
    assert_eq!(
        code(catalog.alias("media", "7", "x", &Uuid::new_v4().to_string())),
        "artifact_missing"
    );
    assert_eq!(
        code(catalog.alias(&"n".repeat(257), "7", "x", &first.artifact_id)),
        "invalid_alias"
    );
    // Deleting the family deletes both, and reports it on the feed.
    assert_eq!(node.service.delete_family("media", "7").unwrap(), 2);
    assert_eq!(page(50, 0).unwrap().len(), 0);
}

#[test]
fn mime_header_injection_rejected() {
    let node = Node::new("mime");
    let bad = ArtifactOptions { mime_type: "image/jpeg\r\nX-Injection: yes".into(), ..options() };
    let outcome = node.service.put_bytes(ContentKind::Snapshot, b"x", None, &bad);
    assert!(matches!(outcome, Err(crate::Error::Value(_))), "{outcome:?}");
    assert!(node.service.catalog.list(&ArtifactFilter::default()).unwrap().is_empty());
}

#[test]
fn frozen_admission_keeps_retention_and_workspace_limit() {
    let node = Node::new("frozen-retention");
    let mut policy = node.service.get_policy().unwrap();
    policy.retention.enabled = true;
    policy.retention.max_age_seconds = 60;
    node.service.set_policy(&policy, None).unwrap();
    let plan = node
        .service
        .admit(
            ContentKind::ModelOutput,
            &AdmitOptions { requires_workspace: true, ..Default::default() },
        )
        .unwrap();
    policy.retention.enabled = false;
    policy.workspace_max_bytes = 0;
    node.service.set_policy(&policy, None).unwrap();
    let lease = node
        .service
        .workspace(ContentKind::ModelOutput, 10, &AdmitOptions::default(), Some(&plan))
        .unwrap();
    std::fs::write(lease.path.join("weight.pt"), b"weights").unwrap();
    let artifact = node
        .service
        .finalize(
            &lease.path.join("weight.pt"),
            ContentKind::ModelOutput,
            Some(&plan),
            false,
            &options(),
        )
        .unwrap();
    assert!(artifact.retention.enabled);
    assert_eq!(artifact.retention.max_age_seconds, 60);
    lease.release(true).unwrap();
    // The weights kept their extension under the opaque name.
    let stored = node.service.resolve(&artifact.artifact_id).unwrap();
    assert_eq!(
        stored.file_name().unwrap().to_str().unwrap(),
        format!(".tailcam-object-{}.pt", artifact.artifact_id)
    );
}

#[test]
fn finalize_takes_a_plain_file_and_can_remove_it() {
    let node = Node::new("finalize");
    let source = node.scratch.path("clip.mp4");
    std::fs::write(&source, b"moving pictures").unwrap();
    let options = ArtifactOptions {
        mime_type: "video/mp4".into(),
        metadata: serde_json::Map::from_iter([("filename".to_string(), json!("report.JSON"))]),
        ..options()
    };
    let artifact =
        node.service.finalize(&source, ContentKind::Recording, None, true, &options).unwrap();
    assert!(!source.exists());
    assert_eq!(artifact.size_bytes, 15);
    // A harmless requested extension wins over the kind's default.
    assert_eq!(
        object_files(&node.media()),
        [format!(".tailcam-object-{}.json", artifact.artifact_id)]
    );
    assert_eq!(
        code(node.service.finalize(&source, ContentKind::Recording, None, false, &options)),
        "invalid_source"
    );
    assert_eq!(
        code(node.service.finalize(&node.media(), ContentKind::Recording, None, false, &options)),
        "invalid_source"
    );
}

#[test]
fn artifact_cache_does_not_require_new_output_destination() {
    let node = Node::new("cache");
    let artifact = put(&node, ContentKind::ModelOutput, b"weights");
    let mut policy = node.service.get_policy().unwrap();
    policy.default_destination = DestinationRef::node(Uuid::new_v4().to_string());
    node.service.set_policy(&policy, None).unwrap();
    let lease = node.service.workspace_for_artifact(&artifact.artifact_id, 7).unwrap();
    lease
        .run(|lease| {
            let materialized = node.service.materialize(&artifact.artifact_id, lease)?;
            assert_eq!(std::fs::read(&materialized)?, b"weights");
            // Asking again reuses the verified copy.
            assert_eq!(node.service.materialize(&artifact.artifact_id, lease)?, materialized);
            Ok(())
        })
        .unwrap();
    assert!(!lease.path.exists());
    assert_eq!(
        code(node.service.workspace_for_artifact(&Uuid::new_v4().to_string(), 7)),
        "artifact_missing"
    );
}

#[test]
fn retention_skips_protected_and_linked_parents() {
    let node = Node::new("retention");
    let mut policy = node.service.get_policy().unwrap();
    policy.retention.enabled = true;
    policy.retention.max_age_seconds = 1;
    node.service.set_policy(&policy, None).unwrap();
    let parent = put(&node, ContentKind::TimelapseVideo, b"video");
    let child = node
        .service
        .put_bytes(
            ContentKind::Thumbnail,
            b"thumb",
            None,
            &ArtifactOptions { parent_id: Some(parent.artifact_id.clone()), ..options() },
        )
        .unwrap();
    policy.retention.protect = true;
    node.service.set_policy(&policy, None).unwrap();
    let protected = put(&node, ContentKind::TrainingSample, b"sample");
    let future = parent.created_at.max(child.created_at).max(protected.created_at) + 2.0;
    let state = |id: &str| node.service.catalog.get(id).unwrap().unwrap().state;
    // Children expire before their parent.
    assert_eq!(node.service.prune(Some(future), 100).unwrap(), 1);
    assert_eq!(state(&child.artifact_id), ArtifactState::Deleted);
    assert_eq!(state(&parent.artifact_id), ArtifactState::Committed);
    assert_eq!(node.service.prune(Some(future), 100).unwrap(), 1);
    assert_eq!(state(&protected.artifact_id), ArtifactState::Committed);
    // Nothing is due yet at the time the content was made.
    assert_eq!(node.service.prune(Some(parent.created_at), 100).unwrap(), 0);
}

#[test]
fn background_recovery_worker_is_explicit_singleton_and_stoppable() {
    let node = Node::new("worker");
    assert!(!node.service.is_running());
    node.service.get_policy().unwrap();
    node.service.list_locations().unwrap();
    assert!(!node.service.is_running());
    assert!(node.service.start(0.0).is_err());
    assert!(node.service.start(301.0).is_err());
    node.service.start(0.01).unwrap();
    node.service.start(0.01).unwrap();
    assert!(node.service.is_running());
    node.service.close();
    assert!(!node.service.is_running());
}

#[test]
fn existing_artifact_retention_can_be_changed_without_rewriting_bytes() {
    let node = Node::new("retention-edit");
    let artifact = put(&node, ContentKind::Snapshot, b"original");
    let path = node.service.resolve(&artifact.artifact_id).unwrap();
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
    let protect = |protect| {
        node.service.set_retention(
            &artifact.artifact_id,
            &RetentionPolicy { protect, ..Default::default() },
        )
    };
    assert!(protect(true).unwrap().retention.protect);
    assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), modified);
    assert_eq!(code(node.service.delete(&artifact.artifact_id)), "artifact_protected");
    protect(false).unwrap();
    assert!(node.service.delete(&artifact.artifact_id).unwrap());
    assert_eq!(code(protect(true)), "artifact_missing");
}

#[test]
fn the_storage_role_gates_every_write() {
    let node = Node::new("role");
    let artifact = put(&node, ContentKind::Snapshot, b"kept");
    let disabled = node.restarted_with(super::storage_disabled());
    let location = node.default_location();
    let role_disabled =
        |outcome: crate::Result<()>| matches!(outcome, Err(crate::Error::RoleDisabled(_)));
    assert!(role_disabled(
        disabled
            .register_location(node.media().to_str().unwrap(), &Registration::default())
            .map(drop)
    ));
    assert!(role_disabled(
        disabled.update_location(&location, &LocationChange::default()).map(drop)
    ));
    assert!(role_disabled(
        disabled.put_bytes(ContentKind::Snapshot, b"x", None, &options()).map(drop)
    ));
    assert!(role_disabled(disabled.delete(&artifact.artifact_id).map(drop)));
    assert!(role_disabled(
        disabled.set_retention(&artifact.artifact_id, &RetentionPolicy::default()).map(drop)
    ));
    assert!(role_disabled(disabled.transfers.cancel(&uuid::Uuid::new_v4().to_string()).map(drop)));
    // Reading still works.
    assert_eq!(disabled.list_locations().unwrap().len(), 1);
    assert_eq!(std::fs::read(disabled.resolve(&artifact.artifact_id).unwrap()).unwrap(), b"kept");
}
