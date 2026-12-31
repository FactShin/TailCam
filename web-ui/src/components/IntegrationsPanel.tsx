import { useEffect, useRef } from "react";
import { useLocation, useNavigate } from "react-router-dom";

import { useIntegrations, useSystem } from "../api/hooks";
import { IconDevice, IconHome } from "../icons";
import { HomeAssistantCard } from "./HomeAssistantCard";
import { HomeKitCard } from "./HomeKitCard";
import { useToast } from "./toast";

export function IntegrationsPanel() {
  const data = useIntegrations().data;
  const roles = useSystem().data?.node_roles;
  const { hash, search } = useLocation();
  const navigate = useNavigate();
  const toast = useToast();
  const panel = useRef<HTMLDivElement>(null);
  const loaded = !!data;

  // Home Assistant's approval page and the camera page's banner land here.
  useEffect(() => {
    if (loaded && hash === "#integrations") panel.current?.scrollIntoView({ block: "start" });
  }, [loaded, hash]);

  useEffect(() => {
    const result = new URLSearchParams(search).get("homeassistant");
    if (!loaded || !result) return;
    if (result === "connected") toast.ok("Home Assistant connected");
    else toast.err("Home Assistant was not connected", { duration: 7000 });
    navigate("/settings#integrations", { replace: true });
  }, [loaded, search]);

  if (!data) return null;
  return (
    <div className="intg-wrap" id="integrations" ref={panel}>
      <div className="intg-head">
        <IconDevice size={16} /> Integrations
      </div>
      {Array.isArray(roles) && !roles.includes("capture") ? (
        <section className="panel notif-panel" aria-label="Home Assistant and HomeKit">
          <div className="panel-title"><IconHome size={16} /> Home Assistant and HomeKit</div>
          <p className="ais-intro">
            Camera capture is off on this computer, so there is nothing to share from here. Open
            the dashboard of the TailCam computer that has the cameras, and connect there.
          </p>
        </section>
      ) : (
        <>
          <HomeAssistantCard ha={data.homeassistant} />
          <HomeKitCard hk={data.homekit} />
        </>
      )}
    </div>
  );
}
