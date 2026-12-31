import { createServer, type Server } from "node:http";
import { expect, test, type Page, type TestInfo } from "@playwright/test";
import type { CameraInfo, HomeAssistantLink, HomeAssistantStatus, HomeKitStatus, IntegrationsInfo } from "../src/types";

// Stands in for TailCam and for Home Assistant's own approval page. Real HTTP,
// so the trip away from the dashboard and back passes the service worker too.
const APP = "http://127.0.0.1:4173";
const FIXTURE = "http://127.0.0.1:4174";
const HOME = { name: "Lake House", url: "http://192.168.1.20:8123", version: "2026.12.4" };
const CAMERAS = [
  { camera_id: "/dev/video0", name: "Front door" },
  { camera_id: "/dev/video2", name: "Back garden" },
];
const QR = '<svg xmlns="http://www.w3.org/2000/svg" height="116" width="116"><path d="M8 8h100v100H8z"/></svg>';

let backend: Server;
let info: IntegrationsInfo;
let nodeRoles: string[];
let connectError: string;
let approve: boolean;
let afterFind: Partial<HomeAssistantLink>;
let cameras: Partial<CameraInfo>[];
let finishFind: Promise<void> | undefined;
let requests: { path: string; method: string; body: any }[];

const setLink = (patch: Partial<HomeAssistantLink>) => {
  info.homeassistant.link = { ...info.homeassistant.link, ...patch };
};
const found = (...homes: (typeof HOME)[]) =>
  setLink({ state: "found", found: homes.map((h) => ({ ...h, id: h.url })) });
const connected = (patch: Partial<HomeAssistantLink> = {}) =>
  setLink({
    state: "connected", home: HOME, found: [], problem: "", route: "local_network", sensors: true,
    last_sync: new Date(Date.now() - 120_000).toISOString(),
    cameras: CAMERAS.map((c) => ({ ...c, state: "added" as const, problem: "" })),
    ...patch,
  });
const sent = (action: string) =>
  requests.filter((r) => r.method === "POST" && r.path === `/api/integrations/homeassistant/${action}`).map((r) => r.body);

test.beforeAll(async () => {
  backend = createServer(async (req, res) => {
    const url = new URL(req.url!, FIXTURE);
    let raw = "";
    for await (const chunk of req) raw += chunk;
    const body = raw ? JSON.parse(raw) : undefined;
    const path = url.pathname;
    requests.push({ path, method: req.method!, body });
    res.setHeader("Cache-Control", "no-store");
    const send = (data: unknown, status = 200) => {
      res.setHeader("Content-Type", "application/json");
      res.writeHead(status).end(JSON.stringify(data));
    };
    const redirect = (to: string) => res.writeHead(303, { Location: to }).end();

    if (path === "/auth/authorize") {
      const back = url.searchParams.get("redirect_uri")!;
      const state = url.searchParams.get("state")!;
      res.setHeader("Content-Type", "text/html");
      res.end(`<title>Home Assistant</title><a href="${back}?state=${state}&code=once">Allow TailCam</a>`);
      return;
    }
    if (path === "/api/integrations") return send(info);
    if (path === "/api/integrations/homekit") {
      Object.assign(info.homekit, body);
      return send(info.homekit);
    }
    if (path === "/api/integrations/homekit/reset") {
      info.homekit.paired = false;
      return send(info.homekit);
    }
    if (path === "/api/integrations/homeassistant") {
      const { mqtt_password: _never_returned, ...update } = body;
      Object.assign(info.homeassistant, update);
      return send(info.homeassistant);
    }
    if (path === "/api/integrations/homeassistant/find") {
      if (finishFind) {
        setLink({ state: "searching" });
        await finishFind;
      }
      setLink({ state: "not_found", ...afterFind });
      return send(info.homeassistant);
    }
    if (path === "/api/integrations/homeassistant/connect") {
      if (connectError) return send({ detail: connectError }, 400);
      const query = new URLSearchParams({
        client_id: body.origin, state: "one-time",
        redirect_uri: `${body.origin}/api/integrations/homeassistant/callback`,
      });
      return send({ authorize_url: `${FIXTURE}/auth/authorize?${query}` });
    }
    if (path === "/api/integrations/homeassistant/callback") {
      if (approve) connected();
      else setLink({ problem: "Home Assistant said no. Sign in with an administrator account and approve again." });
      return redirect(`/settings?homeassistant=${approve ? "connected" : "failed"}#integrations`);
    }
    if (path === "/api/integrations/homeassistant/sync") {
      const { link } = info.homeassistant;
      connected({
        cameras: link.cameras.map((c) =>
          c.state === "removed" && !body.restore ? c : { ...c, state: "added", problem: "" }),
      });
      return send(info.homeassistant);
    }
    if (path === "/api/integrations/homeassistant/disconnect") {
      setLink({ home: null, cameras: [], sensors: false, route: "" });
      found(HOME);
      return send(info.homeassistant);
    }
    const fixtures: Record<string, unknown> = {
      "/api/cameras": cameras, "/api/events": [], "/api/media": [],
      "/api/hosts": [{ host: "studio", node_key: "local", kind: "local", online: true, version: "1.11.0", camera_count: 0, proxy_prefix: "" }],
      "/api/update": { current: "1.11.0", latest: "1.11.0", available: false },
      "/api/system": {
        version: "1.11.0", host: "studio", node_id: "fixture", node_name: "Studio", node_roles: nodeRoles,
        tailscale_installed: false, tailscale_running: false, access_url: APP, local_url: APP,
        media_bytes: 0, hidden_count: 0, host_model: "Browser fixture", ram_gb: 8, cpu_count: 4, low_power: false,
      },
    };
    if (path in fixtures) return send(fixtures[path]);
    return send({ detail: "Unavailable in browser fixture" }, 404);
  });
  await new Promise<void>((resolve, reject) => {
    backend.once("error", reject);
    backend.listen(4174, "127.0.0.1", resolve);
  });
});

