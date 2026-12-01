import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { useLocation, useNavigate } from "react-router-dom";

import { useCameras, useNativeServer, useSystem, useUpdate } from "../api/hooks";
import { BootOverlay } from "../components/BootOverlay";
import { CommandPalette } from "../components/CommandPalette";
import { VideoWall } from "../components/VideoWall";
import { fmtBytes } from "../lib/format";
import {
  IconAi,
  IconBook,
  IconChip,
  IconChevL,
  IconChevR,
  IconFilm,
  IconGrid,
  IconHdd,
  IconMore,
  IconServer,
  IconMotion,
  IconPerson,
  IconSearch,
  IconSettings,
  IconTimelapse,
  IconWall,
  Logo,
  type IconProps,
} from "../icons";

// `native` marks a screen only a 2.x server can fill; it is left out on 1.x.
const NAV: { to: string; label: string; icon: (p: IconProps) => JSX.Element; key: string; native?: boolean }[] = [
  { to: "/", label: "Cameras", icon: IconGrid, key: "1" },
  { to: "/gallery", label: "Gallery", icon: IconFilm, key: "2" },
  { to: "/events", label: "Events", icon: IconMotion, key: "3" },
  // AI, Training, and Models are one subject — one destination (with tabs).
  { to: "/ai", label: "AI Studio", icon: IconAi, key: "4" },
  { to: "/people", label: "People", icon: IconPerson, key: "P", native: true },
  { to: "/timelapse", label: "Timelapse", icon: IconTimelapse, key: "5" },
  { to: "/storage", label: "Storage", icon: IconHdd, key: "0" },
  { to: "/plugins", label: "Plugins", icon: IconChip, key: "6" },
  { to: "/agents", label: "MCP", icon: IconServer, key: "7" },
  { to: "/settings", label: "Settings", icon: IconSettings, key: "8" },
  { to: "/docs", label: "Docs", icon: IconBook, key: "9" },
];

// Mobile bottom bar shows the primary destinations; the rest live in a "More"
// sheet so the bar stays uncluttered and evenly spaced.
const PRIMARY_NAV = NAV.slice(0, 4);

const isActive = (path: string, to: string) =>
  to === "/" ? path === "/" || path.startsWith("/camera/") : path.startsWith(to);

/** Dispatch from anywhere (dashboard button, palette) to open the video wall. */
export const openVideoWall = () => window.dispatchEvent(new CustomEvent("tailcam:wall"));

function Clock() {
  const [now, setNow] = useState(() => new Date());
  useEffect(() => {
    const t = setInterval(() => setNow(new Date()), 1000);
    return () => clearInterval(t);
  }, []);
  const p = (n: number) => String(n).padStart(2, "0");
  return <>{`${p(now.getHours())}:${p(now.getMinutes())}:${p(now.getSeconds())}`}</>;
}

function TopTelemetry() {
  const navigate = useNavigate();
  const sys = useSystem().data;
  const cameras = useCameras().data ?? [];
  const recCount = cameras.filter((c) => c.recording).length;
  return (
    <div className="tele">
      {recCount > 0 && (
        <>
          <div className="tele-item tele-hide-sm">
            <span className="microlabel">Rec</span>
            <span className="v" style={{ color: "var(--err)" }}>
              <span className="rec-dot" />{recCount}
            </span>
          </div>
          <span className="tele-div tele-hide-sm" />
        </>
      )}
      {sys && (
        <>
          <button className="tele-item tele-hide-sm" onClick={() => navigate("/settings")} title="System & access">
            <span className="microlabel">Tailnet</span>
            <span className="v">
              <span className={`led ${sys.tailscale_running ? "ok" : "err"}`} />
              {sys.host}
            </span>
          </button>
          <span className="tele-div tele-hide-sm" />
          <div className="tele-item tele-hide-sm">
            <span className="microlabel">Storage</span>
            <span className="v">{fmtBytes(sys.media_bytes)}</span>
          </div>
          <span className="tele-div tele-hide-sm" />
        </>
      )}
      <div className="tele-item tele-clock">
        <span className="microlabel">Local</span>
        <span className="v"><Clock /></span>
      </div>
    </div>
  );
}

