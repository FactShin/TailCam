//! The outbound queue: content that is safe somewhere, but not yet where the
//! policy wants it.
//!
//! Ported from the delivery half of `src/tailcam/storage/service.py`. A job
//! is queued when content was spooled locally because its owner was
//! unreachable, or was placed on the secondary owner. The delivery worker
//! retries each job with a growing delay until the requested owner confirms
//! the bytes.
//!
//! Job rows are free-form JSON written by either implementation and selected
//! in SQL with `json_extract`, so they are handled here as JSON objects, key
//! by key, exactly as the Python code handles its dictionaries. A job a
//! Python node queued before an upgrade is delivered by this code.

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use tailcam_core::pyjson;
use uuid::Uuid;

use crate::error::{refuse, Error, Result, StorageError};
use crate::models::{
    Admission, Artifact, ArtifactState, Contract, DestinationRef, Transfer, Validate,
};
use crate::service::StorageService;

type Job = Map<String, Value>;

/// `job[key]`: a missing key is a damaged row.
fn field<'a>(job: &'a Job, key: &str) -> Result<&'a Value> {
    job.get(key).ok_or_else(|| Error::value(format!("outbound job has no {key}")))
}

fn text<'a>(job: &'a Job, key: &str) -> Result<&'a str> {
    field(job, key)?.as_str().ok_or_else(|| Error::value(format!("outbound job {key} is not text")))
}

fn number(value: &Value) -> Result<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        _ => None,
    }
    .ok_or_else(|| Error::value("outbound job field is not a number"))
}

/// Python truthiness of a decoded JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn parse(data: &str) -> Result<Job> {
    match serde_json::from_str(data)? {
        Value::Object(job) => Ok(job),
        _ => Err(Error::value("outbound job is not an object")),
    }
}

impl StorageService {
    /// Queue delivery of `result` to the owner its policy asked for.
    pub(crate) fn enqueue_delivery(
        &self,
        result: &Artifact,
        admission: &Admission,
        spool_token: Option<&str>,
    ) -> Result<()> {
        let now = tailcam_store::now;
        let job = json!({
            "id": Uuid::new_v4().to_string(),
            "artifact_id": result.artifact_id,
            "destination": admission.requested_destination,
            "state": "pending_transfer",
            "created_at": now(),
            "updated_at": now(),
            "attempts": 0,
            "error_code": null,
            "spooled": admission.spooled,
            "spool_token": spool_token,
            "source_cleanup": admission.source_cleanup,
            // A spooled artifact that cannot be delivered in this time stops
            // being retried and is flagged for a person to look at.
            "expires_at": now() + admission.spool_max_age_seconds as f64,
            "next_attempt": 0,
            "source_location_id":
                if result.owner_node_id == self.node_id { result.location_id.clone() } else { None },
        });
        self.catalog.with(|conn| {
            // One job per artifact: a retry of the publish must not queue a second.
            conn.execute(
                "INSERT INTO storage_outbound VALUES(?1,?2,?3) ON CONFLICT(artifact_id) DO NOTHING",
                params![job["id"].as_str(), result.artifact_id, pyjson::dumps(&job)],
            )?;
            Ok(())
        })?;
        self.wake.set();
        Ok(())
    }

