import { useNavigate } from "react-router-dom";

import { useCameras, useEvents, useHosts, useRefreshCameras, useRestoreHidden, useSystem } from "../api/hooks";
import { openVideoWall } from "../app/AppShell";
import { ActivityFeed } from "../components/ActivityFeed";
import { CameraTile } from "../components/CameraTile";
import { HomeAssistantBanner } from "../components/HomeAssistantBanner";
import { Button } from "../components/ui";
import { useToast } from "../components/toast";
import { IconCamera, IconFps, IconRefresh, IconServer, IconWall } from "../icons";
import { fmtBytes } from "../lib/format";
import { cameraPath } from "../lib/nav";
import type { CameraInfo, HostInfo } from "../types";

function StatStrip() {
  const cameras = useCameras().data ?? [];
  const system = useSystem().data;
  const events = useEvents({ limit: 200 }).data ?? [];

  const online = cameras.filter((c) => c.status !== "offline").length;
  const recording = cameras.filter((c) => c.recording).length;
  const dayAgo = Date.now() / 1000 - 86400;
  const ev24 = events.filter((e) => e.start_ts > dayAgo).length;

  return (
    <div className="statstrip">
      <div className="stat">
        <span className="microlabel">Cameras</span>
        <span className="stat-v"><span className="up">{online}</span><small>/ {cameras.length} online</small></span>
      </div>
      <div className="stat">
        <span className="microlabel">Recording</span>
        <span className="stat-v">{recording}<small>active</small></span>
        {recording > 0 && <span className="led err blink stat-led" />}
      </div>
      <div className="stat">
        <span className="microlabel">Events · 24h</span>
        <span className="stat-v">{ev24}<small>motion</small></span>
      </div>
      <div className="stat">
        <span className="microlabel">Storage</span>
        <span className="stat-v">{system ? fmtBytes(system.media_bytes) : "—"}<small>local</small></span>
      </div>
    </div>
  );
}

