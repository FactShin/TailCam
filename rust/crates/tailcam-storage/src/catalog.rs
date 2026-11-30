//! Local SQLite artifact journal and cached fleet index; never a shared database.
//!
//! Ported from `src/tailcam/storage/catalog.py`. Every node keeps its own
//! catalog. Rows for artifacts this node owns are the truth and are published
//! on a change feed; rows for artifacts other nodes own are a cache of their
//! feeds, kept so a dashboard can still list an owner that is offline.

use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::value::RawValue;
use serde_json::Value;
use tailcam_store::Store;

use crate::db::Db;
use crate::error::{refuse, Error, Result};
use crate::models::{Artifact, ArtifactState, ContentKind, Contract, Validate};

/// Which artifacts to list. `None` means "any", except that a listing that
/// does not ask for a state leaves deleted artifacts out.
#[derive(Debug, Clone)]
pub struct ArtifactFilter<'a> {
    pub kind: Option<ContentKind>,
    pub origin_node_id: Option<&'a str>,
    pub camera_id: Option<&'a str>,
    pub state: Option<ArtifactState>,
    pub owner_node_id: Option<&'a str>,
    pub limit: i64,
    pub offset: i64,
}

impl Default for ArtifactFilter<'_> {
    fn default() -> Self {
        Self {
            kind: None,
            origin_node_id: None,
            camera_id: None,
            state: None,
            owner_node_id: None,
            limit: 50,
            offset: 0,
        }
    }
}

/// A stable name an older URL scheme uses for an artifact, for example media
/// row 14's thumbnail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Alias {
    pub namespace: String,
    pub legacy_id: String,
    pub variant: String,
    pub artifact_id: String,
}

/// One page of the change feed peers follow to mirror this catalog.
#[derive(Debug, Serialize)]
pub struct Changes {
    /// Pass this as `after` to get what follows.
    pub cursor: i64,
    /// The artifacts as they were stored, oldest change first.
    pub artifacts: Vec<Box<RawValue>>,
}

pub struct ArtifactCatalog {
    db: Db,
    pub node_id: String,
}

impl ArtifactCatalog {
    /// The catalog inside `store`'s database file.
    pub fn new(store: &Store, node_id: &str) -> Result<Self> {
        Ok(Self { db: Db::open(store.path())?, node_id: node_id.to_string() })
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Run `body` with this thread's connection.
    pub fn with<T>(&self, body: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.db.with(body)
    }

    /// Run `body` in a `BEGIN IMMEDIATE` transaction (see [`Db::transaction`]).
    pub fn transaction<T>(&self, body: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.db.transaction(body)
    }

    pub fn get(&self, artifact_id: &str) -> Result<Option<Artifact>> {
        let row: Option<String> = self.with(|conn| {
            Ok(conn
                .query_row("SELECT data FROM storage_artifacts WHERE id=?1", [artifact_id], |row| {
                    row.get(0)
                })
                .optional()?)
        })?;
        row.map(|data| Artifact::from_json(&data)).transpose()
    }

    /// Where this node keeps the artifact's bytes, if it does.
    pub fn local_path(&self, artifact_id: &str) -> Result<Option<String>> {
        self.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT local_path FROM storage_artifacts WHERE id=?1",
                    [artifact_id],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
    }

    /// Insert or replace an artifact in its own transaction.
    ///
    /// `publish` puts the record on the change feed; left unset it is
    /// published exactly when this node owns the artifact. A record cached
    /// from a peer must never be republished as if it were this node's.
    pub fn save(
        &self,
        artifact: &Artifact,
        local_path: Option<&str>,
        publish: Option<bool>,
    ) -> Result<()> {
        self.transaction(|conn| self.save_on(conn, artifact, local_path, publish))
    }

    /// [`save`](Self::save) as part of the caller's transaction.
    pub fn save_on(
        &self,
        conn: &Connection,
        artifact: &Artifact,
        local_path: Option<&str>,
        publish: Option<bool>,
    ) -> Result<()> {
        let encoded = artifact.to_json()?;
        conn.execute(
            "INSERT INTO storage_artifacts
             (id,owner,origin,camera,kind,state,created,data,local_path,location,size)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11) ON CONFLICT(id) DO UPDATE SET
             owner=excluded.owner,origin=excluded.origin,camera=excluded.camera,
             kind=excluded.kind,state=excluded.state,created=excluded.created,
             data=excluded.data,local_path=excluded.local_path,location=excluded.location,
             size=excluded.size",
            params![
                artifact.artifact_id,
                artifact.owner_node_id,
                artifact.origin_node_id,
                artifact.camera_id,
                artifact.kind.as_str(),
                artifact.state.as_str(),
                artifact.created_at,
                encoded,
                local_path,
                artifact.location_id,
                artifact.size_bytes,
            ],
        )?;
        if publish.unwrap_or(artifact.owner_node_id == self.node_id) {
            conn.execute(
                "INSERT INTO storage_changes(artifact_id,data) VALUES(?1,?2)",
                params![artifact.artifact_id, encoded],
            )?;
        }
        if let (Some(path), Some(location)) = (local_path, artifact.location_id.as_deref()) {
            if !path.is_empty() && artifact.state != ArtifactState::Deleted {
                conn.execute(
                    "INSERT INTO storage_copies VALUES(?1,?2,?3,?4) ON CONFLICT(artifact_id,location) \
                     DO UPDATE SET path=excluded.path,size=excluded.size",
                    params![artifact.artifact_id, location, path, artifact.size_bytes],
                )?;
            }
        }
        Ok(())
    }