    /// An artifact was deleted: stop delivering it and free its spool budget.
    pub(crate) fn cancel_delivery_on(&self, conn: &Connection, artifact_id: &str) -> Result<()> {
        let outbound: Option<String> = conn
            .query_row(
                "SELECT data FROM storage_outbound WHERE artifact_id=?1",
                [artifact_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(outbound) = outbound else { return Ok(()) };
        let mut job = parse(&outbound)?;
        job.insert("state".to_string(), "cancelled".into());
        job.insert("updated_at".to_string(), tailcam_store::now().into());
        conn.execute(
            "UPDATE storage_outbound SET data=?1 WHERE artifact_id=?2",
            params![pyjson::dumps(&job), artifact_id],
        )?;
        if let Some(token) =
            job.get("spool_token").and_then(Value::as_str).filter(|t| !t.is_empty())
        {
            self.locations.release_on(conn, token)?;
        }
        Ok(())
    }

    /// Transfers this node receives and deliveries it owes, newest first, in
    /// one shape. Local paths and manifests never appear.
    pub fn list_transfers(&self, limit: i64, offset: i64) -> Result<Vec<Value>> {
        if !(1..=1000).contains(&limit) || offset < 0 {
            return refuse("invalid_page", "Invalid transfer page.", 422);
        }
        let rows: Vec<(String, String)> = self.catalog.with(|conn| {
            let mut statement = conn.prepare(
                "SELECT * FROM (SELECT 'receiver' AS direction,data FROM storage_transfers UNION ALL \
                 SELECT 'outbound' AS direction,data FROM storage_outbound) \
                 ORDER BY json_extract(data,'$.created_at') DESC LIMIT ?1 OFFSET ?2",
            )?;
            let rows = statement
                .query_map(params![limit, offset], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })?;
        let mut result = Vec::new();
        for (direction, data) in rows {
            if direction == "receiver" {
                result.push(Transfer::from_json(&data)?.to_value()?);
                continue;
            }
            let job = parse(&data)?;
            let Some(artifact) = self.catalog.get(text(&job, "artifact_id")?)? else { continue };
            let state = field(&job, "state")?;
            let finished = state == "replicated";
            // An outbound job has no byte offset of its own; it is either
            // done, stopped, or (as far as a reader can tell) under way.
            let shown = if finished {
                "committed".into()
            } else if state == "failed" || state == "cancelled" {
                state.clone()
            } else {
                Value::from("receiving")
            };
            result.push(json!({
                "transfer_id": field(&job, "id")?,
                "artifact_id": artifact.artifact_id,
                "location_id": artifact.location_id,
                "offset": if finished { artifact.size_bytes } else { 0 },
                "size_bytes": artifact.size_bytes,
                "state": shown,
                "created_at": field(&job, "created_at")?,
                "updated_at": field(&job, "updated_at")?,
                "error_code": field(&job, "error_code")?,
                "direction": "outbound",
                "requested_destination": field(&job, "destination")?,
                "actual_owner_node_id": artifact.owner_node_id,
            }));
        }
        Ok(result)
    }

    /// Try to deliver queued content: one job by id, or every job that is
    /// due. Returns how many were delivered. Only one pass runs at a time; a
    /// second caller returns 0 at once.
    pub fn retry_pending(&self, transfer_id: Option<&str>, limit: i64) -> Result<usize> {
        if !(1..=100).contains(&limit) {
            return refuse("invalid_page", "Retry batch must contain 1 to 100 jobs.", 422);
        }
        let Some(_running) = self.retry_lock.try_lock() else { return Ok(0) };
        let transfer_id = transfer_id.filter(|id| !id.is_empty());
        let rows: Vec<String> = self.catalog.with(|conn| {
            let rows = match transfer_id {
                Some(id) => conn
                    .prepare(
                        "SELECT data FROM storage_outbound WHERE id=?1 \
                         ORDER BY json_extract(data,'$.next_attempt') LIMIT ?2",
                    )?
                    .query_map(params![id, limit], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?,
                None => conn
                    .prepare(
                        "SELECT data FROM storage_outbound \
                         WHERE json_extract(data,'$.state') NOT IN ('replicated','cancelled') \
                         AND COALESCE(json_extract(data,'$.error_code'),'')!='spool_expired' \
                         AND COALESCE(json_extract(data,'$.next_attempt'),0)<=?1 \
                         ORDER BY json_extract(data,'$.next_attempt') LIMIT ?2",
                    )?
                    .query_map(params![tailcam_store::now(), limit], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?,
            };
            Ok(rows)
        })?;
        let mut completed = 0;
        for data in rows {
            let mut job = parse(&data)?;
            if matches!(text(&job, "state")?, "replicated" | "cancelled") {
                continue;
            }
            if transfer_id.is_none() {
                let expired = job.get("error_code").is_some_and(|code| code == "spool_expired");
                let next_attempt = job.get("next_attempt").map(number).transpose()?.unwrap_or(0.0);
                if expired || tailcam_store::now() < next_attempt {
                    continue;
                }
            }
            let Some(artifact) = self.catalog.get(text(&job, "artifact_id")?)? else { continue };
            let attempts = number(field(&job, "attempts")?)? + 1.0;
            job.insert("attempts".to_string(), (attempts as i64).into());
            let spooled = truthy(field(&job, "spooled")?);
            match self.deliver(&job, &artifact, spooled) {
                Ok(()) => {
                    job.insert("state".to_string(), "replicated".into());
                    job.insert("error_code".to_string(), Value::Null);
                    let token =
                        job.get("spool_token").and_then(Value::as_str).filter(|t| !t.is_empty());
                    if let Some(token) = token {
                        self.locations.release(token)?;
                    }
                    completed += 1;
                }
                // A refusal, or the storage role being off, is an outcome of
                // the attempt and is recorded on the job. Anything else is a
                // fault in this node and is not.
                Err(err @ (Error::Storage(_) | Error::RoleDisabled(_))) => {
                    job.insert("state".to_string(), "failed".into());
                    job.insert(
                        "error_code".to_string(),
                        err.code().unwrap_or("role_disabled").into(),
                    );
                    let mut current = self.catalog.get(&artifact.artifact_id)?.unwrap_or(artifact);
                    if spooled && current.owner_node_id == self.node_id {
                        current.state = ArtifactState::Failed;
                    }
                    current.updated_at = tailcam_store::now();
                    let local_path = self.catalog.local_path(&current.artifact_id)?;
                    self.catalog.save(&current, local_path.as_deref(), None)?;
                }
                Err(other) => return Err(other),
            }
            job.insert("updated_at".to_string(), tailcam_store::now().into());
            // 2, 4, 8, ... seconds, at most a minute.
            let delay = 60f64.min(2f64.powf(attempts.min(6.0)));
            job.insert("next_attempt".to_string(), (tailcam_store::now() + delay).into());
            let id = text(&job, "id")?.to_string();
            self.catalog.with(|conn| {
                conn.execute(
                    "UPDATE storage_outbound SET data=?1 WHERE id=?2",
                    params![pyjson::dumps(&job), id],
                )?;
                Ok(())
            })?;
        }
        Ok(completed)
    }

    fn deliver(&self, job: &Job, artifact: &Artifact, spooled: bool) -> Result<()> {
        if spooled && tailcam_store::now() > number(field(job, "expires_at")?)? {
            return Err(Error::Storage(StorageError::new(
                "spool_expired",
                "Spool age limit reached; inspect this artifact.",
            )));
        }
        let destination = field(job, "destination")?;
        let remove_source = field(job, "source_cleanup")? == "after_primary_commit";
        let source_location_id = job.get("source_location_id").and_then(Value::as_str);
        self.transfer_to(
            &artifact.artifact_id,
            || DestinationRef::validate(destination),
            remove_source,
            source_location_id,
        )?;
        Ok(())
    }
}
