//! Registered roots and transactional space reservations; no implicit mount recreation.
//!
//! Ported from `src/tailcam/storage/locations.py`. A location is a directory
//! the user registered, usually the root of a drive. The failure this module
//! exists to prevent: the drive is unplugged, the mount point is still there
//! as an empty directory on the boot disk, and the node quietly fills the
//! boot disk. So a location is recognised by what it *is*, a marker file plus
//! the directory's own device and inode numbers, and that is checked before
//! every operation. Nothing here ever creates a missing root, except the one
//! explicit setup action that asks for it.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::catalog::ArtifactCatalog;
use crate::error::{refuse, Error, Result, StorageError};
use crate::fsx::{self, Root};
use crate::lax;
use crate::models::{Contract, LocationState, StorageLocation, Validate};

pub const MARKER: &str = ".tailcam-storage-location";

/// How a root is registered. The defaults are the Python defaults.
#[derive(Debug, Clone)]
pub struct Registration<'a> {
    pub label: &'a str,
    /// Create the directory if it is missing. Only ever an explicit setup
    /// action; the HTTP route never sets it.
    pub create: bool,
    pub quota_bytes: i64,
    pub reserve_bytes: i64,
    pub make_default: bool,
}

impl Default for Registration<'_> {
    fn default() -> Self {
        Self { label: "", create: false, quota_bytes: 0, reserve_bytes: 0, make_default: true }
    }
}

/// Changes to a registered root. `None` leaves a setting as it is.
#[derive(Debug, Clone, Default)]
pub struct LocationChange<'a> {
    pub label: Option<&'a str>,
    pub quota_bytes: Option<i64>,
    pub reserve_bytes: Option<i64>,
    pub make_default: Option<bool>,
}

type DiskFree = Arc<dyn Fn(&Path) -> std::io::Result<u64> + Send + Sync>;

pub struct LocationRegistry {
    catalog: Arc<ArtifactCatalog>,
    /// Free bytes on the file system holding a path. Replaceable so tests can
    /// stage a nearly full disk.
    disk_free: parking_lot::RwLock<DiskFree>,
}

fn mount_changed(detail: &'static str) -> Error {
    Error::Storage(StorageError::with_status("mount_changed", detail, 503))
}

/// A failure while examining a root: a missing path means the drive is not
/// mounted; anything else means what is there is not what was registered.
fn examine<T>(result: std::io::Result<T>) -> Result<T> {
    result.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            Error::Storage(StorageError::with_status(
                "mount_missing",
                "The registered storage mount is missing.",
                503,
            ))
        } else {
            mount_changed("The registered storage identity changed.")
        }
    })
}

impl LocationRegistry {
    pub fn new(catalog: Arc<ArtifactCatalog>) -> Self {
        Self { catalog, disk_free: parking_lot::RwLock::new(Arc::new(fsx::disk_free)) }
    }

    #[cfg(test)]
    pub(crate) fn set_disk_free(
        &self,
        probe: impl Fn(&Path) -> std::io::Result<u64> + Send + Sync + 'static,
    ) {
        *self.disk_free.write() = Arc::new(probe);
    }

    fn free(&self, root: &Path) -> Result<i128> {
        let probe = self.disk_free.read().clone();
        Ok(i128::from(probe(root)?))
    }

    /// The location with this id, or the default location for `None`.
    pub fn get(&self, location_id: Option<&str>) -> Result<StorageLocation> {
        let location_id = location_id.filter(|id| !id.is_empty());
        let row: Option<String> = self.catalog.with(|conn| {
            Ok(match location_id {
                Some(id) => conn
                    .query_row("SELECT data FROM storage_locations WHERE id=?1", [id], |row| {
                        row.get(0)
                    })
                    .optional()?,
                None => conn
                    .query_row("SELECT data FROM storage_locations WHERE active=1", [], |row| {
                        row.get(0)
                    })
                    .optional()?,
            })
        })?;
        match row {
            Some(data) => StorageLocation::from_json(&data),
            None => refuse("location_missing", "No registered storage location is available.", 503),
        }
    }

    fn by_path(&self, path: &str) -> Result<Option<StorageLocation>> {
        let row: Option<String> = self.catalog.with(|conn| {
            Ok(conn
                .query_row("SELECT data FROM storage_locations WHERE path=?1", [path], |row| {
                    row.get(0)
                })
                .optional()?)
        })?;
        row.map(|data| StorageLocation::from_json(&data)).transpose()
    }

