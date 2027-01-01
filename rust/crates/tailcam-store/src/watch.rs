//! What 2.0 learns about a motion event beyond 1.x's one label: whether the
//! local model confirmed it, what it saw, who was there and what they were
//! doing.
//!
//! These tables are new in 2.0. Nothing 1.x reads is changed: a 1.x process
//! that opens the database never looks at them, and the event's own row
//! still carries the label, description and confidence it knows.

use std::collections::HashMap;

use rusqlite::{params, OptionalExtension, Row};

use crate::{Result, Store};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS event_insights (
    event_id INTEGER PRIMARY KEY,
    state TEXT NOT NULL,
    source TEXT NOT NULL DEFAULT '',
    objects TEXT NOT NULL DEFAULT '[]',
    frames_seen INTEGER NOT NULL DEFAULT 0,
    frames_with INTEGER NOT NULL DEFAULT 0,
    confirm_ms INTEGER NOT NULL DEFAULT 0,
    people TEXT NOT NULL DEFAULT '[]',
    activity TEXT NOT NULL DEFAULT '',
    evidence_path TEXT NOT NULL DEFAULT '',
    has_evidence INTEGER NOT NULL DEFAULT 0,
    notified_ts REAL,
    updated_ts REAL NOT NULL
);
";

/// One event's insight. `objects` and `people` are JSON lists, kept as text:
/// the store does not interpret them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EventInsight {
    pub event_id: i64,
    /// `confirmed` or `unconfirmed`.
    pub state: String,
    /// What looked at the frames: `builtin`, `model`, `node`, `ollama`, ...
    pub source: String,
    pub objects: String,
    pub frames_seen: i64,
    pub frames_with: i64,
    pub confirm_ms: i64,
    pub people: String,
    pub activity: String,
    /// The best frame as a plain file of this node's, when it is one.
    /// Empty when unified storage holds it, here or on another node.
    pub evidence_path: String,
    /// Whether the best frame was kept at all.
    pub has_evidence: bool,
    pub notified_ts: Option<f64>,
    pub updated_ts: f64,
}

fn insight(row: &Row<'_>) -> rusqlite::Result<EventInsight> {
    Ok(EventInsight {
        event_id: row.get("event_id")?,
        state: row.get("state")?,
        source: row.get("source")?,
        objects: row.get("objects")?,
        frames_seen: row.get("frames_seen")?,
        frames_with: row.get("frames_with")?,
        confirm_ms: row.get("confirm_ms")?,
        people: row.get("people")?,
        activity: row.get("activity")?,
        evidence_path: row.get("evidence_path")?,
        has_evidence: row.get("has_evidence")?,
        notified_ts: row.get("notified_ts")?,
        updated_ts: row.get("updated_ts")?,
    })
}

