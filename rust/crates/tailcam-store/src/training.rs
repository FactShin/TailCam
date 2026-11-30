//! The model registry and (later) datasets, samples and training runs.

use rusqlite::{params, OptionalExtension, Row};

use crate::{Result, Store};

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

const MODEL_COLUMNS: &str =
    "id, name, kind, path, classes_json, base_model, metrics_json, created_ts, active, task";

fn model_from_row(row: &Row<'_>) -> rusqlite::Result<ModelRecord> {
    Ok(ModelRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        kind: row.get(2)?,
        path: row.get(3)?,
        classes_json: row.get(4)?,
        base_model: row.get(5)?,
        metrics_json: row.get(6)?,
        created_ts: row.get(7)?,
        active: row.get::<_, i64>(8)? != 0,
        task: row.get(9)?,
    })
}

impl Store {
    pub fn get_model(&self, model_id: i64) -> Result<Option<ModelRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row(
                &format!("SELECT {MODEL_COLUMNS} FROM models WHERE id=?1"),
                params![model_id],
                model_from_row,
            )
            .optional()?)
    }

    /// Every registered model, newest first.
    pub fn list_models(&self) -> Result<Vec<ModelRecord>> {
        let conn = self.conn.lock();
        let mut stmt =
            conn.prepare(&format!("SELECT {MODEL_COLUMNS} FROM models ORDER BY created_ts DESC"))?;
        let rows = stmt.query_map([], model_from_row)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn active_model(&self) -> Result<Option<ModelRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row(
                &format!("SELECT {MODEL_COLUMNS} FROM models WHERE active=1 LIMIT 1"),
                [],
                model_from_row,
            )
            .optional()?)
    }
}