test.afterAll(async () => {
  await new Promise<void>((resolve, reject) => {
    backend.close((error) => (error ? reject(error) : resolve()));
    backend.closeAllConnections();
  });
});

test.beforeEach(async ({ page }) => {
  requests = [];
  nodeRoles = ["capture", "storage"];
  connectError = "";
  approve = true;
  afterFind = {};
  finishFind = undefined;
  cameras = [];
  const homekit: HomeKitStatus = {
    enabled: true, available: true, ffmpeg_present: true, running: true, paired: false,
    pin: "482-19-365", setup_uri: "X-HM://fixture", setup_qr: QR, bridge_name: "TailCam studio",
    port: 51826, error: "", selected: [], cameras: CAMERAS.map((c) => ({ id: c.camera_id, name: c.name })),
  };
  const homeassistant: HomeAssistantStatus = {
    enabled: false, mqtt_available: true, mqtt_configured: false, mqtt_connected: false,
    mqtt_host: "", mqtt_port: 1883, mqtt_username: "", mqtt_tls: false,
    discovery_prefix: "homeassistant", node_id: "tailcam", publish_motion: true, publish_status: true,
    base_url: APP, yaml: "camera:\n",
    cameras: CAMERAS.map((c) => ({ ...c, mjpeg_url: `${APP}/stream${c.camera_id}.mjpg`, still_image_url: `${APP}/stream${c.camera_id}/snapshot.jpg` })),
    link: {
      state: "not_found", auto_search: true, found: [], home: null, problem: "", route: "", feed_port: 8089,
      sensors: false, last_sync: null, cameras: [],
    },
  };
  info = { homekit, homeassistant };
  await page.addInitScript(() => sessionStorage.setItem("tailcam.booted", "1"));
});

const card = (page: Page) => page.getByRole("region", { name: "Home Assistant", exact: true });
const homekitCard = (page: Page) => page.getByRole("region", { name: "Apple HomeKit", exact: true });
const banner = (page: Page) => page.getByRole("complementary", { name: "Home Assistant found" });