impl Store {
    /// Record what was concluded about an event, replacing any earlier
    /// conclusion. Who and what are filled in later, by their own calls.
    pub fn save_event_insight(&self, insight: &EventInsight) -> Result<()> {
        self.conn.lock().execute(
            "INSERT INTO event_insights
                 (event_id, state, source, objects, frames_seen, frames_with, confirm_ms,
                  people, activity, evidence_path, has_evidence, notified_ts, updated_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(event_id) DO UPDATE SET
                 state=excluded.state, source=excluded.source, objects=excluded.objects,
                 frames_seen=excluded.frames_seen, frames_with=excluded.frames_with,
                 confirm_ms=excluded.confirm_ms, people=excluded.people,
                 activity=excluded.activity, evidence_path=excluded.evidence_path,
                 has_evidence=excluded.has_evidence,
                 notified_ts=excluded.notified_ts, updated_ts=excluded.updated_ts",
            params![
                insight.event_id,
                insight.state,
                insight.source,
                insight.objects,
                insight.frames_seen,
                insight.frames_with,
                insight.confirm_ms,
                insight.people,
                insight.activity,
                insight.evidence_path,
                insight.has_evidence,
                insight.notified_ts,
                insight.updated_ts,
            ],
        )?;
        Ok(())
    }

    pub fn get_event_insight(&self, event_id: i64) -> Result<Option<EventInsight>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT * FROM event_insights WHERE event_id=?1", [event_id], insight)
            .optional()?)
    }

    /// The insights of these events, by event id. Events without one are
    /// simply absent.
    pub fn event_insights(&self, event_ids: &[i64]) -> Result<HashMap<i64, EventInsight>> {
        let mut found = HashMap::new();
        if event_ids.is_empty() {
            return Ok(found);
        }
        let conn = self.conn.lock();
        // Ids are numbers from our own rows, so they are written in directly;
        // a long list would outrun the limit on bound parameters.
        let list = event_ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let mut statement =
            conn.prepare(&format!("SELECT * FROM event_insights WHERE event_id IN ({list})"))?;
        for row in statement.query_map([], insight)? {
            let row = row?;
            found.insert(row.event_id, row);
        }
        Ok(found)
    }

    /// Change one text column of an event's insight. False if there is none.
    fn set_insight_text(&self, event_id: i64, column: &str, value: &str) -> Result<bool> {
        let changed = self.conn.lock().execute(
            &format!("UPDATE event_insights SET {column}=?1, updated_ts=?2 WHERE event_id=?3"),
            params![value, crate::now(), event_id],
        )?;
        Ok(changed > 0)
    }

    /// Who was seen: a JSON list.
    pub fn set_event_people(&self, event_id: i64, people: &str) -> Result<bool> {
        self.set_insight_text(event_id, "people", people)
    }

    /// What they were doing: one sentence.
    pub fn set_event_activity(&self, event_id: i64, activity: &str) -> Result<bool> {
        self.set_insight_text(event_id, "activity", activity)
    }

    /// Note whether the event's best frame is kept, and where when it is a
    /// plain file of this node's.
    pub fn set_event_evidence(&self, event_id: i64, kept: bool, path: &str) -> Result<bool> {
        let changed = self.conn.lock().execute(
            "UPDATE event_insights SET has_evidence=?1, evidence_path=?2, updated_ts=?3
             WHERE event_id=?4",
            params![kept, path, crate::now(), event_id],
        )?;
        Ok(changed > 0)
    }

    /// Evidence kept as plain files for events that began before `before`:
    /// `(event id, path)`. Retention removes these with the media of
    /// their age; evidence unified storage holds has its own retention.
    pub fn evidence_files_before(&self, before: f64) -> Result<Vec<(i64, String)>> {
        let conn = self.conn.lock();
        let mut statement = conn.prepare(
            "SELECT i.event_id, i.evidence_path FROM event_insights i
             JOIN motion_events e ON e.id = i.event_id
             WHERE i.evidence_path != '' AND e.start_ts < ?1",
        )?;
        let rows = statement.query_map([before], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Note that an alert went out for the event.
    pub fn set_event_notified(&self, event_id: i64, when: f64) -> Result<bool> {
        let changed = self.conn.lock().execute(
            "UPDATE event_insights SET notified_ts=?1 WHERE event_id=?2",
            params![when, event_id],
        )?;
        Ok(changed > 0)
    }

    /// Drop insights whose event is gone (deleted, pruned by retention, or
    /// removed by a 1.x process that never knew this table). Returns how many.
    pub fn prune_event_insights(&self) -> Result<usize> {
        Ok(self.conn.lock().execute(
            "DELETE FROM event_insights WHERE event_id NOT IN (SELECT id FROM motion_events)",
            [],
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let folder = std::env::temp_dir().join(format!(
            "tailcam-store-watch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&folder).unwrap();
        Store::open(folder.join("tailcam.db")).unwrap()
    }

    #[test]
    fn an_insight_is_saved_filled_in_and_replaced() {
        let store = store();
        let event = store.add_motion_event("cam", 10.0, 0.5).unwrap();
        assert_eq!(store.get_event_insight(event).unwrap(), None);
        // Nothing to fill in yet.
        assert!(!store.set_event_activity(event, "walking").unwrap());

        let first = EventInsight {
            event_id: event,
            state: "confirmed".to_string(),
            source: "builtin".to_string(),
            objects: r#"[{"label":"person"}]"#.to_string(),
            frames_seen: 3,
            frames_with: 2,
            confirm_ms: 412,
            people: "[]".to_string(),
            updated_ts: 11.0,
            ..EventInsight::default()
        };
        store.save_event_insight(&first).unwrap();
        assert_eq!(store.get_event_insight(event).unwrap(), Some(first.clone()));

        assert!(store.set_event_people(event, r#"[{"name":"Ada"}]"#).unwrap());
        assert!(store.set_event_activity(event, "walking down the hallway").unwrap());
        assert!(store.set_event_evidence(event, true, "/data/e.jpg").unwrap());
        assert_eq!(
            store.evidence_files_before(10.5).unwrap(),
            [(event, "/data/e.jpg".to_string())]
        );
        assert!(store.evidence_files_before(10.0).unwrap().is_empty());
        assert!(store.set_event_notified(event, 12.5).unwrap());
        let filled = store.get_event_insight(event).unwrap().unwrap();
        assert_eq!(filled.people, r#"[{"name":"Ada"}]"#);
        assert_eq!(filled.activity, "walking down the hallway");
        assert_eq!(filled.evidence_path, "/data/e.jpg");
        assert!(filled.has_evidence);
        assert_eq!(filled.notified_ts, Some(12.5));
        assert!(filled.updated_ts >= 11.0);
        assert_eq!(filled.state, "confirmed");

        // A new conclusion replaces the old one whole.
        let second = EventInsight { state: "unconfirmed".to_string(), ..first };
        store.save_event_insight(&second).unwrap();
        assert_eq!(store.get_event_insight(event).unwrap(), Some(second));
    }

    #[test]
    fn insights_are_listed_by_event_and_pruned_with_their_events() {
        let store = store();
        let kept = store.add_motion_event("cam", 1.0, 0.1).unwrap();
        let plain = store.add_motion_event("cam", 2.0, 0.1).unwrap();
        for event_id in [kept, 9_999] {
            store
                .save_event_insight(&EventInsight {
                    event_id,
                    state: "confirmed".to_string(),
                    objects: "[]".to_string(),
                    people: "[]".to_string(),
                    ..EventInsight::default()
                })
                .unwrap();
        }
        let found = store.event_insights(&[kept, plain, 9_999]).unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.contains_key(&kept) && !found.contains_key(&plain));
        assert!(store.event_insights(&[]).unwrap().is_empty());

        // The insight of an event that no longer exists goes.
        assert_eq!(store.prune_event_insights().unwrap(), 1);
        assert_eq!(store.event_insights(&[kept, 9_999]).unwrap().len(), 1);
    }
}
