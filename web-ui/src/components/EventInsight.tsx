import { Link } from "react-router-dom";

import type { EventInsight } from "../api/v2";

/** The people an event's insight names, and whether anyone in it is a stranger. */
export function peopleOf(insight: EventInsight | undefined): { names: string[]; stranger: boolean } {
  const people = insight?.people ?? [];
  return {
    names: people.filter((p) => p.person_id != null && p.name).map((p) => p.name),
    stranger: people.some((p) => p.person_id == null),
  };
}

/** What an event's insight adds to its row: confirmed or not, and who was there. */
export function InsightChips({ insight, compact }: { insight: EventInsight | undefined; compact?: boolean }) {
  if (!insight) return null;
  const { names, stranger } = peopleOf(insight);
  const judged = insight.frames_seen > 0
    ? `${insight.frames_with} of ${insight.frames_seen} frames · ${insight.confirm_ms} ms`
    : "";
  return (
    <>
      {names.map((name) => (
        <span key={name} className="event-person" title="Recognised from an enrolled face">{name}</span>
      ))}
      {stranger && (
        compact
          ? <span className="event-person is-unknown">Unknown person</span>
          : <Link to="/people" className="event-person is-unknown" title="Say who this is">Unknown person</Link>
      )}
      {!compact && insight.state === "confirmed" && (
        <span className="event-state is-confirmed" title={`Confirmed by the local model${judged ? ` · ${judged}` : ""}`}>confirmed</span>
      )}
      {!compact && insight.state === "unconfirmed" && (
        <span className="event-state" title={`The local model did not see what you watch for${judged ? ` · ${judged}` : ""}. No alert was sent.`}>unconfirmed</span>
      )}
    </>
  );
}
