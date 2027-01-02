"""What a session costs, estimated from the usage that OpenAI and Anthropic report.

Prices are public list prices in US dollars. When they change, change them here.
Web search calls have their own small fee, which is not counted.
"""

from __future__ import annotations

import sqlite3
import time
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from datetime import date
from typing import Any

PRICES_AS_OF = "2026-12-24"

# gpt-live-1.2, dollars per minute.
VOICE_ACTIVE = 0.07  # with video. Without it is 0.05, but only the phone knows, and a limit must not undercount.
VOICE_STANDBY = 0.02
VOICE_MIN_SECONDS = 15  # billed when the session is created


@dataclass(frozen=True)
class BrainPrice:
    """Dollars per million tokens."""

    input: float
    cached_input: float
    cache_write: float  # at the length of time you get without asking
    output: float


BRAIN: dict[str, BrainPrice] = {
    "gpt-6.3-astra": BrainPrice(input=8.0, cached_input=0.40, cache_write=10.0, output=40.0),
    "claude-opus-5-6": BrainPrice(input=4.0, cached_input=0.20, cache_write=5.0, output=20.0),
    # Not used by choice: Anthropic may hand a question that Opus 5.6 declines to one of these.
    "claude-opus-5-5": BrainPrice(input=4.0, cached_input=0.20, cache_write=5.0, output=20.0),
    "claude-opus-5": BrainPrice(input=5.0, cached_input=0.50, cache_write=6.25, output=25.0),
    "claude-opus-4-8": BrainPrice(input=5.0, cached_input=0.50, cache_write=6.25, output=25.0),
}


class Meter:
    """One session's running cost.

    OpenAI reports usage now and then. In between, the meter counts on from the
    last report by the clock, so limits work even if no report ever comes.
    """

    def __init__(self, brain_model: str, clock: Callable[[], float] = time.monotonic) -> None:
        self._price = BRAIN.get(brain_model)
        self._clock = clock
        self._active = 0.0
        self._standby = 0.0
        self._since = clock()
        self._mode = "active"
        self._brain: dict[str, float] = {}

    def set_mode(self, mode: str) -> None:
        """'active', 'standby' or 'stopped'."""
        self._roll()
        self._mode = mode

    def _roll(self) -> None:
        now = self._clock()
        if self._mode == "active":
            self._active += now - self._since
        elif self._mode == "standby":
            self._standby += now - self._since
        self._since = now

    def voice_report(self, seconds: float, active: float | None, standby: float | None) -> None:
        """Take OpenAI's running totals as the truth from here on."""
        self._since = self._clock()
        self._standby = standby or 0.0
        self._active = active if active is not None else max(0.0, seconds - self._standby)

    def brain_report(self, response_id: str, usage: Mapping[str, Any], model: str = "") -> None:
        """Token counts for one brain response. The same id twice counts once.
        'model' is for when another one answered than was asked."""
        price = BRAIN.get(model, self._price)
        if self._price is None or price is None:
            return
        tokens_in = int(usage.get("input_tokens") or 0)
        details = usage.get("input_tokens_details")
        details = details if isinstance(details, Mapping) else {}
        cached = int(details.get("cached_tokens") or 0)
        written = int(details.get("cache_write_tokens") or 0)
        tokens_out = int(usage.get("output_tokens") or 0)
        self._brain[response_id] = (
            (tokens_in - cached - written) * price.input
            + cached * price.cached_input
            + written * price.cache_write
            + tokens_out * price.output
        ) / 1_000_000

    @property
    def rate(self) -> float:
        """Dollars per second of voice while active."""
        return VOICE_ACTIVE / 60

    @property
    def brain_usd(self) -> float:
        return sum(self._brain.values())

    @property
    def usd(self) -> float:
        self._roll()
        active = max(self._active, VOICE_MIN_SECONDS)
        return active * self.rate + self._standby * VOICE_STANDBY / 60 + self.brain_usd


class Ledger:
    """Spend per day, kept in the hub's database. Days are the computer's own."""

    def __init__(self, db: sqlite3.Connection, today: Callable[[], date] = date.today) -> None:
        self._db = db
        self._today = today
        db.execute(
            "CREATE TABLE IF NOT EXISTS spend (day TEXT, session_id TEXT, usd REAL, PRIMARY KEY (day, session_id))"
        )
        # Sessions OpenAI has not confirmed closed. One left here was running when the hub was killed.
        db.execute("CREATE TABLE IF NOT EXISTS open_sessions (session_id TEXT PRIMARY KEY, brain_usd REAL)")
        db.commit()

    def opened(self, session_id: str, brain_usd: float) -> None:
        self._db.execute("INSERT OR REPLACE INTO open_sessions VALUES (?, ?)", (session_id, brain_usd))
        self._db.commit()

    def closed(self, session_id: str) -> None:
        self._db.execute("DELETE FROM open_sessions WHERE session_id = ?", (session_id,))
        self._db.commit()

    def left_open(self) -> dict[str, float]:
        """Session ids, each with what its brain responses had cost."""
        return dict(self._db.execute("SELECT session_id, brain_usd FROM open_sessions").fetchall())

    def record(self, session_id: str, usd: float) -> None:
        """Set a session's total so far. What it cost before midnight stays on yesterday."""
        day = self._today().isoformat()
        (before,) = self._db.execute(
            "SELECT COALESCE(SUM(usd), 0) FROM spend WHERE session_id = ? AND day < ?", (session_id, day)
        ).fetchone()
        self._db.execute(
            "INSERT INTO spend VALUES (?, ?, ?) ON CONFLICT (day, session_id) DO UPDATE SET usd = excluded.usd",
            (day, session_id, max(0.0, usd - before)),
        )
        self._db.commit()

    def today_usd(self) -> float:
        (total,) = self._db.execute(
            "SELECT COALESCE(SUM(usd), 0) FROM spend WHERE day = ?", (self._today().isoformat(),)
        ).fetchone()
        return float(total)
