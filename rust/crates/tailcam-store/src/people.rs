//! The people this node can recognise, and the faces it has seen.
//!
//! New in 2.0; a 1.x process opening the database never looks at these
//! tables. A face is a signature (128 numbers) and a small upright picture
//! of it, kept in the row so that forgetting a person is one statement and
//! nothing is left on disk. A face belongs to a person once someone has said
//! whose it is; until then it waits, and is dropped after a while.

use rusqlite::{params, OptionalExtension, Row};

use crate::{Result, Store};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS people (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    created_ts REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS faces (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    person_id INTEGER,
    signature BLOB NOT NULL,
    picture BLOB NOT NULL,
    event_id INTEGER,
    camera_id TEXT NOT NULL DEFAULT '',
    score REAL NOT NULL DEFAULT 0,
    source TEXT NOT NULL DEFAULT '',
    created_ts REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_faces_person ON faces (person_id);
";

#[derive(Debug, Clone, PartialEq)]
pub struct PersonRecord {
    pub id: i64,
    pub name: String,
    pub created_ts: f64,
    /// How many faces are enrolled for this person.
    pub faces: i64,
    /// When a face of theirs was last added.
    pub last_face_ts: Option<f64>,
}

/// A face without its picture and signature, for listing.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceRecord {
    pub id: i64,
    pub person_id: Option<i64>,
    pub event_id: Option<i64>,
    pub camera_id: String,
    pub score: f64,
    /// `event` (seen by a camera) or `upload` (a photo someone added).
    pub source: String,
    pub created_ts: f64,
}

/// A face to keep.
#[derive(Debug, Clone, Default)]
pub struct NewFace<'a> {
    pub person_id: Option<i64>,
    pub signature: &'a [u8],
    pub picture: &'a [u8],
    pub event_id: Option<i64>,
    pub camera_id: &'a str,
    pub score: f64,
    pub source: &'a str,
}

fn person(row: &Row<'_>) -> rusqlite::Result<PersonRecord> {
    Ok(PersonRecord {
        id: row.get("id")?,
        name: row.get("name")?,
        created_ts: row.get("created_ts")?,
        faces: row.get("faces")?,
        last_face_ts: row.get("last_face_ts")?,
    })
}

fn face(row: &Row<'_>) -> rusqlite::Result<FaceRecord> {
    Ok(FaceRecord {
        id: row.get("id")?,
        person_id: row.get("person_id")?,
        event_id: row.get("event_id")?,
        camera_id: row.get("camera_id")?,
        score: row.get("score")?,
        source: row.get("source")?,
        created_ts: row.get("created_ts")?,
    })
}

const PEOPLE: &str = "
SELECT p.id, p.name, p.created_ts,
       (SELECT COUNT(*) FROM faces f WHERE f.person_id = p.id) AS faces,
       (SELECT MAX(f.created_ts) FROM faces f WHERE f.person_id = p.id) AS last_face_ts
FROM people p";

const FACE_COLUMNS: &str = "id, person_id, event_id, camera_id, score, source, created_ts";

