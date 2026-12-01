// Everything one camera does, edited in one place (the 2.0 settings document).
//
// The sections are generated from what the camera's node reports: the sizes
// and frame rates the device offers, and every control its driver exposes
// with its real range. A value nobody has set for this camera is marked as
// following the default; a value that was set has a reset beside it.

import { useEffect, useState, type ReactNode } from "react";
import { Link } from "react-router-dom";

import {
  useCameraCapabilities,
  usePatchCameraDocument,
  type V2Camera,
  type V2Capabilities,
  type V2Control,
  type V2Patch,
} from "../api/v2";
import { IconBrain, IconFps, IconMotion, IconRecord, IconRefresh, IconResolution, IconSliders } from "../icons";
import { useToast } from "./toast";
import { ScopeBadge, Segmented, Spinner, Toggle } from "./ui";

const FALLBACK_SIZES = [
  { width: 1920, height: 1080, fps: [30, 15] },
  { width: 1280, height: 720, fps: [30, 15] },
  { width: 640, height: 480, fps: [30, 15] },
];

/** Whether this camera follows its node's default for a value. */
const follows = (doc: V2Camera, path: string) => doc.following_defaults.includes(path);

function DefaultMark({ doc, path, onReset }: { doc: V2Camera; path: string; onReset: () => void }) {
  if (follows(doc, path)) return <span className="v2-default" title="Follows this node's default">default</span>;
  return (
    <button className="v2-reset" onClick={onReset} title="Back to the default" aria-label="Back to the default">
      <IconRefresh size={11} /> reset
    </button>
  );
}

function Row({ label, icon, mark, children }: { label: string; icon?: ReactNode; mark?: ReactNode; children: ReactNode }) {
  return (
    <div className="ctl-row">
      <span className="ctl-row-label">{icon}{label}{mark}</span>
      {children}
    </div>
  );
}

/** A slider that edits locally and saves when released. Its header has
 * room for the "default" mark or the reset beside the value. */
function SavedSlider({
  label,
  icon,
  value,
  min,
  max,
  step = 1,
  format,
  disabled,
  mark,
  onSave,
}: {
  label: string;
  icon?: ReactNode;
  value: number;
  min: number;
  max: number;
  step?: number;
  format?: (v: number) => string;
  disabled?: boolean;
  mark?: ReactNode;
  onSave: (v: number) => void;
}) {
  const [local, setLocal] = useState(value);
  useEffect(() => setLocal(value), [value]);
  const commit = () => local !== value && onSave(local);
  const pct = max > min ? ((local - min) / (max - min)) * 100 : 0;
  return (
    <div className={`slider v2-slider ${disabled ? "is-disabled" : ""}`}>
      <div className="slider-head">
        <span className="slider-label">{icon && <span className="slider-ic">{icon}</span>}{label}</span>
        <span className="v2-slider-r">
          {mark}
          <span className="slider-val mono">{format ? format(local) : local}</span>
        </span>
      </div>
      <input
        type="range"
        min={min}
        max={max}
        step={step}
        value={local}
        disabled={disabled}
        aria-label={label}
        onChange={(e) => setLocal(parseFloat(e.target.value))}
        onMouseUp={commit}
        onTouchEnd={commit}
        onKeyUp={commit}
        style={{ ["--pct" as string]: pct + "%" }}
      />
    </div>
  );
}

function DeviceControl({
  control,
  overridden,
  onSet,
  onReset,
}: {
  control: V2Control;
  overridden: boolean;
  onSet: (value: number) => void;
  onReset: () => void;
}) {
  const value = control.value ?? control.default;
  const held = !control.active || control.read_only;
  const mark = overridden ? (
    <button className="v2-reset" onClick={onReset} title={`Back to the device's own value (${control.default})`}>
      <IconRefresh size={11} /> reset
    </button>
  ) : undefined;
  const hint = control.read_only ? "read-only" : !control.active ? "held by an automatic mode" : null;

  if (control.type === "boolean") {
    return (
      <Row label={control.label} mark={mark}>
        <Toggle checked={value !== 0} label={control.label} disabled={held} onChange={(on) => onSet(on ? 1 : 0)} />
      </Row>
    );
  }
  if (control.type === "menu") {
    return (
      <Row label={control.label} mark={mark}>
        <select
          className="tl-select v2-select"
          value={value}
          disabled={held}
          aria-label={control.label}
          onChange={(e) => onSet(Number(e.target.value))}
        >
          {control.options.map((option) => (
            <option key={option.value} value={option.value}>{option.label}</option>
          ))}
        </select>
      </Row>
    );
  }
  return (
    <div className="v2-device">
      <SavedSlider
        label={control.label}
        value={value}
        min={control.min}
        max={control.max}
        step={control.step}
        disabled={held}
        mark={mark}
        onSave={onSet}
      />
      {hint && <span className="v2-hint">{hint}</span>}
    </div>
  );
}

