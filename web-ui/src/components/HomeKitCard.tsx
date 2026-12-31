import { useEffect, useState } from "react";

import { useResetHomeKit, useUpdateHomeKit } from "../api/hooks";
import { IconCopy, IconPhone } from "../icons";
import type { HomeKitStatus } from "../types";
import { useCopy, useToast } from "./toast";
import { Button, ConfirmDialog, Toggle } from "./ui";

function Badge({ ok, children }: { ok: boolean; children: React.ReactNode }) {
  return <span className={`ais-badge ${ok ? "ok" : "rec"}`}>{children}</span>;
}

/** The setup code, for the iPhone's camera or typed by hand. */
function Pair({ hk }: { hk: HomeKitStatus }) {
  const copy = useCopy();
  return (
    <div className="hk-pair">
      {hk.setup_qr ? (
        // An <img> scales the whole code; inline SVG without a viewBox is cut off.
        <img
          className="hk-qr"
          alt="HomeKit setup code to scan"
          src={`data:image/svg+xml,${encodeURIComponent(hk.setup_qr)}`}
        />
      ) : (
        <div className="hk-qr hk-qr-empty">starting…</div>
      )}
      <div className="hk-pair-info">
        <ol className="hk-steps">
          <li>On your iPhone, open <b>Home</b> and tap <b>+</b>, then <b>Add Accessory</b>.</li>
          <li>Scan this code.</li>
        </ol>
        <p className="ha-note">
          Can&apos;t scan it? Tap <b>More options</b>, pick <b>{hk.bridge_name}</b>, and type:
        </p>
        <div className="hk-pin">
          {hk.pin || "— — —"}
          {hk.pin && (
            <button className="intg-url" aria-label="Copy setup code" onClick={() => copy(hk.pin, "Setup code")}>
              <IconCopy size={13} />
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

function Options({ hk }: { hk: HomeKitStatus }) {
  const update = useUpdateHomeKit();
  const reset = useResetHomeKit();
  const toast = useToast();
  const [confirmReset, setConfirmReset] = useState(false);

  const allIds = hk.cameras.map((c) => c.id);
  const [name, setName] = useState(hk.bridge_name);
  // Explicit checked-id list in the UI. The API's "[] = all cameras" sentinel
  // is only applied on save — otherwise unchecking the last camera would
  // collapse to [] and silently re-select everything.
  const [sel, setSel] = useState<string[]>(hk.selected.length === 0 ? allIds : hk.selected);
  const [dirty, setDirty] = useState(false);

  useEffect(() => {
    if (!dirty) {
      setName(hk.bridge_name);
      setSel(hk.selected.length === 0 ? hk.cameras.map((c) => c.id) : hk.selected);
    }
  }, [hk.bridge_name, hk.selected, hk.cameras, dirty]);

  const toggleCam = (id: string) => {
    setSel((s) => (s.includes(id) ? s.filter((x) => x !== id) : [...s, id]));
    setDirty(true);
  };
  const noneSelected = hk.cameras.length > 0 && sel.length === 0;

  const save = async () => {
    try {
      await update.mutateAsync({
        bridge_name: name,
        cameras: sel.length === allIds.length ? [] : sel,
      });
      setDirty(false);
      toast.ok("HomeKit updated");
    } catch {
      toast.err("Could not update HomeKit");
    }
  };
  const forget = async () => {
    setConfirmReset(false);
    try {
      await reset.mutateAsync();
      toast.ok("Pairing reset");
    } catch {
      toast.err("Could not reset pairing");
    }
  };

  return (
    <details className="ha-more">
      <summary>Name, cameras and pairing</summary>
      <div className="notif-grid" style={{ marginTop: 14 }}>
        <label className="tl-field">
          <span className="microlabel">Name shown in Home</span>
          <input
            className="tl-input"
            value={name}
            onChange={(e) => {
              setName(e.target.value);
              setDirty(true);
            }}
          />
        </label>
      </div>
      <div className="notif-row">
        <span className="microlabel">Cameras to show in Home</span>
        <div className="intg-cams">
          {hk.cameras.map((c) => (
            <label key={c.id} className="intg-cam">
              <input type="checkbox" checked={sel.includes(c.id)} onChange={() => toggleCam(c.id)} />
              <span>{c.name}</span>
            </label>
          ))}
          {hk.cameras.length === 0 && <span className="ha-note">No cameras detected yet.</span>}
        </div>
        {noneSelected && (
          <span className="intg-hint">
            Select at least one camera. To show none, turn HomeKit off instead.
          </span>
        )}
      </div>
      <div className="notif-actions ha-actions">
        <Button variant="primary" disabled={!dirty || noneSelected || update.isPending} onClick={save}>
          {update.isPending ? "Saving…" : "Save"}
        </Button>
        {!hk.paired && (
          <Button
            variant="outline"
            disabled={update.isPending}
            onClick={() => update.mutate({ regenerate_pin: true })}
          >
            New setup code
          </Button>
        )}
        <Button variant="ghost" disabled={reset.isPending} onClick={() => setConfirmReset(true)}>
          {reset.isPending ? "Resetting…" : "Reset pairing"}
        </Button>
      </div>
      <ConfirmDialog
        open={confirmReset}
        title="Reset HomeKit pairing?"
        body="TailCam forgets the home it is paired with, and its cameras stop working there. Remove the bridge in the Home app too, then add it again."
        confirmLabel="Reset pairing"
        onCancel={() => setConfirmReset(false)}
        onConfirm={forget}
      />
    </details>
  );
}

export function HomeKitCard({ hk }: { hk: HomeKitStatus }) {
  const update = useUpdateHomeKit();
  return (
    <section className="panel notif-panel" aria-label="Apple HomeKit">
      <div className="panel-title">
        <IconPhone size={16} /> Apple HomeKit
        <span style={{ flex: 1 }} />
        <Toggle
          checked={hk.enabled}
          label="HomeKit"
          disabled={!hk.available || update.isPending}
          onChange={(enabled) => update.mutate({ enabled })}
        />
      </div>
      <p className="ais-intro">
        See your cameras in the Home app on iPhone, iPad and Mac. Away from home, a HomePod or Apple
        TV passes them on.
      </p>

      {!hk.available && (
        <div className="intg-warn">
          The HomeKit part of TailCam is missing. Run the TailCam installer again on this computer.
        </div>
      )}

      {hk.enabled && hk.available && (
        <>
          <div className="intg-status">
            <Badge ok={hk.running}>{hk.running ? "running" : hk.error ? "not running" : "starting…"}</Badge>
            <Badge ok={hk.paired}>{hk.paired ? "paired" : "not paired"}</Badge>
            {!hk.ffmpeg_present && (
              <span className="ais-badge warn">ffmpeg missing — snapshots only</span>
            )}
          </div>
          {!hk.running && hk.error && <p className="ha-problem">{hk.error}</p>}
          {!hk.paired && (hk.running || !hk.error) && <Pair hk={hk} />}
          <p className="ha-note">
            HomeKit pairs with one home at a time. Use this for the Home app, and Connect above for
            Home Assistant.
            {!hk.paired && (
              <>
                {" "}Is TailCam missing under More options? Put the iPhone on the same Wi-Fi, and run{" "}
                <code>tailcam network-setup</code> on this computer to open its firewall.
              </>
            )}
          </p>
          <Options hk={hk} />
        </>
      )}
    </section>
  );
}
