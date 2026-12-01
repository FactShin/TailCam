//! Producing training artifacts through unified storage.
//!
//! Ported from `src/tailcam/media/storage.py` and the model lease of
//! `src/tailcam/training/inference.py`. With a storage policy applied, a
//! sample, a thumbnail, an annotation, a dataset export and a trained model
//! are artifacts the policy places, and work that needs local files (an
//! export, a training run) happens in a workspace with a fixed byte budget.
//! The workspace and the image helpers are the ones recordings and
//! timelapses use, in `tailcam_media::storage`. This module adds what only
//! training needs: copying files into a job, archiving a folder, and
//! fetching a model's weights.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Local, Timelike};
use serde_json::{Map, Value};
use tailcam_media::storage::{self, StoredImage};
use tailcam_storage::models::{Artifact, ContentKind, StoragePolicy};
use tailcam_storage::{StorageService, WorkspaceLease};
use tailcam_store::{ModelRecord, SampleRecord};

use crate::{Result, StudioError};

pub use tailcam_media::storage::{
    image_bound, thumbnail_bytes, thumbnail_size, Details, ProducerWorkspace,
};

/// Whether a storage policy is applied on this node.
pub fn enabled(service: &StorageService) -> Result<bool> {
    Ok(storage::enabled(service)?)
}

/// The file a row may name for an artifact: its path when this node holds
/// the bytes, nothing when another node does.
pub fn local_path(service: &StorageService, artifact: &Artifact) -> Result<String> {
    Ok(storage::local_path(service, artifact)?)
}

/// Record that the item `legacy_id` of `namespace` is now `artifact`, so the
/// URLs that name the item keep working.
pub fn alias(
    service: &StorageService,
    namespace: &str,
    legacy_id: i64,
    variant: &str,
    artifact: &Artifact,
) -> Result<()> {
    Ok(storage::alias(service, namespace, legacy_id, variant, artifact)?)
}

/// Store a training sample of `size` pixels and its thumbnail, both already
/// encoded. Both are admitted before either is written, so a refusal leaves
/// nothing half-stored.
pub fn store_image(
    service: &StorageService,
    size: (u32, u32),
    jpeg_bytes: &[u8],
    thumb_bytes: &[u8],
    camera_id: &str,
    metadata: &Map<String, Value>,
    policy: Option<&StoragePolicy>,
) -> Result<(Artifact, Artifact)> {
    let image = StoredImage {
        kind: ContentKind::TrainingSample,
        size,
        jpeg: jpeg_bytes,
        thumbnail: thumb_bytes,
        camera_id,
        metadata,
    };
    Ok(storage::store_image(service, &image, policy)?)
}

/// Where a sample's image can be read by a job: a verified copy in the
/// job's workspace when the catalog manages it, the row's own path if not.
pub fn sample_path(job: &ProducerWorkspace, sample: &SampleRecord) -> Result<PathBuf> {
    let managed = job.service.catalog.resolve_alias("sample", &sample.id.to_string(), "file")?;
    match managed {
        Some(artifact) => Ok(job.service.materialize(&artifact.artifact_id, &job.lease)?),
        None => Ok(PathBuf::from(&sample.path)),
    }
}

/// Copy a file into the workspace, a megabyte at a time, checking the budget
/// before each one. The target must not exist.
pub fn bounded_copy(job: &ProducerWorkspace, source: &Path, target: &Path) -> Result<()> {
    job.check(std::fs::metadata(source)?.len() as i64)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut input = File::open(source)?;
    let mut output = File::options().write(true).create_new(true).open(target)?;
    let mut chunk = vec![0u8; 1024 * 1024];
    loop {
        let read = input.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        job.check(read as i64)?;
        output.write_all(&chunk[..read])?;
    }
}

fn is_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Every entry below `root`, as paths relative to it.
fn walk(root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        for entry in std::fs::read_dir(root.join(&relative))? {
            let entry = entry?;
            let child = relative.join(entry.file_name());
            // A link is listed, never followed.
            if entry.file_type()?.is_dir() {
                pending.push(child.clone());
            }
            found.push(child);
        }
    }
    Ok(found)
}

