//! A database the Python implementation wrote, opened by this one.
//!
//! `fixtures/python-1.10-storage.sql` holds the storage tables of a TailCam
//! 1.10 node: two locations, committed, replicated, deleted and spooled
//! artifacts, an upload that stopped after its first chunk, a failed outbound
//! delivery and a queued migration. Every JSON column must be readable here,
//! and must be written back exactly as it was read: the same rows are
//! filtered in SQL with `json_extract`, and a node may be downgraded.

use std::sync::Arc;

use parking_lot::RwLock;
use serde_json::Value;
use tailcam_core::config::AppConfig;
use tailcam_core::pyjson;
use tailcam_store::Store;

use super::Scratch;
use crate::catalog::ArtifactFilter;
use crate::migration::{Job, MigrationService, Preview};
use crate::models::{
    Admission, Artifact, ArtifactState, Contract, LocationState, OutagePolicy, StorageLocation,
    StoragePolicy, Transfer, TransferManifest, TransferState,
};
use crate::service::StorageService;

const FIXTURE: &str = include_str!("../../fixtures/python-1.10-storage.sql");

fn load() -> (Scratch, Arc<StorageService>) {
    let scratch = Scratch::new("python-db");
    let store = Store::open(scratch.path("tailcam.db")).unwrap();
    // The root appears in plain columns and inside JSON documents. Inside
    // JSON a backslash, which every Windows path has, is written doubled.
    let root = scratch.0.to_str().unwrap();
    // The scratch folder's canonical name on Windows is the `\\?\` kind, in
    // which a forward slash is not a separator, and the fixture's paths are
    // written with them. The plain form of the same folder takes both.
    let root = root.strip_prefix(r"\\?\").unwrap_or(root);
    let sql = FIXTURE
        .replace("\"{ROOT}", &format!("\"{}", root.replace('\\', "\\\\")))
        .replace("{ROOT}", root);
    store.with_connection(|conn| Ok(conn.execute_batch(&sql)?)).unwrap();
    let config = Arc::new(RwLock::new(AppConfig::defaults(scratch.path("config.toml"))));
    let node_id = store.node_id().unwrap();
    let service = Arc::new(StorageService::new(config, &store, &node_id, None).unwrap());
    (scratch, service)
}

fn column(service: &StorageService, sql: &str) -> Vec<String> {
    service
        .catalog
        .with(|conn| {
            let mut statement = conn.prepare(sql)?;
            let rows =
                statement.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .unwrap()
}

/// Every row of `sql` parses as `T` and serializes back to the same text.
fn round_trips<T: Contract>(service: &StorageService, sql: &str) -> usize {
    let rows = column(service, sql);
    for text in &rows {
        assert_eq!(&T::from_json(text).unwrap().to_json().unwrap(), text, "{sql}");
    }
    rows.len()
}

#[test]
fn every_python_row_is_read_and_written_back_unchanged() {
    let (_scratch, service) = load();
    assert_eq!(round_trips::<Artifact>(&service, "SELECT data FROM storage_artifacts"), 5);
    assert_eq!(round_trips::<Artifact>(&service, "SELECT data FROM storage_changes"), 12);
    assert_eq!(round_trips::<StorageLocation>(&service, "SELECT data FROM storage_locations"), 2);
    assert_eq!(round_trips::<Transfer>(&service, "SELECT data FROM storage_transfers"), 7);
    assert_eq!(
        round_trips::<TransferManifest>(&service, "SELECT manifest FROM storage_transfers"),
        7
    );
    assert_eq!(
        round_trips::<StoragePolicy>(
            &service,
            "SELECT value FROM storage_settings WHERE key='policy'"
        ),
        1
    );
    assert_eq!(
        round_trips::<Admission>(
            &service,
            "SELECT value FROM storage_settings WHERE key LIKE 'admission:%'"
        ),
        5
    );
    // The free-form rows are Python's `json.dumps`, spacing included.
    for text in column(&service, "SELECT data FROM storage_outbound") {
        let job: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(pyjson::dumps(&job), text);
    }
    for text in column(&service, "SELECT data FROM storage_migrations") {
        assert_eq!(pyjson::dumps(&serde_json::from_str::<Job>(&text).unwrap()), text);
    }
    for text in column(&service, "SELECT data FROM storage_migration_previews") {
        assert_eq!(pyjson::dumps(&serde_json::from_str::<Preview>(&text).unwrap()), text);
    }
}

#[test]
fn the_service_reads_a_python_node_s_state() {
    let (scratch, service) = load();
    // The applied policy and what it turned on.
    assert!(service.enabled().unwrap());
    let policy = service.get_policy().unwrap();
    assert_eq!((policy.revision, policy.outage_policy), (2, OutagePolicy::LocalSpool));
    assert_eq!((policy.spool_max_bytes, policy.overrides.len()), (1024, 2));
    // Both locations are known. Their drives are not here, and are not created.
    let locations = service.list_locations().unwrap();
    assert_eq!(locations.len(), 2);
    assert_eq!(locations[0].label, "Fast disk");
    assert!(locations[0].is_default && !locations[1].is_default);
    assert_eq!((locations[1].quota_bytes, locations[1].reserve_bytes), (1_000_000_000, 4096));
    assert!(locations.iter().all(|location| location.state == LocationState::Missing));
    assert_eq!(locations[0].reserved_bytes, 18); // the interrupted upload's promise
    assert!(!scratch.path("media").exists());
    // The catalog, without its tombstone unless asked.
    let listed = service.catalog.list(&ArtifactFilter::default()).unwrap();
    assert_eq!(listed.len(), 4);
    let deleted = service
        .catalog
        .list(&ArtifactFilter { state: Some(ArtifactState::Deleted), ..Default::default() })
        .unwrap();
    assert_eq!(deleted.len(), 1);
    let by_camera = service
        .catalog
        .list(&ArtifactFilter { camera_id: Some("caméra"), ..Default::default() })
        .unwrap();
    assert_eq!(by_camera.len(), 1);
    assert_eq!(by_camera[0].metadata["name"], "clip ✓");
    assert_eq!(by_camera[0].metadata["big"], 1e22);
    let aliased = service.catalog.resolve_alias("media", "14", "file").unwrap().unwrap();
    assert_eq!(aliased.state, ArtifactState::Replicated);
    assert_eq!((aliased.retention.max_age_seconds, aliased.retention.min_replicas), (3600, 2));
    assert_eq!(aliased.replicas.len(), 1);
    assert_eq!(service.catalog.changes(0, 100).unwrap().cursor, 12);
    // The upload that was interrupted is where it stopped.
    let receiving: Vec<Transfer> = service
        .transfers
        .list(50, 0)
        .unwrap()
        .into_iter()
        .filter(|transfer| transfer.state == TransferState::Receiving)
        .collect();
    assert_eq!(receiving.len(), 1);
    assert_eq!((receiving[0].offset, receiving[0].size_bytes), (7, 18));
    let manifest = service.transfers.manifest(&receiving[0].transfer_id).unwrap();
    assert_eq!(manifest.idempotency_key, "resume-me");
    // Receiver transfers and the failed delivery, in one list, newest first.
    let transfers = service.list_transfers(50, 0).unwrap();
    assert_eq!(transfers.len(), 8);
    assert_eq!(transfers[0]["direction"], "outbound");
    assert_eq!(
        (&transfers[0]["state"], &transfers[0]["error_code"]),
        (&"failed".into(), &"owner_unavailable".into())
    );
    // The spooled artifact is still within its retry schedule; nothing is due
    // for an owner nobody can reach, and the job is left as it was.
    let spooled = service
        .catalog
        .list(&ArtifactFilter { state: Some(ArtifactState::Failed), ..Default::default() })
        .unwrap();
    assert_eq!(spooled.len(), 1);
    // A queued migration is paused by the restart, never resumed by itself.
    let migration = MigrationService::new(service.clone(), None).unwrap();
    let jobs = migration.list().unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        (jobs[0].state.as_str(), jobs[0].total_items, jobs[0].total_bytes),
        ("paused", 2, 20)
    );
    assert!(jobs[0].can_resume && jobs[0].can_cancel);
}

#[test]
fn sql_filters_see_this_implementation_s_json_as_they_see_python_s() {
    // The queries that reach into the JSON columns give the same answers for
    // rows written by Python and rows written here.
    let (_scratch, service) = load();
    let count = |sql: &str| -> i64 {
        service.catalog.with(|conn| Ok(conn.query_row(sql, [], |row| row.get(0))?)).unwrap()
    };
    let retained = "SELECT COUNT(*) FROM storage_artifacts \
                    WHERE json_extract(data,'$.retention.enabled')=1 \
                    AND json_extract(data,'$.retention.protect')=0 \
                    AND json_extract(data,'$.retention.max_age_seconds')>0";
    let active = "SELECT COUNT(*) FROM storage_transfers \
                  WHERE json_extract(data,'$.state') IN ('receiving','verifying')";
    let children = "SELECT COUNT(*) FROM storage_artifacts \
                    WHERE json_extract(data,'$.parent_id') IS NOT NULL";
    let before = (count(retained), count(active), count(children));
    assert_eq!(before, (1, 1, 1));
    // Rewrite every artifact and transfer through this implementation.
    for artifact in
        service.catalog.list(&ArtifactFilter { limit: 1000, ..Default::default() }).unwrap()
    {
        let local = service.catalog.local_path(&artifact.artifact_id).unwrap();
        service.catalog.save(&artifact, local.as_deref(), Some(false)).unwrap();
    }
    assert_eq!((count(retained), count(active), count(children)), before);
}
