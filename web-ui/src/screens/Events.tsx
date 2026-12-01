import { useEffect, useState } from "react";
import { useNavigate } from "react-router-dom";

import { eventThumbUrl } from "../api/client";
import { useCameras, useEvents } from "../api/hooks";
import { evidenceUrl, insightKey, useDescribeEvent, useEventInsights } from "../api/v2";
import { InsightChips } from "../components/EventInsight";
import { useToast } from "../components/toast";
import { Button } from "../components/ui";
import { IconBrain, IconMotion, IconPlay } from "../icons";
import { fmtDateTime, fmtDur } from "../lib/format";
import type { CameraInfo } from "../types";

const LABEL_ICON: Record<string, string> = {
  person: "🧍",
  animal: "🐾",
  vehicle: "🚗",
  package: "📦",
  plant: "🌿",
  nothing: "—",
};

// Filter value is "<host> <id>": camera ids repeat across nodes (/dev/video0 on
// every Pi), so a chip must identify the node too. Hostnames never contain
// spaces; the id (which may) is everything after the first one.
const camFilterKey = (c: { host: string; id: string }) => `${c.host} ${c.id}`;
const splitCamFilter = (v: string): { host: string; id: string } => {
  const i = v.indexOf(" ");
  return i < 0 ? { host: "", id: v } : { host: v.slice(0, i), id: v.slice(i + 1) };
};

function CamFilter({
  cameras,
  value,
  onChange,
}: {
  cameras: CameraInfo[];
  value: string;
  onChange: (v: string) => void;
}) {
  return (
    <div className="filter-scroll">
      <button className={`chip-filter ${!value ? "is-on" : ""}`} onClick={() => onChange("")}>All cameras</button>
      {cameras.map((c) => (
        <button key={`${c.host}/${c.id}`} className={`chip-filter ${value === camFilterKey(c) ? "is-on" : ""}`} onClick={() => onChange(camFilterKey(c))}>
          {c.name}
        </button>
      ))}
    </div>
  );
}

export function Events() {
  const navigate = useNavigate();
  const cameras = useCameras().data ?? [];
  // Camera ids repeat across nodes (/dev/video0 on every Pi): match host too.
  const camName = (row: { camera_id: string; host: string; source_host?: string }) =>
    cameras.find((c) => c.id === row.camera_id && c.host === (row.source_host || row.host))?.name
    ?? cameras.find((c) => c.id === row.camera_id)?.name
    ?? row.camera_id;
  const [cam, setCam] = useState("");
  // The API filters by camera id only; narrow to the chosen node client-side.
  const camSel = splitCamFilter(cam);
  const fetched = useEvents(camSel.id ? { camera_id: camSel.id, limit: 80 } : { limit: 80 }).data ?? [];
  const events = camSel.host
    ? fetched.filter((e) => ((e as { source_host?: string }).source_host || e.host) === camSel.host)
    : fetched;
  // What each node's local model made of its events. Nothing on 1.x nodes.
  const insights = useEventInsights(events).data;
  const describe = useDescribeEvent();
  const toast = useToast();
  const describeAgain = (proxyPrefix: string, eventId: number) =>
    describe.mutate({ proxyPrefix, eventId }, {
      onSuccess: (r) => toast.ok(r.activity),
      onError: (err) => toast.err(err instanceof Error ? err.message : "Could not describe the event"),
    });

  const [now, setNow] = useState(Date.now() / 1000);
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now() / 1000), 1000);
    return () => clearInterval(t);
  }, []);

  return (
    <div className="screen">
      <div className="screen-head">
        <div>
          <div className="kicker"><span className="kicker-rule" /><span className="microlabel lit">Motion Log</span></div>
          <h1 className="screen-title">Events</h1>
          <p className="screen-sub">{events.length} event{events.length !== 1 ? "s" : ""} · newest first · all devices</p>
        </div>
      </div>
      <CamFilter cameras={cameras} value={cam} onChange={setCam} />

      {events.length === 0 ? (
        <div className="empty">
          <div className="empty-ic"><IconMotion size={36} /></div>
          <div className="empty-title">No motion events</div>
          <div className="empty-sub">Events appear when motion-enabled cameras detect movement.</div>
        </div>
      ) : (
        <div className="event-list">
          {events.map((e) => {
            const ongoing = e.end_ts == null;
            const dur = ongoing ? now - e.start_ts : e.end_ts! - e.start_ts;
            const pct = Math.round(e.peak_score * 100);
            const sev = pct >= 75 ? "high" : pct >= 50 ? "mid" : "low";
            const icon = LABEL_ICON[e.label ?? ""] ?? "•";
            const insight = insights?.get(insightKey(e.proxy_prefix, e.id));
            const sure = e.confidence != null ? ` ${Math.round(e.confidence * 100)}%` : "";
            const asking = describe.isPending && describe.variables?.eventId === e.id
              && describe.variables.proxyPrefix === e.proxy_prefix;
            return (
              <div key={`${e.host}/${e.id}`} className={`event-row ${ongoing ? "is-live" : ""}`}>
                {e.has_thumb && insight?.has_evidence ? (
                  <a className="event-evidence" href={evidenceUrl(e.proxy_prefix, e.id)} target="_blank" rel="noreferrer" title="Open the full picture">
                    <img className="event-thumb" src={eventThumbUrl(e.proxy_prefix, e.id)} alt="The frame that confirmed this event" loading="lazy" />
                  </a>
                ) : e.has_thumb ? (
                  <img className="event-thumb" src={eventThumbUrl(e.proxy_prefix, e.id)} alt="" loading="lazy" />
                ) : (
                  <div className="event-score">
                    <div className={`score-ring score-${sev}`} style={{ ["--p" as string]: pct }}>
                      <span className="mono">{pct}%</span>
                    </div>
                  </div>
                )}
                <div className="event-body">
                  <div className="event-l1">
                    <span className="event-cam">{camName(e)}</span>
                    {e.label && <span className={`event-label label-${e.label}`}>{icon} {e.label}{sure}</span>}
                    <InsightChips insight={insight} />
                    {ongoing && <span className="event-ongoing"><span className="rec-dot" /> ongoing</span>}
                  </div>
                  <div className="event-l2 mono">
                    {e.host} · {fmtDateTime(e.start_ts)} · {fmtDur(dur)} · peak {pct}%
                  </div>
                  {insight?.activity
                    ? <div className="event-desc event-activity">{insight.activity}</div>
                    : e.description && <div className="event-desc">{e.description}</div>}
                </div>
                <div className="event-actions">
                  {insight?.has_evidence && (
                    <Button variant="ghost" size="sm" icon={<IconBrain size={14} />} disabled={asking}
                      title="Ask the vision model again what is happening in this event"
                      onClick={() => describeAgain(e.proxy_prefix, e.id)}>
                      {asking ? "Asking…" : "Describe"}
                    </Button>
                  )}
                  {e.recording_id != null && e.recording_host && e.recording_proxy_prefix == null ? (
                    <span className="event-noclip mono" title={`Recording is on ${e.recording_host}, which is not currently available`}>storage unavailable</span>
                  ) : e.recording_id != null ? (
                    <Button variant="outline" size="sm" icon={<IconPlay size={14} />} onClick={() => navigate(`/gallery?${new URLSearchParams({
                      media: String(e.recording_id),
                      owner: e.recording_proxy_prefix ?? e.proxy_prefix,
                    })}`)}>View clip</Button>
                  ) : (
                    <span className="event-noclip mono" title="Clips save automatically when “Save a clip for motion events” is on (Settings → Recording & storage)">no clip</span>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
