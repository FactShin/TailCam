// "What is looking at my cameras?" in one view (GET /api/v2/ai).
//
// Four things can analyze a frame. Each gets a card with its state and, when
// it is not working, the next step in plain words. Below that: which cameras
// actually get boxes and labels, and a live check on a camera of your choice.

import { useState } from "react";
import { Link } from "react-router-dom";

import { useAiCheck, useAiSetup, usePeople, useWatch, type AiCheck, type AiSetup as Setup, type AiSourceName } from "../api/v2";
import { IconBrain, IconCheck, IconChip, IconServer, IconSparkle } from "../icons";
import { Button, Spinner } from "./ui";

const SOURCE_TITLE: Record<AiSourceName, string> = {
  builtin: "Built-in detector",
  node: "Detection node",
  ollama: "Vision model (Ollama)",
  model: "Your own model",
  none: "Nothing",
};

/** How a source's state reads, and how loudly. */
const STATE: Record<string, { label: string; tone: "ok" | "warn" | "err" | "off" }> = {
  ready: { label: "Ready", tone: "ok" },
  loaded: { label: "Loaded", tone: "ok" },
  reachable: { label: "Connected", tone: "ok" },
  downloading: { label: "Downloading", tone: "warn" },
  idle: { label: "Standing by", tone: "ok" },
  routed: { label: "Sent to a node", tone: "off" },
  model_missing: { label: "Model missing", tone: "warn" },
  unreachable: { label: "Not answering", tone: "err" },
  error: { label: "Problem", tone: "err" },
  unavailable: { label: "Not on this node", tone: "off" },
  off: { label: "Off", tone: "off" },
  none: { label: "None", tone: "off" },
};

function SourceCard({
  name,
  icon,
  state,
  used,
  facts,
  progress,
  nextStep,
  blurb,
  title,
}: {
  title?: string;
  name: AiSourceName;
  icon: React.ReactNode;
  state: string;
  used: string[];
  facts: (string | false | null | undefined)[];
  progress?: number;
  nextStep: string | null;
  blurb: string;
}) {
  const look = STATE[state] ?? { label: state, tone: "off" as const };
  return (
    <div className={`aiset-card tone-${look.tone} ${used.length ? "is-used" : ""}`}>
      <div className="aiset-card-head">
        <span className="aiset-card-ic">{icon}</span>
        <b>{title ?? SOURCE_TITLE[name]}</b>
        <span className={`aiset-state tone-${look.tone}`}><span className="dot" />{look.label}</span>
      </div>
      <p className="aiset-blurb">{blurb}</p>
      {facts.filter(Boolean).length > 0 && (
        <div className="aiset-facts mono">{facts.filter(Boolean).join(" · ")}</div>
      )}
      {progress !== undefined && (
        <div className="aiset-bar"><span style={{ width: `${Math.max(2, Math.min(100, progress))}%` }} /></div>
      )}
      {used.length > 0 && (
        <div className="aiset-used"><IconCheck size={12} /> In use for {used.join(" and ")}</div>
      )}
      {nextStep && <div className="aiset-next"><span>Next</span>{nextStep}</div>}
    </div>
  );
}

function CheckResult({ result }: { result: AiCheck }) {
  if (!result.ok) return <div className="aiset-check-out is-err">{result.error}</div>;
  const { boxes, label, frame } = result;
  return (
    <div className="aiset-check-out">
      <div className="aiset-check-col">
        <span className="microlabel">Boxes</span>
        {boxes?.ran ? (
          <>
            <b>{boxes.found.length ? `${boxes.found.length} found` : "Nothing in view"}</b>
            <div className="aiset-found">
              {boxes.found.map((box, i) => (
                <span key={i} className="ais-label-chip">{box.label} {Math.round(box.confidence * 100)}%</span>
              ))}
            </div>
            <span className="aiset-facts mono">
              {SOURCE_TITLE[boxes.source]} · {boxes.took_ms} ms · at least {Math.round(boxes.confidence * 100)}% sure
            </span>
            {boxes.note && <span className="aiset-note">{boxes.note}</span>}
          </>
        ) : (
          <span className="aiset-note">{boxes?.note}</span>
        )}
      </div>
      <div className="aiset-check-col">
        <span className="microlabel">Label</span>
        {label?.ran ? (
          <>
            <b>{label.label ?? "No answer"}</b>
            {label.description && <span className="aiset-note">{label.description}</span>}
            <span className="aiset-facts mono">{SOURCE_TITLE[label.source]} · {label.took_ms} ms</span>
            {label.note && <span className="aiset-note">{label.note}</span>}
          </>
        ) : (
          <span className="aiset-note">{label?.note}</span>
        )}
      </div>
      {frame && <span className="aiset-frame mono">frame analysed at {frame.width}×{frame.height}</span>}
    </div>
  );
}

