//! Timelapse rows and the printer-analysis events attached to them.

use std::collections::HashMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, OptionalExtension, Row};

use crate::{Result, Store};

#[derive(Debug, Clone, PartialEq)]
pub struct TimelapseRecord {
    pub id: i64,
    pub camera_id: String,
    pub name: String,
    /// `capturing`, `encoding`, `complete`, `interrupted` or `error`.
    pub state: String,
    pub mode: String,
    pub interval_seconds: f64,
    pub output_fps: i64,
    pub frames_captured: i64,
    pub created_ts: f64,
    pub start_ts: f64,
    pub end_ts: Option<f64>,
    /// The captured JPEGs are kept, not only the encoded video, so smoothing
    /// can re-stitch them later.
    pub frames_dir: String,
    pub video_path: Option<String>,
    pub thumb_path: Option<String>,
    pub size_bytes: i64,
    pub width: i64,
    pub height: i64,
    /// `none`, `processing`, `complete` or `error`.
    pub smooth_state: String,
    pub smooth_path: Option<String>,
    pub smooth_size_bytes: i64,
    /// `ffmpeg` or `rife`: which engine produced the smoothed video.
    pub smooth_engine: String,
    pub jpeg_quality: i64,
    pub max_frames: i64,
    pub auto_smooth: bool,
    pub smooth_target_fps: i64,
    pub smooth_interpolate: bool,
    pub smooth_deflicker: bool,
    pub smooth_quality: String,
    pub analysis_enabled: bool,
    pub analysis_cadence_seconds: f64,
    /// The node whose camera is being captured; empty for this node.
    pub source_host: String,
}