    pub fn register(&self, path: &str, options: &Registration<'_>) -> Result<StorageLocation> {
        let target = tailcam_core::paths::expand_user(path);
        if !target.is_absolute() || options.quota_bytes < 0 || options.reserve_bytes < 0 {
            return refuse("invalid_location", "Use an absolute path and nonnegative limits.", 422);
        }
        // Creation is an explicit setup action only, never part of status/admission/startup checks.
        let known = self.by_path(&path_text(&fsx::resolve(&target))?)?;
        if let Some(known) = &known {
            self.verify(known)?;
        }
        if options.label.chars().count() > 128 {
            return refuse("invalid_location", "Location label exceeds 128 characters.", 422);
        }
        if options.create && known.is_none() {
            std::fs::create_dir_all(&target)?;
        }
        if !target.is_dir() {
            return refuse("mount_missing", "The selected storage directory is missing.", 503);
        }
        let target = fsx::resolve_strict(&target)?;
        let target_text = path_text(&target)?;
        let mut location = match self.by_path(&target_text)? {
            Some(mut location) => {
                self.verify(&location)?;
                location.quota_bytes = options.quota_bytes;
                location.reserve_bytes = options.reserve_bytes;
                if !options.label.is_empty() {
                    location.label = options.label.to_string();
                }
                location
            }
            None => {
                let marker_path = target.join(MARKER);
                if fsx::is_symlink(&marker_path) {
                    return Err(mount_changed("Storage identity is not a regular marker."));
                }
                let (location_id, token) = if marker_path.exists() {
                    // A drive this node registered before, back at a new path.
                    self.read_own_marker(&marker_path)
                        .ok_or_else(|| mount_changed("Storage marker belongs to another root."))?
                } else {
                    let ids = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
                    self.write_marker(&marker_path, &ids.0, &ids.1)?;
                    ids
                };
                let invalid = || Error::value("StorageLocation: marker does not hold UUIDs");
                let info = fsx::stat(&target)?;
                StorageLocation {
                    location_id: lax::py_uuid(&location_id).ok_or_else(invalid)?,
                    node_id: self.catalog.node_id.clone(),
                    label: options.label.to_string(),
                    path: target_text,
                    marker: lax::py_uuid(&token).ok_or_else(invalid)?,
                    device: info.dev,
                    inode: info.ino,
                    created_at: tailcam_store::now(),
                    quota_bytes: options.quota_bytes,
                    reserve_bytes: options.reserve_bytes,
                    is_default: false,
                    state: LocationState::Ready,
                    used_bytes: 0,
                    reserved_bytes: 0,
                    free_bytes: None,
                    allocatable_bytes: None,
                }
            }
        };
        location.is_default = options.make_default;
        let encoded = location.to_json()?;
        self.catalog.transaction(|conn| {
            if options.make_default {
                conn.execute("UPDATE storage_locations SET active=0", [])?;
            }
            conn.execute(
                "INSERT INTO storage_locations VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET \
                 active=excluded.active,data=excluded.data",
                params![location.location_id, location.path, options.make_default, encoded],
            )?;
            Ok(())
        })?;
        self.describe(Some(&location.location_id))
    }

    /// The ids in a marker this node wrote, or `None` if the marker is not
    /// this node's or is not a marker at all.
    fn read_own_marker(&self, marker_path: &Path) -> Option<(String, String)> {
        if std::fs::metadata(marker_path).ok()?.len() > 1024 {
            return None;
        }
        let marker: Value =
            serde_json::from_str(&std::fs::read_to_string(marker_path).ok()?).ok()?;
        let marker = marker.as_object()?;
        if marker.get("node_id").and_then(Value::as_str) != Some(self.catalog.node_id.as_str()) {
            return None;
        }
        let location_id = marker.get("location_id")?.as_str()?;
        let token = marker.get("token")?.as_str()?;
        (token.chars().count() == 36 && location_id.chars().count() == 36)
            .then(|| (location_id.to_string(), token.to_string()))
    }

    /// Write the marker so it is on the device before the location is
    /// recorded: a location must never exist in the database without the
    /// marker that identifies it.
    fn write_marker(&self, marker_path: &Path, location_id: &str, token: &str) -> Result<()> {
        use std::io::Write;
        let marker = json!({
            "location_id": location_id,
            "node_id": self.catalog.node_id,
            "token": token,
        });
        // Never over an existing file: a marker already there is someone's identity.
        let mut stream =
            std::fs::OpenOptions::new().write(true).create_new(true).open(marker_path)?;
        stream.write_all(tailcam_core::pyjson::dumps(&marker).as_bytes())?;
        stream.flush()?;
        fsx::sync(&stream)?;
        Ok(())
    }