export function Dashboard() {
  const navigate = useNavigate();
  const toast = useToast();
  const camerasQ = useCameras();
  const system = useSystem().data;
  const restoreHidden = useRestoreHidden();
  const hostsQ = useHosts();
  const refresh = useRefreshCameras();

  const cameras = camerasQ.data ?? [];
  const hosts = hostsQ.data ?? [];
  const online = cameras.filter((c) => c.status === "online").length;
  const captureDisabled = Array.isArray(system?.node_roles) && !system.node_roles.includes("capture");

  const doRefresh = async () => {
    try {
      await refresh.mutateAsync();
      toast.ok(captureDisabled ? "Fleet refreshed" : "Devices re-scanned");
    } catch {
      toast.err(captureDisabled ? "Fleet refresh failed" : "Re-scan failed");
    }
  };

  if (camerasQ.isLoading) {
    return (
      <div className="screen">
        <div className="grid" data-tile="cinematic">
          {[0, 1, 2, 3].map((i) => (
            <div key={i} className="tile tile-skeleton" />
          ))}
        </div>
      </div>
    );
  }

  if (camerasQ.isError && cameras.length === 0) {
    return (
      <div className="screen">
        <div className="empty">
          <div className="empty-ic"><IconCamera size={40} /></div>
          <div className="empty-title">Can't reach TailCam</div>
          <div className="empty-sub">
            The server isn't responding. Check that TailCam is running and you're connected to your tailnet.
          </div>
          <Button variant="primary" icon={<IconRefresh size={16} />} onClick={() => camerasQ.refetch()}>
            Retry
          </Button>
        </div>
      </div>
    );
  }

  // Group cameras by host, ordered local-first using the hosts list. The
  // cameras and hosts queries poll independently, so a host that only the
  // cameras list knows about yet (hosts lagging, or not loaded) still gets a
  // section — otherwise its tiles would silently vanish.
  const byHost = (h: string) => cameras.filter((c) => c.host === h);
  const known = new Set(hosts.map((h) => h.host));
  const extra: HostInfo[] = [];
  for (const c of cameras) {
    if (known.has(c.host)) continue;
    known.add(c.host);
    const local = c.proxy_prefix === "";
    extra.push({
      host: c.host,
      node_key: local ? "local" : c.proxy_prefix.replace(/^\/proxy\//, ""),
      kind: local ? "local" : "peer",
      online: true,
      version: null,
      camera_count: byHost(c.host).length,
      proxy_prefix: c.proxy_prefix,
    });
  }
  const orderedHosts: HostInfo[] = [
    ...hosts,
    ...extra.filter((h) => h.kind === "local"),
    ...extra.filter((h) => h.kind !== "local"),
  ];
  const multiHost = orderedHosts.length > 1;

  return (
    <div className="screen">
      <div className="screen-head">
        <div>
          <div className="kicker"><span className="kicker-rule" /><span className="microlabel lit">Grid Overview</span></div>
          <h1 className="screen-title">Cameras</h1>
          <p className="screen-sub">
            {cameras.length} camera{cameras.length !== 1 ? "s" : ""}
            {multiHost ? ` across ${orderedHosts.length} devices` : ""} ·{" "}
            <span style={{ color: "var(--ok)" }}>{online} online</span>
            <span className="bw-note" title="Grid tiles request a low-bandwidth stream (8 fps, 480px) and pause when off-screen or the tab is hidden.">
              <IconFps size={13} /> low-bandwidth grid
            </span>
            {camerasQ.isFetching && <span className="updating"> · updating…</span>}
          </p>
        </div>
        <div className="head-actions">
          {system && system.hidden_count > 0 && !captureDisabled && (
            <Button
              variant="ghost"
              onClick={async () => {
                try {
                  await restoreHidden.mutateAsync();
                  toast.ok("Hidden cameras restored");
                } catch {
                  toast.err("Restore failed");
                }
              }}
              disabled={restoreHidden.isPending}
            >
              Restore hidden ({system.hidden_count})
            </Button>
          )}
          <Button variant="outline" icon={<IconWall size={15} />} onClick={openVideoWall}>
            Video wall
          </Button>
          <Button
            variant="ghost"
            icon={<IconRefresh size={16} className={refresh.isPending ? "spin" : ""} />}
            onClick={doRefresh}
            disabled={refresh.isPending}
          >
            {refresh.isPending ? (captureDisabled ? "Refreshing…" : "Scanning…") : (captureDisabled ? "Refresh fleet" : "Re-scan")}
          </Button>
        </div>
      </div>

      <HomeAssistantBanner />
      <StatStrip />

      {cameras.length === 0 ? (
        <div className="empty">
          <div className="empty-ic"><IconCamera size={40} /></div>
          <div className="empty-title">{captureDisabled ? "This device does not capture cameras" : "No cameras found"}</div>
          <div className="empty-sub">
            {captureDisabled
              ? "Camera capture is off here. Cameras from other TailCam devices appear when those devices are connected. Change this device’s purpose in Settings to capture locally."
              : "Plug in a USB camera on any TailCam device on your tailnet, then re-scan."}
          </div>
          <Button variant="primary" icon={<IconRefresh size={16} />} disabled={refresh.isPending} onClick={doRefresh}>{captureDisabled ? "Refresh fleet" : "Refresh devices"}</Button>
          {captureDisabled && <Button onClick={() => navigate("/settings")}>Node purpose settings</Button>}
        </div>
      ) : (
        <div className="dash-cols has-feed">
          <div>
            {orderedHosts.map((h) => {
              const cams = byHost(h.host);
              if (!cams.length && h.online) return null;
              const liveCount = cams.filter((c) => c.status === "online").length;
              return (
                <section key={h.host} className="host-group">
                  {multiHost && (
                    <header className="host-head">
                      <span className="host-name">
                        <IconServer size={13} /> {h.host}
                        {h.kind === "local" && <span className="host-tag">local</span>}
                      </span>
                      <span className="host-rule" />
                      <span className={`host-status ${h.online && liveCount ? "ok" : "off"}`}>
                        <span className={`led ${h.online && liveCount ? "ok" : "err"}`} />
                        {h.online ? `${liveCount}/${cams.length} online` : "node offline"}
                      </span>
                    </header>
                  )}
                  <div className="grid" data-tile="cinematic">
                    {cams.map((c: CameraInfo) => (
                      <CameraTile key={`${c.host}/${c.id}`} cam={c} onOpen={() => navigate(cameraPath(c))} />
                    ))}
                  </div>
                </section>
              );
            })}
          </div>
          <ActivityFeed />
        </div>
      )}
    </div>
  );
}
