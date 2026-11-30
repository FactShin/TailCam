//! Bounded, idempotent offset transfers with checksum-verified atomic commit.
//!
//! Ported from `src/tailcam/storage/transfers.py`. A sender declares an
//! artifact, uploads it in chunks, and asks for a commit. It may lose its
//! connection or its process at any point and so may the receiver; whatever
//! happens, the sender asks for the acknowledged offset and carries on, and
//! the catalog never lists bytes that were not verified and made durable.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::catalog::ArtifactCatalog;
use crate::error::{refuse, Error, Result};
use crate::fsx::{self, OpenMode, Root};
use crate::lax;
use crate::locations::{path_text, LocationRegistry};
use crate::models::{
    same_content, Artifact, ArtifactState, ContentKind, Contract, DestinationRef, Transfer,
    TransferDirection, TransferManifest, TransferState, Validate, MAX_CHUNK_BYTES,
};
use crate::RoleCheck;

/// Lower-case hex, as `hashlib`'s `hexdigest`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// Open a transfer file inside the verified root and make sure it is a plain
/// file with exactly one name.
///
/// Two things are refused, and both exist to keep an upload from being
/// steered into a file it should never touch:
///
/// * a symbolic link (the open itself fails, see [`Root::open_file`]);
/// * a hard link (`st_nlink != 1`): the incoming name could have been linked
///   to another file on the same volume, and writing "the upload" would then
///   overwrite that file's contents.
fn open(root: &Root, name: &str, mode: OpenMode) -> Result<File> {
    #[cfg(test)]
    hooks::before_open(root.path());
    let file = root.open_file(name, mode)?;
    let info = fsx::fstat(&file)?;
    if !info.is_file || info.nlink != 1 {
        return refuse("invalid_file", "Transfer target is not a regular file.", 409);
    }
    Ok(file)
}

fn not_found(error: &Error) -> bool {
    matches!(error, Error::Io(err) if err.kind() == std::io::ErrorKind::NotFound)
}

/// Size and SHA-256 of everything left in `stream`.
pub(crate) fn digest(stream: &mut impl Read) -> std::io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut size: u64 = 0;
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        size += read as u64;
        hasher.update(&buffer[..read]);
    }
    Ok((size, hex(&hasher.finalize())))
}

/// Read until `buffer` is full or the stream ends; returns how much was read.
pub(crate) fn read_full(stream: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match stream.read(&mut buffer[filled..])? {
            0 => break,
            read => filled += read,
        }
    }
    Ok(filled)
}

/// The name an artifact's bytes are stored under: opaque, derived only from
/// its id, never from anything the sender chose.
pub fn artifact_filename(artifact: &Artifact) -> String {
    let mut suffix = match artifact.kind {
        ContentKind::Recording | ContentKind::TimelapseVideo | ContentKind::TimelapseSmooth => {
            ".mp4"
        }
        ContentKind::Snapshot
        | ContentKind::Thumbnail
        | ContentKind::TimelapseFrame
        | ContentKind::AnalysisEvidence
        | ContentKind::TrainingSample => ".jpg",
        ContentKind::Annotation => ".json",
        ContentKind::ModelOutput => ".pt",
        ContentKind::Export => ".zip",
    }
    .to_string();
    // Manifest files and model directory members need their actual, harmless extension.
    let requested = artifact
        .metadata
        .get("filename")
        .and_then(|name| name.as_str())
        .and_then(|name| std::path::Path::new(name).extension())
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_lowercase()));
    if let Some(requested) = requested {
        if [".pt", ".json", ".yaml", ".txt", ".safetensors", ".bin", ".zip"]
            .contains(&requested.as_str())
        {
            suffix = requested;
        }
    }
    format!(".tailcam-object-{}{suffix}", artifact.artifact_id)
}

fn incoming_name(transfer: &Transfer) -> String {
    format!(".tailcam-incoming-{}", transfer.transfer_id)
}

struct Row {
    manifest: String,
    data: String,
}

type SizeLimit = Box<dyn Fn() -> Result<i64> + Send + Sync>;