/// Pack a folder of the workspace into one ZIP file, stored, not compressed:
/// that costs no processor time and lets the size be known, and checked
/// against the budget, before the archive is opened. Links and anything that
/// is not a plain file or folder are refused.
pub fn archive_tree(job: &ProducerWorkspace, source: &Path, target: &Path) -> Result<PathBuf> {
    let mut entries = walk(source)?;
    // The order Python sorts paths in: folder by folder, not as one string.
    entries.sort_by_key(|path| {
        path.components().map(|part| part.as_os_str().to_os_string()).collect::<Vec<_>>()
    });
    if entries.len() > 10000 || is_symlink(source) {
        return Err(StudioError::refused(
            "unsafe_output",
            "Managed output has too many entries or an unsafe root",
        ));
    }
    let mut files = Vec::new();
    let mut total: i64 = 0;
    for relative in &entries {
        let path = source.join(relative);
        if is_symlink(&path) || !(path.is_file() || path.is_dir()) {
            return Err(StudioError::refused(
                "unsafe_output",
                "Managed output contains a non-regular file",
            ));
        }
        if path.is_file() {
            let name = relative
                .components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            total += std::fs::metadata(&path)?.len() as i64 + name.len() as i64 * 2 + 256;
            files.push((path, name));
        }
    }
    job.check(total + 1024)?;
    let mut archive = StoredZip::new(File::create(target)?, u64::from(u32::MAX));
    for (path, name) in &files {
        archive.add(path, name)?;
    }
    archive.finish()?;
    job.check(0)?;
    Ok(target.to_path_buf())
}

struct ZipEntry {
    name: String,
    crc: u32,
    size: u64,
    offset: u64,
    time: u16,
    date: u16,
    mode: u32,
}

/// Writes a ZIP archive whose members are stored as they are.
struct StoredZip<W: Write + Seek> {
    out: W,
    entries: Vec<ZipEntry>,
    /// Sizes and offsets from this value up are written in the 64-bit form.
    /// It is the format's own limit everywhere but in the tests.
    wide_from: u64,
}

/// The modification time of a file in the two 16-bit fields of a ZIP entry.
/// The format cannot say anything before 1980.
fn dos_time(modified: std::io::Result<std::time::SystemTime>) -> (u16, u16) {
    let when: DateTime<Local> = modified.map(DateTime::from).unwrap_or_else(|_| Local::now());
    if when.year() < 1980 {
        return (0, (1 << 5) | 1);
    }
    let time = (when.hour() << 11) | (when.minute() << 5) | (when.second() / 2);
    let date = (((when.year() - 1980) as u32) << 9) | (when.month() << 5) | when.day();
    (time as u16, date as u16)
}

#[cfg(unix)]
fn file_mode(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;
    meta.mode() & 0xFFFF
}

#[cfg(not(unix))]
fn file_mode(_meta: &std::fs::Metadata) -> u32 {
    // A plain file anyone may read, as Python reports one on Windows.
    0o100666
}

impl<W: Write + Seek> StoredZip<W> {
    fn new(out: W, wide_from: u64) -> Self {
        Self { out, entries: Vec::new(), wide_from }
    }

    fn wide(&self, value: u64) -> bool {
        value >= self.wide_from
    }

    /// The 32-bit field for `value`: the value, or all ones when the real
    /// one is in the 64-bit extra field.
    fn narrow(&self, value: u64) -> u32 {
        if self.wide(value) {
            u32::MAX
        } else {
            value as u32
        }
    }

