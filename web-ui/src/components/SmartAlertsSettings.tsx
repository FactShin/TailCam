import { useEffect, useState } from "react";
import { Link } from "react-router-dom";

import { useNotifications, useTestNotification, useUpdateNotifications } from "../api/hooks";
import { useUpdateWatch, useWatch, type WatchPatch, type WatchSettings } from "../api/v2";
import { IconMotion, IconPhone } from "../icons";
import { useCopy, useToast } from "./toast";
import { Button, Toggle } from "./ui";

const message = (err: unknown, fallback: string) => (err instanceof Error ? err.message : fallback);

/** A topic nobody could guess: anyone who knows a topic's name can read it. */
function randomTopic(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(12));
  return `tailcam-${[...bytes].map((b) => (b % 36).toString(36)).join("")}`;
}

/** Confirm motion with the local model before alerting; who and what. */
function ConfirmPanel({ watch }: { watch: WatchSettings }) {
  const update = useUpdateWatch();
  const toast = useToast();
  const [form, setForm] = useState(watch);
  const [classes, setClasses] = useState(watch.classes.join(", "));
  const [dirty, setDirty] = useState(false);

  useEffect(() => {
    if (!dirty) {
      setForm(watch);
      setClasses(watch.classes.join(", "));
    }
  }, [watch, dirty]);

  const set = (patch: Partial<WatchSettings>) => {
    setForm((f) => ({ ...f, ...patch }));
    setDirty(true);
  };
  // The switch is saved at once: the Save button is only there while it is on.
  const setEnabled = (enabled: boolean) =>
    update.mutate({ enabled }, {
      onSuccess: () => toast.ok(enabled ? "Smart alerts on" : "Smart alerts off"),
      onError: (err) => toast.err(message(err, "Could not update")),
    });
  const save = () =>
    update.mutate({
      classes: classes.split(",").map((s) => s.trim()).filter(Boolean),
      frames_required: form.frames_required,
      window_seconds: form.window_seconds,
      min_confidence: form.min_confidence,
      only_confirmed: form.only_confirmed,
      recognize: form.recognize,
      describe: form.describe,
      follow_up: form.follow_up,
    }, {
      onSuccess: () => { setDirty(false); toast.ok("Smart alerts saved"); },
      onError: (err) => toast.err(message(err, "Could not save")),
    });

  return (
    <div className="panel notif-panel">
      <div className="panel-title">
        <IconMotion size={16} /> Smart alerts
        <span style={{ flex: 1 }} />
        <Toggle checked={watch.enabled} label="Enable smart alerts" disabled={update.isPending} onChange={setEnabled} />
      </div>
      <p className="ais-intro">
        {watch.status.note} {watch.status.next_step}
      </p>

      {watch.enabled && (
        <>
          <div className="notif-grid">
            <label className="tl-field">
              <span className="microlabel">Watch for (comma-sep · blank = anything it can name)</span>
              <input className="tl-input" value={classes} placeholder="person, car, dog"
                onChange={(e) => { setClasses(e.target.value); setDirty(true); }} />
            </label>
            <label className="tl-field">
              <span className="microlabel">How sure it must be — {Math.round(form.min_confidence * 100)}%</span>
              <input type="range" min={0.05} max={0.95} step={0.05} value={form.min_confidence}
                onChange={(e) => set({ min_confidence: parseFloat(e.target.value) })} />
            </label>
            <label className="tl-field">
              <span className="microlabel">Frames that must show it (1–8)</span>
              <input className="tl-input" type="number" min={1} max={8} value={form.frames_required}
                onChange={(e) => set({ frames_required: Math.min(8, Math.max(1, parseInt(e.target.value, 10) || 1)) })} />
            </label>
            <label className="tl-field">
              <span className="microlabel">Within how long (seconds)</span>
              <input className="tl-input" type="number" min={0.2} max={30} step={0.5} value={form.window_seconds}
                onChange={(e) => set({ window_seconds: Math.min(30, Math.max(0.2, parseFloat(e.target.value) || 2)) })} />
            </label>
          </div>

          <div className="notif-row">
            <span className="microlabel">When motion is confirmed</span>
            <div className="notif-trigs watch-trigs">
              <span className="notif-trig">
                <Toggle checked={form.only_confirmed} label="Alert only when confirmed"
                  onChange={(v) => set({ only_confirmed: v })} />
                <span>Alert only when confirmed<small>Unconfirmed motion is still logged, without an alert.</small></span>
              </span>
              <span className="notif-trig">
                <Toggle checked={form.recognize} label="Recognise people"
                  onChange={(v) => set({ recognize: v })} />
                <span>Say who it is<small>Faces are matched against the people you enrol on <Link to="/people">People</Link>.</small></span>
              </span>
              <span className="notif-trig">
                <Toggle checked={form.describe} label="Describe what is happening"
                  onChange={(v) => set({ describe: v })} />
                <span>Say what they are doing<small>One sentence from your vision model, a few seconds after the alert.</small></span>
              </span>
              <span className="notif-trig">
                <Toggle checked={form.follow_up} label="Send the description as a second alert" disabled={!form.describe}
                  onChange={(v) => set({ follow_up: v })} />
                <span>Send that sentence as a second alert</span>
              </span>
            </div>
          </div>

          <div className="notif-actions">
            <Button variant="primary" disabled={!dirty || update.isPending} onClick={save}>
              {update.isPending ? "Saving…" : "Save"}
            </Button>
          </div>
        </>
      )}
    </div>
  );
}