impl Default for TimelapseRecord {
    fn default() -> Self {
        Self {
            id: 0,
            camera_id: String::new(),
            name: String::new(),
            state: "capturing".to_string(),
            mode: "interval".to_string(),
            interval_seconds: 0.0,
            output_fps: 0,
            frames_captured: 0,
            created_ts: 0.0,
            start_ts: 0.0,
            end_ts: None,
            frames_dir: String::new(),
            video_path: None,
            thumb_path: None,
            size_bytes: 0,
            width: 0,
            height: 0,
            smooth_state: "none".to_string(),
            smooth_path: None,
            smooth_size_bytes: 0,
            smooth_engine: String::new(),
            jpeg_quality: 90,
            max_frames: 0,
            auto_smooth: false,
            smooth_target_fps: 60,
            smooth_interpolate: true,
            smooth_deflicker: true,
            smooth_quality: "high".to_string(),
            analysis_enabled: false,
            analysis_cadence_seconds: 60.0,
            source_host: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimelapseAnalysisEvent {
    pub id: i64,
    pub timelapse_id: i64,
    pub frame_number: i64,
    pub state: String,
    pub confidence: f64,
    pub description: String,
    pub evidence_path: String,
    pub created_ts: f64,
}

/// One column change for [`Store::update_timelapse`].
#[derive(Debug, Clone, PartialEq)]
pub enum Patch {
    Text(&'static str, String),
    OptText(&'static str, Option<String>),
    Int(&'static str, i64),
    Real(&'static str, f64),
    OptReal(&'static str, Option<f64>),
}

/// The columns a patch may name. Names are compile-time constants in every
/// caller; this list is the second lock on that door.
const PATCHABLE: [&str; 18] = [
    "name",
    "state",
    "frames_captured",
    "end_ts",
    "frames_dir",
    "video_path",
    "thumb_path",
    "size_bytes",
    "width",
    "height",
    "smooth_state",
    "smooth_path",
    "smooth_size_bytes",
    "smooth_engine",
    "smooth_target_fps",
    "smooth_interpolate",
    "smooth_deflicker",
    "smooth_quality",
];

fn timelapse(row: &Row<'_>) -> rusqlite::Result<TimelapseRecord> {
    Ok(TimelapseRecord {
        id: row.get("id")?,
        camera_id: row.get("camera_id")?,
        name: row.get("name")?,
        state: row.get("state")?,
        mode: row.get("mode")?,
        interval_seconds: row.get("interval_seconds")?,
        output_fps: row.get("output_fps")?,
        frames_captured: row.get("frames_captured")?,
        created_ts: row.get("created_ts")?,
        start_ts: row.get("start_ts")?,
        end_ts: row.get("end_ts")?,
        frames_dir: row.get("frames_dir")?,
        video_path: row.get("video_path")?,
        thumb_path: row.get("thumb_path")?,
        size_bytes: row.get("size_bytes")?,
        width: row.get("width")?,
        height: row.get("height")?,
        smooth_state: row.get("smooth_state")?,
        smooth_path: row.get("smooth_path")?,
        smooth_size_bytes: row.get("smooth_size_bytes")?,
        smooth_engine: row.get("smooth_engine")?,
        jpeg_quality: row.get("jpeg_quality")?,
        max_frames: row.get("max_frames")?,
        auto_smooth: row.get("auto_smooth")?,
        smooth_target_fps: row.get("smooth_target_fps")?,
        smooth_interpolate: row.get("smooth_interpolate")?,
        smooth_deflicker: row.get("smooth_deflicker")?,
        smooth_quality: row.get("smooth_quality")?,
        analysis_enabled: row.get("analysis_enabled")?,
        analysis_cadence_seconds: row.get("analysis_cadence_seconds")?,
        source_host: row.get("source_host")?,
    })
}

fn analysis_event(row: &Row<'_>) -> rusqlite::Result<TimelapseAnalysisEvent> {
    Ok(TimelapseAnalysisEvent {
        id: row.get("id")?,
        timelapse_id: row.get("timelapse_id")?,
        frame_number: row.get("frame_number")?,
        state: row.get("state")?,
        confidence: row.get("confidence")?,
        description: row.get("description")?,
        evidence_path: row.get("evidence_path")?,
        created_ts: row.get("created_ts")?,
    })
}

impl Store {
    /// Insert a timelapse and return its id. `record.id` is ignored.
    pub fn add_timelapse(&self, record: &TimelapseRecord) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO timelapses
                 (camera_id, name, state, mode, interval_seconds, output_fps,
                  frames_captured, created_ts, start_ts, end_ts, frames_dir,
                  video_path, thumb_path, size_bytes, width, height,
                  smooth_engine, jpeg_quality, max_frames, auto_smooth, smooth_target_fps,
                  smooth_interpolate, smooth_deflicker, smooth_quality,
                  analysis_enabled, analysis_cadence_seconds, source_host)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                     ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
            params![
                record.camera_id,
                record.name,
                record.state,
                record.mode,
                record.interval_seconds,
                record.output_fps,
                record.frames_captured,
                record.created_ts,
                record.start_ts,
                record.end_ts,
                record.frames_dir,
                record.video_path,
                record.thumb_path,
                record.size_bytes,
                record.width,
                record.height,
                record.smooth_engine,
                record.jpeg_quality,
                record.max_frames,
                record.auto_smooth,
                record.smooth_target_fps,
                record.smooth_interpolate,
                record.smooth_deflicker,
                record.smooth_quality,
                record.analysis_enabled,
                record.analysis_cadence_seconds,
                record.source_host
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Change some columns of one timelapse.
    pub fn update_timelapse(&self, id: i64, patches: &[Patch]) -> Result<()> {
        let mut assignments = Vec::new();
        let mut values: Vec<SqlValue> = Vec::new();
        for patch in patches {
            let (column, value) = match patch {
                Patch::Text(column, value) => (*column, SqlValue::Text(value.clone())),
                Patch::OptText(column, value) => {
                    (*column, value.clone().map_or(SqlValue::Null, SqlValue::Text))
                }
                Patch::Int(column, value) => (*column, SqlValue::Integer(*value)),
                Patch::Real(column, value) => (*column, SqlValue::Real(*value)),
                Patch::OptReal(column, value) => {
                    (*column, value.map_or(SqlValue::Null, SqlValue::Real))
                }
            };
            if !PATCHABLE.contains(&column) {
                continue;
            }
            values.push(value);
            assignments.push(format!("{column}=?{}", values.len()));
        }
        if assignments.is_empty() {
            return Ok(());
        }
        values.push(SqlValue::Integer(id));
        let sql =
            format!("UPDATE timelapses SET {} WHERE id=?{}", assignments.join(", "), values.len());
        self.conn.lock().execute(&sql, rusqlite::params_from_iter(values))?;
        Ok(())
    }

    pub fn get_timelapse(&self, id: i64) -> Result<Option<TimelapseRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM timelapses WHERE id=?1", [id], timelapse)
            .optional()?)
    }

    /// Newest first. An empty `camera_id` means any camera.
    pub fn list_timelapses(
        &self,
        camera_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<TimelapseRecord>> {
        let camera_id = camera_id.filter(|id| !id.is_empty());
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT * FROM timelapses WHERE (?1 IS NULL OR camera_id=?1)
             ORDER BY created_ts DESC LIMIT ?2 OFFSET ?3",
        )?;
        let rows = stmt
            .query_map(params![camera_id, limit, offset], timelapse)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn delete_timelapse(&self, id: i64) -> Result<()> {
        self.conn.lock().execute("DELETE FROM timelapses WHERE id=?1", [id])?;
        Ok(())
    }

    pub fn add_timelapse_analysis_event(&self, event: &TimelapseAnalysisEvent) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO timelapse_analysis_events
                 (timelapse_id, frame_number, state, confidence, description, evidence_path, created_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                event.timelapse_id,
                event.frame_number,
                event.state,
                event.confidence,
                event.description,
                event.evidence_path,
                event.created_ts
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_timelapse_analysis_events(
        &self,
        timelapse_id: i64,
    ) -> Result<Vec<TimelapseAnalysisEvent>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT * FROM timelapse_analysis_events WHERE timelapse_id=?1
             ORDER BY frame_number, created_ts",
        )?;
        let rows =
            stmt.query_map([timelapse_id], analysis_event)?.collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    /// `(event count, latest state)` for one timelapse; the state is empty
    /// when it has no events.
    pub fn timelapse_analysis_summary(&self, timelapse_id: i64) -> Result<(i64, String)> {
        Ok(self.timelapse_analysis_summaries()?.remove(&timelapse_id).unwrap_or_default())
    }

    /// The summary of every analyzed timelapse in one query, so listing
    /// timelapses does not ask once per row.
    pub fn timelapse_analysis_summaries(&self) -> Result<HashMap<i64, (i64, String)>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT timelapse_id,
                    COUNT(*) AS event_count,
                    (SELECT state FROM timelapse_analysis_events e2
                     WHERE e2.timelapse_id = e1.timelapse_id
                     ORDER BY created_ts DESC, id DESC LIMIT 1) AS latest_state
             FROM timelapse_analysis_events e1
             GROUP BY timelapse_id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    (row.get::<_, i64>(1)?, row.get::<_, Option<String>>(2)?.unwrap_or_default()),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows)
    }

    pub fn oldest_media_ts(&self) -> Result<Option<f64>> {
        Ok(self.conn.lock().query_row("SELECT MIN(created_ts) FROM media", [], |row| row.get(0))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (Store, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("tailcam-timelapse-{}.db", uuid::Uuid::new_v4()));
        (Store::open(&path).unwrap(), path)
    }

    fn cleanup(path: &std::path::Path) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn timelapses_round_trip_and_patch() {
        let (store, path) = store();
        let record = TimelapseRecord {
            camera_id: "/dev/video0".into(),
            name: "Benchy".into(),
            interval_seconds: 2.5,
            output_fps: 30,
            created_ts: 100.0,
            start_ts: 100.0,
            frames_dir: "/media/timelapse/1/frames".into(),
            auto_smooth: true,
            source_host: "cam".into(),
            ..Default::default()
        };
        let id = store.add_timelapse(&record).unwrap();
        let stored = store.get_timelapse(id).unwrap().unwrap();
        assert_eq!(stored, TimelapseRecord { id, ..record.clone() });
        store
            .update_timelapse(
                id,
                &[
                    Patch::Text("state", "complete".into()),
                    Patch::Int("frames_captured", 42),
                    Patch::OptReal("end_ts", Some(200.0)),
                    Patch::OptText("video_path", Some("/media/timelapse/1/out.mp4".into())),
                    Patch::Text("camera_id", "not patchable".into()),
                ],
            )
            .unwrap();
        let patched = store.get_timelapse(id).unwrap().unwrap();
        assert_eq!(
            (patched.state.as_str(), patched.frames_captured, patched.end_ts),
            ("complete", 42, Some(200.0))
        );
        assert_eq!(patched.camera_id, "/dev/video0");
        store.update_timelapse(id, &[]).unwrap();
        let newer = store
            .add_timelapse(&TimelapseRecord {
                created_ts: 300.0,
                camera_id: "other".into(),
                ..record
            })
            .unwrap();
        let ids: Vec<i64> =
            store.list_timelapses(None, 10, 0).unwrap().iter().map(|t| t.id).collect();
        assert_eq!(ids, [newer, id]);
        assert_eq!(store.list_timelapses(Some("other"), 10, 0).unwrap().len(), 1);
        assert_eq!(store.list_timelapses(Some(""), 10, 1).unwrap().len(), 1);
        store.delete_timelapse(id).unwrap();
        assert!(store.get_timelapse(id).unwrap().is_none());
        cleanup(&path);
    }

    #[test]
    fn analysis_summaries_report_the_latest_state() {
        let (store, path) = store();
        let id = store.add_timelapse(&TimelapseRecord::default()).unwrap();
        assert_eq!(store.timelapse_analysis_summary(id).unwrap(), (0, String::new()));
        for (frame, state, at) in [(1, "printing", 10.0), (2, "failed", 20.0)] {
            store
                .add_timelapse_analysis_event(&TimelapseAnalysisEvent {
                    id: 0,
                    timelapse_id: id,
                    frame_number: frame,
                    state: state.into(),
                    confidence: 0.9,
                    description: "d".into(),
                    evidence_path: "/e.jpg".into(),
                    created_ts: at,
                })
                .unwrap();
        }
        assert_eq!(store.timelapse_analysis_summary(id).unwrap(), (2, "failed".to_string()));
        assert_eq!(store.timelapse_analysis_summaries().unwrap().len(), 1);
        assert_eq!(store.list_timelapse_analysis_events(id).unwrap()[0].state, "printing");
        assert_eq!(store.oldest_media_ts().unwrap(), None);
        cleanup(&path);
    }
}