    /// Check that the registered root is present and is still the directory
    /// that was registered. Returns its path.
    pub fn verify(&self, location: &StorageLocation) -> Result<PathBuf> {
        let root = PathBuf::from(&location.path);
        let changed = || mount_changed("The registered storage identity changed.");
        let info = examine(fsx::stat(&root))?;
        if fsx::is_symlink(&root) || !fsx::same_path(&examine(fsx::resolve_strict(&root))?, &root) {
            return Err(changed());
        }
        if !info.is_dir {
            return Err(changed());
        }
        // A different directory at the same path: another drive, or the bare
        // mount point of a drive that is not mounted.
        if !info.is_identity(location.device, location.inode) {
            return Err(changed());
        }
        let marker_path = root.join(MARKER);
        if fsx::is_symlink(&marker_path) || examine(std::fs::metadata(&marker_path))?.len() > 1024 {
            return Err(changed());
        }
        let text = match std::fs::read_to_string(&marker_path) {
            Ok(text) => text,
            // Not text at all is "not our marker", not "missing".
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => return Err(changed()),
            Err(err) => return examine(Err(err)),
        };
        let marker: Value = serde_json::from_str(&text).map_err(|_| changed())?;
        let expected = json!({
            "location_id": location.location_id,
            "node_id": location.node_id,
            "token": location.marker,
        });
        if marker != expected {
            return Err(changed());
        }
        Ok(root)
    }

    /// Anchor POSIX transfer operations to the verified directory, even during an unmount.
    pub(crate) fn with_root<T>(
        &self,
        location_id: &str,
        body: impl FnOnce(&Root) -> Result<T>,
    ) -> Result<T> {
        let location = self.get(Some(location_id))?;
        let path = self.verify(&location)?;
        let root = Root::open(&path)?;
        // The directory was verified by path and opened by path; make sure
        // the handle is the directory that was verified.
        if root.anchored() && !root.stat()?.is_identity(location.device, location.inode) {
            return Err(mount_changed("Storage changed during admission."));
        }
        body(&root)
    }

    /// Bytes committed to a location and bytes promised to work in progress.
    pub fn accounting(&self, location_id: &str) -> Result<(i64, i64)> {
        self.catalog.with(|conn| self.accounting_on(conn, location_id))
    }

    pub fn accounting_on(&self, conn: &Connection, location_id: &str) -> Result<(i64, i64)> {
        let used = conn.query_row(
            "SELECT COALESCE(SUM(size),0) FROM storage_copies WHERE location=?1",
            [location_id],
            |row| row.get(0),
        )?;
        let reserved = conn.query_row(
            "SELECT COALESCE(SUM(bytes),0) FROM storage_reservations WHERE location=?1",
            [location_id],
            |row| row.get(0),
        )?;
        Ok((used, reserved))
    }

    /// Promise `size` bytes of a location to `token`, in its own transaction.
    pub fn reserve(&self, token: &str, location_id: &str, size: i64, category: &str) -> Result<()> {
        if size < 0 {
            return refuse("invalid_size", "Invalid storage reservation.", 422);
        }
        self.catalog.transaction(|conn| self.reserve_on(conn, token, location_id, size, category))
    }

    /// [`reserve`](Self::reserve) inside the caller's transaction. The check
    /// and the insert must share one write transaction: two uploads that each
    /// fit would otherwise both be admitted to a quota only one fits in.
    pub fn reserve_on(
        &self,
        conn: &Connection,
        token: &str,
        location_id: &str,
        size: i64,
        category: &str,
    ) -> Result<()> {
        if size < 0 {
            return refuse("invalid_size", "Invalid storage reservation.", 422);
        }
        let location = self.get(Some(location_id))?;
        let root = self.verify(&location)?;
        let old: Option<(String, i64)> = conn
            .query_row(
                "SELECT location,bytes FROM storage_reservations WHERE id=?1",
                [token],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((old_location, old_size)) = old {
            if (old_location.as_str(), old_size) != (location_id, size) {
                return refuse("reservation_conflict", "Reservation identity already exists.", 409);
            }
            return Ok(());
        }
        let (used, reserved) = self.accounting_on(conn, location_id)?;
        let (used, reserved, size_wide) =
            (i128::from(used), i128::from(reserved), i128::from(size));
        let free = self.free(&root)?;
        if location.quota_bytes != 0
            && used + reserved + size_wide > i128::from(location.quota_bytes)
        {
            return refuse("quota_exceeded", "Storage quota cannot admit this artifact.", 507);
        }
        if free - reserved - size_wide < i128::from(location.reserve_bytes) {
            return refuse("reserve_exceeded", "Reserved free space would be consumed.", 507);
        }
        conn.execute(
            "INSERT INTO storage_reservations VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                token,
                location_id,
                size,
                category,
                Option::<String>::None,
                tailcam_store::now()
            ],
        )?;
        Ok(())
    }