function UpdateBanner() {
  const upd = useUpdate().data;
  if (!upd?.available) return null;
  return (
    <div className="update-banner" role="status">
      Update available: {upd.current} → {upd.latest}. Run <code className="mono">tailcam update</code> on this device.
    </div>
  );
}

function ConnectionBanner() {
  const q = useCameras();
  if (!q.isError) return null;
  return (
    <div className="conn-banner" role="status">
      <span className="conn-dot" /> Connection lost — reconnecting…
    </div>
  );
}

function Brand({ onClick, mobile = false }: { onClick: () => void; mobile?: boolean }) {
  return (
    <button className={`brand ${mobile ? "brand-mobile" : ""}`} onClick={onClick} aria-label="TailCam home">
      <Logo size={mobile ? 24 : 30} />
      <span className="brand-text">
        <span className="brand-name">Tail<b>Cam</b></span>
        {!mobile && <span className="brand-sub">Tailnet Camera Grid</span>}
      </span>
    </button>
  );
}

export function AppShell({ children }: { children: ReactNode }) {
  const navigate = useNavigate();
  const path = useLocation().pathname;
  const sys = useSystem().data;
  const native = useNativeServer();
  const shown = useMemo(() => NAV.filter((n) => !n.native || native), [native]);
  const overflow = shown.filter((n) => !PRIMARY_NAV.includes(n));
  const [palOpen, setPalOpen] = useState(false);
  const [wallOpen, setWallOpen] = useState(false);
  const [moreOpen, setMoreOpen] = useState(false);
  const [collapsed, setCollapsed] = useState(() => {
    try { return localStorage.getItem("tailcam.nav") === "collapsed"; } catch { return false; }
  });
  const toggleNav = () => {
    setCollapsed((c) => {
      try { localStorage.setItem("tailcam.nav", c ? "expanded" : "collapsed"); } catch { /* ignore */ }
      return !c;
    });
  };

  // Open the wall from anywhere (dashboard button, command palette, "w").
  useEffect(() => {
    const open = () => setWallOpen(true);
    window.addEventListener("tailcam:wall", open);
    return () => window.removeEventListener("tailcam:wall", open);
  }, []);

  // Global keyboard shortcuts.
  const onKey = useCallback(
    (e: KeyboardEvent) => {
      const tag = ((e.target as HTMLElement)?.tagName || "").toLowerCase();
      const typing =
        tag === "input" || tag === "textarea" || tag === "select" || (e.target as HTMLElement)?.isContentEditable;
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setPalOpen((o) => !o);
        return;
      }
      if (typing || e.metaKey || e.ctrlKey || e.altKey) return;
      const nav = shown.find((n) => n.key.toLowerCase() === e.key.toLowerCase());
      if (nav) navigate(nav.to);
      if (e.key.toLowerCase() === "w") setWallOpen(true);
    },
    [navigate, shown],
  );
  useEffect(() => {
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [onKey]);

  return (
    // .app-frame is the named CSS container ("appframe") that every desktop
    // @container rule (side rail, activity feed, grid columns) is gated on.
    <div className="app-frame">
      <div className="shell">
      <aside className={`sidebar ${collapsed ? "is-collapsed" : ""}`}>
        <Brand onClick={() => navigate("/")} />
        <nav className="side-nav">
          {shown.map((n) => {
            const Ic = n.icon;
            const active = isActive(path, n.to);
            return (
              <button
                key={n.to}
                className={`side-link ${active ? "is-on" : ""}`}
                onClick={() => navigate(n.to)}
                aria-current={active ? "page" : undefined}
                title={`${n.label} (${n.key})`}
              >
                <Ic size={19} /><span>{n.label}</span><span className="navkey">{n.key}</span>
              </button>
            );
          })}
        </nav>
        <div className="side-mid">
          <button className="side-link" onClick={() => setWallOpen(true)} title="Video wall (W)">
            <IconWall size={19} /><span>Video wall</span><span className="navkey">W</span>
          </button>
        </div>
        <button
          className="collapse-btn"
          onClick={toggleNav}
          title={collapsed ? "Expand navigation" : "Collapse navigation"}
          aria-expanded={!collapsed}
        >
          {collapsed ? <IconChevR size={16} /> : <IconChevL size={16} />}<span>Collapse</span>
        </button>
        <div className="side-foot">
          <div className="side-foot-row">
            <span className={`led ${sys?.tailscale_running ? "ok" : "err"}`} />
            <span>tailnet</span>
            <span className="grow" />
            <span className="val">{sys?.host ?? "—"}</span>
          </div>
          <div className="side-foot-row">
            <span>TailCam</span>
            <span className="grow" />
            <span className="val">v{sys?.version ?? "—"}</span>
          </div>
        </div>
      </aside>

      <div className="main">
        <header className="topbar">
          <Brand onClick={() => navigate("/")} mobile />
          <button className="palette-btn" onClick={() => setPalOpen(true)} aria-label="Open command palette">
            <IconSearch size={13} />
            <span className="palette-btn-label">Search</span>
            <span className="navkey">⌘K</span>
          </button>
          <span className="topbar-spacer" />
          <TopTelemetry />
        </header>
        <ConnectionBanner />
        <UpdateBanner />
        <main className="content">{children}</main>
      </div>

      <nav className="tabbar" aria-label="Primary">
        {PRIMARY_NAV.map((n) => {
          const Ic = n.icon;
          const active = isActive(path, n.to);
          return (
            <button key={n.to} className={`tab ${active ? "is-on" : ""}`} onClick={() => navigate(n.to)} aria-current={active ? "page" : undefined}>
              <span className="tab-ico"><Ic size={21} /></span><span>{n.label}</span>
            </button>
          );
        })}
        <button
          className={`tab ${overflow.some((n) => isActive(path, n.to)) ? "is-on" : ""}`}
          onClick={() => setMoreOpen(true)}
          aria-haspopup="dialog"
          aria-expanded={moreOpen}
        >
          <span className="tab-ico"><IconMore size={21} /></span><span>More</span>
        </button>
      </nav>

        {moreOpen && (
          <div className="navsheet-root" role="dialog" aria-label="More navigation" onClick={() => setMoreOpen(false)}>
            <div className="navsheet-backdrop" />
            <div className="navsheet" onClick={(e) => e.stopPropagation()}>
              <div className="navsheet-grab" />
              <div className="navsheet-title">More</div>
              <div className="navsheet-grid">
                {overflow.map((n) => {
                  const Ic = n.icon;
                  const active = isActive(path, n.to);
                  return (
                    <button
                      key={n.to}
                      className={`navsheet-link ${active ? "is-on" : ""}`}
                      onClick={() => { navigate(n.to); setMoreOpen(false); }}
                    >
                      <Ic size={21} /><span>{n.label}</span>
                    </button>
                  );
                })}
                <button className="navsheet-link" onClick={() => { setWallOpen(true); setMoreOpen(false); }}>
                  <IconWall size={21} /><span>Video wall</span>
                </button>
              </div>
              <div className="navsheet-foot">
                <span className={`led ${sys?.tailscale_running ? "ok" : "err"}`} />
                <span>{sys?.host ?? "—"}</span>
                <span className="grow" />
                <span>TailCam v{sys?.version ?? "—"}</span>
              </div>
            </div>
          </div>
        )}

        <CommandPalette open={palOpen} onClose={() => setPalOpen(false)} onOpenWall={() => setWallOpen(true)} />
        {wallOpen && <VideoWall onClose={() => setWallOpen(false)} />}
        <BootOverlay />
      </div>
    </div>
  );
}