    fn local_header(&self, entry: &ZipEntry) -> Vec<u8> {
        let wide = self.wide(entry.size);
        let mut header = Vec::with_capacity(64 + entry.name.len());
        header.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        header.extend_from_slice(&(if wide { 45u16 } else { 20 }).to_le_bytes());
        // Bit 11: the name is UTF-8. Set only when it has to be said.
        let flags: u16 = if entry.name.is_ascii() { 0 } else { 0x800 };
        header.extend_from_slice(&flags.to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes()); // stored
        header.extend_from_slice(&entry.time.to_le_bytes());
        header.extend_from_slice(&entry.date.to_le_bytes());
        header.extend_from_slice(&entry.crc.to_le_bytes());
        header.extend_from_slice(&self.narrow(entry.size).to_le_bytes());
        header.extend_from_slice(&self.narrow(entry.size).to_le_bytes());
        header.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        header.extend_from_slice(&(if wide { 20u16 } else { 0 }).to_le_bytes());
        header.extend_from_slice(entry.name.as_bytes());
        if wide {
            header.extend_from_slice(&1u16.to_le_bytes());
            header.extend_from_slice(&16u16.to_le_bytes());
            header.extend_from_slice(&entry.size.to_le_bytes());
            header.extend_from_slice(&entry.size.to_le_bytes());
        }
        header
    }

    /// Append one file under `name`, which uses `/` between folders.
    fn add(&mut self, path: &Path, name: &str) -> std::io::Result<()> {
        let mut input = File::open(path)?;
        let meta = input.metadata()?;
        let (time, date) = dos_time(meta.modified());
        let offset = self.out.stream_position()?;
        let mut entry = ZipEntry {
            name: name.to_string(),
            crc: 0,
            size: meta.len(),
            offset,
            time,
            date,
            mode: file_mode(&meta),
        };
        // The header goes first with the checksum still unknown, then the
        // bytes, then the header again with the checksum filled in.
        self.out.write_all(&self.local_header(&entry))?;
        let mut crc = flate2::Crc::new();
        let mut chunk = vec![0u8; 1024 * 1024];
        let mut remaining = entry.size;
        while remaining > 0 {
            let wanted = remaining.min(chunk.len() as u64) as usize;
            let read = input.read(&mut chunk[..wanted])?;
            if read == 0 {
                // The file shrank while it was being read: the archive would
                // not match its own headers.
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "a file changed while it was being archived",
                ));
            }
            crc.update(&chunk[..read]);
            self.out.write_all(&chunk[..read])?;
            remaining -= read as u64;
        }
        entry.crc = crc.sum();
        let end = self.out.stream_position()?;
        self.out.seek(SeekFrom::Start(offset))?;
        self.out.write_all(&self.local_header(&entry))?;
        self.out.seek(SeekFrom::Start(end))?;
        self.entries.push(entry);
        Ok(())
    }

    fn central_header(&self, entry: &ZipEntry) -> Vec<u8> {
        let mut extra = Vec::new();
        if self.wide(entry.size) {
            extra.extend_from_slice(&entry.size.to_le_bytes());
            extra.extend_from_slice(&entry.size.to_le_bytes());
        }
        if self.wide(entry.offset) {
            extra.extend_from_slice(&entry.offset.to_le_bytes());
        }
        let wide = !extra.is_empty();
        let version: u16 = if wide { 45 } else { 20 };
        let mut header = Vec::with_capacity(80 + entry.name.len());
        header.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        // Made by: this version of the format, on Unix (3), whose
        // permission bits the high half of the attributes below holds.
        header.extend_from_slice(&((3u16 << 8) | version).to_le_bytes());
        header.extend_from_slice(&version.to_le_bytes());
        let flags: u16 = if entry.name.is_ascii() { 0 } else { 0x800 };
        header.extend_from_slice(&flags.to_le_bytes());
        header.extend_from_slice(&0u16.to_le_bytes());
        header.extend_from_slice(&entry.time.to_le_bytes());
        header.extend_from_slice(&entry.date.to_le_bytes());
        header.extend_from_slice(&entry.crc.to_le_bytes());
        header.extend_from_slice(&self.narrow(entry.size).to_le_bytes());
        header.extend_from_slice(&self.narrow(entry.size).to_le_bytes());
        header.extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
        let extra_len = if wide { extra.len() as u16 + 4 } else { 0 };
        header.extend_from_slice(&extra_len.to_le_bytes());
        header.extend_from_slice(&[0u8; 6]); // comment, disk, internal attributes
        header.extend_from_slice(&(entry.mode << 16).to_le_bytes());
        header.extend_from_slice(&self.narrow(entry.offset).to_le_bytes());
        header.extend_from_slice(entry.name.as_bytes());
        if wide {
            header.extend_from_slice(&1u16.to_le_bytes());
            header.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            header.extend_from_slice(&extra);
        }
        header
    }

    /// Write the directory that makes the file an archive.
    fn finish(mut self) -> std::io::Result<()> {
        let start = self.out.stream_position()?;
        let mut directory = Vec::new();
        for entry in &self.entries {
            directory.extend_from_slice(&self.central_header(entry));
        }
        self.out.write_all(&directory)?;
        let (count, size) = (self.entries.len() as u64, directory.len() as u64);
        if self.wide(start) || self.wide(size) || count >= 0xFFFF {
            let record = start + size;
            let mut wide = Vec::with_capacity(76);
            wide.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
            wide.extend_from_slice(&44u64.to_le_bytes());
            wide.extend_from_slice(&45u16.to_le_bytes());
            wide.extend_from_slice(&45u16.to_le_bytes());
            wide.extend_from_slice(&[0u8; 8]); // this disk, directory's disk
            wide.extend_from_slice(&count.to_le_bytes());
            wide.extend_from_slice(&count.to_le_bytes());
            wide.extend_from_slice(&size.to_le_bytes());
            wide.extend_from_slice(&start.to_le_bytes());
            // And where that record is, for a reader coming from the end.
            wide.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
            wide.extend_from_slice(&0u32.to_le_bytes());
            wide.extend_from_slice(&record.to_le_bytes());
            wide.extend_from_slice(&1u32.to_le_bytes());
            self.out.write_all(&wide)?;
        }
        let mut end = Vec::with_capacity(22);
        end.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        end.extend_from_slice(&[0u8; 4]);
        let short_count = count.min(0xFFFF) as u16;
        end.extend_from_slice(&short_count.to_le_bytes());
        end.extend_from_slice(&short_count.to_le_bytes());
        end.extend_from_slice(&self.narrow(size).to_le_bytes());
        end.extend_from_slice(&self.narrow(start).to_le_bytes());
        end.extend_from_slice(&0u16.to_le_bytes());
        self.out.write_all(&end)?;
        self.out.flush()
    }
}