impl Store {
    pub fn add_person(&self, name: &str) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO people (name, created_ts) VALUES (?1, ?2)",
            params![name, crate::now()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_person(&self, person_id: i64) -> Result<Option<PersonRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row(&format!("{PEOPLE} WHERE p.id=?1"), [person_id], person)
            .optional()?)
    }

    /// Everyone enrolled, by name.
    pub fn list_people(&self) -> Result<Vec<PersonRecord>> {
        let conn = self.conn.lock();
        let mut statement =
            conn.prepare(&format!("{PEOPLE} ORDER BY p.name COLLATE NOCASE, p.id"))?;
        let rows = statement.query_map([], person)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// False if there is no such person.
    pub fn rename_person(&self, person_id: i64, name: &str) -> Result<bool> {
        let changed = self
            .conn
            .lock()
            .execute("UPDATE people SET name=?1 WHERE id=?2", params![name, person_id])?;
        Ok(changed > 0)
    }

    /// Forget a person: the row and every face of theirs, signatures and
    /// pictures included. False if there is no such person.
    pub fn delete_person(&self, person_id: i64) -> Result<bool> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM faces WHERE person_id=?1", [person_id])?;
        let removed = tx.execute("DELETE FROM people WHERE id=?1", [person_id])?;
        tx.commit()?;
        Ok(removed > 0)
    }

    pub fn add_face(&self, new: &NewFace<'_>) -> Result<i64> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO faces
                 (person_id, signature, picture, event_id, camera_id, score, source, created_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                new.person_id,
                new.signature,
                new.picture,
                new.event_id,
                new.camera_id,
                new.score,
                new.source,
                crate::now(),
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn get_face(&self, face_id: i64) -> Result<Option<FaceRecord>> {
        Ok(self
            .conn
            .lock()
            .query_row(&format!("SELECT {FACE_COLUMNS} FROM faces WHERE id=?1"), [face_id], face)
            .optional()?)
    }

    /// A face's upright picture, a small JPEG.
    pub fn face_picture(&self, face_id: i64) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT picture FROM faces WHERE id=?1", [face_id], |row| row.get(0))
            .optional()?)
    }

    /// A face's signature, as stored.
    pub fn face_signature(&self, face_id: i64) -> Result<Option<Vec<u8>>> {
        Ok(self
            .conn
            .lock()
            .query_row("SELECT signature FROM faces WHERE id=?1", [face_id], |row| row.get(0))
            .optional()?)
    }

    /// Faces, newest first: one person's, or with `None` the ones nobody
    /// has named yet.
    pub fn list_faces(&self, person_id: Option<i64>, limit: i64) -> Result<Vec<FaceRecord>> {
        let conn = self.conn.lock();
        let (filter, value) = match person_id {
            Some(id) => ("person_id = ?1", id),
            // The parameter is unused here; binding it keeps one statement shape.
            None => ("person_id IS NULL AND ?1 = ?1", 0),
        };
        let mut statement = conn.prepare(&format!(
            "SELECT {FACE_COLUMNS} FROM faces WHERE {filter} ORDER BY created_ts DESC, id DESC \
             LIMIT ?2"
        ))?;
        let rows = statement.query_map(params![value, limit], face)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn count_unknown_faces(&self) -> Result<i64> {
        Ok(self.conn.lock().query_row(
            "SELECT COUNT(*) FROM faces WHERE person_id IS NULL",
            [],
            |row| row.get(0),
        )?)
    }

    /// Say whose a face is, or with `None` that it is nobody's again. False
    /// if there is no such face; the person is the caller's to check.
    pub fn assign_face(&self, face_id: i64, person_id: Option<i64>) -> Result<bool> {
        let changed = self
            .conn
            .lock()
            .execute("UPDATE faces SET person_id=?1 WHERE id=?2", params![person_id, face_id])?;
        Ok(changed > 0)
    }

    pub fn delete_face(&self, face_id: i64) -> Result<bool> {
        Ok(self.conn.lock().execute("DELETE FROM faces WHERE id=?1", [face_id])? > 0)
    }

    /// Every enrolled face: `(person id, name, signature)`. What a seen face
    /// is compared against.
    pub fn enrolled_signatures(&self) -> Result<Vec<(i64, String, Vec<u8>)>> {
        let conn = self.conn.lock();
        let mut statement = conn.prepare(
            "SELECT f.person_id, p.name, f.signature FROM faces f
             JOIN people p ON p.id = f.person_id ORDER BY f.id",
        )?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The signatures of faces nobody has named: `(face id, signature)`,
    /// newest first.
    pub fn unknown_signatures(&self, limit: i64) -> Result<Vec<(i64, Vec<u8>)>> {
        let conn = self.conn.lock();
        let mut statement = conn.prepare(
            "SELECT id, signature FROM faces WHERE person_id IS NULL
             ORDER BY created_ts DESC, id DESC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Drop faces nobody named that were seen before `before`. Returns how
    /// many.
    pub fn prune_unknown_faces(&self, before: f64) -> Result<usize> {
        Ok(self
            .conn
            .lock()
            .execute("DELETE FROM faces WHERE person_id IS NULL AND created_ts < ?1", [before])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let folder = std::env::temp_dir().join(format!(
            "tailcam-store-people-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&folder).unwrap();
        Store::open(folder.join("tailcam.db")).unwrap()
    }

    fn seen<'a>(person_id: Option<i64>, signature: &'a [u8], source: &'a str) -> NewFace<'a> {
        NewFace {
            person_id,
            signature,
            picture: b"jpeg",
            event_id: Some(3),
            camera_id: "cam",
            score: 0.9,
            source,
        }
    }

    #[test]
    fn people_are_enrolled_renamed_listed_and_forgotten_whole() {
        let store = store();
        let grace = store.add_person("grace").unwrap();
        let ada = store.add_person("Ada").unwrap();
        let first = store.add_face(&seen(Some(ada), b"sig-1", "upload")).unwrap();
        store.add_face(&seen(Some(ada), b"sig-2", "event")).unwrap();
        store.add_face(&seen(Some(grace), b"sig-3", "event")).unwrap();

        // By name, whatever the case; each with their count.
        let listed = store.list_people().unwrap();
        let summary: Vec<_> = listed.iter().map(|p| (p.name.as_str(), p.faces)).collect();
        assert_eq!(summary, [("Ada", 2), ("grace", 1)]);
        assert!(listed[0].last_face_ts.is_some());

        assert!(store.rename_person(grace, "Grace").unwrap());
        assert!(!store.rename_person(999, "Nobody").unwrap());
        assert_eq!(store.get_person(grace).unwrap().unwrap().name, "Grace");
        assert_eq!(store.get_person(999).unwrap(), None);

        let enrolled = store.enrolled_signatures().unwrap();
        assert_eq!(enrolled.len(), 3);
        assert_eq!(enrolled[0], (ada, "Ada".to_string(), b"sig-1".to_vec()));
        assert_eq!(store.face_picture(first).unwrap(), Some(b"jpeg".to_vec()));
        assert_eq!(store.face_signature(first).unwrap(), Some(b"sig-1".to_vec()));

        // Forgetting Ada takes her faces with her, and nobody else's.
        assert!(store.delete_person(ada).unwrap());
        assert!(!store.delete_person(ada).unwrap());
        assert_eq!(store.get_face(first).unwrap(), None);
        assert_eq!(store.face_picture(first).unwrap(), None);
        assert_eq!(store.enrolled_signatures().unwrap().len(), 1);
        assert_eq!(store.list_people().unwrap().len(), 1);
    }

    #[test]
    fn faces_wait_to_be_named_and_are_dropped_if_nobody_does() {
        let store = store();
        let ada = store.add_person("Ada").unwrap();
        let stranger = store.add_face(&seen(None, b"sig-a", "event")).unwrap();
        let other = store.add_face(&seen(None, b"sig-b", "event")).unwrap();
        assert_eq!(store.count_unknown_faces().unwrap(), 2);
        let waiting = store.list_faces(None, 10).unwrap();
        assert_eq!(waiting.len(), 2);
        assert_eq!(waiting[0].id, other, "newest first");
        assert_eq!((waiting[0].source.as_str(), waiting[0].event_id), ("event", Some(3)));
        assert_eq!(store.unknown_signatures(10).unwrap()[1], (stranger, b"sig-a".to_vec()));
        assert!(store.list_faces(Some(ada), 10).unwrap().is_empty());

        // Someone says who it is: it is enrolled from then on.
        assert!(store.assign_face(stranger, Some(ada)).unwrap());
        assert!(!store.assign_face(999, Some(ada)).unwrap());
        assert_eq!(store.count_unknown_faces().unwrap(), 1);
        assert_eq!(store.list_faces(Some(ada), 10).unwrap()[0].id, stranger);
        assert_eq!(store.get_face(stranger).unwrap().unwrap().person_id, Some(ada));
        // And can be taken back.
        assert!(store.assign_face(stranger, None).unwrap());
        assert_eq!(store.count_unknown_faces().unwrap(), 2);
        assert!(store.assign_face(stranger, Some(ada)).unwrap());

        // Old faces nobody named go; named ones stay however old.
        assert_eq!(store.prune_unknown_faces(crate::now() + 10.0).unwrap(), 1);
        assert_eq!(store.get_face(other).unwrap(), None);
        assert!(store.get_face(stranger).unwrap().is_some());
        assert!(store.delete_face(stranger).unwrap());
        assert!(!store.delete_face(stranger).unwrap());
    }
}
