import { useState } from "react";
import { useNavigate } from "react-router-dom";

import { useConnectHomeAssistant, useIntegrations } from "../api/hooks";
import { IconClose, IconHome } from "../icons";
import { useToast } from "./toast";
import { Button } from "./ui";

const KEY = "tailcam.ha-banner";
const SETTINGS = "/settings#integrations";

export function dismissHomeAssistantBanner() {
  try { localStorage.setItem(KEY, "dismissed"); } catch { /* ignore */ }
}

/** One quiet line on the camera page when a Home Assistant is waiting to be
 * connected. Closing it is for good. */
export function HomeAssistantBanner() {
  const navigate = useNavigate();
  const toast = useToast();
  const connect = useConnectHomeAssistant();
  const [dismissed, setDismissed] = useState(() => {
    try { return localStorage.getItem(KEY) !== null; } catch { return false; }
  });
  const ha = useIntegrations({ enabled: !dismissed, idleMs: 60000 }).data?.homeassistant;

  if (dismissed || !ha || ha.link.state !== "found" || ha.cameras.length === 0) return null;
  const only = ha.link.found.length === 1 ? ha.link.found[0] : null;

  const go = () => {
    if (!only) return navigate(SETTINGS);
    connect.mutate(only.url, {
      onError: (e) => {
        toast.err(e.message || "Could not reach Home Assistant", { duration: 7000 });
        navigate(SETTINGS);
      },
    });
  };
  const close = () => {
    dismissHomeAssistantBanner();
    setDismissed(true);
  };

  return (
    <aside className="ha-banner rise" aria-label="Home Assistant found">
      <span className="plug-ic"><IconHome size={18} /></span>
      <div className="ha-banner-text">
        <b>Home Assistant found</b>
        <span>
          {only ? `Connect ${only.name || "it"} and your cameras show up there, live.` : "Pick which one should show your cameras."}
        </span>
      </div>
      <Button variant="primary" size="sm" disabled={connect.isPending} onClick={go}>
        {connect.isPending ? "Opening…" : only ? "Connect" : "Choose"}
      </Button>
      <button className="ha-banner-x" aria-label="Don't show this again" title="Don't show this again" onClick={close}>
        <IconClose size={15} />
      </button>
    </aside>
  );
}
