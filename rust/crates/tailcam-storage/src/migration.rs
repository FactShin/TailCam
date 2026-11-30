//! Reviewed, restartable copy/move of registered content; never whole-folder moves.
//!
//! Ported from `src/tailcam/storage/migration.py`. Moving a library to a new
//! drive happens in two steps a person controls. A *preview* lists exactly
//! which files would be copied or moved, with the size, checksum, inode and
//! modification time each had when it was listed, and is kept for ten
//! minutes. *Starting* the preview turns it into a job that copies one
//! artifact at a time through the transfer protocol, checking before each
//! one that the file is still the file that was reviewed.
//!
//! A job survives a restart, but paused: copying may delete source files, and
//! nothing deletes files that a person did not ask for in this run.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tailcam_core::pyjson;
use uuid::Uuid;

use crate::error::{refuse, Error, Result, StorageError};
use crate::fsx::{self, Stat};
use crate::http::{collect_body, Method, PeerRequest};
use crate::locations::path_text;
use crate::models::{
    location_items, Artifact, ArtifactState, ContentKind, Contract, DestinationRef, LocationState,
    StorageLocation, Validate, DEFAULT_MIME_TYPE,
};
use crate::service::{Event, StorageService, Worker};
use crate::transfers::hex;
use crate::ResolvePeer;

const MAX_ITEMS: usize = 10000;

/// One line of a plan as a person reviews it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanItem {
    /// Empty for a file that is not in the catalog.
    pub artifact_id: String,
    pub name: String,
    pub kind: String,
    pub size_bytes: i64,
    /// `copy`, `move`, or `skip`.
    pub action: String,
    /// Why a skipped file is skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What a file was when it was reviewed. Private to this node: it holds a
/// local path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ManifestItem {
    artifact_id: String,
    sha256: String,
    size_bytes: i64,
    pub(crate) path: String,
    mtime_ns: i128,
    inode: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device: Option<u64>,
    done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Preview {
    preview_id: String,
    pub(crate) expires_at: f64,
    source_location_id: String,
    pub(crate) source_identity: StorageLocation,
    pub(crate) target_identity: StorageLocation,
    destination: DestinationRef,
    remove_source: bool,
    item_count: i64,
    total_bytes: i64,
    can_start: bool,
    blockers: Vec<String>,
    items: Vec<PlanItem>,
    pub(crate) manifest: Vec<ManifestItem>,
}

/// A preview as it is shown: everything except the private manifest and the
/// identities of the two mounts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreviewPlan {
    pub preview_id: String,
    pub expires_at: f64,
    pub source_location_id: String,
    pub destination: DestinationRef,
    pub remove_source: bool,
    pub item_count: i64,
    pub total_bytes: i64,
    pub can_start: bool,
    pub blockers: Vec<String>,
    pub items: Vec<PlanItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Job {
    migration_id: String,
    state: String,
    phase: String,
    completed_items: i64,
    total_items: i64,
    bytes_done: i64,
    total_bytes: i64,
    detail: String,
    remove_source: bool,
    destination: DestinationRef,
    pub(crate) source_identity: StorageLocation,
    pub(crate) target_identity: StorageLocation,
    pub(crate) manifest: Vec<ManifestItem>,
}

impl Job {
    fn set(&mut self, state: &str, detail: &str) {
        self.state = state.to_string();
        self.phase = state.to_string();
        self.detail = detail.to_string();
    }
}

/// A job as it is shown.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MigrationStatus {
    pub migration_id: String,
    pub state: String,
    pub phase: String,
    pub completed_items: i64,
    pub total_items: i64,
    pub bytes_done: i64,
    pub total_bytes: i64,
    pub detail: String,
    pub remove_source: bool,
    pub destination: DestinationRef,
    pub can_cancel: bool,
    pub can_resume: bool,
}

/// A file from before unified storage, as the older tables record it.
struct LegacyFile {
    namespace: &'static str,
    legacy_id: String,
    variant: String,
    kind: String,
    pub(crate) path: String,
    camera: Option<String>,
    created: f64,
    /// Something is still writing it, or reading it for work in progress.
    active: bool,
}

/// The MIME type recorded for a legacy file. Only the image and video types
/// below are ever served inline; everything else is a download regardless.
fn guess_mime_type(name: &str) -> &'static str {
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "webm" => "video/webm",
        "mpg" | "mpeg" => "video/mpeg",
        "json" => "application/json",
        "zip" => "application/zip",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "pdf" => "application/pdf",
        _ => DEFAULT_MIME_TYPE,
    }
}