/** One line of the smart-alerts chain: working or not, and what to do next. */
function Stage({ title, ok, note, next }: { title: string; ok: boolean; note: string; next?: React.ReactNode }) {
  return (
    <div className={`aiset-stage ${ok ? "is-ok" : ""}`}>
      <span className={`ais-pipe-dot ${ok ? "ok" : ""}`} />
      <div>
        <b>{title}</b>
        <span className="aiset-note">{note}</span>
        {next && <span className="aiset-next">{next}</span>}
      </div>
    </div>
  );
}

/**
 * Smart alerts, step by step: is motion confirmed, are people recognised,
 * is what they are doing described. Each says what it needs when it is not
 * working. Nothing on a node without the 2.0 API.
 */
function SmartAlertStages({ setup }: { setup: Setup }) {
  const watch = useWatch().data;
  const people = usePeople().data;
  if (!watch) return null;
  const settings = <Link to="/settings">Settings → Smart alerts</Link>;
  const vision = setup.sources.ollama;
  const visionReady = ["ready", "loaded", "reachable", "idle"].includes(vision.state);
  const small = /moondream/i.test(vision.model ?? "");
  return (
    <>
      <div className="aiset-sub microlabel lit">Smart alerts · confirm, who, what</div>
      <div className="aiset-stages">
        <Stage
          title="1 · Confirm the motion"
          ok={watch.status.ready}
          note={watch.status.note}
          next={watch.enabled ? watch.status.next_step : <>Switch it on in {settings}.</>}
        />
        <Stage
          title="2 · Say who it is"
          ok={watch.enabled && people?.status.state === "ready" && people.people.length > 0}
          note={people?.status.note ?? "Recognising people is off."}
          next={!watch.recognize
            ? <>Switch on “Say who it is” in {settings}, then enrol people on <Link to="/people">People</Link>.</>
            : !watch.enabled
              ? <>Recognition is on, but smart alerts are off, so events are not checked for faces. {settings}.</>
              : people?.status.next_step
                ? <>{people.status.next_step} <Link to="/people">Open People</Link>.</>
                : undefined}
        />
        <Stage
          title="3 · Say what they are doing"
          ok={watch.enabled && watch.describe && visionReady}
          note={!watch.describe
            ? "Describing what is happening is off."
            : visionReady
              ? `Four frames of each confirmed event go to ${vision.model || "your vision model"}, which answers with one sentence. It is told not to say who anyone is.`
              : "It is switched on, but the vision model is not answering."}
          next={!watch.describe
            ? <>Switch on “Say what they are doing” in {settings}. It needs the vision model above.</>
            : !visionReady
              ? vision.next_step ?? "Set up the vision model above."
              : small
                ? "moondream is a small model: expect short, general sentences. A larger vision model says more. Use Describe on an event to compare."
                : undefined}
        />
      </div>
    </>
  );
}

function usedFor(setup: Setup, name: AiSourceName): string[] {
  const used: string[] = [];
  if (setup.boxes.source === name) used.push("boxes");
  if (setup.labels.source === name) used.push("event labels");
  return used;
}