    /// Newest first.
    pub fn list(&self, filter: &ArtifactFilter<'_>) -> Result<Vec<Artifact>> {
        if !(1..=1000).contains(&filter.limit) || filter.offset < 0 {
            return refuse("invalid_page", "Invalid artifact page.", 422);
        }
        let mut terms: Vec<&str> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        let kind = filter.kind.map(ContentKind::as_str);
        let state = filter.state.map(ArtifactState::as_str);
        for (term, value) in [
            ("kind=?", kind),
            ("origin=?", filter.origin_node_id),
            ("camera=?", filter.camera_id),
            ("state=?", state),
            ("owner=?", filter.owner_node_id),
        ] {
            if let Some(value) = value {
                terms.push(term);
                values.push(value.to_string().into());
            }
        }
        if filter.state.is_none() {
            terms.push("state!='deleted'");
        }
        values.push(filter.limit.into());
        values.push(filter.offset.into());
        let sql = format!(
            "SELECT data FROM storage_artifacts WHERE {} ORDER BY created DESC,id LIMIT ? OFFSET ?",
            terms.join(" AND ")
        );
        let rows: Vec<String> = self.with(|conn| {
            let mut statement = conn.prepare(&sql)?;
            let rows = statement
                .query_map(params_from_iter(values), |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        rows.iter().map(|data| Artifact::from_json(data)).collect()
    }

    pub fn alias(
        &self,
        namespace: &str,
        legacy_id: &str,
        variant: &str,
        artifact_id: &str,
    ) -> Result<()> {
        if self.get(artifact_id)?.is_none() {
            return refuse("artifact_missing", "Artifact does not exist.", 404);
        }
        if [namespace, legacy_id, variant].iter().any(|value| value.chars().count() > 256) {
            return refuse("invalid_alias", "Artifact alias is too long.", 422);
        }
        self.with(|conn| {
            conn.execute(
                "INSERT INTO storage_aliases VALUES(?1,?2,?3,?4)
                 ON CONFLICT(namespace,legacy_id,variant)
                 DO UPDATE SET artifact_id=excluded.artifact_id",
                params![namespace, legacy_id, variant, artifact_id],
            )?;
            Ok(())
        })
    }

    pub fn resolve_alias(
        &self,
        namespace: &str,
        legacy_id: &str,
        variant: &str,
    ) -> Result<Option<Artifact>> {
        let artifact_id: Option<String> = self.with(|conn| {
            Ok(conn
                .query_row(
                    "SELECT artifact_id FROM storage_aliases \
                     WHERE namespace=?1 AND legacy_id=?2 AND variant=?3",
                    params![namespace, legacy_id, variant],
                    |row| row.get(0),
                )
                .optional()?)
        })?;
        match artifact_id {
            Some(artifact_id) => self.get(&artifact_id),
            None => Ok(None),
        }
    }

    /// Every variant recorded for one legacy item, by variant name.
    pub fn aliases(&self, namespace: &str, legacy_id: &str) -> Result<Vec<Alias>> {
        self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT namespace,legacy_id,variant,artifact_id FROM storage_aliases \
                 WHERE namespace=?1 AND legacy_id=?2 ORDER BY variant",
            )?;
            let rows = statement
                .query_map(params![namespace, legacy_id], |row| {
                    Ok(Alias {
                        namespace: row.get(0)?,
                        legacy_id: row.get(1)?,
                        variant: row.get(2)?,
                        artifact_id: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
    }

    /// Mirror one page of a peer's change feed. Returns how many records the
    /// page held.
    ///
    /// A peer is only believed about artifacts it owns, and may never change
    /// what an artifact is: the page is refused whole if it claims an
    /// artifact another peer owns here, or alters the content of a known one.
    pub fn import_index(&self, owner_node_id: &str, artifacts: &[Value]) -> Result<usize> {
        if artifacts.len() > 1000 {
            return refuse("page_too_large", "Catalog page exceeds 1000 artifacts.", 422);
        }
        let validated: Vec<Artifact> =
            artifacts.iter().map(Artifact::validate).collect::<Result<_>>()?;
        self.transaction(|conn| {
            for artifact in &validated {
                if owner_node_id == self.node_id {
                    return refuse("owner_mismatch", "Catalog owner does not match its peer.", 409);
                }
                let old = self.get(&artifact.artifact_id)?;
                if old.as_ref().is_some_and(|old| old.owner_node_id != owner_node_id) {
                    return refuse(
                        "owner_conflict",
                        "A different peer owns this artifact UUID.",
                        409,
                    );
                }
                if artifact.owner_node_id != owner_node_id && old.is_none() {
                    // An old owner's handoff for an artifact never observed here; the new
                    // owner's own feed supplies the authoritative full inventory.
                    continue;
                }
                if let Some(old) = &old {
                    if (&old.sha256, old.size_bytes, &old.origin_node_id, old.kind)
                        != (
                            &artifact.sha256,
                            artifact.size_bytes,
                            &artifact.origin_node_id,
                            artifact.kind,
                        )
                    {
                        return refuse(
                            "artifact_conflict",
                            "Peer changed immutable artifact content.",
                            409,
                        );
                    }
                    if old.updated_at > artifact.updated_at {
                        continue;
                    }
                }
                let mut seen = artifact.clone();
                seen.owner_online = Some(true);
                seen.last_seen = Some(tailcam_store::now());
                self.save_on(conn, &seen, None, Some(false))?;
            }
            Ok(())
        })?;
        Ok(validated.len())
    }

    /// [`import_index`](Self::import_index) for records already in hand.
    pub fn import_artifacts(&self, owner_node_id: &str, artifacts: &[Artifact]) -> Result<usize> {
        let values: Vec<Value> = artifacts.iter().map(Contract::to_value).collect::<Result<_>>()?;
        self.import_index(owner_node_id, &values)
    }

    fn owned_by(&self, owner_node_id: &str) -> Result<Vec<Artifact>> {
        let rows: Vec<String> = self.with(|conn| {
            let mut statement =
                conn.prepare("SELECT data FROM storage_artifacts WHERE owner=?1")?;
            let rows = statement
                .query_map([owner_node_id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        rows.iter().map(|data| Artifact::from_json(data)).collect()
    }

    /// The owner stopped answering: keep its entries, flagged, so the
    /// dashboard can say where the content is rather than lose track of it.
    pub fn mark_owner_offline(&self, owner_node_id: &str) -> Result<()> {
        let artifacts = self.owned_by(owner_node_id)?;
        self.transaction(|conn| {
            for mut artifact in artifacts {
                artifact.owner_online = Some(false);
                self.save_on(conn, &artifact, None, Some(false))?;
            }
            Ok(())
        })
    }

    pub fn mark_owner_online(&self, owner_node_id: &str) -> Result<()> {
        let artifacts = self.owned_by(owner_node_id)?;
        self.transaction(|conn| {
            for mut artifact in artifacts {
                artifact.owner_online = Some(true);
                artifact.last_seen = Some(tailcam_store::now());
                self.save_on(conn, &artifact, None, Some(false))?;
            }
            Ok(())
        })
    }

    /// What changed in this node's own artifacts after `after`.
    pub fn changes(&self, after: i64, limit: i64) -> Result<Changes> {
        if after < 0 || !(1..=1000).contains(&limit) {
            return refuse("invalid_page", "Invalid catalog cursor.", 422);
        }
        let rows: Vec<(i64, String)> = self.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT sequence,data FROM storage_changes WHERE sequence>?1 ORDER BY sequence LIMIT ?2",
            )?;
            let rows = statement
                .query_map(params![after, limit], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        let cursor = rows.last().map_or(after, |(sequence, _)| *sequence);
        let artifacts = rows
            .into_iter()
            .map(|(_, data)| RawValue::from_string(data).map_err(Error::from))
            .collect::<Result<_>>()?;
        Ok(Changes { cursor, artifacts })
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        self.with(|conn| {
            Ok(conn
                .query_row("SELECT value FROM storage_settings WHERE key=?1", [key], |row| {
                    row.get(0)
                })
                .optional()?)
        })
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.with(|conn| self.set_setting_on(conn, key, value))
    }

    /// [`set_setting`](Self::set_setting) as part of the caller's transaction.
    pub fn set_setting_on(&self, conn: &Connection, key: &str, value: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO storage_settings VALUES(?1,?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}