/// The id a file is catalogued under when a preview first indexes it. This
/// scheme (a URL-namespace UUID over the node id and the file's old name) is
/// deliberately not the one `adopt_existing` uses; both exist in the field
/// and each must keep producing the ids it always produced.
pub fn indexed_artifact_id(
    node_id: &str,
    namespace: &str,
    legacy_id: &str,
    variant: &str,
) -> String {
    let name = format!("tailcam:{node_id}:{namespace}:{legacy_id}:{variant}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes()).to_string()
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn skipped(artifact_id: &str, path: &Path, kind: &str, size_bytes: i64, reason: &str) -> PlanItem {
    PlanItem {
        artifact_id: artifact_id.to_string(),
        name: file_name(path),
        kind: kind.to_string(),
        size_bytes,
        action: "skip".to_string(),
        reason: Some(reason.to_string()),
    }
}

/// A failure that means "this file is not what was reviewed" rather than "the
/// storage it is on has a problem".
fn is_file_problem(error: &Error) -> bool {
    matches!(error, Error::Io(_) | Error::Value(_))
}

/// In tests, stands in for (or wraps) the transfer of one artifact.
#[cfg(test)]
type TransferHook = Arc<dyn Fn(&dyn Fn() -> Result<Artifact>) -> Result<Artifact> + Send + Sync>;

pub struct MigrationService {
    storage: Arc<StorageService>,
    resolve_peer: Option<ResolvePeer>,
    /// Serializes enqueueing, cancelling and resuming against the worker's
    /// decisions about what to do next.
    lock: Mutex<()>,
    pub(crate) stop: Event,
    worker: Mutex<Option<Worker>>,
    active_job: Mutex<Option<String>>,
    /// Tests drive the worker loop themselves so that every persistence
    /// boundary is exact.
    #[cfg(test)]
    pub(crate) manual_worker: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) transfer_hook: Mutex<Option<TransferHook>>,
}

impl MigrationService {
    pub fn new(storage: Arc<StorageService>, resolve_peer: Option<ResolvePeer>) -> Result<Self> {
        let service = Self {
            storage,
            resolve_peer,
            lock: Mutex::new(()),
            stop: Event::default(),
            worker: Mutex::new(None),
            active_job: Mutex::new(None),
            #[cfg(test)]
            manual_worker: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            transfer_hook: Mutex::new(None),
        };
        // Resumption is explicit; a restart must not silently restart deletion.
        for mut job in service.jobs()? {
            if job.state == "running" || job.state == "queued" {
                job.set("paused", "Interrupted; resume the reviewed plan");
                service.save_job(&job)?;
            }
        }
        Ok(service)
    }

    fn save(&self, table: &str, key: &str, value: &impl Serialize) -> Result<()> {
        let encoded = pyjson::dumps(value);
        self.storage.catalog.with(|conn| {
            conn.execute(
                &format!(
                    "INSERT INTO {table} VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data"
                ),
                params![key, encoded],
            )?;
            Ok(())
        })
    }

    pub(crate) fn save_job(&self, job: &Job) -> Result<()> {
        self.save("storage_migrations", &job.migration_id, job)
    }

    pub(crate) fn save_preview(&self, preview: &Preview) -> Result<()> {
        self.save("storage_migration_previews", &preview.preview_id, preview)
    }

    fn load<T: for<'de> Deserialize<'de>>(&self, table: &str, key: &str) -> Result<T> {
        let row: Option<String> = self.storage.catalog.with(|conn| {
            Ok(conn
                .query_row(&format!("SELECT data FROM {table} WHERE id=?1"), [key], |row| {
                    row.get(0)
                })
                .optional()?)
        })?;
        match row {
            Some(data) => Ok(serde_json::from_str(&data)?),
            None => refuse("migration_missing", "Migration plan was not found.", 404),
        }
    }

    pub(crate) fn load_job(&self, key: &str) -> Result<Job> {
        self.load("storage_migrations", key)
    }

    pub(crate) fn load_preview(&self, key: &str) -> Result<Preview> {
        self.load("storage_migration_previews", key)
    }

    fn public(&self, job: &Job) -> MigrationStatus {
        let active = self.active_job.lock().as_deref() == Some(job.migration_id.as_str());
        MigrationStatus {
            migration_id: job.migration_id.clone(),
            state: job.state.clone(),
            phase: job.phase.clone(),
            completed_items: job.completed_items,
            total_items: job.total_items,
            bytes_done: job.bytes_done,
            total_bytes: job.total_bytes,
            detail: job.detail.clone(),
            remove_source: job.remove_source,
            destination: job.destination.clone(),
            can_cancel: matches!(job.state.as_str(), "queued" | "running" | "paused" | "failed"),
            can_resume: matches!(job.state.as_str(), "paused" | "failed" | "cancelled") && !active,
        }
    }

    pub fn get(&self, migration_id: &str) -> Result<MigrationStatus> {
        Ok(self.public(&self.load_job(migration_id)?))
    }

    fn jobs(&self) -> Result<Vec<Job>> {
        let rows: Vec<String> = self.storage.catalog.with(|conn| {
            let mut statement =
                conn.prepare("SELECT data FROM storage_migrations ORDER BY rowid")?;
            let rows =
                statement.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        rows.iter().map(|data| Ok(serde_json::from_str(data)?)).collect()
    }

    /// The hundred most recent jobs, newest first.
    pub fn list(&self) -> Result<Vec<MigrationStatus>> {
        let jobs = self.jobs()?;
        let recent = &jobs[jobs.len().saturating_sub(100)..];
        Ok(recent.iter().rev().map(|job| self.public(job)).collect())
    }

    /// Read only a stable regular file beneath the registered source root.
    ///
    /// The file is reached by descending from the root's open directory one
    /// component at a time, refusing a symbolic link at every step, so a
    /// link planted anywhere under the root cannot make this node hash (and
    /// later move or delete) a file outside it. The file must also be the
    /// same file, unchanged, before and after it was read.
    fn fingerprint(&self, path: &Path, location: &StorageLocation) -> Result<(Stat, String)> {
        let moved = || Error::value("source path changed");
        let root = self.storage.locations.verify(location)?;
        let relative = fsx::relative_to(path, &root).ok_or_else(moved)?;
        if relative.as_os_str().is_empty()
            || relative.components().any(|part| part == std::path::Component::ParentDir)
            || !fsx::same_path(&fsx::resolve_strict(path)?, path)
        {
            return Err(moved());
        }
        self.storage.locations.with_root(&location.location_id, |root| {
            let changed = || Error::value("source changed while reading");
            let mut located = root.locate(&relative)?;
            let before = fsx::fstat(&located.file)?;
            if !before.is_file {
                return Err(Error::value("source is not regular"));
            }
            let mut hasher = Sha256::new();
            let mut size: u64 = 0;
            let mut buffer = vec![0u8; 1024 * 1024];
            loop {
                let read = located.file.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                size += read as u64;
                if size > before.size {
                    return Err(changed());
                }
                hasher.update(&buffer[..read]);
            }
            let after = fsx::fstat(&located.file)?;
            // The name must still lead to the file that was just read.
            let named = located.named_stat()?;
            if before.change_key() != after.change_key()
                || before.change_key() != named.change_key()
                || size != before.size
            {
                return Err(changed());
            }
            if !fsx::same_path(&fsx::resolve_strict(path)?, path) {
                return Err(moved());
            }
            self.storage.locations.verify(location)?;
            Ok((before, hex(&hasher.finalize())))
        })
    }

    /// Whether the legacy item an alias names is in use right now.
    fn alias_active(&self, namespace: &str, legacy_id: &str) -> Result<bool> {
        self.storage.catalog.with(|conn| {
            let exists = |sql: &str| -> Result<bool> {
                Ok(conn
                    .query_row(sql, [legacy_id], |row| row.get::<_, i64>(0))
                    .optional()?
                    .is_some())
            };
            match namespace {
                "timelapse" => {
                    let row: Option<(String, String)> = conn
                        .query_row(
                            "SELECT state,smooth_state FROM timelapses WHERE id=?1",
                            [legacy_id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?;
                    Ok(row.is_some_and(|(state, smooth)| {
                        state == "capturing" || state == "encoding" || smooth == "processing"
                    }))
                }
                "motion" => exists("SELECT 1 FROM motion_events WHERE id=?1 AND end_ts IS NULL"),
                "media" => {
                    exists("SELECT 1 FROM motion_events WHERE recording_id=?1 AND end_ts IS NULL")
                }
                "model" => exists("SELECT 1 FROM models WHERE id=?1 AND active=1"),
                "sample" => exists(
                    "SELECT 1 FROM dataset_samples s \
                     JOIN training_runs r ON r.dataset_id=s.dataset_id \
                     WHERE s.id=?1 AND r.status IN ('queued','preparing','training')",
                ),
                _ => Ok(false),
            }
        })
    }

    fn artifact_active(&self, artifact_id: &str) -> Result<bool> {
        let aliases: Vec<(String, String)> = self.storage.catalog.with(|conn| {
            let mut statement = conn
                .prepare("SELECT namespace,legacy_id FROM storage_aliases WHERE artifact_id=?1")?;
            let rows = statement
                .query_map([artifact_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        for (namespace, legacy_id) in aliases {
            if self.alias_active(&namespace, &legacy_id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Every file the older tables know about, wherever it is.
    fn legacy_files(&self) -> Result<Vec<LegacyFile>> {
        struct Media(i64, String, String, Option<String>, Option<String>, f64);
        struct Timelapse {
            id: i64,
            state: String,
            smooth_state: String,
            paths: [Option<String>; 3],
            frames_dir: Option<String>,
            camera: Option<String>,
            created: f64,
        }
        let (media, timelapses, samples, events, models) = self.storage.catalog.with(|conn| {
            let media: Vec<Media> = conn
                .prepare("SELECT id,media_type,path,thumbnail,camera_id,created_ts FROM media ORDER BY id")?
                .query_map([], |row| {
                    Ok(Media(row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let timelapses: Vec<Timelapse> = conn
                .prepare(
                    "SELECT id,state,smooth_state,video_path,smooth_path,thumb_path,frames_dir,\
                     camera_id,created_ts FROM timelapses ORDER BY id",
                )?
                .query_map([], |row| {
                    Ok(Timelapse {
                        id: row.get(0)?,
                        state: row.get(1)?,
                        smooth_state: row.get(2)?,
                        paths: [row.get(3)?, row.get(4)?, row.get(5)?],
                        frames_dir: row.get(6)?,
                        camera: row.get(7)?,
                        created: row.get(8)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            type Sample = (i64, Option<String>, Option<String>, Option<String>, f64);
            let samples: Vec<Sample> = conn
                .prepare("SELECT id,path,thumb,camera_id,created_ts FROM dataset_samples ORDER BY id")?
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            type MotionEvent = (i64, String, Option<String>, f64, Option<f64>);
            let events: Vec<MotionEvent> = conn
                .prepare(
                    "SELECT id,thumb_path,camera_id,start_ts,end_ts FROM motion_events \
                     WHERE thumb_path IS NOT NULL ORDER BY id",
                )?
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            let models: Vec<(i64, String, f64, i64)> = conn
                .prepare(
                    "SELECT id,path,created_ts,active FROM models \
                     WHERE kind='trained' AND path!='' ORDER BY id",
                )?
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok((media, timelapses, samples, events, models))
        })?;

        let present = |path: Option<String>| path.filter(|path| !path.is_empty());
        let mut files = Vec::new();
        for Media(id, media_type, path, thumbnail, camera, created) in media {
            let active = self.alias_active("media", &id.to_string())?;
            files.push(LegacyFile {
                namespace: "media",
                legacy_id: id.to_string(),
                variant: "file".to_string(),
                kind: media_type,
                path,
                camera: camera.clone(),
                created,
                active,
            });
            if let Some(thumbnail) = present(thumbnail) {
                files.push(LegacyFile {
                    namespace: "media",
                    legacy_id: id.to_string(),
                    variant: "thumbnail".to_string(),
                    kind: "thumbnail".to_string(),
                    path: thumbnail,
                    camera,
                    created,
                    active,
                });
            }
        }
        for row in timelapses {
            let active = row.state == "capturing"
                || row.state == "encoding"
                || row.smooth_state == "processing";
            let outputs = [
                ("timelapse_video", "video"),
                ("timelapse_smooth", "smooth"),
                ("thumbnail", "thumbnail"),
            ];
            for (path, (kind, variant)) in row.paths.into_iter().zip(outputs) {
                if let Some(path) = present(path) {
                    files.push(LegacyFile {
                        namespace: "timelapse",
                        legacy_id: row.id.to_string(),
                        variant: variant.to_string(),
                        kind: kind.to_string(),
                        path,
                        camera: row.camera.clone(),
                        created: row.created,
                        active,
                    });
                }
            }
            let Some(frames_dir) = present(row.frames_dir).map(PathBuf::from) else { continue };
            if !frames_dir.is_dir() || fsx::is_symlink(&frames_dir) {
                continue;
            }
            // Frames are numbered stills: exactly six digits and ".jpg".
            for entry in std::fs::read_dir(&frames_dir).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(stem) = name.strip_suffix(".jpg") else { continue };
                if stem.len() != 6 || !stem.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                files.push(LegacyFile {
                    namespace: "timelapse",
                    legacy_id: row.id.to_string(),
                    variant: format!("frame/{stem}"),
                    kind: "timelapse_frame".to_string(),
                    path: path_text(&frames_dir.join(&name))?,
                    camera: row.camera.clone(),
                    created: row.created,
                    active,
                });
            }
        }
        for (id, path, thumb, camera, created) in samples {
            for (path, kind, variant) in
                [(path, "training_sample", "file"), (thumb, "thumbnail", "thumbnail")]
            {
                if let Some(path) = present(path) {
                    files.push(LegacyFile {
                        namespace: "sample",
                        legacy_id: id.to_string(),
                        variant: variant.to_string(),
                        kind: kind.to_string(),
                        path,
                        camera: camera.clone(),
                        created,
                        active: self.alias_active("sample", &id.to_string())?,
                    });
                }
            }
        }
        for (id, thumb_path, camera, start_ts, end_ts) in events {
            files.push(LegacyFile {
                namespace: "motion",
                legacy_id: id.to_string(),
                variant: "thumbnail".to_string(),
                kind: "analysis_evidence".to_string(),
                path: thumb_path,
                camera,
                created: start_ts,
                active: end_ts.is_none(),
            });
        }
        for (id, path, created, active) in models {
            if Path::new(&path).is_file() {
                files.push(LegacyFile {
                    namespace: "model",
                    legacy_id: id.to_string(),
                    variant: "file".to_string(),
                    kind: "model_output".to_string(),
                    path,
                    camera: Some(String::new()),
                    created,
                    active: active != 0,
                });
            }
        }
        Ok(files)
    }

    /// Put the legacy files that lie under `location` into the catalog, in
    /// place. Returns the ones that cannot be migrated, each with its reason.
    fn index_legacy(&self, location: &StorageLocation) -> Result<Vec<PlanItem>> {
        let root = self.storage.locations.verify(location)?;
        let node_id = &self.storage.node_id;
        let mut excluded = Vec::new();
        let mut count = 0;
        for file in self.legacy_files()? {
            let path = PathBuf::from(&file.path);
            if !fsx::is_within(&path, &root) {
                continue;
            }
            count += 1;
            if count > MAX_ITEMS {
                return refuse(
                    "migration_too_large",
                    "Select a smaller source; preview supports 10,000 files.",
                    422,
                );
            }
            let previous = self.storage.catalog.resolve_alias(
                file.namespace,
                &file.legacy_id,
                &file.variant,
            )?;
            let mut reason = if file.active { "active output" } else { "" };
            // Whether the path is anything other than a plain file reached
            // without a link; an error means it cannot be examined at all.
            let irregular = fsx::stat(&path).and_then(|info| {
                let irregular = fsx::is_symlink(&path)
                    || !info.is_file
                    || !fsx::same_path(&fsx::resolve_strict(&path)?, &path);
                Ok((info, irregular))
            });
            match irregular {
                Ok((info, irregular)) => {
                    if irregular {
                        reason = "symbolic link or nonregular file";
                    }
                    if i128::from(info.size)
                        > i128::from(self.storage.get_policy()?.artifact_max_bytes)
                    {
                        reason = "exceeds artifact size limit";
                    }
                }
                Err(_) => reason = "missing or unreadable file",
            }
            if !reason.is_empty() {
                let known = previous.as_ref().map_or("", |artifact| artifact.artifact_id.as_str());
                excluded.push(skipped(known, &path, &file.kind, 0, reason));
                continue;
            }
            if previous.is_some() {
                continue;
            }
            let (info, sha256) = match self.fingerprint(&path, location) {
                Ok(found) => found,
                Err(Error::Io(_) | Error::Value(_) | Error::Storage(_)) => {
                    excluded.push(skipped("", &path, &file.kind, 0, "file changed or unreadable"));
                    continue;
                }
                Err(other) => return Err(other),
            };
            let invalid =
                |what: &str| Error::value(format!("Artifact: legacy {what} is not valid"));
            let identity =
                indexed_artifact_id(node_id, file.namespace, &file.legacy_id, &file.variant);
            let name = file_name(&path);
            let destination =
                DestinationRef::new(node_id.clone(), Some(location.location_id.clone()));
            let artifact = Artifact {
                artifact_id: identity.clone(),
                owner_node_id: node_id.clone(),
                origin_node_id: node_id.clone(),
                camera_id: file.camera.clone().ok_or_else(|| invalid("camera"))?,
                kind: ContentKind::parse(&file.kind).ok_or_else(|| invalid("kind"))?,
                mime_type: guess_mime_type(&name).to_string(),
                size_bytes: i64::try_from(info.size).map_err(|_| invalid("size"))?,
                sha256,
                created_at: file.created,
                updated_at: tailcam_store::now(),
                state: ArtifactState::Committed,
                location_id: Some(location.location_id.clone()),
                requested_destination: destination,
                policy_revision: self.storage.get_policy()?.revision,
                parent_id: None,
                metadata: serde_json::Map::from_iter([
                    ("name".to_string(), Value::from(name)),
                    ("legacy_namespace".to_string(), Value::from(file.namespace)),
                    ("legacy_id".to_string(), Value::from(file.legacy_id.clone())),
                    ("legacy_variant".to_string(), Value::from(file.variant.clone())),
                ]),
                retention: Default::default(),
                replicas: Vec::new(),
                owner_online: None,
                last_seen: None,
            }
            .revalidated()?;
            self.storage.catalog.save(&artifact, Some(&path_text(&path)?), None)?;
            self.storage.catalog.alias(
                file.namespace,
                &file.legacy_id,
                &file.variant,
                &identity,
            )?;
        }
        Ok(excluded)
    }

    /// The destination location as it is right now, which must be ready.
    fn destination(&self, destination: &DestinationRef) -> Result<StorageLocation> {
        let location = if destination.node_id == self.storage.node_id {
            self.storage.locations.describe(destination.location_id.as_deref())?
        } else {
            let base = self.resolve_peer.as_ref().and_then(|resolve| resolve(&destination.node_id));
            let Some(base) = base else {
                return refuse("owner_unavailable", "Destination is unavailable.", 503);
            };
            match self.remote_location(&base, destination) {
                Some(location) => location,
                None => {
                    return refuse(
                        "owner_unavailable",
                        "Destination did not provide a valid location.",
                        503,
                    )
                }
            }
        };
        if location.state != LocationState::Ready {
            return refuse("mount_changed", "Destination mount is not ready.", 503);
        }
        Ok(location)
    }

    fn remote_location(&self, base: &str, destination: &DestinationRef) -> Option<StorageLocation> {
        const LIMIT: usize = 1024 * 1024;
        let request = PeerRequest::new(
            Method::Get,
            format!("{base}/api/v1/storage/locations"),
            Duration::from_secs(5),
        )
        .header("Accept-Encoding", "identity");
        let mut body = Vec::new();
        self.storage
            .transport()
            .send(
                request,
                &mut |head| {
                    if (200..300).contains(&head.status) && head.content_encoding() == "identity" {
                        Ok(())
                    } else {
                        Err(Error::value("destination refused"))
                    }
                },
                &mut collect_body(&mut body, LIMIT, || {
                    Error::value("destination answer is too large")
                }),
            )
            .ok()?;
        let items = location_items(&body, false).filter(|items| items.len() <= 100)?;
        // The entry is chosen on the raw answer, and only that entry has to
        // be a valid location.
        let mut selected = None;
        for item in &items {
            let value: Value = serde_json::from_str(item.get()).ok()?;
            let entry = value.as_object()?;
            let chosen = match &destination.location_id {
                Some(wanted) if !wanted.is_empty() => entry.get("location_id")? == wanted.as_str(),
                _ => entry.get("is_default").is_some_and(|flag| match flag {
                    Value::Null => false,
                    Value::Bool(flag) => *flag,
                    Value::Number(number) => number.as_f64() != Some(0.0),
                    Value::String(text) => !text.is_empty(),
                    Value::Array(items) => !items.is_empty(),
                    Value::Object(map) => !map.is_empty(),
                }),
            };
            if chosen {
                selected = Some(item);
                break;
            }
        }
        let location = StorageLocation::from_json(selected?.get()).ok()?;
        (location.node_id == destination.node_id).then_some(location)
    }

    /// The destination must still be the mount that was reviewed.
    fn check_destination(
        &self,
        destination: &DestinationRef,
        reviewed: &StorageLocation,
    ) -> Result<()> {
        let target = self.destination(&destination.revalidated()?)?;
        if (
            &target.location_id,
            &target.node_id,
            &target.path,
            &target.marker,
            target.device,
            target.inode,
        ) != (
            &reviewed.location_id,
            &reviewed.node_id,
            &reviewed.path,
            &reviewed.marker,
            reviewed.device,
            reviewed.inode,
        ) {
            return refuse("mount_changed", "The reviewed destination identity changed.", 503);
        }
        Ok(())
    }

    /// List what a migration from `source_location_id` to `destination`
    /// would do. Nothing is copied, moved or deleted.
    pub fn preview(
        &self,
        source_location_id: &str,
        destination: &DestinationRef,
        kinds: Option<&[ContentKind]>,
        remove_source: bool,
    ) -> Result<PreviewPlan> {
        let source = self.storage.locations.get(Some(source_location_id))?;
        let target = self.destination(destination)?;
        let destination =
            DestinationRef::new(target.node_id.clone(), Some(target.location_id.clone()));
        if (&destination.node_id, destination.location_id.as_ref())
            == (&source.node_id, Some(&source.location_id))
        {
            return refuse("same_location", "Source and destination must differ.", 422);
        }
        let mut excluded = self.index_legacy(&source)?;
        let rows: Vec<(String, Option<String>)> = self.storage.catalog.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT data,local_path FROM storage_artifacts WHERE owner=?1 AND location=?2 \
                 AND state IN ('committed','replicated') ORDER BY id LIMIT ?3",
            )?;
            let rows = statement
                .query_map(
                    params![self.storage.node_id, source_location_id, (MAX_ITEMS + 1) as i64],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        if rows.len() > MAX_ITEMS {
            return refuse(
                "migration_too_large",
                "Select a smaller source; preview supports 10,000 files.",
                422,
            );
        }
        let mut manifest = Vec::new();
        let mut items = Vec::new();
        for (data, local_path) in rows {
            let artifact = Artifact::from_json(&data)?;
            if kinds.is_some_and(|kinds| !kinds.is_empty() && !kinds.contains(&artifact.kind)) {
                continue;
            }
            let path = PathBuf::from(local_path.unwrap_or_default());
            let id = &artifact.artifact_id;
            if self.artifact_active(id)? {
                if !excluded.iter().any(|item| item.artifact_id == *id) {
                    excluded.push(skipped(
                        id,
                        &path,
                        artifact.kind.as_str(),
                        artifact.size_bytes,
                        "active output",
                    ));
                }
                continue;
            }
            let checked = self.storage.resolve(id).and_then(|resolved| {
                let (info, sha256) = self.fingerprint(&resolved, &source)?;
                if !fsx::same_path(&resolved, &path)
                    || info.size != artifact.size_bytes as u64
                    || sha256 != artifact.sha256
                {
                    return Err(Error::value("artifact file does not match its record"));
                }
                Ok(info)
            });
            let info = match checked {
                Ok(info) => info,
                Err(Error::Io(_) | Error::Value(_) | Error::Storage(_)) => {
                    excluded.push(skipped(
                        id,
                        &path,
                        artifact.kind.as_str(),
                        artifact.size_bytes,
                        "file changed or unavailable",
                    ));
                    continue;
                }
                Err(other) => return Err(other),
            };
            manifest.push(ManifestItem {
                artifact_id: id.clone(),
                sha256: artifact.sha256.clone(),
                size_bytes: artifact.size_bytes,
                path: path_text(&path)?,
                mtime_ns: info.mtime_ns,
                inode: info.ino,
                device: Some(info.dev),
                done: false,
            });
            items.push(PlanItem {
                artifact_id: id.clone(),
                name: file_name(&path),
                kind: artifact.kind.as_str().to_string(),
                size_bytes: artifact.size_bytes,
                action: if remove_source { "move" } else { "copy" }.to_string(),
                reason: None,
            });
        }
        let total = items
            .iter()
            .try_fold(0i64, |total, item| total.checked_add(item.size_bytes))
            .ok_or_else(|| Error::value("migration plan is too large to total"))?;
        let mut blockers = Vec::new();
        if items.is_empty() {
            blockers.push("No eligible committed content in this location".to_string());
        }
        match target.allocatable_bytes {
            Some(allocatable) if total > allocatable => {
                blockers.push("Destination cannot reserve enough space for this plan".to_string());
            }
            Some(_) => {}
            None => blockers.push("Destination capacity is not currently available".to_string()),
        }
        let item_count = items.len() as i64;
        items.extend(excluded);
        let preview = Preview {
            preview_id: Uuid::new_v4().to_string(),
            // Long enough to read the plan, short enough that the files it
            // describes have probably not changed.
            expires_at: tailcam_store::now() + 600.0,
            source_location_id: source_location_id.to_string(),
            source_identity: source,
            target_identity: target,
            destination,
            remove_source,
            item_count,
            total_bytes: total,
            can_start: blockers.is_empty(),
            blockers,
            items,
            manifest,
        };
        self.save_preview(&preview)?;
        Ok(PreviewPlan {
            preview_id: preview.preview_id,
            expires_at: preview.expires_at,
            source_location_id: preview.source_location_id,
            destination: preview.destination,
            remove_source: preview.remove_source,
            item_count: preview.item_count,
            total_bytes: preview.total_bytes,
            can_start: preview.can_start,
            blockers: preview.blockers,
            items: preview.items,
        })
    }

    /// A reviewed file must still be the artifact, in the place, with the
    /// bytes, inode and modification time it was reviewed with.
    fn verify_item(&self, item: &ManifestItem, source: &StorageLocation) -> Result<()> {
        let stale = || Error::value("reviewed file changed");
        let outcome = (|| {
            let artifact = self.storage.catalog.get(&item.artifact_id)?.ok_or_else(stale)?;
            if artifact.owner_node_id != self.storage.node_id
                || artifact.location_id.as_deref() != Some(source.location_id.as_str())
                || !artifact.state.is_settled()
            {
                return Err(stale());
            }
            if self.artifact_active(&item.artifact_id)? {
                return Err(stale());
            }
            let (info, sha256) = self.fingerprint(Path::new(&item.path), source)?;
            if (i128::from(info.size), info.mtime_ns)
                != (i128::from(item.size_bytes), item.mtime_ns)
                || !info.is_recorded_file(item.inode, item.device)
                || sha256 != item.sha256
            {
                return Err(stale());
            }
            Ok(())
        })();
        match outcome {
            Err(err) if is_file_problem(&err) => Err(Error::Storage(StorageError::new(
                "preview_stale",
                "A reviewed source file changed; create a new preview.",
            ))),
            other => other,
        }
    }

    /// Whether an item already arrived, as it can have if an earlier run was
    /// interrupted after the destination committed.
    fn destination_committed(
        &self,
        item: &ManifestItem,
        destination: &DestinationRef,
    ) -> Result<bool> {
        Ok(self.storage.catalog.get(&item.artifact_id)?.is_some_and(|artifact| {
            artifact.state.is_settled()
                && artifact.owner_node_id == destination.node_id
                && artifact.location_id == destination.location_id
                && artifact.sha256 == item.sha256
                && artifact.size_bytes == item.size_bytes
        }))
    }

    /// Turn a preview into a job and queue it.
    pub fn start(self: &Arc<Self>, preview_id: &str) -> Result<MigrationStatus> {
        {
            let _guard = self.lock.lock();
            // Double submission returns the same persistent operation.
            let existing: Option<String> = self.storage.catalog.with(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT data FROM storage_migrations WHERE id=?1",
                        [preview_id],
                        |row| row.get(0),
                    )
                    .optional()?)
            })?;
            if let Some(existing) = existing {
                return Ok(self.public(&serde_json::from_str(&existing)?));
            }
            let preview = self.load_preview(preview_id)?;
            if !preview.can_start || preview.expires_at < tailcam_store::now() {
                return refuse("preview_stale", "Migration preview expired or cannot start.", 409);
            }
            self.storage.locations.verify(&preview.source_identity)?;
            self.check_destination(&preview.destination, &preview.target_identity)?;
            for item in &preview.manifest {
                self.verify_item(item, &preview.source_identity)?;
            }
            self.save_job(&Job {
                migration_id: preview_id.to_string(),
                state: "queued".to_string(),
                phase: "queued".to_string(),
                completed_items: 0,
                total_items: preview.item_count,
                bytes_done: 0,
                total_bytes: preview.total_bytes,
                detail: "Reviewed copy queued".to_string(),
                remove_source: preview.remove_source,
                destination: preview.destination,
                source_identity: preview.source_identity,
                target_identity: preview.target_identity,
                manifest: preview.manifest,
            })?;
        }
        self.ensure_worker()?;
        self.get(preview_id)
    }

    fn ensure_worker(self: &Arc<Self>) -> Result<()> {
        #[cfg(test)]
        if self.manual_worker.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        let _guard = self.lock.lock();
        let mut worker = self.worker.lock();
        if worker.as_ref().is_some_and(Worker::is_alive) {
            return Ok(());
        }
        self.stop.clear();
        let service = self.clone();
        *worker = Some(Worker::spawn("storage-migration", move || service.run())?);
        Ok(())
    }

    /// Forget the worker if it is the current thread.
    fn retire(&self) {
        let mut worker = self.worker.lock();
        if worker.as_ref().is_some_and(|worker| worker.thread == std::thread::current().id()) {
            *worker = None;
        }
    }

    /// The worker: take queued jobs one at a time until none is left.
    pub(crate) fn run(&self) {
        loop {
            let key = {
                // Picking work and retiring the worker use the same lock as enqueue.
                // A start racing this exit therefore always creates a live worker.
                let _guard = self.lock.lock();
                let pending = if self.stop.is_set() {
                    None
                } else {
                    self.jobs()
                        .ok()
                        .and_then(|jobs| jobs.into_iter().find(|job| job.state == "queued"))
                };
                let Some(pending) = pending else {
                    self.retire();
                    return;
                };
                *self.active_job.lock() = Some(pending.migration_id.clone());
                pending.migration_id
            };
            let outcome =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.process_job(&key)));
            if !matches!(outcome, Ok(Ok(()))) {
                // Includes unexpected implementation/transport errors. Never store
                // exception text: it can contain peer addresses and private paths.
                let _guard = self.lock.lock();
                if let Ok(mut job) = self.load_job(&key) {
                    if job.state != "cancelled" {
                        job.set(
                            "failed",
                            "Migration stopped; inspect storage availability \
                             and resume or create a new preview",
                        );
                    }
                    let _ = self.save_job(&job);
                }
            }
            let _guard = self.lock.lock();
            *self.active_job.lock() = None;
        }
    }

    /// Whether work on `job` must stop here. A shutdown pauses the job; a
    /// cancellation has already been recorded by whoever asked for it.
    fn stopped(&self, job: &mut Job) -> Result<bool> {
        if job.state == "cancelled" {
            return Ok(true);
        }
        if self.stop.is_set() {
            job.set("paused", "Stopped between files; verified copies are preserved");
            self.save_job(job)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn process_job(&self, key: &str) -> Result<()> {
        let planned = {
            let _guard = self.lock.lock();
            let mut job = self.load_job(key)?;
            if self.stopped(&mut job)? {
                return Ok(());
            }
            job.set("running", "Copying and verifying reviewed content");
            job.phase = "copying".to_string();
            self.save_job(&job)?;
            job.manifest
        };
        for planned in &planned {
            let (latest, item) = {
                let _guard = self.lock.lock();
                let mut latest = self.load_job(key)?;
                if self.stopped(&mut latest)? {
                    return Ok(());
                }
                let item = latest
                    .manifest
                    .iter()
                    .find(|item| item.artifact_id == planned.artifact_id)
                    .cloned()
                    .ok_or_else(|| Error::value("migration manifest lost an item"))?;
                if item.done {
                    continue;
                }
                (latest, item)
            };
            self.check_destination(&latest.destination, &latest.target_identity)?;
            if self.artifact_active(&item.artifact_id)? {
                return refuse(
                    "active_output",
                    "A reviewed artifact is in use; wait for its producer to finish.",
                    409,
                );
            }
            if !self.destination_committed(&item, &latest.destination)? {
                self.verify_item(&item, &latest.source_identity)?;
            }
            {
                let _guard = self.lock.lock();
                if self.stopped(&mut self.load_job(key)?)? {
                    return Ok(());
                }
            }
            let transfer = || {
                self.storage.transfer_artifact(
                    &item.artifact_id,
                    &latest.destination,
                    latest.remove_source,
                    Some(&latest.source_identity.location_id),
                )
            };
            #[cfg(not(test))]
            let artifact = transfer()?;
            #[cfg(test)]
            let artifact = {
                let hook = self.transfer_hook.lock().clone();
                match hook {
                    Some(hook) => hook(&transfer),
                    None => transfer(),
                }?
            };
            if artifact.sha256 != item.sha256
                || artifact.size_bytes != item.size_bytes
                || artifact.owner_node_id != latest.destination.node_id
                || artifact.location_id != latest.destination.location_id
                || !artifact.state.is_settled()
            {
                return refuse(
                    "verification_failed",
                    "Destination did not confirm the reviewed bytes.",
                    409,
                );
            }
            let _guard = self.lock.lock();
            // Cancellation can arrive during transfer. Merge progress into the
            // latest durable job instead of overwriting the cancellation state.
            let mut latest = self.load_job(key)?;
            for recorded in &mut latest.manifest {
                if recorded.artifact_id == item.artifact_id {
                    recorded.done = true;
                }
            }
            latest.completed_items = latest.manifest.iter().filter(|item| item.done).count() as i64;
            latest.bytes_done =
                latest.manifest.iter().filter(|item| item.done).map(|item| item.size_bytes).sum();
            self.save_job(&latest)?;
            if self.stopped(&mut latest)? {
                return Ok(());
            }
        }
        let _guard = self.lock.lock();
        let mut latest = self.load_job(key)?;
        if !self.stopped(&mut latest)? {
            latest.set("completed", "Reviewed content verified at destination");
            self.save_job(&latest)?;
        }
        Ok(())
    }

    /// Ask a job to stop. A file that is mid-transfer still finishes and is
    /// verified; nothing is rolled back.
    pub fn cancel(&self, migration_id: &str) -> Result<MigrationStatus> {
        let _guard = self.lock.lock();
        let mut job = self.load_job(migration_id)?;
        if job.state != "completed" {
            job.set(
                "cancelled",
                "Cancellation requested; an in-flight file may finish verification",
            );
            self.save_job(&job)?;
        }
        Ok(self.public(&job))
    }

    /// Queue a paused, failed or cancelled job again, after checking that
    /// what remains of it is still what was reviewed.
    pub fn resume(self: &Arc<Self>, migration_id: &str) -> Result<MigrationStatus> {
        {
            let _guard = self.lock.lock();
            let mut job = self.load_job(migration_id)?;
            let active = self.active_job.lock().as_deref() == Some(migration_id);
            if active || !matches!(job.state.as_str(), "paused" | "failed" | "cancelled") {
                return refuse(
                    "migration_active",
                    "Wait for active work to stop before resuming.",
                    409,
                );
            }
            self.check_destination(&job.destination, &job.target_identity)?;
            for item in job.manifest.iter().filter(|item| !item.done) {
                if self.artifact_active(&item.artifact_id)? {
                    return refuse(
                        "active_output",
                        "A reviewed artifact is in use; wait for its producer to finish.",
                        409,
                    );
                }
                // A prior attempt can have committed the destination and removed
                // the source before saving progress. Replay finishes any cleanup.
                if !self.destination_committed(item, &job.destination)? {
                    self.verify_item(item, &job.source_identity)?;
                }
            }
            job.set("queued", "Reviewed migration queued to resume");
            self.save_job(&job)?;
        }
        self.ensure_worker()?;
        self.get(migration_id)
    }

    /// Stop after the file in progress. The job is left paused.
    pub fn shutdown(&self) {
        self.stop.set();
        let finished = self.worker.lock().as_ref().map(|worker| worker.finished.clone());
        if let Some(finished) = finished {
            finished.wait(Duration::from_secs(5));
        }
    }
}