/// A registered model's weights, somewhere they can be loaded from. For a
/// model the catalog manages that is a verified copy in a workspace, held
/// for as long as this value lives.
pub struct ManagedModel {
    pub path: String,
    lease: Option<WorkspaceLease>,
}

impl ManagedModel {
    pub fn resolve(service: &StorageService, record: &ModelRecord) -> Result<Self> {
        let managed = service.catalog.resolve_alias("model", &record.id.to_string(), "file")?;
        let Some(artifact) = managed else {
            return Ok(Self { path: record.path.clone(), lease: None });
        };
        let policy = service.get_policy()?;
        let lease = service
            .workspace_for_artifact(&artifact.artifact_id, policy.workspace_max_bytes / 4)?;
        let fetched = || -> Result<PathBuf> {
            // 1.x also unpacked a model saved as a zipped folder. It never
            // wrote one: fine-tuning a vision model, the only source of
            // those, is refused under unified storage. It is refused here.
            if artifact.metadata.get("format").and_then(Value::as_str) == Some("directory-zip") {
                return Err(StudioError::refused(
                    "unsupported_cache_control",
                    "Model folders stored as an archive need the Python add-on",
                ));
            }
            Ok(service.materialize(&artifact.artifact_id, &lease)?)
        };
        match fetched() {
            Ok(path) => Ok(Self { path: path.display().to_string(), lease: Some(lease) }),
            Err(error) => {
                let _ = lease.release(true);
                Err(error)
            }
        }
    }

    /// Whether the weights sit in a workspace rather than where the row says.
    pub fn managed(&self) -> bool {
        self.lease.is_some()
    }