    pub fn release(&self, token: &str) -> Result<()> {
        self.catalog.with(|conn| self.release_on(conn, token))
    }

    pub fn release_on(&self, conn: &Connection, token: &str) -> Result<()> {
        conn.execute("DELETE FROM storage_reservations WHERE id=?1", [token])?;
        Ok(())
    }

    fn active(&self, conn: &Connection, location_id: &str) -> Result<bool> {
        conn.query_row("SELECT active FROM storage_locations WHERE id=?1", [location_id], |row| {
            row.get::<_, i64>(0)
        })
        .optional()?
        .map(|active| active != 0)
        .ok_or_else(|| Error::value("storage location row is missing"))
    }

    /// A location with its live state: whether the mount is there, how much
    /// is used and promised, and how much more it could take right now.
    pub fn describe(&self, location_id: Option<&str>) -> Result<StorageLocation> {
        let mut location = self.get(location_id)?;
        location.is_default = self.catalog.with(|conn| self.active(conn, &location.location_id))?;
        let (used, reserved) = self.accounting(&location.location_id)?;
        location.used_bytes = used;
        location.reserved_bytes = reserved;
        match self.verify(&location) {
            Ok(root) => {
                let free = self.free(&root)?;
                let (used, reserved) = (i128::from(used), i128::from(reserved));
                let mut available = (free - i128::from(location.reserve_bytes) - reserved).max(0);
                if location.quota_bytes != 0 {
                    available =
                        available.min((i128::from(location.quota_bytes) - used - reserved).max(0));
                }
                let narrow = |value: i128| {
                    i64::try_from(value).map_err(|_| Error::value("StorageLocation: byte count"))
                };
                location.free_bytes = Some(narrow(free)?);
                location.allocatable_bytes = Some(narrow(available)?);
                location.state = if fsx::writable_dir(&root) {
                    LocationState::Ready
                } else {
                    LocationState::Unwritable
                };
            }
            Err(Error::Storage(refusal)) => {
                location.state = if refusal.code == "mount_missing" {
                    LocationState::Missing
                } else {
                    LocationState::Changed
                };
            }
            Err(other) => return Err(other),
        }
        Ok(location)
    }

    /// Every registered location, in the order they were registered.
    pub fn list(&self) -> Result<Vec<StorageLocation>> {
        let ids: Vec<String> = self.catalog.with(|conn| {
            let mut statement = conn.prepare("SELECT id FROM storage_locations ORDER BY rowid")?;
            let ids =
                statement.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?;
            Ok(ids)
        })?;
        ids.iter().map(|id| self.describe(Some(id))).collect()
    }

    pub fn update(
        &self,
        location_id: &str,
        change: &LocationChange<'_>,
    ) -> Result<StorageLocation> {
        self.catalog.transaction(|conn| {
            let mut location = self.get(Some(location_id))?;
            let root = self.verify(&location)?;
            if let Some(label) = change.label {
                if label.chars().count() > 128 {
                    return refuse("invalid_location", "Location label is too long.", 422);
                }
                location.label = label.to_string();
            }
            for (value, slot) in [
                (change.quota_bytes, &mut location.quota_bytes),
                (change.reserve_bytes, &mut location.reserve_bytes),
            ] {
                if let Some(value) = value {
                    if value < 0 {
                        return refuse(
                            "invalid_location",
                            "Storage limits must be nonnegative.",
                            422,
                        );
                    }
                    *slot = value;
                }
            }
            let (used, reserved) = self.accounting_on(conn, location_id)?;
            let (used, reserved) = (i128::from(used), i128::from(reserved));
            if location.quota_bytes != 0 && used + reserved > i128::from(location.quota_bytes) {
                return refuse(
                    "quota_exceeded",
                    "Quota is below committed and reserved bytes.",
                    507,
                );
            }
            if self.free(&root)? - reserved < i128::from(location.reserve_bytes) {
                return refuse(
                    "reserve_exceeded",
                    "Free-space reserve is not currently available.",
                    507,
                );
            }
            let mut active = self.active(conn, location_id)?;
            if let Some(make_default) = change.make_default {
                active = make_default;
                if active {
                    conn.execute("UPDATE storage_locations SET active=0", [])?;
                }
            }
            location.is_default = active;
            conn.execute(
                "UPDATE storage_locations SET active=?1,data=?2 WHERE id=?3",
                params![active, location.to_json()?, location_id],
            )?;
            Ok(())
        })?;
        self.describe(Some(location_id))
    }
}

/// A path as it is stored. Paths that are not Unicode cannot be stored at
/// all (nor could Python store them).
pub(crate) fn path_text(path: &Path) -> Result<String> {
    path.to_str().map(str::to_string).ok_or_else(|| Error::value("path is not valid Unicode"))
}
