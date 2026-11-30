//! SQLite persistence: camera registry, media index, motion events, audit log.
//!
//! Ported from `src/tailcam/persistence/store.py`. The database file is a
//! compatibility surface in both directions: this code opens a database a
//! Python 1.x node left behind, and leaves one a Python node can still open.
//! Table and column definitions are therefore the Python ones, verbatim.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, Row};
use thiserror::Error;
use uuid::Uuid;

mod timelapse;
mod training;

pub use timelapse::{Patch, TimelapseAnalysisEvent, TimelapseRecord};
pub use training::ModelRecord;

const SCHEMA: &str = include_str!("schema.sql");

/// Written on every start, as Python does. Nothing reads it to make a
/// decision; migration is driven by which columns exist.
pub const SCHEMA_VERSION: i64 = 13;

/// Columns later releases added with `ALTER TABLE`. Applied to databases that
/// predate them (store.py `_EVENT_COLUMNS` and friends).
const ADDED_COLUMNS: &[(&str, &[(&str, &str)])] = &[
    (
        "motion_events",
        &[
            ("label", "TEXT"),
            ("description", "TEXT"),
            ("confidence", "REAL"),
            ("thumb_path", "TEXT"),
            ("recording_host", "TEXT NOT NULL DEFAULT ''"),
        ],
    ),
    ("media", &[("source_host", "TEXT NOT NULL DEFAULT ''")]),
    (
        "timelapses",
        &[
            ("smooth_state", "TEXT NOT NULL DEFAULT 'none'"),
            ("smooth_path", "TEXT"),
            ("smooth_size_bytes", "INTEGER NOT NULL DEFAULT 0"),
            ("smooth_engine", "TEXT NOT NULL DEFAULT ''"),
            ("jpeg_quality", "INTEGER NOT NULL DEFAULT 90"),
            ("max_frames", "INTEGER NOT NULL DEFAULT 0"),
            ("auto_smooth", "INTEGER NOT NULL DEFAULT 0"),
            ("smooth_target_fps", "INTEGER NOT NULL DEFAULT 60"),
            ("smooth_interpolate", "INTEGER NOT NULL DEFAULT 1"),
            ("smooth_deflicker", "INTEGER NOT NULL DEFAULT 1"),
            ("smooth_quality", "TEXT NOT NULL DEFAULT 'high'"),
            ("analysis_enabled", "INTEGER NOT NULL DEFAULT 0"),
            ("analysis_cadence_seconds", "REAL NOT NULL DEFAULT 60"),
            ("source_host", "TEXT NOT NULL DEFAULT ''"),
        ],
    ),
    ("models", &[("task", "TEXT NOT NULL DEFAULT 'classification'")]),
    ("datasets", &[("version", "INTEGER NOT NULL DEFAULT 1")]),
];

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("could not prepare {path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    /// Never silently replace a corrupted identity: ownership references must
    /// stay stable even when a database needs repair.
    #[error("the stored node identity is not a UUID: {0}")]
    BadNodeId(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// Seconds since the Unix epoch as a float, the timestamp format of every row.
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

#[derive(Debug, Clone, PartialEq)]
pub struct CameraRecord {
    pub id: String,
    pub name: String,
    pub backend: String,
    pub settings_json: String,
    pub last_seen: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaRecord {
    pub id: i64,
    pub camera_id: String,
    /// "snapshot" or "recording"
    pub media_type: String,
    pub path: String,
    pub thumbnail: Option<String>,
    pub created_ts: f64,
    /// "manual" or "motion"
    pub trigger: String,
    pub size_bytes: i64,
    /// Set when this node recorded on behalf of a peer's camera.
    pub source_host: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewMedia {
    pub camera_id: String,
    pub media_type: String,
    pub path: String,
    pub thumbnail: Option<String>,
    pub created_ts: f64,
    pub trigger: String,
    pub size_bytes: i64,
    pub source_host: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MotionEventRecord {
    pub id: i64,
    pub camera_id: String,
    pub start_ts: f64,
    pub end_ts: Option<f64>,
    pub peak_score: f64,
    pub recording_id: Option<i64>,
    pub label: Option<String>,
    pub description: Option<String>,
    pub confidence: Option<f64>,
    pub thumb_path: Option<String>,
    pub recording_host: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DatasetRecord {
    pub id: i64,
    pub name: String,
    pub task: String,
    pub created_ts: f64,
    pub note: String,
    pub version: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AuditRecord {
    pub id: i64,
    pub created_ts: f64,
    pub actor: String,
    pub source: String,
    pub action: String,
    pub target: String,
    pub result: String,
    pub detail: Option<String>,
    pub metadata_json: String,
}

pub struct NewAudit<'a> {
    pub actor: &'a str,
    pub source: &'a str,
    pub action: &'a str,
    pub target: &'a str,
    pub result: &'a str,
    pub detail: Option<&'a str>,
    /// Stored with sorted keys and no whitespace, as Python does.
    pub metadata: serde_json::Value,
}

/// One connection, serialized. Reads and writes are short; the storage layer
/// takes its own write transactions through [`Store::with_connection`].
pub struct Store {
    conn: Mutex<Connection>,
    path: PathBuf,
}

fn column_names(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?.collect();
    names
}

fn camera(row: &Row<'_>) -> rusqlite::Result<CameraRecord> {
    Ok(CameraRecord {
        id: row.get("id")?,
        name: row.get("name")?,
        backend: row.get("backend")?,
        settings_json: row.get("settings_json")?,
        last_seen: row.get("last_seen")?,
    })
}

fn media(row: &Row<'_>) -> rusqlite::Result<MediaRecord> {
    Ok(MediaRecord {
        id: row.get("id")?,
        camera_id: row.get("camera_id")?,
        media_type: row.get("media_type")?,
        path: row.get("path")?,
        thumbnail: row.get("thumbnail")?,
        created_ts: row.get("created_ts")?,
        trigger: row.get("trigger")?,
        size_bytes: row.get("size_bytes")?,
        source_host: row.get("source_host")?,
    })
}

fn event(row: &Row<'_>) -> rusqlite::Result<MotionEventRecord> {
    Ok(MotionEventRecord {
        id: row.get("id")?,
        camera_id: row.get("camera_id")?,
        start_ts: row.get("start_ts")?,
        end_ts: row.get("end_ts")?,
        peak_score: row.get("peak_score")?,
        recording_id: row.get("recording_id")?,
        label: row.get("label")?,
        description: row.get("description")?,
        confidence: row.get("confidence")?,
        thumb_path: row.get("thumb_path")?,
        recording_host: row.get("recording_host")?,
    })
}

fn audit(row: &Row<'_>) -> rusqlite::Result<AuditRecord> {
    Ok(AuditRecord {
        id: row.get("id")?,
        created_ts: row.get("created_ts")?,
        actor: row.get("actor")?,
        source: row.get("source")?,
        action: row.get("action")?,
        target: row.get("target")?,
        result: row.get("result")?,
        detail: row.get("detail")?,
        metadata_json: row.get("metadata_json")?,
    })
}

/// `json.dumps(value, sort_keys=True, separators=(",", ":"))`.
fn canonical_json(value: &serde_json::Value) -> String {
    fn sorted(value: &serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                serde_json::Value::Object(
                    keys.into_iter().map(|k| (k.clone(), sorted(&map[k]))).collect(),
                )
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(sorted).collect())
            }
            other => other.clone(),
        }
    }
    serde_json::to_string(&sorted(value)).unwrap_or_else(|_| "{}".to_string())
}

impl Store {
    /// Open (creating if needed) and migrate the database at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|source| StoreError::Io { path: parent.to_path_buf(), source })?;
        }
        let conn = Connection::open(&path)?;
        // Python's sqlite3 module waits 5 s on a locked database by default.
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self { conn: Mutex::new(conn), path };
        store.migrate()?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Run `f` with the connection. For callers that need several statements
    /// in one transaction.
    pub fn with_connection<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        f(&mut self.conn.lock())
    }

    fn migrate(&self) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA)?;
        for (table, columns) in ADDED_COLUMNS {
            let existing = column_names(&tx, table)?;
            for (name, definition) in *columns {
                if !existing.iter().any(|have| have == name) {
                    tx.execute(&format!("ALTER TABLE {table} ADD COLUMN {name} {definition}"), [])?;
                }
            }
        }
        let has_version: Option<i64> = tx
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |r| r.get(0))
            .optional()?;
        if has_version.is_some() {
            tx.execute("UPDATE schema_version SET version=?1", [SCHEMA_VERSION])?;
        } else {
            tx.execute("INSERT INTO schema_version (version) VALUES (?1)", [SCHEMA_VERSION])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Stable per-database identity, safe for concurrent process startup.
    pub fn node_id(&self) -> Result<String> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR IGNORE INTO node_identity (singleton, node_id) VALUES (1, ?1)",
            [Uuid::new_v4().to_string()],
        )?;
        let raw: String =
            conn.query_row("SELECT node_id FROM node_identity WHERE singleton=1", [], |r| {
                r.get(0)
            })?;
        Uuid::parse_str(&raw).map(|id| id.to_string()).map_err(|_| StoreError::BadNodeId(raw))
    }

    // -- cameras ---------------------------------------------------------
    pub fn upsert_camera(&self, record: &CameraRecord) -> Result<()> {
        self.conn.lock().execute(
            "INSERT INTO cameras (id, name, backend, settings_json, last_seen)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
                 name=excluded.name,
                 backend=excluded.backend,
                 settings_json=excluded.settings_json,
                 last_seen=excluded.last_seen",
            params![record.id, record.name, record.backend, record.settings_json, record.last_seen],
        )?;
        Ok(())
    }

    pub fn get_camera(&self, camera_id: &str) -> Result<Option<CameraRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM cameras WHERE id=?1", [camera_id], camera)
            .optional()?)
    }

    pub fn list_cameras(&self) -> Result<Vec<CameraRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT * FROM cameras ORDER BY name")?;
        let rows = stmt.query_map([], camera)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn set_camera_name(&self, camera_id: &str, name: &str) -> Result<()> {
        self.conn
            .lock()
            .execute("UPDATE cameras SET name=?1 WHERE id=?2", params![name, camera_id])?;
        Ok(())
    }

    pub fn delete_camera(&self, camera_id: &str) -> Result<()> {
        self.conn.lock().execute("DELETE FROM cameras WHERE id=?1", [camera_id])?;
        Ok(())
    }

    pub fn set_camera_settings(&self, camera_id: &str, settings: &serde_json::Value) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE cameras SET settings_json=?1 WHERE id=?2",
            params![settings.to_string(), camera_id],
        )?;
        Ok(())
    }

    // -- media -----------------------------------------------------------
    pub fn add_media(&self, record: &NewMedia) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO media
                 (camera_id, media_type, path, thumbnail, created_ts, trigger, size_bytes,
                  source_host)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                record.camera_id,
                record.media_type,
                record.path,
                record.thumbnail,
                record.created_ts,
                record.trigger,
                record.size_bytes,
                record.source_host
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Newest first. An empty `camera_id` or `media_type` means "any", as in Python.
    pub fn list_media(
        &self,
        camera_id: Option<&str>,
        media_type: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MediaRecord>> {
        let camera_id = camera_id.filter(|v| !v.is_empty());
        let media_type = media_type.filter(|v| !v.is_empty());
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT * FROM media
             WHERE (?1 IS NULL OR camera_id=?1) AND (?2 IS NULL OR media_type=?2)
             ORDER BY created_ts DESC LIMIT ?3 OFFSET ?4",
        )?;
        let rows = stmt
            .query_map(params![camera_id, media_type, limit, offset], media)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn get_media(&self, media_id: i64) -> Result<Option<MediaRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM media WHERE id=?1", [media_id], media)
            .optional()?)
    }

    pub fn delete_media(&self, media_id: i64) -> Result<()> {
        self.conn.lock().execute("DELETE FROM media WHERE id=?1", [media_id])?;
        Ok(())
    }

    pub fn total_media_bytes(&self) -> Result<i64> {
        Ok(self.conn.lock().query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM media",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn count_media(&self) -> Result<i64> {
        Ok(self.conn.lock().query_row("SELECT COUNT(*) FROM media", [], |r| r.get(0))?)
    }

    pub fn total_timelapse_bytes(&self) -> Result<i64> {
        Ok(self.conn.lock().query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) + COALESCE(SUM(smooth_size_bytes), 0)
             FROM timelapses",
            [],
            |r| r.get(0),
        )?)
    }

    // -- motion events ---------------------------------------------------
    pub fn add_motion_event(&self, camera_id: &str, start_ts: f64, peak_score: f64) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO motion_events
                 (camera_id, start_ts, end_ts, peak_score, recording_id, recording_host)
             VALUES (?1, ?2, NULL, ?3, NULL, '')",
            params![camera_id, start_ts, peak_score],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn close_motion_event(
        &self,
        event_id: i64,
        end_ts: f64,
        peak_score: f64,
        recording_id: Option<i64>,
        recording_host: &str,
    ) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE motion_events SET end_ts=?1, peak_score=?2, recording_id=?3, recording_host=?4
             WHERE id=?5",
            params![end_ts, peak_score, recording_id, recording_host, event_id],
        )?;
        Ok(())
    }

    pub fn set_event_thumb(&self, event_id: i64, thumb_path: &str) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE motion_events SET thumb_path=?1 WHERE id=?2",
            params![thumb_path, event_id],
        )?;
        Ok(())
    }

    pub fn set_event_analysis(
        &self,
        event_id: i64,
        label: &str,
        description: Option<&str>,
        confidence: Option<f64>,
    ) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE motion_events SET label=?1, description=?2, confidence=?3 WHERE id=?4",
            params![label, description, confidence, event_id],
        )?;
        Ok(())
    }

    pub fn get_motion_event(&self, event_id: i64) -> Result<Option<MotionEventRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM motion_events WHERE id=?1", [event_id], event)
            .optional()?)
    }

    /// Close any event still marked ongoing.
    ///
    /// Called at startup: nothing can genuinely be ongoing then, so leftovers
    /// are orphans from a crash. The true end time is unknown, so close at
    /// `start_ts` (zero duration) rather than showing a bogus hours-long event.
    pub fn close_stale_motion_events(&self) -> Result<usize> {
        Ok(self
            .conn
            .lock()
            .execute("UPDATE motion_events SET end_ts=start_ts WHERE end_ts IS NULL", [])?)
    }

    pub fn list_motion_events(
        &self,
        camera_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<MotionEventRecord>> {
        let camera_id = camera_id.filter(|v| !v.is_empty());
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT * FROM motion_events WHERE (?1 IS NULL OR camera_id=?1)
             ORDER BY start_ts DESC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(params![camera_id, limit, offset], event)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    // -- startup recovery ------------------------------------------------
    /// Mark non-terminal timelapses as interrupted (their worker is gone).
    /// Frames stay on disk, so they can still be encoded. A smoothing pass cut
    /// short by the restart is reset to "error" so it is not stuck.
    pub fn interrupt_active_timelapses(&self) -> Result<usize> {
        let conn = self.conn.lock();
        let changed = conn.execute(
            "UPDATE timelapses SET state='interrupted' WHERE state IN ('capturing', 'encoding')",
            [],
        )?;
        conn.execute(
            "UPDATE timelapses SET smooth_state='error' WHERE smooth_state='processing'",
            [],
        )?;
        Ok(changed)
    }

    /// Non-terminal training runs whose worker is gone become errors.
    pub fn interrupt_active_runs(&self) -> Result<usize> {
        Ok(self.conn.lock().execute(
            "UPDATE training_runs SET status='error'
             WHERE status IN ('queued', 'preparing', 'training')",
            [],
        )?)
    }

    // -- datasets (read side; the rest arrives with the training role) -----
    pub fn list_datasets(&self) -> Result<Vec<DatasetRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT * FROM datasets ORDER BY created_ts DESC")?;
        let rows = stmt
            .query_map([], |row| {
                Ok(DatasetRecord {
                    id: row.get("id")?,
                    name: row.get("name")?,
                    task: row.get("task")?,
                    created_ts: row.get("created_ts")?,
                    note: row.get("note")?,
                    version: row.get("version")?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    // -- audit -----------------------------------------------------------
    pub fn add_audit_event(&self, entry: &NewAudit<'_>) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO audit_events
                 (created_ts, actor, source, action, target, result, detail, metadata_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                now(),
                entry.actor,
                entry.source,
                entry.action,
                entry.target,
                entry.result,
                entry.detail,
                canonical_json(&entry.metadata)
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_audit_events(&self, limit: i64, offset: i64) -> Result<Vec<AuditRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT * FROM audit_events ORDER BY created_ts DESC, id DESC LIMIT ?1 OFFSET ?2",
        )?;
        let rows =
            stmt.query_map(params![limit, offset], audit)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_NODE_ID: &str = "0f7c1b9e-52a4-4d1b-9c3e-7a6f2e8d4b10";

    fn temp_db() -> PathBuf {
        std::env::temp_dir().join(format!("tailcam-store-{}.db", Uuid::new_v4()))
    }

    fn load_fixture(sql: &str) -> PathBuf {
        let path = temp_db();
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&sql.replace("{MEDIA}/", "/media/")).unwrap();
        path
    }

    fn cleanup(path: &Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn a_new_database_gets_an_identity_that_persists() {
        let path = temp_db();
        let first = Store::open(&path).unwrap().node_id().unwrap();
        Uuid::parse_str(&first).unwrap();
        assert_eq!(Store::open(&path).unwrap().node_id().unwrap(), first);
        cleanup(&path);
    }

    fn assert_fixture_contents(store: &Store, labelled: bool) {
        assert_eq!(store.node_id().unwrap(), FIXTURE_NODE_ID);
        let cameras = store.list_cameras().unwrap();
        assert_eq!(cameras.len(), 1);
        assert_eq!((cameras[0].id.as_str(), cameras[0].name.as_str()), ("synthetic-0", "Workshop"));
        let media = store.list_media(None, None, 50, 0).unwrap();
        assert_eq!(media.iter().map(|m| m.id).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(media[0].trigger, "motion");
        assert_eq!(media[0].source_host, "");
        assert_eq!(store.list_media(None, Some("snapshot"), 50, 0).unwrap().len(), 1);
        assert_eq!(store.total_media_bytes().unwrap(), 2048 + 4096);
        let first = store.get_motion_event(1).unwrap().unwrap();
        assert_eq!(first.recording_id, Some(2));
        assert_eq!(first.recording_host, "");
        assert_eq!(first.label.as_deref(), if labelled { Some("person") } else { None });
        // Event 2 was left open by a crash.
        assert_eq!(store.get_motion_event(2).unwrap().unwrap().end_ts, None);
        assert_eq!(store.close_stale_motion_events().unwrap(), 1);
        let closed = store.get_motion_event(2).unwrap().unwrap();
        assert_eq!(closed.end_ts, Some(closed.start_ts));
        assert_eq!(store.list_datasets().unwrap()[0].version, 1);
        assert_eq!(store.list_audit_events(10, 0).unwrap()[0].action, "node.config");
    }

    #[test]
    fn opens_a_python_1_10_database_in_place() {
        let path = load_fixture(include_str!("../../../../contract/fixtures/tailcam-1.10.sql"));
        assert_fixture_contents(&Store::open(&path).unwrap(), true);
        cleanup(&path);
    }

    #[test]
    fn migrates_a_database_from_before_the_added_columns() {
        let path = load_fixture(include_str!("../../../../contract/fixtures/tailcam-legacy.sql"));
        let store = Store::open(&path).unwrap();
        assert_fixture_contents(&store, false);
        store
            .with_connection(|conn| {
                for (table, columns) in ADDED_COLUMNS {
                    let have = column_names(conn, table)?;
                    for (name, _) in *columns {
                        assert!(have.iter().any(|c| c == name), "{table}.{name}");
                    }
                }
                let version: i64 =
                    conn.query_row("SELECT version FROM schema_version", [], |r| r.get(0))?;
                assert_eq!(version, SCHEMA_VERSION);
                Ok(())
            })
            .unwrap();
        // Opening again changes nothing.
        drop(store);
        Store::open(&path).unwrap();
        cleanup(&path);
    }

    #[test]
    fn audit_metadata_is_stored_canonically() {
        let path = temp_db();
        let store = Store::open(&path).unwrap();
        store
            .add_audit_event(&NewAudit {
                actor: "local",
                source: "local",
                action: "node.config",
                target: "node",
                result: "success",
                detail: Some("saved"),
                metadata: serde_json::json!({"restart_required": true, "configured_roles": ["capture"]}),
            })
            .unwrap();
        let entry = &store.list_audit_events(10, 0).unwrap()[0];
        assert_eq!(
            entry.metadata_json,
            r#"{"configured_roles":["capture"],"restart_required":true}"#
        );
        cleanup(&path);
    }

    #[test]
    fn motion_event_lifecycle() {
        let path = temp_db();
        let store = Store::open(&path).unwrap();
        let id = store.add_motion_event("cam", 100.0, 0.1).unwrap();
        store.set_event_thumb(id, "/t.jpg").unwrap();
        store.set_event_analysis(id, "person", Some("at the door"), Some(0.9)).unwrap();
        store.close_motion_event(id, 110.0, 0.4, Some(7), "store").unwrap();
        let event = store.get_motion_event(id).unwrap().unwrap();
        assert_eq!(event.end_ts, Some(110.0));
        assert_eq!(event.recording_id, Some(7));
        assert_eq!(event.recording_host, "store");
        assert_eq!(event.label.as_deref(), Some("person"));
        assert_eq!(store.list_motion_events(Some("other"), 50, 0).unwrap().len(), 0);
        cleanup(&path);
    }
}