pub struct TransferReceiver {
    catalog: Arc<ArtifactCatalog>,
    locations: Arc<LocationRegistry>,
    role_check: RoleCheck,
    max_artifact_bytes: SizeLimit,
    /// At most this many transfers may be open at once (128). Each one holds
    /// a space reservation, so the bound also bounds reserved space.
    max_active_transfers: AtomicI64,
}

impl TransferReceiver {
    pub const MAX_ACTIVE_TRANSFERS: i64 = 128;

    pub fn new(
        catalog: Arc<ArtifactCatalog>,
        locations: Arc<LocationRegistry>,
        role_check: RoleCheck,
        max_artifact_bytes: impl Fn() -> Result<i64> + Send + Sync + 'static,
    ) -> Self {
        Self {
            catalog,
            locations,
            role_check,
            max_artifact_bytes: Box::new(max_artifact_bytes),
            max_active_transfers: AtomicI64::new(Self::MAX_ACTIVE_TRANSFERS),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_max_active_transfers(&self, limit: i64) {
        self.max_active_transfers.store(limit, Ordering::Relaxed);
    }

    fn row(&self, transfer_id: &str) -> Result<Row> {
        let missing = || refuse("transfer_missing", "Transfer does not exist.", 404);
        let Some(transfer_id) = lax::py_uuid(transfer_id) else { return missing() };
        let row = self.catalog.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT manifest,data FROM storage_transfers WHERE id=?1",
                    [&transfer_id],
                    |row| Ok(Row { manifest: row.get(0)?, data: row.get(1)? }),
                )
                .optional()?)
        })?;
        match row {
            Some(row) => Ok(row),
            None => missing(),
        }
    }

    /// Declare a transfer. Declaring the same one again returns the same
    /// transfer, so a sender that never saw the answer can simply repeat it.
    pub fn begin(&self, manifest: &TransferManifest) -> Result<Transfer> {
        (self.role_check)()?;
        let mut manifest = manifest.revalidated()?;
        if manifest.destination.node_id != self.catalog.node_id {
            return refuse("owner_mismatch", "Transfer destination is another node.", 409);
        }
        if manifest.artifact.size_bytes > (self.max_artifact_bytes)()? {
            return refuse(
                "artifact_too_large",
                "Artifact exceeds the receiver's size limit.",
                413,
            );
        }
        let location = self.locations.get(manifest.destination.location_id.as_deref())?;
        self.locations.verify(&location)?;
        manifest.destination.location_id = Some(location.location_id.clone());
        let encoded = manifest.to_json()?;
        self.catalog.transaction(|conn| {
            let row: Option<Row> = conn
                .query_row(
                    "SELECT manifest,data FROM storage_transfers WHERE (origin=?1 AND idempotency_key=?2) \
                     OR (artifact_id=?3 AND location=?4)",
                    params![
                        manifest.artifact.origin_node_id,
                        manifest.idempotency_key,
                        manifest.artifact.artifact_id,
                        location.location_id,
                    ],
                    |row| Ok(Row { manifest: row.get(0)?, data: row.get(1)? }),
                )
                .optional()?;
            if let Some(row) = row {
                let old = TransferManifest::from_json(&row.manifest)?;
                // Mutable delivery observations do not create a different content identity.
                if !same_content(&old.artifact, &manifest.artifact)
                    || old.destination != manifest.destination
                {
                    return refuse(
                        "transfer_conflict",
                        "Transfer identity has a different manifest.",
                        409,
                    );
                }
                return Transfer::from_json(&row.data);
            }
            if let Some(existing) = self.catalog.get(&manifest.artifact.artifact_id)? {
                if existing.sha256 != manifest.artifact.sha256
                    || existing.size_bytes != manifest.artifact.size_bytes
                    || existing.origin_node_id != manifest.artifact.origin_node_id
                    || existing.state == ArtifactState::Deleted
                {
                    return refuse("artifact_conflict", "Artifact identity is already registered.", 409);
                }
            }
            let active: i64 = conn.query_row(
                "SELECT COUNT(*) FROM storage_transfers \
                 WHERE json_extract(data,'$.state') IN ('receiving','verifying')",
                [],
                |row| row.get(0),
            )?;
            if active >= self.max_active_transfers.load(Ordering::Relaxed) {
                return refuse("transfer_queue_full", "Receiver transfer queue is full.", 429);
            }
            let token = Uuid::new_v4().to_string();
            // The space is promised here, in the same transaction that admits
            // the transfer, so the disk cannot be oversubscribed by transfers
            // that were all admitted against the same free space.
            self.locations.reserve_on(
                conn,
                &token,
                &location.location_id,
                manifest.artifact.size_bytes,
                "transfer",
            )?;
            let now = tailcam_store::now();
            let transfer = Transfer {
                transfer_id: token.clone(),
                artifact_id: manifest.artifact.artifact_id.clone(),
                location_id: location.location_id.clone(),
                offset: 0,
                size_bytes: manifest.artifact.size_bytes,
                state: TransferState::Receiving,
                created_at: now,
                updated_at: now,
                error_code: None,
                direction: TransferDirection::Receiver,
                requested_destination: None,
                actual_owner_node_id: None,
            };
            conn.execute(
                "INSERT INTO storage_transfers VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    token,
                    manifest.artifact.origin_node_id,
                    manifest.idempotency_key,
                    manifest.artifact.artifact_id,
                    encoded,
                    transfer.to_json()?,
                    location.location_id,
                ],
            )?;
            Ok(transfer)
        })
    }

    /// The receiver's durable view of a transfer. After a lost connection the
    /// `offset` here, not the sender's own count, is where to resume.
    pub fn status(&self, transfer_id: &str) -> Result<Transfer> {
        Transfer::from_json(&self.row(transfer_id)?.data)
    }

    pub fn manifest(&self, transfer_id: &str) -> Result<TransferManifest> {
        TransferManifest::from_json(&self.row(transfer_id)?.manifest)
    }

    /// Most recently declared first.
    pub fn list(&self, limit: i64, offset: i64) -> Result<Vec<Transfer>> {
        if !(1..=1000).contains(&limit) || offset < 0 {
            return refuse("invalid_page", "Invalid transfer page.", 422);
        }
        let rows: Vec<String> = self.catalog.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT data FROM storage_transfers ORDER BY rowid DESC LIMIT ?1 OFFSET ?2",
            )?;
            let rows = statement
                .query_map(params![limit, offset], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        rows.iter().map(|data| Transfer::from_json(data)).collect()
    }

    fn save(&self, conn: &Connection, transfer: &mut Transfer) -> Result<()> {
        transfer.updated_at = tailcam_store::now();
        conn.execute(
            "UPDATE storage_transfers SET data=?1 WHERE id=?2",
            params![transfer.to_json()?, transfer.transfer_id],
        )?;
        Ok(())
    }

    /// Accept one chunk at `offset`. `sha256` is the sender's digest of the
    /// chunk, checked before anything touches the disk.
    ///
    /// The whole step runs in one `BEGIN IMMEDIATE` transaction that is held
    /// across the write and the fsync. That makes two things true at once:
    /// two requests for the same transfer cannot interleave their writes, and
    /// the offset recorded in the database is never ahead of the bytes on the
    /// device. If the process dies after the fsync but before the commit, the
    /// file is longer than the acknowledged offset; the next chunk truncates
    /// that unacknowledged tail away before writing.
    pub fn append(
        &self,
        transfer_id: &str,
        offset: i64,
        data: &[u8],
        sha256: &str,
    ) -> Result<Transfer> {
        (self.role_check)()?;
        if offset < 0 || data.is_empty() || data.len() > MAX_CHUNK_BYTES {
            return refuse("invalid_chunk", "Chunk or offset is outside transfer limits.", 413);
        }
        if sha256_hex(data) != sha256 {
            return refuse("checksum_mismatch", "Chunk checksum does not match.", 422);
        }
        let length = data.len() as i64;
        self.catalog.transaction(|conn| {
            let mut transfer = self.status(transfer_id)?;
            if transfer.state != TransferState::Receiving {
                return refuse("transfer_closed", "Transfer does not accept further chunks.", 409);
            }
            if offset > transfer.offset
                || i128::from(offset) + i128::from(length) > i128::from(transfer.size_bytes)
            {
                return refuse(
                    "offset_mismatch",
                    "Resume from the acknowledged transfer offset.",
                    409,
                );
            }
            self.locations.with_root(&transfer.location_id.clone(), |root| {
                let mut stream = open(root, &incoming_name(&transfer), OpenMode::Create)?;
                let acknowledged = transfer.offset as u64;
                let on_disk = fsx::fstat(&stream)?.size;
                if on_disk < acknowledged {
                    return refuse(
                        "transfer_damaged",
                        "Acknowledged transfer bytes are missing.",
                        409,
                    );
                }
                if on_disk > acknowledged {
                    // Bytes past the acknowledged offset were never confirmed
                    // to the sender; it will send them again.
                    stream.set_len(acknowledged)?;
                }
                if offset < transfer.offset {
                    // A retry of bytes already acknowledged (the sender never
                    // saw the answer). It must carry the same bytes: accepting
                    // different ones would mean the sender and the receiver
                    // disagree about the file while both believe it is intact.
                    if offset + length > transfer.offset {
                        return refuse(
                            "offset_mismatch",
                            "Chunk overlaps unacknowledged bytes.",
                            409,
                        );
                    }
                    stream.seek(SeekFrom::Start(offset as u64))?;
                    let mut stored = vec![0u8; data.len()];
                    let read = read_full(&mut stream, &mut stored)?;
                    if stored[..read] != *data {
                        return refuse(
                            "chunk_conflict",
                            "Retried bytes differ from acknowledged bytes.",
                            409,
                        );
                    }
                    return Ok(transfer.clone());
                }
                stream.seek(SeekFrom::Start(offset as u64))?;
                stream.write_all(data)?;
                stream.flush()?;
                // On the device before the offset is recorded.
                fsx::sync(&stream)?;
                drop(stream);
                transfer.offset += length;
                self.save(conn, &mut transfer)?;
                Ok(transfer.clone())
            })
        })
    }

    /// Verify the whole file and publish it as an artifact.
    ///
    /// Order is what makes this crash-safe:
    ///
    /// 1. hash the whole file again (chunk digests prove each chunk, not that
    ///    the file is the declared artifact);
    /// 2. fsync the file, so the verified bytes are on the device;
    /// 3. rename it to its final name (atomic: readers see all or nothing);
    /// 4. fsync the directory, so the new name is on the device too;
    /// 5. record the artifact, in the transaction that was open throughout.
    ///
    /// A crash between 3 and 5 leaves the file under its final name with no
    /// catalog entry. The next commit finds no incoming file, finds the final
    /// one instead, verifies and flushes it again, and records it.
    pub fn commit(&self, transfer_id: &str) -> Result<Artifact> {
        (self.role_check)()?;
        self.catalog.transaction(|conn| {
            let mut transfer = self.status(transfer_id)?;
            let manifest = self.manifest(transfer_id)?;
            if transfer.state == TransferState::Committed {
                return match self.catalog.get(&transfer.artifact_id)? {
                    Some(artifact) => Ok(artifact),
                    None => {
                        refuse("catalog_damaged", "Committed artifact metadata is missing.", 409)
                    }
                };
            }
            if transfer.state != TransferState::Receiving || transfer.offset != transfer.size_bytes
            {
                return refuse(
                    "transfer_incomplete",
                    "All declared bytes must arrive before commit.",
                    409,
                );
            }
            self.locations.with_root(&transfer.location_id.clone(), |root| {
                let incoming = incoming_name(&transfer);
                let final_name = artifact_filename(&manifest.artifact);
                let mut recovered = false;
                let mut stream = match open(root, &incoming, OpenMode::Existing) {
                    Ok(stream) => stream,
                    Err(err) if not_found(&err) => {
                        // Recovery still flushes verified bytes before publishing
                        // metadata. Windows fsync requires a writable handle.
                        match open(root, &final_name, OpenMode::Existing) {
                            Ok(stream) => {
                                recovered = true;
                                stream
                            }
                            Err(err) if not_found(&err) => {
                                if transfer.size_bytes != 0 {
                                    return refuse(
                                        "transfer_damaged",
                                        "Transfer bytes are missing.",
                                        409,
                                    );
                                }
                                // An empty artifact never received a chunk.
                                open(root, &incoming, OpenMode::CreateNew)?
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    Err(err) => return Err(err),
                };
                let (size, sha256) = digest(&mut stream)?;
                if size != transfer.size_bytes as u64 || sha256 != manifest.artifact.sha256 {
                    return refuse(
                        "checksum_mismatch",
                        "Final artifact checksum does not match.",
                        422,
                    );
                }
                fsx::sync(&stream)?;
                drop(stream);
                if !recovered {
                    if !root.anchored() {
                        // No directory handle on this platform: make sure the
                        // path still leads to the registered root right before
                        // publishing a file through it.
                        self.locations.verify(&self.locations.get(Some(&transfer.location_id))?)?;
                    }
                    root.rename(&incoming, &final_name)?;
                }
                root.sync()?;
                #[cfg(test)]
                hooks::after_rename()?;
                let source = DestinationRef::new(
                    manifest.artifact.owner_node_id.clone(),
                    manifest.artifact.location_id.clone(),
                );
                // The sender keeps its copy: remember where, unless that is here.
                let replicas = if manifest.retain_source
                    && source.location_id.is_some()
                    && source != manifest.destination
                {
                    vec![source]
                } else {
                    Vec::new()
                };
                let now = tailcam_store::now();
                let mut artifact = manifest.artifact.clone();
                artifact.owner_node_id = self.catalog.node_id.clone();
                artifact.location_id = Some(transfer.location_id.clone());
                artifact.state = if replicas.is_empty() {
                    ArtifactState::Committed
                } else {
                    ArtifactState::Replicated
                };
                artifact.updated_at = now;
                artifact.replicas = replicas;
                artifact.owner_online = Some(true);
                artifact.last_seen = Some(tailcam_store::now());
                let stored_at = path_text(&root.path().join(&final_name))?;
                self.catalog.save_on(conn, &artifact, Some(&stored_at), None)?;
                transfer.state = TransferState::Committed;
                self.save(conn, &mut transfer)?;
                self.locations.release_on(conn, &transfer.transfer_id)?;
                Ok(artifact)
            })
        })
    }

    /// Abandon a transfer: remove what arrived and give its space back.
    pub fn cancel(&self, transfer_id: &str) -> Result<Transfer> {
        (self.role_check)()?;
        self.catalog.transaction(|conn| {
            let mut transfer = self.status(transfer_id)?;
            if transfer.state == TransferState::Committed {
                return refuse(
                    "already_committed",
                    "Delete the committed artifact explicitly.",
                    409,
                );
            }
            self.locations.with_root(&transfer.location_id, |root| {
                Ok(root.unlink(&incoming_name(&transfer))?)
            })?;
            transfer.state = TransferState::Cancelled;
            self.save(conn, &mut transfer)?;
            self.locations.release_on(conn, &transfer.transfer_id)?;
            Ok(transfer)
        })
    }
}

/// Places where a test can interrupt the receiver, standing in for a crash or
/// for the drive changing under it at the worst moment.
#[cfg(test)]
pub(crate) mod hooks {
    use std::cell::RefCell;
    use std::path::Path;

    use crate::error::{Error, Result};

    type OpenAction = Box<dyn FnMut(&Path)>;

    thread_local! {
        static BEFORE_OPEN: RefCell<Option<OpenAction>> = const { RefCell::new(None) };
        static FAIL_AFTER_RENAME: RefCell<bool> = const { RefCell::new(false) };
    }

    /// Run `action` once, just before this thread next opens a transfer file.
    /// Only the test of directory-relative opens uses it, and those exist on
    /// Unix alone.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn on_next_open(action: impl FnMut(&Path) + 'static) {
        BEFORE_OPEN.with(|slot| *slot.borrow_mut() = Some(Box::new(action)));
    }

    pub(super) fn before_open(root: &Path) {
        let action = BEFORE_OPEN.with(|slot| slot.borrow_mut().take());
        if let Some(mut action) = action {
            action(root);
        }
    }

    /// Make this thread's commits stop after the rename, before the catalog
    /// is written.
    pub(crate) fn fail_after_rename(enabled: bool) {
        FAIL_AFTER_RENAME.with(|flag| *flag.borrow_mut() = enabled);
    }

    pub(super) fn after_rename() -> Result<()> {
        if FAIL_AFTER_RENAME.with(|flag| *flag.borrow()) {
            return Err(Error::Internal("simulated process interruption".to_string()));
        }
        Ok(())
    }
}
