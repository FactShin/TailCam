"""Things the owner asked Jarvis to remember. One SQLite file on this computer."""

from __future__ import annotations

import re
import sqlite3
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path


def open_db(path: Path) -> sqlite3.Connection:
    # Create it private before SQLite writes anything into it.
    path.touch(mode=0o600, exist_ok=True)
    db = sqlite3.connect(path, check_same_thread=False)
    db.execute("PRAGMA journal_mode = WAL")
    db.execute("PRAGMA synchronous = NORMAL")
    return db


@dataclass(frozen=True)
class Note:
    id: int
    text: str
    saved: str


class Memory:
    def __init__(self, db: sqlite3.Connection) -> None:
        self._db = db
        db.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT, saved TEXT)")
        db.commit()

    def add(self, text: str) -> Note:
        saved = datetime.now().strftime("%Y-%m-%d %H:%M")
        cursor = self._db.execute("INSERT INTO notes (text, saved) VALUES (?, ?)", (text, saved))
        self._db.commit()
        return Note(int(cursor.lastrowid or 0), text, saved)

    def search(self, query: str, limit: int = 20) -> list[Note]:
        """Notes sharing a word with the query, best first. An empty query gives the newest."""
        notes = [Note(*row) for row in self._db.execute("SELECT id, text, saved FROM notes ORDER BY id DESC")]
        wanted = _words(query)
        if not wanted:
            return notes[:limit]
        scored = [(len(wanted & _words(note.text)), note) for note in notes]
        found = [pair for pair in scored if pair[0]]
        found.sort(key=lambda pair: pair[0], reverse=True)
        return [note for _, note in found][:limit]

    def delete(self, note_id: int) -> Note | None:
        row = self._db.execute("SELECT id, text, saved FROM notes WHERE id = ?", (note_id,)).fetchone()
        if row is None:
            return None
        self._db.execute("DELETE FROM notes WHERE id = ?", (note_id,))
        self._db.commit()
        return Note(*row)


def _words(text: str) -> set[str]:
    # Four letters, no plural: "keys" finds "key", "parking" finds "parked".
    return {word[:4].rstrip("s") for word in set(re.findall(r"\w+", text.lower())) - _SMALL}


_SMALL = set("a an the i my me is are was were where what when did do does to of in on at it that this".split())