/** Pictures for a person to look at, and proof that nothing sticks out sideways. */
async function shoot(page: Page, info: TestInfo, name: string) {
  for (const [size, width, height] of [["phone", 390, 844], ["desktop", 1280, 900]] as const) {
    await page.setViewportSize({ width, height });
    expect(await page.locator(".content").evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
    await page.locator("#integrations").screenshot({ path: info.outputPath(`${name}-${size}.png`) });
  }
}

test("one Connect press goes to Home Assistant's page and comes back connected", async ({ page }, testInfo) => {
  found(HOME);
  await page.goto("/settings");
  await page.evaluate(() => navigator.serviceWorker.ready);
  await expect(card(page)).toContainText("Lake House");
  await expect(card(page)).toContainText("192.168.1.20:8123 · version 2026.12.4");
  await expect(card(page).getByText("Camera addresses", { exact: true })).toBeHidden();
  await shoot(page, testInfo, "found");

  await card(page).getByRole("button", { name: "Connect", exact: true }).click();
  await page.getByRole("link", { name: "Allow TailCam" }).click();
  await expect(page).toHaveURL(`${APP}/settings#integrations`);
  expect(sent("connect")).toEqual([{ url: HOME.url, origin: APP }]);
  await expect(page.getByText("Home Assistant connected", { exact: true })).toBeVisible();
  await expect(card(page).getByText("Connected", { exact: true })).toBeInViewport();
  const cameras = card(page).getByRole("list", { name: "Cameras in Home Assistant" });
  await expect(cameras.getByRole("listitem")).toHaveCount(2);
  await expect(cameras.getByRole("listitem").first()).toContainText("Front door");
  await expect(cameras.getByRole("listitem").first()).toContainText("In Home Assistant");
  await expect(card(page)).toContainText("Over your local network, port 8089, with a password");
  await expect(card(page)).toContainText("Motion and online, for every camera");
  await expect(card(page)).toContainText("2m ago");
  await expect(card(page).getByRole("link", { name: "Open Home Assistant" })).toHaveAttribute("href", HOME.url);
  await shoot(page, testInfo, "connected");
});

test("a refused approval says why and leaves Connect ready", async ({ page }) => {
  approve = false;
  found(HOME);
  await page.goto("/settings");
  await card(page).getByRole("button", { name: "Connect", exact: true }).click();
  await page.getByRole("link", { name: "Allow TailCam" }).click();
  await expect(page).toHaveURL(`${APP}/settings#integrations`);
  await expect(page.getByText("Home Assistant was not connected", { exact: true })).toBeVisible();
  await expect(card(page).getByRole("alert")).toContainText("Sign in with an administrator account");
  await expect(card(page).getByRole("button", { name: "Connect", exact: true })).toBeEnabled();
});

test("Connect shows the reason when Home Assistant cannot be reached", async ({ page }) => {
  connectError = "Home Assistant did not answer at 192.168.1.20:8123.";
  found(HOME);
  await page.goto("/settings");
  await card(page).getByRole("button", { name: "Connect", exact: true }).click();
  await expect(page.getByText(connectError, { exact: true })).toBeVisible();
  await expect(card(page).getByRole("button", { name: "Connect", exact: true })).toBeEnabled();
});

test("nothing found: search harder, then type the address", async ({ page }, testInfo) => {
  let finish = () => {};
  finishFind = new Promise((resolve) => { finish = resolve; });
  await page.goto("/settings");
  await expect(card(page).getByRole("status")).toContainText("No Home Assistant found on your network yet. TailCam keeps looking.");
  const address = card(page).getByLabel("Home Assistant address");
  await expect(card(page).getByRole("button", { name: "Check", exact: true })).toBeDisabled();
  await address.fill("10.0.0.9");
  await card(page).getByRole("button", { name: "Search harder", exact: true }).click();
  await expect(card(page).getByRole("button", { name: "Searching…", exact: true })).toBeDisabled();
  // Outlast a status poll: the form and what was typed must stay while it searches.
  requests = [];
  await expect.poll(() => requests.filter((r) => r.path === "/api/integrations").length, { timeout: 20_000 }).toBeGreaterThan(0);
  await expect(address).toHaveValue("10.0.0.9");
  finish();
  await expect(card(page).getByRole("alert")).toContainText("Still nothing");
  finishFind = undefined;
  await shoot(page, testInfo, "not-found");

  afterFind = { problem: "Nothing answers at http://10.0.0.9:8123. Check the address and that it is running." };
  await address.press("Enter");
  await expect(card(page).getByText(afterFind.problem!, { exact: true })).toHaveCount(1);
  await expect(address).toHaveValue("10.0.0.9");
  afterFind = { state: "found", problem: "", found: [{ ...HOME, id: "a" }, { ...HOME, name: "Garage", url: "http://192.168.1.30:8123", id: "b" }] };
  await address.fill("192.168.1.20");
  await card(page).getByRole("button", { name: "Check", exact: true }).click();
  await expect(card(page).getByRole("button", { name: "Connect", exact: true })).toHaveCount(2);
  await expect(card(page).getByRole("alert")).toHaveCount(0);
  await shoot(page, testInfo, "found-two");
});

test("with the automatic search off the card asks you to search", async ({ page }, testInfo) => {
  setLink({ auto_search: false });
  await page.goto("/settings");
  const intro = card(page).getByRole("status");
  await expect(intro).toContainText("does not look for Home Assistant by itself");
  await expect(intro).not.toContainText("keeps looking");
  await shoot(page, testInfo, "search-off");
  await card(page).getByRole("button", { name: "Search harder", exact: true }).click();
  await expect(card(page).getByRole("alert")).toContainText("Still nothing");
});

test("searching and connecting update by themselves", async ({ page }) => {
  setLink({ state: "searching" });
  await page.goto("/settings");
  await expect(card(page).getByRole("status")).toContainText("Looking for Home Assistant on your network");
  setLink({
    state: "connecting", home: HOME,
    cameras: [{ ...CAMERAS[0], state: "pending", problem: "" }],
  });
  await expect(card(page).getByRole("status")).toContainText("Adding your cameras to Lake House");
  await expect(card(page).getByRole("listitem")).toContainText("Adding…");
  connected();
  await expect(card(page).getByText("Connected", { exact: true })).toBeVisible();
});

test("deleted and failed cameras can be added again", async ({ page }, testInfo) => {
  connected({
    cameras: [
      { ...CAMERAS[0], state: "removed", problem: "" },
      { ...CAMERAS[1], state: "failed", problem: "Home Assistant cannot reach this computer to get the picture. Run `tailcam network-setup` on this computer, then try again." },
      { camera_id: "/dev/video4", name: "Shed", state: "pending", problem: "This camera is off. It is added when it is back." },
    ],
  });
  await page.goto("/settings");
  await expect(card(page)).toContainText("You deleted Front door in Home Assistant, so TailCam leaves it out.");
  await expect(card(page).locator("code", { hasText: "tailcam network-setup" })).toBeVisible();
  await expect(card(page).getByRole("listitem").nth(2)).toContainText("Waiting");
  await expect(card(page).getByRole("listitem").nth(2)).toContainText("It is added when it is back.");
  await shoot(page, testInfo, "attention");
  await card(page).getByRole("button", { name: "Try now", exact: true }).click();
  await expect(card(page).getByRole("listitem").nth(1)).toContainText("In Home Assistant");
  await expect(card(page).getByRole("listitem").first()).toContainText("Left out");
  await card(page).getByRole("button", { name: "Add again", exact: true }).click();
  await expect(card(page).getByRole("listitem").first()).toContainText("In Home Assistant");
  expect(sent("sync")).toEqual([{ restore: false }, { restore: true }]);
});

test("cameras nobody watches for motion are named, with the way to switch it on", async ({ page }, testInfo) => {
  connected();
  const camera = (id: string, name: string, motion_enabled: boolean, proxy_prefix = ""): Partial<CameraInfo> => ({
    id, name, motion_enabled, proxy_prefix, host: proxy_prefix ? "attic" : "studio", backend: "v4l2", status: "online",
    fps: 15, width: 1280, height: 720, recording: false, properties: {}, last_error: null,
  });
  cameras = [
    camera("/dev/video0", "Front door", false), camera("/dev/video2", "Back garden", true),
    camera("/dev/video0", "Attic", false, "/proxy/attic"),
  ];
  await page.goto("/settings");
  const note = card(page).getByText("Motion detection is off for");
  await expect(note).toHaveText("Motion detection is off for Front door. To make the motion sensor work, switch it on there under Controls.");
  await shoot(page, testInfo, "motion-off");
  await note.getByRole("link", { name: "Front door" }).click();
  await expect(page).toHaveURL(/dev%2Fvideo0|video0/);
});

test("missing sensors are explained and can be added again", async ({ page }) => {
  connected({ sensors: false });
  await page.goto("/settings");
  await expect(card(page)).toContainText("The sensors are not in Home Assistant.");
  await card(page).getByRole("button", { name: "Add again", exact: true }).click();
  await expect(card(page)).toContainText("Motion and online, for every camera");
  expect(sent("sync")).toEqual([{ restore: true }]);

  connected({ sensors: false });
  Object.assign(info.homeassistant, { enabled: true, mqtt_connected: true });
  await page.reload();
  await expect(card(page)).toContainText("Through your MQTT broker");
  await expect(card(page).getByRole("button", { name: "Add again", exact: true })).toHaveCount(0);
});

test("a withdrawn approval and a silent Home Assistant each say what to do", async ({ page }, testInfo) => {
  setLink({ state: "needs_approval", home: HOME });
  await page.goto("/settings");
  await expect(card(page).getByRole("alert")).toContainText("Lake House no longer accepts TailCam");
  await shoot(page, testInfo, "needs-approval");
  // Without an approval nothing can be removed over there, so it isn't offered.
  await card(page).getByRole("button", { name: "Disconnect", exact: true }).click();
  await expect(page.getByRole("dialog")).toContainText("connect again first");
  await expect(page.getByRole("dialog").getByRole("checkbox")).toHaveCount(0);
  await page.getByRole("dialog").getByRole("button", { name: "Cancel" }).click();
  await card(page).getByRole("button", { name: "Connect again", exact: true }).click();
  await expect(page.getByRole("link", { name: "Allow TailCam" })).toBeVisible();

  setLink({ state: "unreachable", home: HOME });
  await page.goto("/settings");
  await expect(card(page).getByRole("status")).toContainText("Lake House is not answering");
  await card(page).getByText("Did its address change?", { exact: true }).click();
  afterFind = { state: "unreachable", found: [{ ...HOME, url: "http://192.168.1.77:8123", id: "moved" }] };
  await card(page).getByLabel("Home Assistant address").fill("192.168.1.77");
  await card(page).getByRole("button", { name: "Check", exact: true }).click();
  await expect(card(page).getByRole("button", { name: "Connect", exact: true })).toBeVisible();
  await shoot(page, testInfo, "unreachable");
  await card(page).getByRole("button", { name: "Try now", exact: true }).click();
  await expect(card(page).getByText("Connected", { exact: true })).toBeVisible();
});

for (const remove of [true, false]) {
  test(`disconnect ${remove ? "removes" : "keeps"} what was added and stays quiet afterwards`, async ({ page }, testInfo) => {
    connected();
    await page.goto("/settings");
    await card(page).getByRole("button", { name: "Disconnect", exact: true }).click();
    const dialog = page.getByRole("dialog", { name: "Disconnect Lake House?" });
    const choice = dialog.getByRole("checkbox", { name: /Also remove the cameras and sensors/ });
    await expect(choice).toBeChecked();
    if (!remove) await choice.uncheck();
    await page.screenshot({ path: testInfo.outputPath("disconnect.png") });
    await dialog.getByRole("button", { name: "Disconnect", exact: true }).click();
    await expect(card(page).getByRole("button", { name: "Connect", exact: true })).toBeVisible();
    expect(sent("disconnect")).toEqual([{ remove }]);
    await page.goto("/");
    await expect(page.getByRole("heading", { name: "Cameras", exact: true })).toBeVisible();
    await expect(banner(page)).toHaveCount(0);
  });
}

test("the camera page offers Connect once, and closing it is for good", async ({ page }, testInfo) => {
  found(HOME);
  await page.goto("/");
  await expect(banner(page)).toContainText("Connect Lake House and your cameras show up there, live.");
  for (const [size, width, height] of [["phone", 390, 844], ["desktop", 1280, 900]] as const) {
    await page.setViewportSize({ width, height });
    expect(await page.locator(".content").evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
    await page.screenshot({ path: testInfo.outputPath(`banner-${size}.png`) });
  }
  await banner(page).getByRole("button", { name: "Connect", exact: true }).click();
  await expect(page.getByRole("link", { name: "Allow TailCam" })).toBeVisible();
  await page.goto("/");
  await banner(page).getByRole("button", { name: "Don't show this again" }).click();
  await expect(banner(page)).toHaveCount(0);
  await page.reload();
  await expect(page.getByRole("heading", { name: "Cameras", exact: true })).toBeVisible();
  await expect(banner(page)).toHaveCount(0);
});

test("the camera page stays quiet without a home to connect or a camera to add", async ({ page }) => {
  for (const arrange of [
    () => setLink({ state: "not_found", found: [] }),
    () => connected(),
    () => { found(HOME); info.homeassistant.cameras = []; },
  ]) {
    arrange();
    requests = [];
    await page.goto("/");
    await expect.poll(() => requests.some((r) => r.path === "/api/integrations")).toBe(true);
    await expect(page.getByRole("heading", { name: "Cameras", exact: true })).toBeVisible();
    await expect(banner(page)).toHaveCount(0);
  }
});

test("with several homes the banner leads to the choice in Settings", async ({ page }) => {
  found(HOME, { ...HOME, name: "Garage", url: "http://192.168.1.30:8123" });
  await page.goto("/");
  await banner(page).getByRole("button", { name: "Choose", exact: true }).click();
  await expect(page).toHaveURL(`${APP}/settings#integrations`);
  await expect(card(page).getByRole("button", { name: "Connect", exact: true })).toHaveCount(2);
});

test("MQTT and hand-made cameras wait under Advanced and keep a stored password", async ({ page }, testInfo) => {
  connected();
  await page.goto("/settings");
  await card(page).getByText("Advanced: add cameras by hand, or use MQTT", { exact: true }).click();
  await expect(card(page).getByRole("button", { name: "Copy configuration.yaml" })).toBeVisible();
  await expect(card(page).getByLabel("Broker address")).toHaveCount(0);
  await card(page).getByRole("switch", { name: "Your own MQTT broker" }).click();
  await card(page).getByLabel("Broker address").fill("broker.local");
  await shoot(page, testInfo, "advanced");
  await card(page).getByRole("button", { name: "Save MQTT", exact: true }).click();
  const posts = () => requests.filter((r) => r.method === "POST").map((r) => r.body);
  await expect.poll(() => posts().length).toBe(2);
  expect(posts()[0]).toEqual({ enabled: true });
  expect(posts()[1]).toMatchObject({ mqtt_host: "broker.local", mqtt_port: 1883 });
  expect(posts()[1]).not.toHaveProperty("mqtt_password");
});

test("a hub without cameras points to the computer that has them", async ({ page }) => {
  nodeRoles = [];
  found(HOME);
  await page.goto("/settings");
  await expect(page.getByRole("region", { name: "Home Assistant and HomeKit" })).toContainText("the TailCam computer that has the cameras");
  await expect(page.getByRole("button", { name: "Connect", exact: true })).toHaveCount(0);
  await expect(homekitCard(page)).toHaveCount(0);
});

test("HomeKit that cannot run says why instead of showing a code", async ({ page }) => {
  Object.assign(info.homekit, { running: false, setup_qr: null, error: "No camera yet. Plug one in and HomeKit starts by itself." });
  await page.goto("/settings");
  await expect(homekitCard(page).getByText("not running", { exact: true })).toBeVisible();
  await expect(homekitCard(page)).toContainText("Plug one in and HomeKit starts by itself.");
  await expect(homekitCard(page)).not.toContainText("482-19-365");
});

test("HomeKit is on, shows its whole code, and asks before forgetting a home", async ({ page }) => {
  await page.goto("/settings");
  const hk = homekitCard(page);
  await expect(hk.getByRole("switch", { name: "HomeKit" })).toBeChecked();
  await expect(hk).toContainText("482-19-365");
  await expect(hk).toContainText("HomeKit pairs with one home at a time.");
  // The code is drawn 116 wide; showing less than that would cut its edge off.
  const qr = hk.getByRole("img", { name: "HomeKit setup code to scan" });
  expect(await qr.evaluate((el: HTMLImageElement) => el.complete && el.naturalWidth)).toBe(116);
  expect((await qr.boundingBox())!.width).toBeGreaterThanOrEqual(116);

  info.homekit.paired = true;
  await page.reload();
  await expect(hk.getByText("paired", { exact: true })).toBeVisible();
  await expect(qr).toHaveCount(0);
  await hk.getByText("Name, cameras and pairing", { exact: true }).click();
  await hk.getByRole("button", { name: "Reset pairing", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Reset HomeKit pairing?" });
  await dialog.getByRole("button", { name: "Cancel", exact: true }).click();
  expect(requests.some((r) => r.path.endsWith("/reset"))).toBe(false);
  await hk.getByRole("button", { name: "Reset pairing", exact: true }).click();
  await dialog.getByRole("button", { name: "Reset pairing", exact: true }).click();
  await expect(qr).toBeVisible();
});

test("the manual keeps a wrapped step in its list", async ({ page }) => {
  await page.goto("/docs/home-automation");
  const steps = page.locator(".md-ol").first().getByRole("listitem");
  await expect(steps).toHaveCount(3);
  await expect(steps.nth(1)).toHaveText("Home Assistant opens. Sign in with an administrator account and approve TailCam.");
});
