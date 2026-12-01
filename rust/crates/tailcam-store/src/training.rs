//! Datasets, samples, annotations, the review queue, the model registry and
//! training runs.
//!
//! Ported from the matching sections of `src/tailcam/persistence/store.py`
//! and from `src/tailcam/training/labels.py`. Rows are read and written
//! exactly as Python does, so a database can go back and forth between the
//! two implementations.

use std::collections::BTreeMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, OptionalExtension, Row};

use crate::label_chars::OTHER;
use crate::{DatasetRecord, Result, Store, StoreError};

/// The filter value that selects samples with no label.
pub const UNLABELED: &str = "__unlabeled__";

// -- class labels ------------------------------------------------------------

/// Device names Windows reserves, with or without an extension:
/// `CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9` and `LPT1`-`LPT9`, where the
/// digit may also be a superscript one, two or three.
fn reserved_name(value: &str) -> bool {
    let stem = value.split_once('.').map_or(value, |(stem, _)| stem).to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    let digit = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"));
    digit.is_some_and(|digit| {
        let mut chars = digit.chars();
        matches!((chars.next(), chars.next()), (Some('1'..='9' | '¹' | '²' | '³'), None))
    })
}

fn other_category(c: char) -> bool {
    let code = u32::from(c);
    OTHER
        .binary_search_by(|&(first, last)| {
            if code < first {
                std::cmp::Ordering::Greater
            } else if code > last {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

/// Whether a class label is safe to become a directory name on every OS.
///
/// Display names stay as the user typed them; what is refused is anything
/// that is not a portable path component. No label and the empty label are
/// both the unlabelled state and always pass. The same rule is applied when
/// a dataset is exported, because older databases and imported records may
/// predate it.
pub fn class_label_is_safe(value: &str) -> bool {
    value.is_empty()
        || !(value.chars().count() > 64
            || value == "."
            || value == ".."
            || value != value.trim()
            || value.ends_with('.')
            || value.chars().any(|c| "/\\:*?\"<>|".contains(c) || other_category(c))
            || reserved_name(value))
}

fn check_label(label: Option<&str>) -> Result<()> {
    match label {
        Some(label) if !class_label_is_safe(label) => Err(StoreError::UnsafeLabel),
        _ => Ok(()),
    }
}

// -- records -----------------------------------------------------------------

/// One collected or imported frame of a dataset.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleRecord {
    pub id: i64,
    pub dataset_id: i64,
    /// The image file. Empty when another node holds the bytes.
    pub path: String,
    pub thumb: Option<String>,
    pub label: Option<String>,
    /// `collect`, `motion`, `active-auto` or `active-review`.
    pub source: String,
    pub camera_id: String,
    pub host: String,
    pub created_ts: f64,
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewSample {
    pub dataset_id: i64,
    pub path: String,
    pub thumb: Option<String>,
    pub label: Option<String>,
    pub source: String,
    pub camera_id: String,
    pub host: String,
    pub created_ts: f64,
    pub confidence: Option<f64>,
}

/// One box on a detection sample: centre and size as fractions of the frame.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotationRecord {
    pub id: i64,
    pub sample_id: i64,
    pub label: String,
    pub cx: f64,
    pub cy: f64,
    pub w: f64,
    pub h: f64,
    pub created_ts: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewAnnotation {
    pub label: String,
    pub cx: f64,
    pub cy: f64,
    pub w: f64,
    pub h: f64,
    pub created_ts: f64,
}

/// A frame sent to Label Studio for a person to look at.
#[derive(Debug, Clone, PartialEq)]
pub struct ReviewItemRecord {
    pub id: i64,
    pub sample_id: i64,
    pub dataset_id: i64,
    pub ls_project_id: i64,
    pub ls_task_id: i64,
    /// `pending` or `completed`.
    pub status: String,
    pub labeling_model: String,
    pub confidence: Option<f64>,
    pub created_ts: f64,
    pub completed_ts: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewReviewItem {
    pub sample_id: i64,
    pub dataset_id: i64,
    pub ls_project_id: i64,
    pub ls_task_id: i64,
    pub status: String,
    pub labeling_model: String,
    pub confidence: Option<f64>,
    pub created_ts: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelRecord {
    pub id: i64,
    pub name: String,
    /// `base`, `trained` or `byo`.
    pub kind: String,
    /// Where the weights are; blank for a base model not downloaded yet.
    pub path: String,
    /// JSON list of class names.
    pub classes_json: String,
    /// What it was fine-tuned from.
    pub base_model: String,
    /// JSON object of training metrics.
    pub metrics_json: String,
    pub created_ts: f64,
    /// The one model used for inference.
    pub active: bool,
    /// `classification` or `detection`.
    pub task: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewModel {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub classes_json: String,
    pub base_model: String,
    pub metrics_json: String,
    pub created_ts: f64,
    pub task: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunRecord {
    pub id: i64,
    pub dataset_id: i64,
    pub model_id: Option<i64>,
    pub base_model: String,
    /// `queued`, `preparing`, `training`, `complete`, `error` or `stopped`.
    pub status: String,
    pub params_json: String,
    pub metrics_json: String,
    pub log: String,
    pub epochs: i64,
    pub epoch: i64,
    pub created_ts: f64,
    pub started_ts: Option<f64>,
    pub ended_ts: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewRun {
    pub dataset_id: i64,
    pub base_model: String,
    pub status: String,
    pub params_json: String,
    pub epochs: i64,
    pub created_ts: f64,
}

/// The columns of a run that change while it runs. Only what is set is written.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunPatch {
    pub status: Option<&'static str>,
    pub log: Option<String>,
    pub epoch: Option<i64>,
    pub model_id: Option<i64>,
    pub metrics_json: Option<String>,
    pub started_ts: Option<f64>,
    pub ended_ts: Option<f64>,
}

fn dataset(row: &Row<'_>) -> rusqlite::Result<DatasetRecord> {
    Ok(DatasetRecord {
        id: row.get("id")?,
        name: row.get("name")?,
        task: row.get("task")?,
        created_ts: row.get("created_ts")?,
        note: row.get("note")?,
        version: row.get("version")?,
    })
}

fn sample(row: &Row<'_>) -> rusqlite::Result<SampleRecord> {
    Ok(SampleRecord {
        id: row.get("id")?,
        dataset_id: row.get("dataset_id")?,
        path: row.get("path")?,
        thumb: row.get("thumb")?,
        label: row.get("label")?,
        source: row.get("source")?,
        camera_id: row.get("camera_id")?,
        host: row.get("host")?,
        created_ts: row.get("created_ts")?,
        confidence: row.get("confidence")?,
    })
}

fn annotation(row: &Row<'_>) -> rusqlite::Result<AnnotationRecord> {
    Ok(AnnotationRecord {
        id: row.get("id")?,
        sample_id: row.get("sample_id")?,
        label: row.get("label")?,
        cx: row.get("cx")?,
        cy: row.get("cy")?,
        w: row.get("w")?,
        h: row.get("h")?,
        created_ts: row.get("created_ts")?,
    })
}

fn review_item(row: &Row<'_>) -> rusqlite::Result<ReviewItemRecord> {
    Ok(ReviewItemRecord {
        id: row.get("id")?,
        sample_id: row.get("sample_id")?,
        dataset_id: row.get("dataset_id")?,
        ls_project_id: row.get("ls_project_id")?,
        ls_task_id: row.get("ls_task_id")?,
        status: row.get("status")?,
        labeling_model: row.get("labeling_model")?,
        confidence: row.get("confidence")?,
        created_ts: row.get("created_ts")?,
        completed_ts: row.get("completed_ts")?,
    })
}

fn model(row: &Row<'_>) -> rusqlite::Result<ModelRecord> {
    Ok(ModelRecord {
        id: row.get("id")?,
        name: row.get("name")?,
        kind: row.get("kind")?,
        path: row.get("path")?,
        classes_json: row.get("classes_json")?,
        base_model: row.get("base_model")?,
        metrics_json: row.get("metrics_json")?,
        created_ts: row.get("created_ts")?,
        active: row.get::<_, i64>("active")? != 0,
        task: row.get("task")?,
    })
}

fn run(row: &Row<'_>) -> rusqlite::Result<RunRecord> {
    Ok(RunRecord {
        id: row.get("id")?,
        dataset_id: row.get("dataset_id")?,
        model_id: row.get("model_id")?,
        base_model: row.get("base_model")?,
        status: row.get("status")?,
        params_json: row.get("params_json")?,
        metrics_json: row.get("metrics_json")?,
        log: row.get("log")?,
        epochs: row.get("epochs")?,
        epoch: row.get("epoch")?,
        created_ts: row.get("created_ts")?,
        started_ts: row.get("started_ts")?,
        ended_ts: row.get("ended_ts")?,
    })
}

impl Store {
    // -- datasets --------------------------------------------------------
    pub fn add_dataset(&self, name: &str, task: &str, created_ts: f64, note: &str) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO datasets (name, task, created_ts, note) VALUES (?1, ?2, ?3, ?4)",
            params![name, task, created_ts, note],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_dataset(&self, dataset_id: i64) -> Result<Option<DatasetRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM datasets WHERE id=?1", [dataset_id], dataset)
            .optional()?)
    }

    /// Every dataset, newest first.
    pub fn list_datasets(&self) -> Result<Vec<DatasetRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT * FROM datasets ORDER BY created_ts DESC")?;
        let rows = stmt.query_map([], dataset)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Remove a dataset with its samples and review items. Annotations go
    /// with their samples.
    pub fn delete_dataset(&self, dataset_id: i64) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM al_review_items WHERE dataset_id=?1", [dataset_id])?;
        tx.execute("DELETE FROM dataset_samples WHERE dataset_id=?1", [dataset_id])?;
        tx.execute("DELETE FROM datasets WHERE id=?1", [dataset_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Count one more version of a dataset, after a sync brought in labels a
    /// person made. The new version, or 0 if there is no such dataset.
    pub fn bump_dataset_version(&self, dataset_id: i64) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute("UPDATE datasets SET version = version + 1 WHERE id=?1", [dataset_id])?;
        let version: Option<i64> = conn
            .query_row("SELECT version FROM datasets WHERE id=?1", [dataset_id], |r| r.get(0))
            .optional()?;
        Ok(version.unwrap_or(0))
    }

    // -- samples ---------------------------------------------------------
    pub fn add_sample(&self, record: &NewSample) -> Result<i64> {
        check_label(record.label.as_deref())?;
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO dataset_samples
                 (dataset_id, path, thumb, label, source, camera_id, host, created_ts, confidence)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                record.dataset_id,
                record.path,
                record.thumb,
                record.label,
                record.source,
                record.camera_id,
                record.host,
                record.created_ts,
                record.confidence
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_sample(&self, sample_id: i64) -> Result<Option<SampleRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM dataset_samples WHERE id=?1", [sample_id], sample)
            .optional()?)
    }

    /// A dataset's samples, newest first. `label` narrows to one label;
    /// [`UNLABELED`] selects the samples that have none.
    pub fn list_samples(
        &self,
        dataset_id: i64,
        label: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<SampleRecord>> {
        let mut clauses = vec!["dataset_id=?"];
        let mut values = vec![SqlValue::Integer(dataset_id)];
        match label {
            Some(UNLABELED) => clauses.push("label IS NULL"),
            Some(label) => {
                clauses.push("label=?");
                values.push(SqlValue::Text(label.to_string()));
            }
            None => {}
        }
        values.extend([SqlValue::Integer(limit), SqlValue::Integer(offset)]);
        let sql = format!(
            "SELECT * FROM dataset_samples WHERE {} ORDER BY created_ts DESC LIMIT ? OFFSET ?",
            clauses.join(" AND ")
        );
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values), sample)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Samples with no boxes that are not already waiting for review: what
    /// an active-learning session over a dataset still has to look at.
    /// Filtered in SQL so a large dataset is not loaded whole on every tick.
    pub fn list_unprocessed_samples(
        &self,
        dataset_id: i64,
        limit: i64,
    ) -> Result<Vec<SampleRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT s.* FROM dataset_samples s
             WHERE s.dataset_id=?1
             AND NOT EXISTS (SELECT 1 FROM sample_annotations a WHERE a.sample_id=s.id)
             AND NOT EXISTS (SELECT 1 FROM al_review_items r WHERE r.sample_id=s.id)
             ORDER BY s.created_ts DESC LIMIT ?2",
        )?;
        let rows =
            stmt.query_map(params![dataset_id, limit], sample)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// A label a person chose. It clears the confidence, which belonged to
    /// whatever a model had said before.
    pub fn set_sample_label(&self, sample_id: i64, label: Option<&str>) -> Result<()> {
        check_label(label)?;
        self.conn.lock().execute(
            "UPDATE dataset_samples SET label=?1, confidence=NULL WHERE id=?2",
            params![label, sample_id],
        )?;
        Ok(())
    }

    /// A label a model produced, which keeps its confidence.
    pub fn set_sample_machine_label(
        &self,
        sample_id: i64,
        label: &str,
        confidence: Option<f64>,
    ) -> Result<()> {
        check_label(Some(label))?;
        self.conn.lock().execute(
            "UPDATE dataset_samples SET label=?1, confidence=?2 WHERE id=?3",
            params![label, confidence, sample_id],
        )?;
        Ok(())
    }

    pub fn delete_sample(&self, sample_id: i64) -> Result<()> {
        self.conn.lock().execute("DELETE FROM dataset_samples WHERE id=?1", [sample_id])?;
        Ok(())
    }

    pub fn total_sample_count(&self) -> Result<i64> {
        Ok(self.conn.lock().query_row("SELECT COUNT(*) FROM dataset_samples", [], |r| r.get(0))?)
    }

    /// Samples per label, in the order the database groups them. Samples
    /// with no label, or an empty one, are counted under [`UNLABELED`].
    pub fn dataset_label_counts(&self, dataset_id: i64) -> Result<Vec<(String, i64)>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT label, COUNT(*) FROM dataset_samples WHERE dataset_id=?1 GROUP BY label",
        )?;
        let rows = stmt.query_map([dataset_id], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
        })?;
        // No label and the empty label share a key, and the later group
        // replaces the earlier one, as when Python builds its dictionary.
        let mut counts: Vec<(String, i64)> = Vec::new();
        for row in rows {
            let (label, count) = row?;
            let label = label.filter(|label| !label.is_empty()).unwrap_or(UNLABELED.to_string());
            match counts.iter_mut().find(|(existing, _)| *existing == label) {
                Some(entry) => entry.1 = count,
                None => counts.push((label, count)),
            }
        }
        Ok(counts)
    }

    // -- detection annotations -------------------------------------------
    pub fn list_annotations(&self, sample_id: i64) -> Result<Vec<AnnotationRecord>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT * FROM sample_annotations WHERE sample_id=?1 ORDER BY id")?;
        let rows = stmt.query_map([sample_id], annotation)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Swap a sample's boxes for `boxes` in one transaction: the annotation
    /// editor sends the whole set on save.
    pub fn replace_annotations(&self, sample_id: i64, boxes: &[NewAnnotation]) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM sample_annotations WHERE sample_id=?1", [sample_id])?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO sample_annotations (sample_id, label, cx, cy, w, h, created_ts)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            for b in boxes {
                insert.execute(params![sample_id, b.label, b.cx, b.cy, b.w, b.h, b.created_ts])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Boxes per sample for a dataset in one query. Samples with no boxes
    /// are simply absent.
    pub fn annotation_counts(&self, dataset_id: i64) -> Result<BTreeMap<i64, i64>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT a.sample_id, COUNT(*)
             FROM sample_annotations a
             JOIN dataset_samples s ON s.id = a.sample_id
             WHERE s.dataset_id = ?1
             GROUP BY a.sample_id",
        )?;
        let rows = stmt
            .query_map([dataset_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// How many boxes carry each class label across a dataset, in the order
    /// the database groups them.
    pub fn dataset_annotation_label_counts(&self, dataset_id: i64) -> Result<Vec<(String, i64)>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT a.label, COUNT(*)
             FROM sample_annotations a
             JOIN dataset_samples s ON s.id = a.sample_id
             WHERE s.dataset_id = ?1
             GROUP BY a.label",
        )?;
        let rows = stmt
            .query_map([dataset_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    // -- active-learning review items --------------------------------------
    pub fn add_review_item(&self, record: &NewReviewItem) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO al_review_items
                 (sample_id, dataset_id, ls_project_id, ls_task_id, status, labeling_model,
                  confidence, created_ts, completed_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
            params![
                record.sample_id,
                record.dataset_id,
                record.ls_project_id,
                record.ls_task_id,
                record.status,
                record.labeling_model,
                record.confidence,
                record.created_ts
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Review items, newest first. An empty `status` means any.
    pub fn list_review_items(
        &self,
        status: Option<&str>,
        limit: i64,
    ) -> Result<Vec<ReviewItemRecord>> {
        let status = status.filter(|status| !status.is_empty());
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT * FROM al_review_items WHERE (?1 IS NULL OR status=?1)
             ORDER BY created_ts DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![status, limit], review_item)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// Record that a person finished a review item.
    pub fn complete_review_item(
        &self,
        item_id: i64,
        completed_ts: f64,
        ls_task_id: i64,
    ) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE al_review_items SET status='completed', completed_ts=?1, ls_task_id=?2
             WHERE id=?3",
            params![completed_ts, ls_task_id, item_id],
        )?;
        Ok(())
    }

    /// How many review items there are in each status.
    pub fn review_counts(&self) -> Result<BTreeMap<String, i64>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT status, COUNT(*) FROM al_review_items GROUP BY status")?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    // -- models ----------------------------------------------------------
    pub fn add_model(&self, record: &NewModel) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO models
                 (name, kind, path, classes_json, base_model, metrics_json, created_ts, active,
                  task)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8)",
            params![
                record.name,
                record.kind,
                record.path,
                record.classes_json,
                record.base_model,
                record.metrics_json,
                record.created_ts,
                record.task
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_model(&self, model_id: i64) -> Result<Option<ModelRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM models WHERE id=?1", [model_id], model)
            .optional()?)
    }

    /// Every registered model, newest first.
    pub fn list_models(&self) -> Result<Vec<ModelRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare("SELECT * FROM models ORDER BY created_ts DESC")?;
        let rows = stmt.query_map([], model)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn active_model(&self) -> Result<Option<ModelRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM models WHERE active=1 LIMIT 1", [], model)
            .optional()?)
    }

    /// Make one model the active one, or none of them.
    pub fn set_active_model(&self, model_id: Option<i64>) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute("UPDATE models SET active=0", [])?;
        // Id 0 is no model, as in Python, where it is falsy.
        if let Some(model_id) = model_id.filter(|id| *id != 0) {
            tx.execute("UPDATE models SET active=1 WHERE id=?1", [model_id])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_model(&self, model_id: i64) -> Result<()> {
        self.conn.lock().execute("DELETE FROM models WHERE id=?1", [model_id])?;
        Ok(())
    }

    // -- training runs ---------------------------------------------------
    pub fn add_run(&self, record: &NewRun) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO training_runs
                 (dataset_id, model_id, base_model, status, params_json, metrics_json, log,
                  epochs, epoch, created_ts, started_ts, ended_ts)
             VALUES (?1, NULL, ?2, ?3, ?4, '{}', '', ?5, 0, ?6, NULL, NULL)",
            params![
                record.dataset_id,
                record.base_model,
                record.status,
                record.params_json,
                record.epochs,
                record.created_ts
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_run(&self, run_id: i64) -> Result<Option<RunRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM training_runs WHERE id=?1", [run_id], run)
            .optional()?)
    }

    /// The most recent runs, newest first.
    pub fn list_runs(&self, limit: i64) -> Result<Vec<RunRecord>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare("SELECT * FROM training_runs ORDER BY created_ts DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit], run)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn update_run(&self, run_id: i64, patch: &RunPatch) -> Result<()> {
        let mut assignments = Vec::new();
        let mut values: Vec<SqlValue> = Vec::new();
        let mut set = |column: &str, value: SqlValue| {
            values.push(value);
            assignments.push(format!("{column}=?{}", values.len()));
        };
        if let Some(status) = patch.status {
            set("status", SqlValue::Text(status.to_string()));
        }
        if let Some(log) = &patch.log {
            set("log", SqlValue::Text(log.clone()));
        }
        if let Some(epoch) = patch.epoch {
            set("epoch", SqlValue::Integer(epoch));
        }
        if let Some(model_id) = patch.model_id {
            set("model_id", SqlValue::Integer(model_id));
        }
        if let Some(metrics) = &patch.metrics_json {
            set("metrics_json", SqlValue::Text(metrics.clone()));
        }
        if let Some(started) = patch.started_ts {
            set("started_ts", SqlValue::Real(started));
        }
        if let Some(ended) = patch.ended_ts {
            set("ended_ts", SqlValue::Real(ended));
        }
        if assignments.is_empty() {
            return Ok(());
        }
        values.push(SqlValue::Integer(run_id));
        let sql = format!(
            "UPDATE training_runs SET {} WHERE id=?{}",
            assignments.join(", "),
            values.len()
        );
        self.conn.lock().execute(&sql, rusqlite::params_from_iter(values))?;
        Ok(())
    }

    /// Non-terminal training runs whose worker is gone become errors.
    pub fn interrupt_active_runs(&self) -> Result<usize> {
        Ok(self.conn.lock().execute(
            "UPDATE training_runs SET status='error'
             WHERE status IN ('queued', 'preparing', 'training')",
            [],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (Store, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("tailcam-training-{}.db", uuid::Uuid::new_v4()));
        (Store::open(&path).unwrap(), path)
    }

    fn cleanup(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    fn new_sample(dataset_id: i64, created_ts: f64, label: Option<&str>) -> NewSample {
        NewSample {
            dataset_id,
            path: format!("/frames/{created_ts}.jpg"),
            thumb: None,
            label: label.map(str::to_string),
            source: "collect".to_string(),
            camera_id: "cam".to_string(),
            host: "node".to_string(),
            created_ts,
            confidence: Some(0.5),
        }
    }

    fn boxed(label: &str) -> NewAnnotation {
        NewAnnotation {
            label: label.to_string(),
            cx: 0.5,
            cy: 0.5,
            w: 0.2,
            h: 0.4,
            created_ts: 9.0,
        }
    }

    /// Accepted and refused by `validate_class_label` in Python 3.13, which
    /// is where every one of these verdicts was taken from.
    #[test]
    fn class_labels_are_judged_as_python_judges_them() {
        let long = "x".repeat(64);
        for good in [
            "",
            "person",
            "ok name",
            "é",
            "com0",
            "COM10",
            "nb\u{a0}sp",
            "\u{1f600}",
            &long,
            "lpt",
            "console",
            "a.b",
            "nul0",
        ] {
            assert!(class_label_is_safe(good), "{good:?}");
        }
        let too_long = "x".repeat(65);
        for bad in [
            "../etc",
            "a/b",
            "CON",
            "con.txt",
            " lead",
            "trail ",
            "dot.",
            ".",
            "..",
            &too_long,
            "tab\there",
            "LPT1",
            "COM\u{b9}",
            "a:b",
            "nul",
            "\u{200b}",
            "a*b",
            "aux.tar.gz",
            "\u{3000}wide",
            "\u{e000}",
            "\u{378}",
            "lpt\u{b3}.x",
            "a\\b",
            "q?",
            "\"q\"",
            "a|b",
            "<a>",
            "prn",
            "\u{85}x",
            "x\u{7f}",
        ] {
            assert!(!class_label_is_safe(bad), "{bad:?}");
        }
    }

    #[test]
    fn datasets_samples_and_boxes() {
        let (store, path) = temp_store();
        let first = store.add_dataset("A", "detection", 10.0, "note").unwrap();
        let second = store.add_dataset("B", "classification", 20.0, "").unwrap();
        let listed: Vec<i64> = store.list_datasets().unwrap().iter().map(|d| d.id).collect();
        assert_eq!(listed, [second, first]);
        let dataset = store.get_dataset(first).unwrap().unwrap();
        assert_eq!(
            (dataset.task.as_str(), dataset.note.as_str(), dataset.version),
            ("detection", "note", 1)
        );
        assert_eq!(store.bump_dataset_version(first).unwrap(), 2);
        assert_eq!(store.bump_dataset_version(999).unwrap(), 0);

        let old = store.add_sample(&new_sample(first, 1.0, None)).unwrap();
        let new = store.add_sample(&new_sample(first, 2.0, Some("cat"))).unwrap();
        store.add_sample(&new_sample(second, 3.0, Some("cat"))).unwrap();
        assert!(matches!(
            store.add_sample(&new_sample(first, 4.0, Some("../x"))),
            Err(StoreError::UnsafeLabel)
        ));
        let ids = |label: Option<&str>| -> Vec<i64> {
            store.list_samples(first, label, 200, 0).unwrap().iter().map(|s| s.id).collect()
        };
        assert_eq!(ids(None), [new, old]);
        assert_eq!(ids(Some("cat")), [new]);
        assert_eq!(ids(Some(UNLABELED)), [old]);
        assert_eq!(store.list_samples(first, None, 1, 1).unwrap()[0].id, old);
        assert_eq!(store.total_sample_count().unwrap(), 3);
        assert_eq!(
            store.dataset_label_counts(first).unwrap(),
            [(UNLABELED.to_string(), 1), ("cat".to_string(), 1)]
        );

        // A person's label clears the confidence; a model's keeps it.
        store.set_sample_label(new, Some("dog")).unwrap();
        assert_eq!(store.get_sample(new).unwrap().unwrap().confidence, None);
        store.set_sample_machine_label(new, "dog", Some(0.75)).unwrap();
        assert_eq!(store.get_sample(new).unwrap().unwrap().confidence, Some(0.75));
        assert!(matches!(store.set_sample_label(new, Some("a/b")), Err(StoreError::UnsafeLabel)));
        // The empty label is stored as it is and counted as unlabelled.
        store.set_sample_label(new, Some("")).unwrap();
        assert_eq!(store.dataset_label_counts(first).unwrap(), [(UNLABELED.to_string(), 1)]);

        store.replace_annotations(new, &[boxed("cat"), boxed("dog"), boxed("dog")]).unwrap();
        store.replace_annotations(old, &[boxed("cat")]).unwrap();
        assert_eq!(store.list_annotations(new).unwrap().len(), 3);
        assert_eq!(store.annotation_counts(first).unwrap(), BTreeMap::from([(old, 1), (new, 3)]));
        assert_eq!(
            store.dataset_annotation_label_counts(first).unwrap(),
            [("cat".to_string(), 2), ("dog".to_string(), 2)]
        );
        store.replace_annotations(new, &[]).unwrap();
        assert!(store.list_annotations(new).unwrap().is_empty());

        // Deleting a sample takes its boxes with it.
        store.delete_sample(old).unwrap();
        assert!(store.annotation_counts(first).unwrap().is_empty());
        store.delete_dataset(first).unwrap();
        assert!(store.get_dataset(first).unwrap().is_none());
        assert_eq!(store.total_sample_count().unwrap(), 1);
        cleanup(&path);
    }

    #[test]
    fn the_review_queue() {
        let (store, path) = temp_store();
        let dataset = store.add_dataset("A", "detection", 1.0, "").unwrap();
        let waiting = store.add_sample(&new_sample(dataset, 1.0, None)).unwrap();
        let boxed_one = store.add_sample(&new_sample(dataset, 2.0, None)).unwrap();
        let fresh = store.add_sample(&new_sample(dataset, 3.0, None)).unwrap();
        store.replace_annotations(boxed_one, &[boxed("cat")]).unwrap();
        let item = store
            .add_review_item(&NewReviewItem {
                sample_id: waiting,
                dataset_id: dataset,
                ls_project_id: 7,
                ls_task_id: 0,
                status: "pending".to_string(),
                labeling_model: "builtin".to_string(),
                confidence: Some(0.4),
                created_ts: 5.0,
            })
            .unwrap();
        let unprocessed: Vec<i64> =
            store.list_unprocessed_samples(dataset, 10).unwrap().iter().map(|s| s.id).collect();
        assert_eq!(unprocessed, [fresh]);
        assert_eq!(store.review_counts().unwrap(), BTreeMap::from([("pending".to_string(), 1)]));
        assert_eq!(store.list_review_items(Some("pending"), 1000).unwrap()[0].id, item);
        store.complete_review_item(item, 9.0, 31).unwrap();
        let done = &store.list_review_items(None, 1000).unwrap()[0];
        assert_eq!(
            (done.status.as_str(), done.completed_ts, done.ls_task_id),
            ("completed", Some(9.0), 31)
        );
        assert!(store.list_review_items(Some("pending"), 1000).unwrap().is_empty());
        // The dataset's review items go when it does.
        store.delete_dataset(dataset).unwrap();
        assert!(store.review_counts().unwrap().is_empty());
        cleanup(&path);
    }

    #[test]
    fn models_and_runs() {
        let (store, path) = temp_store();
        let model = |name: &str, created_ts: f64| NewModel {
            name: name.to_string(),
            kind: "byo".to_string(),
            path: "/m.pt".to_string(),
            classes_json: "[]".to_string(),
            base_model: String::new(),
            metrics_json: "{}".to_string(),
            created_ts,
            task: "detection".to_string(),
        };
        let first = store.add_model(&model("one", 1.0)).unwrap();
        let second = store.add_model(&model("two", 2.0)).unwrap();
        assert_eq!(store.list_models().unwrap()[0].id, second);
        assert!(store.active_model().unwrap().is_none());
        store.set_active_model(Some(first)).unwrap();
        store.set_active_model(Some(second)).unwrap();
        assert_eq!(store.active_model().unwrap().unwrap().id, second);
        assert!(!store.get_model(first).unwrap().unwrap().active);
        store.set_active_model(None).unwrap();
        assert!(store.active_model().unwrap().is_none());
        store.delete_model(first).unwrap();
        assert!(store.get_model(first).unwrap().is_none());

        let run = store
            .add_run(&NewRun {
                dataset_id: 3,
                base_model: "yolo11n.pt".to_string(),
                status: "queued".to_string(),
                params_json: "{\"epochs\": 4}".to_string(),
                epochs: 4,
                created_ts: 10.0,
            })
            .unwrap();
        let queued = store.get_run(run).unwrap().unwrap();
        assert_eq!((queued.status.as_str(), queued.epoch, queued.model_id), ("queued", 0, None));
        assert_eq!((queued.metrics_json.as_str(), queued.log.as_str()), ("{}", ""));
        store.update_run(run, &RunPatch::default()).unwrap();
        store
            .update_run(
                run,
                &RunPatch {
                    status: Some("training"),
                    started_ts: Some(11.0),
                    ..RunPatch::default()
                },
            )
            .unwrap();
        // A restart finds it unfinished.
        assert_eq!(store.interrupt_active_runs().unwrap(), 1);
        store
            .update_run(
                run,
                &RunPatch {
                    log: Some("gone".to_string()),
                    epoch: Some(2),
                    model_id: Some(second),
                    metrics_json: Some("{\"top1\": 0.9}".to_string()),
                    ended_ts: Some(12.0),
                    ..RunPatch::default()
                },
            )
            .unwrap();
        let ended = &store.list_runs(50).unwrap()[0];
        assert_eq!((ended.status.as_str(), ended.log.as_str(), ended.epoch), ("error", "gone", 2));
        assert_eq!(
            (ended.model_id, ended.started_ts, ended.ended_ts),
            (Some(second), Some(11.0), Some(12.0))
        );
        cleanup(&path);
    }
}