    /// Give the workspace back. A model that is not managed has none.
    pub fn close(&self) {
        if let Some(lease) = &self.lease {
            if let Err(error) = lease.release(true) {
                tracing::debug!("could not release a model workspace: {error}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn u16_at(bytes: &[u8], at: usize) -> u64 {
        u64::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
    }

    fn u32_at(bytes: &[u8], at: usize) -> u64 {
        u64::from(u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()))
    }

    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }

    /// Read an archive back the way a reader does, from the end: every
    /// member's name and bytes, with its checksum verified.
    fn read_back(archive: &[u8]) -> Vec<(String, Vec<u8>)> {
        let end = archive.len() - 22;
        assert_eq!(u32_at(archive, end), 0x0605_4b50);
        let (mut count, mut start) = (u16_at(archive, end + 10), u32_at(archive, end + 16));
        if start == u64::from(u32::MAX) || count == 0xFFFF {
            let locator = end - 20;
            assert_eq!(u32_at(archive, locator), 0x0706_4b50);
            let record = u64_at(archive, locator + 8) as usize;
            assert_eq!(u32_at(archive, record), 0x0606_4b50);
            count = u64_at(archive, record + 32);
            start = u64_at(archive, record + 48);
        }
        let mut at = start as usize;
        let mut members = Vec::new();
        for _ in 0..count {
            assert_eq!(u32_at(archive, at), 0x0201_4b50);
            let crc = u32_at(archive, at + 16) as u32;
            let (mut size, mut offset) = (u32_at(archive, at + 24), u32_at(archive, at + 42));
            let (name_len, extra_len) =
                (u16_at(archive, at + 28) as usize, u16_at(archive, at + 30) as usize);
            let name = String::from_utf8(archive[at + 46..at + 46 + name_len].to_vec()).unwrap();
            let mut extra = at + 46 + name_len + 4;
            if size == u64::from(u32::MAX) {
                size = u64_at(archive, extra);
                extra += 16;
            }
            if offset == u64::from(u32::MAX) {
                offset = u64_at(archive, extra);
            }
            let local = offset as usize;
            assert_eq!(u32_at(archive, local), 0x0403_4b50);
            let data = local
                + 30
                + u16_at(archive, local + 26) as usize
                + u16_at(archive, local + 28) as usize;
            let bytes = archive[data..data + size as usize].to_vec();
            let mut check = flate2::Crc::new();
            check.update(&bytes);
            assert_eq!(check.sum(), crc, "{name}");
            members.push((name, bytes));
            at += 46 + name_len + extra_len;
        }
        members
    }

    fn archive_of(dir: &Path, wide_from: u64) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        let mut archive = StoredZip::new(&mut out, wide_from);
        archive.add(&dir.join("data.yaml"), "data.yaml").unwrap();
        archive.add(&dir.join("big.jpg"), "images/train/000000.jpg").unwrap();
        archive.add(&dir.join("empty.txt"), "labels/caf\u{e9}.txt").unwrap();
        archive.finish().unwrap();
        out.into_inner()
    }

    #[test]
    fn a_stored_archive_reads_back_in_both_forms() {
        let dir = std::env::temp_dir().join(format!("tailcam-zip-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let big: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join("data.yaml"), b"names:\n  0: cat\n").unwrap();
        std::fs::write(dir.join("big.jpg"), &big).unwrap();
        std::fs::write(dir.join("empty.txt"), b"").unwrap();
        let expected = vec![
            ("data.yaml".to_string(), b"names:\n  0: cat\n".to_vec()),
            ("images/train/000000.jpg".to_string(), big),
            ("labels/caf\u{e9}.txt".to_string(), Vec::new()),
        ];
        let plain = archive_of(&dir, u64::from(u32::MAX));
        assert_eq!(read_back(&plain), expected);
        // With the limit lowered, the big member and every offset after the
        // first take the 64-bit form that archives over 4 GiB need.
        let wide = archive_of(&dir, 1000);
        assert!(wide.len() > plain.len());
        assert_eq!(read_back(&wide), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
