import { Fragment, useEffect, useState, type FormEvent, type ReactNode } from "react";
import { Link } from "react-router-dom";

import {
  useCameras,
  useConnectHomeAssistant,
  useDisconnectHomeAssistant,
  useFindHomeAssistant,
  useHosts,
  useSyncHomeAssistant,
  useUpdateHomeAssistant,
} from "../api/hooks";
import { IconCopy, IconHome, IconSearch } from "../icons";
import { fmtAgo } from "../lib/format";
import { cameraPath } from "../lib/nav";
import type {
  HomeAssistantLink,
  HomeAssistantLinkCamera,
  HomeAssistantServer,
  HomeAssistantStatus,
} from "../types";
import { dismissHomeAssistantBanner } from "./HomeAssistantBanner";
import { useCopy, useToast } from "./toast";
import { Button, ConfirmDialog, Spinner, Toggle } from "./ui";

const host = (url: string) => url.replace(/^https?:\/\//, "").replace(/\/$/, "");
const reason = (e: unknown, fallback: string) => (e instanceof Error && e.message ? e.message : fallback);

/** A sentence from the server, with its `commands` set as code. */
function Say({ text }: { text: string }) {
  return <>{text.split("`").map((part, i) => (i % 2 ? <code key={i}>{part}</code> : part))}</>;
}

/** One Home Assistant: who it is on the left, what you can do on the right. */
function Server({ server, children }: { server: HomeAssistantServer; children?: ReactNode }) {
  return (
    <div className="plug-row ha-server">
      <span className="plug-ic"><IconHome size={18} /></span>
      <div className="plug-main">
        <div className="plug-name">{server.name || "Home Assistant"}</div>
        <div className="plug-desc">
          {host(server.url)}
          {server.version && <> · <span>version {server.version}</span></>}
        </div>
      </div>
      {children}
    </div>
  );
}

function ConnectButton({ url, label = "Connect" }: { url: string; label?: string }) {
  const connect = useConnectHomeAssistant();
  const toast = useToast();
  return (
    <Button
      variant="primary"
      disabled={connect.isPending}
      onClick={() =>
        connect.mutate(url, {
          onError: (e) => toast.err(reason(e, "Could not reach Home Assistant"), { duration: 7000 }),
        })
      }
    >
      {connect.isPending ? "Opening…" : label}
    </Button>
  );
}

/** Ways to find a Home Assistant that did not show up by itself. */
function FindTools({
  find,
  said,
  address,
  onAddress,
}: {
  find: ReturnType<typeof useFindHomeAssistant>;
  said: string;
  address: string;
  onAddress: (v: string) => void;
}) {
  const deep = find.isPending && find.variables.deep;
  const url = address.trim();
  const byAddress = (e: FormEvent) => {
    e.preventDefault();
    if (url && !find.isPending) find.mutate({ url });
  };

  return (
    <div className="ha-find">
      <form className="ha-address" onSubmit={byAddress}>
        <label className="tl-field">
          <span className="microlabel">Home Assistant address</span>
          <input
            className="tl-input"
            value={address}
            placeholder="homeassistant.local:8123"
            inputMode="url"
            autoCapitalize="none"
            autoCorrect="off"
            spellCheck={false}
            onChange={(e) => onAddress(e.target.value)}
          />
        </label>
        <Button type="submit" variant="outline" disabled={!url || find.isPending}>
          {find.isPending && !deep ? "Checking…" : "Check"}
        </Button>
      </form>
      <div className="ha-deep">
        <Button
          variant="outline"
          icon={deep ? <span aria-hidden="true"><Spinner size={14} /></span> : <IconSearch size={14} />}
          disabled={find.isPending}
          onClick={() => find.mutate({ deep: true })}
        >
          {deep ? "Searching…" : "Search harder"}
        </Button>
        <span className="ha-note">Tries every address on your local network. This can take a minute.</span>
      </div>
      {said && !find.isPending && <p className="ha-problem" role="alert"><Say text={said} /></p>}
    </div>
  );
}

const ADDING = { led: "blink", label: "Adding…" };
const CAMERA_STATE: Record<HomeAssistantLinkCamera["state"], typeof ADDING> = {
  added: { led: "ok", label: "In Home Assistant" },
  pending: { led: "warn", label: "Waiting" },
  failed: { led: "err", label: "Not added yet" },
  removed: { led: "", label: "Left out" },
};

function Cameras({ link, sensorsMissing = false }: { link: HomeAssistantLink; sensorsMissing?: boolean }) {
  const sync = useSyncHomeAssistant();
  const toast = useToast();
  const removed = link.cameras.filter((c) => c.state === "removed");
  const failed = link.cameras.some((c) => c.state === "failed");

  const run = (restore: boolean) =>
    sync.mutate({ restore }, { onError: (e) => toast.err(reason(e, "Could not update Home Assistant")) });

  if (link.cameras.length === 0)
    return (
      <p className="ha-note">
        This computer has no cameras yet. Plug one in and TailCam adds it to Home Assistant by itself.
      </p>
    );
  return (
    <>
      <ul className="ha-cams" aria-label="Cameras in Home Assistant">
        {link.cameras.map((c) => {
          const { led, label } = c.state === "pending" && !c.problem ? ADDING : CAMERA_STATE[c.state];
          return (
            <li key={c.camera_id}>
              <span className={`led ${led}`} />
              <span className="ha-cam-name">{c.name}</span>
              <span className={`ha-cam-state is-${c.state}`}>{label}</span>
              {c.problem && <span className="ha-cam-problem"><Say text={c.problem} /></span>}
            </li>
          );
        })}
      </ul>
      {failed && (
        <div className="ha-cams-foot">
          <span className="ha-note">TailCam tries again by itself every 10 minutes.</span>
          <Button variant="outline" size="sm" disabled={sync.isPending} onClick={() => run(false)}>
            {sync.isPending ? "Trying…" : "Try now"}
          </Button>
        </div>
      )}
      {(removed.length > 0 || sensorsMissing) && (
        <div className="ha-cams-foot">
          <span className="ha-note">
            {removed.length > 0
              ? `You deleted ${removed.length === 1 ? removed[0].name : `${removed.length} cameras`} in Home Assistant, so TailCam leaves ${removed.length === 1 ? "it" : "them"} out.`
              : "The sensors are not in Home Assistant. Just after a start, give it a minute. If you deleted them, add them again."}
          </span>
          <Button variant="outline" size="sm" disabled={sync.isPending} onClick={() => run(true)}>
            {sync.isPending ? "Adding…" : "Add again"}
          </Button>
        </div>
      )}
    </>
  );
}

function Disconnect({ home, canRemove = true }: { home: HomeAssistantServer | null; canRemove?: boolean }) {
  const disconnect = useDisconnectHomeAssistant();
  const toast = useToast();
  const [open, setOpen] = useState(false);
  const [removing, setRemove] = useState(true);
  const remove = removing && canRemove;
  const name = home?.name || "Home Assistant";

  const go = () => {
    setOpen(false);
    dismissHomeAssistantBanner();
    disconnect.mutate(
      { remove },
      {
        onSuccess: () => toast.ok("Home Assistant disconnected"),
        onError: (e) => toast.err(reason(e, "Could not disconnect"), { duration: 7000 }),
      },
    );
  };
  return (
    <>
      <Button variant="ghost" disabled={disconnect.isPending} onClick={() => setOpen(true)}>
        {disconnect.isPending ? "Disconnecting…" : "Disconnect"}
      </Button>
      <ConfirmDialog
        open={open}
        title={`Disconnect ${name}?`}
        confirmLabel="Disconnect"
        onCancel={() => setOpen(false)}
        onConfirm={go}
        body={
          <>
            <p className="ha-dialog-text">
              TailCam gives back its approval and adds nothing new. You can connect again any time.
            </p>
            {canRemove ? (
              <label className="ha-check">
                <input type="checkbox" checked={remove} onChange={(e) => setRemove(e.target.checked)} />
                <span>
                  <b>Also remove the cameras and sensors TailCam added</b>
                  <span className="ha-note">
                    {remove
                      ? "Nothing else in Home Assistant is touched."
                      : "They stay in Home Assistant, and the cameras keep showing live video there."}
                  </span>
                </span>
              </label>
            ) : (
              <p className="ha-dialog-text">
                The cameras stay in Home Assistant. To have TailCam remove them, connect again first.
              </p>
            )}
          </>
        }
      />
    </>
  );
}

function route(link: HomeAssistantLink): string {
  switch (link.route) {
    case "this_computer":
      return "Straight from this computer";
    case "tailscale":
      return "Over Tailscale";
    case "local_network":
      return `Over your local network, port ${link.feed_port}, with a password`;
    default:
      return "";
  }
}

function Connected({ link, mqtt }: { link: HomeAssistantLink; mqtt: boolean }) {
  const checked = link.last_sync ? Date.parse(link.last_sync) / 1000 : NaN;
  const ids = link.cameras.map((c) => c.camera_id);
  const unwatched = (useCameras().data ?? []).filter(
    (c) => !c.proxy_prefix && !c.motion_enabled && ids.includes(c.id),
  );
  return (
    <>
      {link.home && (
        <Server server={link.home}>
          <span className="badge badge-ok">Connected</span>
        </Server>
      )}
      {link.problem && <p className="ha-problem"><Say text={link.problem} /></p>}
      <div className="ha-facts">
        {link.route && (
          <div className="kv"><span className="kv-k">Live video</span><span className="kv-v">{route(link)}</span></div>
        )}
        <div className="kv">
          <span className="kv-k">Sensors</span>
          <span className="kv-v">
            {link.sensors ? "Motion and online, for every camera" : mqtt ? "Through your MQTT broker" : "Not there yet"}
          </span>
        </div>
        {!Number.isNaN(checked) && (
          <div className="kv"><span className="kv-k">Last checked</span><span className="kv-v">{fmtAgo(checked)}</span></div>
        )}
      </div>
      {(link.sensors || mqtt) && unwatched.length > 0 && (
        <p className="ha-note">
          Motion detection is off for{" "}
          {unwatched.map((c, i) => (
            <Fragment key={c.id}>{i > 0 && ", "}<Link to={cameraPath(c)}>{c.name}</Link></Fragment>
          ))}
          . To make the motion {unwatched.length === 1 ? "sensor" : "sensors"} work, switch it on there
          under <b>Controls</b>.
        </p>
      )}
      <Cameras link={link} sensorsMissing={!link.sensors && !mqtt && !link.problem && link.cameras.length > 0} />
      <div className="notif-actions ha-actions">
        {link.home && (
          <a className="btn btn-outline btn-md" href={link.home.url} target="_blank" rel="noreferrer noopener">
            Open Home Assistant
          </a>
        )}
        <Disconnect home={link.home} />
      </div>
    </>
  );
}

function LinkView({ link, mqtt }: { link: HomeAssistantLink; mqtt: boolean }) {
  const sync = useSyncHomeAssistant();
  const find = useFindHomeAssistant();
  const toast = useToast();
  const [address, setAddress] = useState("");
  const name = link.home?.name || "Home Assistant";
  const others = link.found.filter((s) => s.url !== link.home?.url);

  // What the last search had to say. It belongs next to the search buttons.
  let said = "";
  if (find.isError) said = reason(find.error, "The search failed. Try again.");
  else if (find.data && !link.home) said = find.data.link.problem;
  if (!said && find.isSuccess && others.length === 0)
    said = find.variables.url
      ? `No Home Assistant answers at ${find.variables.url}. Check the address, and that Home Assistant is running.`
      : "Still nothing. Check that Home Assistant is running and on the same network, or type its address.";
  const problem = link.problem === said ? "" : link.problem;

  const tools = <FindTools find={find} said={said} address={address} onAddress={setAddress} />;
  const list = (
    <div className="ha-list">
      {others.map((s) => <Server key={s.id} server={s}><ConnectButton url={s.url} /></Server>)}
    </div>
  );

  // Keep the search tools on screen while a search from them is running.
  switch (link.state === "searching" && find.isPending ? "not_found" : link.state) {
    case "searching":
      return (
        <p className="ha-wait" role="status">
          <Spinner size={16} /> Looking for Home Assistant on your network…
        </p>
      );

    case "not_found":
      return (
        <>
          <p className="ais-intro" role="status">
            {link.auto_search === false
              ? "TailCam does not look for Home Assistant by itself, because that is switched off. Press Search harder, or type its address."
              : "No Home Assistant found on your network yet. TailCam keeps looking. If you know its address, type it here."}
          </p>
          {problem && <p className="ha-problem"><Say text={problem} /></p>}
          {tools}
        </>
      );

    case "found":
      return (
        <>
          <p className="ais-intro">
            {others.length === 1 ? "TailCam found it on your network." : "TailCam found these on your network."}{" "}
            Press Connect, then approve TailCam on the page Home Assistant opens. TailCam adds every
            camera with live video, plus a motion and an online sensor for each.
          </p>
          {problem && <p className="ha-problem" role="alert"><Say text={problem} /></p>}
          {list}
          <p className="ha-note">
            Use an administrator account, and do this on the same network as Home Assistant.
          </p>
          <details className="ha-more">
            <summary>Not the right one?</summary>
            {tools}
          </details>
        </>
      );

    case "connecting":
      return (
        <>
          {link.home && <Server server={link.home}><span className="badge badge-warn">Connecting</span></Server>}
          <p className="ha-wait" role="status">
            <Spinner size={16} /> Adding your cameras to {name}…
          </p>
          {problem && <p className="ha-problem"><Say text={problem} /></p>}
          {link.cameras.length > 0 && <Cameras link={link} />}
          <div className="notif-actions ha-actions"><Disconnect home={link.home} /></div>
        </>
      );

    case "connected":
      return <Connected link={link} mqtt={mqtt} />;

    case "needs_approval":
      return (
        <>
          {link.home && <Server server={link.home}><span className="badge badge-warn">Needs approval</span></Server>}
          <p className="ha-problem" role="alert">
            <Say text={problem || `${name} no longer accepts TailCam. Press Connect again.`} />
          </p>
          <div className="notif-actions ha-actions">
            {link.home && <ConnectButton url={link.home.url} label="Connect again" />}
            <Disconnect home={link.home} canRemove={false} />
          </div>
        </>
      );

    case "unreachable":
      return (
        <>
          {link.home && <Server server={link.home}><span className="badge badge-err">No answer</span></Server>}
          <p className="ha-problem" role="status">
            <Say text={problem || `${name} is not answering. TailCam keeps trying.`} />
          </p>
          <div className="notif-actions ha-actions">
            <Button
              variant="outline"
              disabled={sync.isPending}
              onClick={() =>
                sync.mutate({}, { onError: (e) => toast.err(reason(e, "Still no answer")) })
              }
            >
              {sync.isPending ? "Trying…" : "Try now"}
            </Button>
            <Disconnect home={link.home} />
          </div>
          <details className="ha-more" open={others.length > 0}>
            <summary>Did its address change?</summary>
            {tools}
            {others.length > 0 && list}
          </details>
        </>
      );
  }
}

/** By hand: stream addresses, YAML, and an MQTT broker of your own. */
function Advanced({ ha }: { ha: HomeAssistantStatus }) {
  const update = useUpdateHomeAssistant();
  const toast = useToast();
  const copy = useCopy();

  const stored = {
    mqtt_host: ha.mqtt_host,
    mqtt_port: ha.mqtt_port,
    mqtt_username: ha.mqtt_username,
    mqtt_password: "",
    mqtt_tls: ha.mqtt_tls,
    publish_motion: ha.publish_motion,
    publish_status: ha.publish_status,
  };
  const [form, setForm] = useState(stored);
  const [dirty, setDirty] = useState(false);
  useEffect(() => {
    if (!dirty) setForm(stored);
  }, [ha, dirty]);

  const set = (patch: Partial<typeof form>) => {
    setForm((f) => ({ ...f, ...patch }));
    setDirty(true);
  };
  const save = async () => {
    try {
      // Omit the password unless the user typed one — the field shows
      // "(unchanged)" and sending "" would erase the stored password.
      const { mqtt_password, ...rest } = form;
      await update.mutateAsync(mqtt_password ? { ...rest, mqtt_password } : rest);
      setDirty(false);
      toast.ok("MQTT settings saved");
    } catch {
      toast.err("Could not save the MQTT settings");
    }
  };

  return (
    <details className="ha-more">
      <summary>Advanced: add cameras by hand, or use MQTT</summary>
      <p className="ha-note">You need neither of these if you use Connect. Using both adds things twice.</p>

      <div className="notif-row">
        <span className="microlabel">Camera addresses</span>
        <div className="intg-cams-list">
          {ha.cameras.map((c) => (
            <div key={c.camera_id} className="intg-url-row">
              <span className="intg-url-name">{c.name}</span>
              <button className="intg-url" onClick={() => copy(c.mjpeg_url, "Stream URL")}>
                <IconCopy size={13} /> stream
              </button>
              <button className="intg-url" onClick={() => copy(c.still_image_url, "Snapshot URL")}>
                <IconCopy size={13} /> snapshot
              </button>
            </div>
          ))}
          {ha.cameras.length === 0 && <span className="ha-note">No cameras detected yet.</span>}
        </div>
        <div>
          <Button variant="outline" size="sm" icon={<IconCopy size={14} />} onClick={() => copy(ha.yaml, "YAML")}>
            Copy configuration.yaml
          </Button>
        </div>
      </div>

      <div className="notif-row">
        <span className="notif-trig">
          <Toggle
            checked={ha.enabled}
            label="Your own MQTT broker"
            disabled={update.isPending}
            onChange={(enabled) => update.mutate({ enabled })}
          />
          <span>Your own MQTT broker</span>
          {ha.enabled && ha.mqtt_configured && (
            <span className={`ais-badge ${ha.mqtt_connected ? "ok" : "warn"}`}>
              {ha.mqtt_connected ? "connected" : "not connected"}
            </span>
          )}
        </span>
        {!ha.mqtt_available && (
          <span className="intg-hint">
            The MQTT part of TailCam is missing. Run the TailCam installer again on this computer.
          </span>
        )}
      </div>
      {ha.enabled && (
        <>
          <div className="notif-grid">
            <label className="tl-field">
              <span className="microlabel">Broker address</span>
              <input className="tl-input" value={form.mqtt_host} placeholder="homeassistant.local"
                onChange={(e) => set({ mqtt_host: e.target.value })} />
            </label>
            <label className="tl-field">
              <span className="microlabel">Port</span>
              <input className="tl-input" type="number" value={form.mqtt_port}
                onChange={(e) => set({ mqtt_port: parseInt(e.target.value) || 1883 })} />
            </label>
            <label className="tl-field">
              <span className="microlabel">Username</span>
              <input className="tl-input" value={form.mqtt_username}
                onChange={(e) => set({ mqtt_username: e.target.value })} />
            </label>
            <label className="tl-field">
              <span className="microlabel">Password</span>
              <input className="tl-input" type="password" value={form.mqtt_password} placeholder="(unchanged)"
                onChange={(e) => set({ mqtt_password: e.target.value })} />
            </label>
          </div>
          <div className="notif-row notif-trigs ha-row">
            <span className="notif-trig">
              <Toggle checked={form.mqtt_tls} label="TLS" onChange={(v) => set({ mqtt_tls: v })} />
              <span>TLS</span>
            </span>
            <span className="notif-trig">
              <Toggle checked={form.publish_motion} label="Motion" onChange={(v) => set({ publish_motion: v })} />
              <span>Publish motion</span>
            </span>
            <span className="notif-trig">
              <Toggle checked={form.publish_status} label="Online" onChange={(v) => set({ publish_status: v })} />
              <span>Publish online</span>
            </span>
          </div>
          <div className="notif-actions">
            <Button variant="primary" disabled={!dirty || update.isPending} onClick={save}>
              {update.isPending ? "Saving…" : "Save MQTT"}
            </Button>
          </div>
        </>
      )}
    </details>
  );
}

export function HomeAssistantCard({ ha }: { ha: HomeAssistantStatus }) {
  const peers = (useHosts().data ?? []).some((h) => h.kind === "peer");
  return (
    <section className="panel notif-panel" aria-label="Home Assistant">
      <div className="panel-title"><IconHome size={16} /> Home Assistant</div>
      <LinkView link={ha.link} mqtt={ha.enabled && ha.mqtt_connected} />
      {peers && (
        <p className="ha-note">
          This covers the cameras on this computer. Your other TailCam computers connect from
          their own dashboards.
        </p>
      )}
      <Advanced ha={ha} />
    </section>
  );
}