/** Renders nothing on a node without the 2.0 API. */
export function AiSetup() {
  const setup = useAiSetup().data;
  const check = useAiCheck();
  const [camera, setCamera] = useState("");
  if (!setup) return null;

  const { builtin, node, ollama, model } = setup.sources;
  const working = setup.boxes.source !== "none" || setup.labels.source !== "none";
  const chosen = camera || setup.cameras[0]?.id || "";

  return (
    <div className="panel aiset">
      <div className="aiset-top">
        <span className={`ais-pipe-dot ${working ? "ok" : ""}`} />
        <div className="ais-pipe-text">
          <b>{setup.summary}</b>
          <span>
            {setup.analysis_role
              ? "Everything below runs on hardware you control."
              : "This node does not analyze frames itself; it can send them to a node that does."}
            {setup.boxes.note && ` ${setup.boxes.note}`}
          </span>
        </div>
      </div>

      <div className="aiset-grid">
        <SourceCard
          name="builtin"
          icon={<IconBrain size={16} />}
          state={builtin.state}
          used={usedFor(setup, "builtin")}
          blurb="Boxes and labels for 80 everyday things — people, pets, vehicles, parcels. No setup; it fetches its model once."
          facts={[
            builtin.model && `${builtin.model}`,
            builtin.engine && `engine ${builtin.engine}`,
            builtin.state === "ready" && `≥ ${Math.round(builtin.confidence * 100)}% sure`,
            builtin.detail,
          ]}
          progress={builtin.state === "downloading" ? builtin.progress : undefined}
          nextStep={builtin.next_step}
        />
        <SourceCard
          name="ollama"
          icon={<IconSparkle size={16} />}
          state={ollama.state}
          used={usedFor(setup, "ollama")}
          title={
            ollama.provider === "openai"
              ? "Vision model (OpenAI-compatible)"
              : ollama.provider && ollama.provider !== "ollama"
                ? `Vision model (${ollama.provider} plugin)`
                : undefined
          }
          blurb={
            ollama.provider === "openai"
              ? "Describes each event in plain words using the OpenAI-compatible endpoint you set up. Frames leave this node only for that endpoint."
              : ollama.provider && ollama.provider !== "ollama"
                ? "Describes each event using an analyzer from a plugin you installed. Where frames go is up to that plugin."
                : "Describes each event in plain words using a vision model running in Ollama. Optional."
          }
          facts={[ollama.model, ollama.base_url, ollama.installed.length > 0 && `${ollama.installed.length} installed`]}
          nextStep={ollama.next_step}
        />
        <SourceCard
          name="node"
          icon={<IconServer size={16} />}
          state={node.state}
          used={usedFor(setup, "node")}
          blurb="Lets a small device stream while a bigger TailCam node on your tailnet does the detecting."
          facts={[node.configured, node.error]}
          nextStep={node.next_step}
        />
        <SourceCard
          name="model"
          icon={<IconChip size={16} />}
          state={model.state}
          used={usedFor(setup, "model")}
          blurb="A model you trained on your own footage, or imported. When one is active it answers first."
          facts={[model.name, model.task]}
          nextStep={model.next_step}
        />
      </div>

      <SmartAlertStages setup={setup} />

      {setup.cameras.length > 0 && (
        <>
          <div className="aiset-sub microlabel lit">Camera by camera</div>
          <div className="aiset-cams">
            {setup.cameras.map((cam) => (
              <div key={cam.id} className="aiset-cam">
                <b>{cam.name}</b>
                <span className={`aiset-flag ${cam.boxes ? "on" : ""}`}>boxes</span>
                <span className={`aiset-flag ${cam.labels ? "on" : ""}`}>labels</span>
                <span className={`aiset-flag ${cam.motion ? "on" : ""}`}>motion</span>
                {cam.note && <span className="aiset-note">{cam.note}</span>}
              </div>
            ))}
          </div>

          <div className="aiset-sub microlabel lit">Try it on a live frame</div>
          <div className="ais-test-row">
            <select className="tl-select" value={chosen} onChange={(e) => setCamera(e.target.value)} aria-label="Camera to check">
              {setup.cameras.map((cam) => <option key={cam.id} value={cam.id}>{cam.name}</option>)}
            </select>
            <Button variant="primary" disabled={!chosen || check.isPending} onClick={() => check.mutate(chosen)}>
              {check.isPending ? <Spinner size={14} /> : "Run check"}
            </Button>
          </div>
          {check.data && <CheckResult result={check.data} />}
          {check.error && <div className="aiset-check-out is-err">{check.error.message}</div>}
        </>
      )}
    </div>
  );
}