/** Alerts on a phone through ntfy, with the picture attached. */
function PhonePanel({ watch }: { watch: WatchSettings }) {
  const update = useUpdateWatch();
  const notifications = useNotifications().data;
  const updateNotifications = useUpdateNotifications();
  const test = useTestNotification();
  const toast = useToast();
  const copy = useCopy();
  const [topic, setTopic] = useState(watch.push.topic);
  const [server, setServer] = useState(watch.push.server);
  const [linkBase, setLinkBase] = useState(watch.push.link_base);
  const [token, setToken] = useState("");
  const [dirty, setDirty] = useState(false);

  useEffect(() => {
    if (!dirty) {
      setTopic(watch.push.topic);
      setServer(watch.push.server);
      setLinkBase(watch.push.link_base);
      setToken("");
    }
  }, [watch, dirty]);

  const touch = <T,>(setter: (value: T) => void) => (value: T) => { setter(value); setDirty(true); };
  const topicOk = /^[A-Za-z0-9_-]{0,64}$/.test(topic);
  const address = `${watch.push.server || "https://ntfy.sh"}/${watch.push.topic}`;
  const notificationsOn = !!notifications?.enabled;

  const save = async (): Promise<boolean> => {
    const push: NonNullable<WatchPatch["push"]> = { topic, server: server.trim(), link_base: linkBase.trim() };
    if (token) push.token = token;
    try {
      await update.mutateAsync({ push });
      setDirty(false);
      toast.ok(topic ? "Phone alerts saved" : "Phone alerts removed");
      return true;
    } catch (err) {
      toast.err(message(err, "Could not save"));
      return false;
    }
  };
  const sendTest = async () => {
    if (dirty && !(await save())) return;
    try {
      const reply = await test.mutateAsync();
      toast.ok(reply.detail || "Test sent");
    } catch (err) {
      toast.err(message(err, "Test failed"));
    }
  };

  return (
    <div className="panel notif-panel">
      <div className="panel-title"><IconPhone size={16} /> Phone alerts</div>
      <p className="ais-intro">
        Alerts on your phone the moment something is confirmed, with the picture attached, through{" "}
        <a href="https://ntfy.sh" target="_blank" rel="noreferrer">ntfy</a>: a free app for iOS and Android.
        Pick a topic nobody could guess, subscribe to it in the app, and save it here.
      </p>

      <div className="notif-grid">
        <label className="tl-field">
          <span className="microlabel">Topic</span>
          <span className="push-topic">
            <input className="tl-input" value={topic} placeholder="tailcam-…" maxLength={64}
              aria-invalid={!topicOk} onChange={(e) => touch(setTopic)(e.target.value)} />
            <Button variant="outline" size="sm" onClick={() => touch(setTopic)(randomTopic())}>Suggest one</Button>
          </span>
          {!topicOk && <span className="aiset-note">Letters, numbers, - and _ only.</span>}
        </label>
        <label className="tl-field">
          <span className="microlabel">Server (blank = the public ntfy.sh)</span>
          <input className="tl-input" value={server} placeholder="https://ntfy.sh"
            onChange={(e) => touch(setServer)(e.target.value)} />
        </label>
        <label className="tl-field">
          <span className="microlabel">Access token (only for a protected topic)</span>
          <input className="tl-input" type="password" autoComplete="off" value={token}
            placeholder={watch.push.token_set ? "A token is saved. Type a new one to replace it" : "tk_…"}
            onChange={(e) => touch(setToken)(e.target.value)} />
        </label>
        <label className="tl-field">
          <span className="microlabel">Tapping an alert opens (blank = this node)</span>
          <input className="tl-input" value={linkBase} placeholder="https://your-node.your-tailnet.ts.net"
            onChange={(e) => touch(setLinkBase)(e.target.value)} />
        </label>
      </div>

      {watch.push.topic && (
        <div className="push-subscribe">
          <span className="microlabel">Subscribe in the ntfy app to</span>
          <code className="url-code mono">{address}</code>
          <Button variant="ghost" size="sm" onClick={() => copy(address, "Topic address")}>Copy</Button>
        </div>
      )}
      {watch.push.topic && notifications && !notificationsOn && (
        <div className="push-subscribe">
          <span className="aiset-note">Notifications are switched off, so nothing is sent yet.</span>
          <Button variant="outline" size="sm" disabled={updateNotifications.isPending}
            onClick={() => updateNotifications.mutate({ enabled: true }, { onError: () => toast.err("Could not update") })}>
            Switch notifications on
          </Button>
        </div>
      )}

      <div className="notif-actions">
        <Button variant="primary" disabled={!dirty || !topicOk || update.isPending} onClick={() => void save()}>
          {update.isPending ? "Saving…" : "Save"}
        </Button>
        <Button variant="outline" disabled={!topic || !topicOk || !notificationsOn || test.isPending} onClick={() => void sendTest()}>
          {test.isPending ? "Sending…" : "Send test"}
        </Button>
        {watch.push.token_set && (
          <Button variant="ghost" disabled={update.isPending}
            onClick={() => update.mutate({ push: { token: "" } }, { onSuccess: () => toast.ok("Token removed") })}>
            Remove token
          </Button>
        )}
      </div>
    </div>
  );
}

/** Renders nothing on a node without the 2.0 API. */
export function SmartAlertsSettings() {
  const watch = useWatch().data;
  if (!watch) return null;
  return (
    <>
      <ConfirmPanel watch={watch} />
      <PhonePanel watch={watch} />
    </>
  );
}