function sizesOf(capabilities: V2Capabilities | null | undefined) {
  const seen = new Map<string, { width: number; height: number; fps: number[] }>();
  for (const format of capabilities?.formats ?? []) {
    for (const size of format.sizes) {
      const key = `${size.width}x${size.height}`;
      const known = seen.get(key);
      // A size offered in two formats can be read at the rates of either.
      const fps = [...new Set([...(known?.fps ?? []), ...size.fps])].sort((a, b) => b - a);
      seen.set(key, { width: size.width, height: size.height, fps });
    }
  }
  const sizes = [...seen.values()].sort((a, b) => b.width * b.height - a.width * a.height);
  return sizes.length ? sizes : FALLBACK_SIZES;
}

export function CameraSettingsV2({ doc }: { doc: V2Camera }) {
  const toast = useToast();
  const node = doc.node.key;
  const patch = usePatchCameraDocument(node, doc.id);
  const capabilities = useCameraCapabilities(node, doc.id, true).data;

  const save = async (update: V2Patch, done?: string) => {
    try {
      await patch.mutateAsync(update);
      if (done) toast.ok(done);
    } catch (e) {
      toast.err(e instanceof Error ? e.message : "That change was not accepted");
    }
  };

  const { capture, motion, detection, watch } = doc;
  const sizes = sizesOf(capabilities);
  const sizeKey = `${capture.width}x${capture.height}`;
  const current = sizes.find((s) => `${s.width}x${s.height}` === sizeKey);
  const rates = current?.fps.length ? current.fps : [30, 25, 20, 15, 10, 5];
  const delivering = capture.delivering;
  const downgraded =
    delivering !== null && (delivering.width !== capture.width || delivering.height !== capture.height);

  const [classes, setClasses] = useState(detection.classes.join(", "));
  useEffect(() => setClasses(detection.classes.join(", ")), [detection.classes.join(",")]); // eslint-disable-line react-hooks/exhaustive-deps
  const wantedClasses = classes.split(",").map((c) => c.trim().toLowerCase()).filter(Boolean);
  const classesChanged = wantedClasses.join(",") !== detection.classes.join(",");

  const watchList = watch?.classes ?? [];
  const [watched, setWatched] = useState(watchList.join(", "));
  useEffect(() => setWatched(watchList.join(", ")), [watchList.join(",")]); // eslint-disable-line react-hooks/exhaustive-deps
  const wantedWatch = watched.split(",").map((c) => c.trim().toLowerCase()).filter(Boolean);
  const watchChanged = wantedWatch.join(",") !== watchList.join(",");

  const controls = capabilities?.controls ?? [];
  const saving = patch.isPending && <div className="ctl-saving mono"><Spinner size={12} /> saving…</div>;

  return (
    <>
      <section className="ctl-sec">
        <header className="ctl-head">
          <div className="ctl-head-l"><IconResolution size={16} /><span>Capture</span></div>
          <ScopeBadge scope="global" />
        </header>
        <p className="ctl-note">What the camera itself is asked to deliver. Changing it reopens the camera.</p>
        <Row label="Resolution" icon={<IconResolution size={14} />}>
          <select
            className="tl-select v2-select"
            aria-label="Resolution"
            value={sizeKey}
            onChange={(e) => {
              const [width, height] = e.target.value.split("x").map(Number);
              void save({ capture: { width, height } }, `Resolution → ${width}×${height}`);
            }}
          >
            {!current && <option value={sizeKey}>{capture.width}×{capture.height}</option>}
            {sizes.map((s) => (
              <option key={`${s.width}x${s.height}`} value={`${s.width}x${s.height}`}>{s.width}×{s.height}</option>
            ))}
          </select>
        </Row>
        <Row label="Frame rate" icon={<IconFps size={14} />}>
          <select
            className="tl-select v2-select"
            aria-label="Frame rate"
            value={capture.fps}
            onChange={(e) => void save({ capture: { fps: Number(e.target.value) } }, `Capture → ${e.target.value} fps`)}
          >
            {!rates.includes(capture.fps) && <option value={capture.fps}>{capture.fps} fps</option>}
            {rates.map((fps) => <option key={fps} value={Math.round(fps)}>{Math.round(fps)} fps</option>)}
          </select>
        </Row>
        <Row label="Picture source">
          <Segmented
            ariaLabel="Picture source"
            value={capture.format}
            options={[{ value: "auto", label: "Camera JPEG" }, { value: "raw", label: "Uncompressed" }]}
            onChange={(v) => void save({ capture: { format: v as "auto" | "raw" } }, v === "raw" ? "Asking for uncompressed frames" : "Using the camera's JPEG")}
          />
        </Row>
        <p className="ctl-note">
          {capture.format === "raw"
            ? "No compression artefacts, but several times the USB bandwidth: expect a lower frame rate at large sizes."
            : "The camera's own JPEG reaches viewers untouched, and several cameras fit on one USB bus."}
        </p>
        {delivering && (
          <div className={`v2-delivering mono ${downgraded ? "is-warn" : ""}`}>
            delivering {delivering.format} · {delivering.width}×{delivering.height}
            {downgraded && " — smaller than asked (USB bandwidth?)"}
          </div>
        )}
      </section>

      <section className="ctl-sec">
        <header className="ctl-head">
          <div className="ctl-head-l"><IconSliders size={16} /><span>Picture</span></div>
          <ScopeBadge scope="global" />
        </header>
        {capabilities === undefined ? (
          <div className="ctl-saving mono"><Spinner size={12} /> asking the camera…</div>
        ) : controls.length === 0 ? (
          <p className="ctl-note">{capabilities?.reason ?? "This camera reports no adjustable controls."}</p>
        ) : (
          <>
            <p className="ctl-note">The camera's own controls, with the ranges it reports. They are applied again whenever it reconnects.</p>
            {controls.map((control) => (
              <DeviceControl
                key={control.name}
                control={control}
                overridden={control.name in doc.controls}
                onSet={(value) => void save({ controls: { [control.name]: value } })}
                onReset={() => void save({ controls: { [control.name]: null } }, `${control.label} back to the device default`)}
              />
            ))}
          </>
        )}
      </section>

      <section className="ctl-sec">
        <header className="ctl-head">
          <div className="ctl-head-l"><IconMotion size={16} /><span>Motion</span></div>
          <Toggle
            checked={motion.enabled}
            label="Motion detection"
            onChange={(on) => void save({ motion: { enabled: on } }, on ? "Motion detection on" : "Motion detection off")}
          />
        </header>
        <p className="ctl-note">Logs an event, and saves a clip, when something moves in front of this camera.</p>
        <SavedSlider
          label="Sensitivity"
          icon={<IconMotion size={14} />}
          value={motion.sensitivity}
          min={1}
          max={100}
          mark={<DefaultMark doc={doc} path="motion.sensitivity" onReset={() => void save({ motion: { sensitivity: null } })} />}
          onSave={(v) => void save({ motion: { sensitivity: v } })}
        />
        <SavedSlider
          label="Ignore smaller than"
          value={motion.min_area}
          min={100}
          max={8000}
          step={100}
          format={(v) => `${v} px²`}
          mark={<DefaultMark doc={doc} path="motion.min_area" onReset={() => void save({ motion: { min_area: null } })} />}
          onSave={(v) => void save({ motion: { min_area: v } })}
        />
        <SavedSlider
          label="Quiet time to end an event"
          value={motion.cooldown_seconds}
          min={1}
          max={60}
          format={(v) => `${v}s`}
          mark={<DefaultMark doc={doc} path="motion.cooldown_seconds" onReset={() => void save({ motion: { cooldown_seconds: null } })} />}
          onSave={(v) => void save({ motion: { cooldown_seconds: v } })}
        />
        <Row
          label="Save a clip"
          icon={<IconRecord size={14} />}
          mark={<DefaultMark doc={doc} path="motion.auto_record" onReset={() => void save({ motion: { auto_record: null } })} />}
        >
          <Toggle checked={motion.auto_record} label="Save a clip of each event" onChange={(on) => void save({ motion: { auto_record: on } })} />
        </Row>
      </section>

      <section className="ctl-sec">
        <header className="ctl-head">
          <div className="ctl-head-l"><IconBrain size={16} /><span>Object detection</span></div>
          <div className="v2-head-r">
            <DefaultMark doc={doc} path="detection.enabled" onReset={() => void save({ detection: { enabled: null } }, "Following the node's switch")} />
            <Toggle
              checked={detection.enabled}
              label="Object detection"
              onChange={(on) => void save({ detection: { enabled: on } }, on ? "Object detection on for this camera" : "Object detection off for this camera")}
            />
          </div>
        </header>
        <p className="ctl-note">Boxes and labels over the live picture. What does the detecting is set up in AI Studio.</p>
        <SavedSlider
          label="Minimum confidence"
          icon={<IconBrain size={14} />}
          value={Math.round(detection.confidence * 100)}
          min={5}
          max={95}
          format={(v) => `${v}%`}
          mark={<DefaultMark doc={doc} path="detection.confidence" onReset={() => void save({ detection: { confidence: null } })} />}
          onSave={(v) => void save({ detection: { confidence: v / 100 } })}
        />
        <div className="ctl-rename">
          <span className="ctl-row-label">
            Only these things
            <DefaultMark doc={doc} path="detection.classes" onReset={() => void save({ detection: { classes: null } })} />
          </span>
          <div className="rename-row">
            <input
              className="text-in"
              value={classes}
              placeholder="everything — or e.g. person, dog, car"
              aria-label="Only these things"
              onChange={(e) => setClasses(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && classesChanged && void save({ detection: { classes: wantedClasses } }, "Saved")}
            />
            <button className="btn btn-primary btn-sm" disabled={!classesChanged || patch.isPending} onClick={() => void save({ detection: { classes: wantedClasses } }, "Saved")}>
              <span>Save</span>
            </button>
          </div>
        </div>
        {!watch && saving}
      </section>

      {watch && (
        <section className="ctl-sec">
          <header className="ctl-head">
            <div className="ctl-head-l"><IconMotion size={16} /><span>Smart alerts</span></div>
            <div className="v2-head-r">
              <DefaultMark doc={doc} path="watch.enabled" onReset={() => void save({ watch: { enabled: null } }, "Following the node's switch")} />
              <Toggle
                checked={watch.enabled}
                label="Smart alerts"
                onChange={(on) => void save({ watch: { enabled: on } }, on ? "Smart alerts on for this camera" : "Smart alerts off for this camera")}
              />
            </div>
          </header>
          <p className="ctl-note">
            This camera&rsquo;s motion is looked at by the local model before it raises an alert. Who it is, what they are doing and
            the phone are set up for the whole node in <Link to="/settings">Settings</Link>.
          </p>
          <div className="ctl-rename">
            <span className="ctl-row-label">
              Alert for
              <DefaultMark doc={doc} path="watch.classes" onReset={() => void save({ watch: { classes: null } })} />
            </span>
            <div className="rename-row">
              <input
                className="text-in"
                value={watched}
                placeholder="anything it can name — or e.g. person, car"
                aria-label="Alert for"
                onChange={(e) => setWatched(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && watchChanged && void save({ watch: { classes: wantedWatch } }, "Saved")}
              />
              <button className="btn btn-primary btn-sm" disabled={!watchChanged || patch.isPending} onClick={() => void save({ watch: { classes: wantedWatch } }, "Saved")}>
                <span>Save</span>
              </button>
            </div>
          </div>
          {saving}
        </section>
      )}
    </>
  );
}
