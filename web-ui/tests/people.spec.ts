import { createServer, type Server } from "node:http";
import { expect, test } from "@playwright/test";
import type { EventInsight, FaceInfo, Person, WatchSettings } from "../src/api/v2";
import type { MotionEventInfo, NotificationsInfo, SystemInfo } from "../src/types";

// A stand-in for a TailCam 2 node with smart alerts: real HTTP replies, kept
// in memory, so the pages are driven the way a browser drives a real node.
// `version` flips it into a 1.x node that knows none of the new addresses.

// The smallest PNG there is: what every face picture is answered with.
const PIXEL = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==",
  "base64",
);

const event = (id: number, overrides: Partial<MotionEventInfo> = {}): MotionEventInfo => ({
  id, camera_id: "/dev/video0", start_ts: 1_700_000_000 + id, end_ts: 1_700_000_020 + id, peak_score: 0.6,
  recording_id: null, label: "person", description: "Dana — walking down the hallway", confidence: 0.91,
  has_thumb: true, host: "browser-hub", proxy_prefix: "", ...overrides,
});
const insight = (overrides: Partial<EventInsight> = {}): EventInsight => ({
  state: "confirmed", source: "builtin", objects: [], people: [], activity: "", has_evidence: true,
  frames_seen: 3, frames_with: 2, confirm_ms: 410, notified: true, ...overrides,
});

let backend: Server;
let version: string;
let watch: WatchSettings;
let people: Person[];
let faces: FaceInfo[];
let faceState: string;
let notifications: NotificationsInfo;
let events: MotionEventInfo[];
let insights: Record<string, EventInsight>;
let nextId: number;
const requests: { url: string; method: string; type: string; body: Buffer }[] = [];
const sent = (method: string, path: string) =>
  requests.filter((r) => r.method === method && r.url.split("?")[0] === path);
const json = (r: { body: Buffer }) => JSON.parse(r.body.toString());

function peopleReply() {
  const counted = people.map((p) => {
    const theirs = faces.filter((f) => f.person_id === p.id);
    return { ...p, faces: theirs.length, last_face_ts: theirs[0]?.created_ts ?? null };
  });
  const off = !watch.recognize;
  return {
    people: counted,
    unknown: faces.filter((f) => f.person_id == null).length,
    status: {
      state: off ? "off" : faceState,
      percent: 100,
      note: off
        ? "Recognising people is off."
        : counted.length === 0
          ? "Ready, with nobody enrolled yet: every face is a stranger."
          : "Faces are matched against the people enrolled on this node. Nothing leaves it.",
      next_step: off ? "Switch it on to have faces matched against the people you enrol here." : "",
    },
  };
}

test.beforeAll(async () => {
  backend = createServer(async (req, res) => {
    const url = new URL(req.url!, "http://127.0.0.1:4174");
    const chunks: Buffer[] = [];
    for await (const chunk of req) chunks.push(chunk as Buffer);
    const raw = Buffer.concat(chunks);
    const method = req.method!;
    const path = url.pathname;
    const type = String(req.headers["content-type"] ?? "");
    requests.push({ url: req.url!, method, type, body: raw });
    const body = type.includes("json") && raw.length ? JSON.parse(raw.toString()) : undefined;
    res.setHeader("Cache-Control", "no-store");
    res.setHeader("Content-Type", "application/json");
    const send = (data: unknown, status = 200) => res.writeHead(status).end(JSON.stringify(data));
    const picture = () => res.writeHead(200, { "Content-Type": "image/png" }).end(PIXEL);

    if (path === "/api/system") {
      return send({
        version, host: "browser-hub", tailscale_installed: false, tailscale_running: false,
        access_url: "http://localhost:4173", local_url: "http://localhost:4173", media_bytes: 0,
        hidden_count: 0, host_model: "Browser fixture", ram_gb: 8, cpu_count: 4, low_power: false,
      } satisfies SystemInfo);
    }
    if (path === "/api/notifications/test") return send({ ok: true, detail: "Test sent to push" });
    if (path === "/api/notifications") {
      if (method === "POST") notifications = { ...notifications, ...body };
      return send({ ...notifications, channels: watch.push.topic ? ["push"] : [] });
    }
    if (path === "/api/events") return send(events);
    if (/^\/api\/events\/\d+\/thumb$/.test(path)) return picture();
    const fixtures: Record<string, unknown> = {
      "/api/cameras": [], "/api/hosts": [], "/api/media": [], "/api/models": [], "/api/datasets": [],
      "/api/training/runs": [], "/api/update": { current: version, latest: version, available: false },
    };
    if (method === "GET" && path in fixtures) return send(fixtures[path]);

    // Everything below is new in 2.0: a 1.x node has never heard of it.
    if (version.startsWith("1.") || !path.startsWith("/api/v2/")) return send({ detail: "Not Found" }, 404);

    if (path === "/api/v2/watch") {
      if (method === "PATCH") {
        const { push, ...rest } = body as Partial<WatchSettings> & { push?: Record<string, string> };
        const { token, ...pushed }: Record<string, string | undefined> = push ?? {};
        watch = {
          ...watch, ...rest,
          push: { ...watch.push, ...pushed, ...(token === undefined ? {} : { token_set: token !== "" }) },
        };
      }
      const note = watch.enabled
        ? `Motion is looked at by the built-in detector for ${watch.classes.join(", ")} before it raises an alert.`
        : "Smart alerts are off. Motion is labelled from its first frame, as in TailCam 1.";
      return send({ ...watch, status: { looks_with: "builtin", ready: watch.enabled, note, next_step: "" } });
    }
    if (path === "/api/v2/events/insights") {
      const wanted = (url.searchParams.get("ids") ?? "").split(",");
      return send(Object.fromEntries(Object.entries(insights).filter(([id]) => wanted.includes(id))));
    }
    const eventPart = path.match(/^\/api\/v2\/events\/(\d+)\/(evidence|describe)$/);
    if (eventPart?.[2] === "evidence") return picture();
    if (eventPart && method === "POST") {
      insights[eventPart[1]] = { ...insights[eventPart[1]], activity: "looking through a drawer" };
      return send({ activity: "looking through a drawer", description: "Dana — looking through a drawer" });
    }
    if (path === "/api/v2/people") {
      if (method === "POST") {
        const person = { id: nextId++, name: body.name, created_ts: 1_700_000_500, faces: 0, last_face_ts: null };
        people.push(person);
        return send(person);
      }
      return send(peopleReply());
    }
    const enrol = path.match(/^\/api\/v2\/people\/(\d+)\/faces$/);
    if (enrol && method === "POST") {
      const face: FaceInfo = {
        id: nextId++, person_id: Number(enrol[1]), event_id: null, camera_id: "", score: 0.93,
        source: "upload", created_ts: 1_700_000_600,
      };
      faces.unshift(face);
      return send(face);
    }
    const person = path.match(/^\/api\/v2\/people\/(\d+)$/);
    if (person) {
      const id = Number(person[1]);
      if (method === "DELETE") {
        people = people.filter((p) => p.id !== id);
        faces = faces.filter((f) => f.person_id !== id);
        return send({ ok: true, detail: "forgotten" });
      }
      const found = people.find((p) => p.id === id)!;
      found.name = body.name;
      return send(found);
    }
    if (path === "/api/v2/faces") {
      const whose = url.searchParams.get("person_id");
      return send(faces.filter((f) => (whose ? f.person_id === Number(whose) : f.person_id == null)));
    }
    const face = path.match(/^\/api\/v2\/faces\/(\d+)(\/image|\/assign)?$/);
    if (face?.[2] === "/image") return picture();
    if (face) {
      const id = Number(face[1]);
      if (method === "DELETE") {
        faces = faces.filter((f) => f.id !== id);
        return send({ ok: true, detail: "deleted" });
      }
      const found = faces.find((f) => f.id === id)!;
      found.person_id = body.person_id;
      return send(found);
    }
    if (path === "/api/v2/recognize") {
      return send({ ready: true, faces: [{ box: { x: 1, y: 1, w: 60, h: 60 }, score: 0.9, person_id: 1, name: "Dana", similarity: 0.74 }] });
    }
    return send({ detail: "Not Found" }, 404);
  });
  await new Promise<void>((resolve, reject) => {
    backend.once("error", reject);
    backend.listen(4174, "127.0.0.1", resolve);
  });
});

test.afterAll(async () => {
  if (!backend?.listening) return;
  await new Promise<void>((resolve, reject) => {
    backend.close((error) => (error ? reject(error) : resolve()));
    backend.closeAllConnections();
  });
});

test.beforeEach(async ({ page }) => {
  version = "2.0.0";
  nextId = 10;
  requests.length = 0;
  faceState = "ready";
  watch = {
    enabled: true, classes: ["person"], frames_required: 2, window_seconds: 2, min_confidence: 0.5,
    only_confirmed: true, recognize: true, match_threshold: 0.363, keep_unknown_days: 7, describe: false,
    follow_up: true, push: { server: "", topic: "", token_set: false, link_base: "" },
    status: { looks_with: "builtin", ready: true, note: "", next_step: "" },
  };
  people = [{ id: 1, name: "Dana", created_ts: 1_700_000_000, faces: 0, last_face_ts: null }];
  faces = [
    { id: 2, person_id: 1, event_id: null, camera_id: "", score: 0.95, source: "upload", created_ts: 1_700_000_100 },
    { id: 3, person_id: null, event_id: 8, camera_id: "Hallway", score: 0.88, source: "event", created_ts: 1_700_000_200 },
  ];
  notifications = {
    enabled: true, discord_webhook: "", telegram_token: "", telegram_chat_id: "", webhook_url: "",
    notify_motion: true, notify_camera_offline: false, notify_training: false, min_confidence: 0,
    labels: [], cooldown_seconds: 60, channels: [],
  };
  events = [
    event(9),
    event(8, { description: "1 person", confidence: 0.58 }),
    event(7, { label: null, description: null, confidence: null }),
  ];
  insights = {
    "9": insight({
      activity: "walking down the hallway",
      people: [{ person_id: 1, name: "Dana", similarity: 0.74, face_id: null }],
    }),
    "8": insight({ people: [{ person_id: null, name: "", similarity: 0, face_id: 3 }] }),
    "7": insight({ state: "unconfirmed", has_evidence: false, frames_with: 0, notified: false }),
  };
  await page.addInitScript(() => sessionStorage.setItem("tailcam.booted", "1"));
});

test("events say who was there, what they were doing and whether it was confirmed", async ({ page }) => {
  await page.goto("/events");
  const rows = page.locator(".event-row");
  await expect(rows).toHaveCount(3);

  // Recognised, described, confirmed, with the model's confidence on the label.
  await expect(rows.nth(0).locator(".event-person")).toHaveText("Dana");
  await expect(rows.nth(0).locator(".event-state")).toHaveText("confirmed");
  await expect(rows.nth(0).locator(".event-label")).toContainText("person 91%");
  await expect(rows.nth(0).locator(".event-activity")).toHaveText("walking down the hallway");
  await expect(rows.nth(0).locator(".event-evidence")).toHaveAttribute("href", "/api/v2/events/9/evidence");

  // A stranger keeps the plain description and links to where they are named.
  await expect(rows.nth(1).locator(".event-person.is-unknown")).toHaveText("Unknown person");
  await expect(rows.nth(1).locator(".event-desc")).toHaveText("1 person");

  // Unconfirmed motion is still listed, says so, and has no full picture.
  await expect(rows.nth(2).locator(".event-state")).toHaveText("unconfirmed");
  await expect(rows.nth(2).locator(".event-evidence")).toHaveCount(0);
  await expect(rows.nth(2).getByRole("button", { name: "Describe" })).toHaveCount(0);

  // Asking the vision model again replaces the sentence.
  await rows.nth(0).getByRole("button", { name: "Describe" }).click();
  await expect(rows.nth(0).locator(".event-activity")).toHaveText("looking through a drawer");
  expect(sent("POST", "/api/v2/events/9/describe")).toHaveLength(1);

  await rows.nth(1).getByRole("link", { name: "Unknown person" }).click();
  await expect(page).toHaveURL(/\/people$/);
  await expect(page.getByRole("heading", { name: "People" })).toBeVisible();
});

test("a face the cameras saw is named, and a person is renamed and forgotten", async ({ page }) => {
  await page.goto("/people");
  await expect(page.locator(".screen-sub")).toHaveText("1 person enrolled · 1 face waiting for a name");
  await expect(page.locator(".people-status")).toContainText("Nothing leaves it.");

  // Someone new: the person is made, then the face is theirs.
  const waiting = page.locator(".face-card");
  await expect(waiting).toHaveCount(1);
  await expect(waiting.locator(".face-meta")).toContainText("Hallway");
  await waiting.getByLabel("Who is this?").selectOption("new");
  await waiting.getByLabel("Name for this person").fill("  Sam  ");
  await waiting.getByRole("button", { name: "Save" }).click();
  await expect(page.locator(".face-card")).toHaveCount(0);
  await expect(page.locator(".person-card")).toHaveCount(2);
  expect(json(sent("POST", "/api/v2/people")[0])).toEqual({ name: "Sam" });
  expect(json(sent("POST", "/api/v2/faces/3/assign")[0])).toEqual({ person_id: 10 });
  await expect(page.locator(".screen-sub")).toHaveText("2 people enrolled · 0 faces waiting for a name");

  // A face that is not theirs goes back to the unnamed ones.
  const sam = page.locator(".person-card", { hasText: "Sam" });
  await sam.locator(".person-face").hover();
  await sam.getByRole("button", { name: "Not Sam" }).click();
  await expect(page.locator(".face-card")).toHaveCount(1);
  expect(json(sent("POST", "/api/v2/faces/3/assign")[1])).toEqual({ person_id: null });

  // Rename by clicking the name.
  // (By position: while the name is being edited the card does not show it.)
  const dana = page.locator(".person-card").first();
  await dana.getByRole("button", { name: "Rename Dana" }).click();
  await dana.getByLabel("Name").fill("Dana R");
  await dana.getByRole("button", { name: "Save" }).click();
  await expect(page.locator(".person-name", { hasText: "Dana R" })).toBeVisible();
  expect(json(sent("PATCH", "/api/v2/people/1")[0])).toEqual({ name: "Dana R" });

  // Forgetting asks first.
  const renamed = page.locator(".person-card", { hasText: "Dana R" });
  await renamed.getByRole("button", { name: "Forget" }).click();
  const dialog = page.getByRole("dialog", { name: "Forget Dana R?" });
  await expect(dialog).toContainText("every face kept for them");
  await dialog.getByRole("button", { name: "Forget" }).click();
  await expect(page.locator(".person-card")).toHaveCount(1);
  expect(sent("DELETE", "/api/v2/people/1")).toHaveLength(1);
});

test("a photo of any kind is enrolled as a JPEG, and a photo can be tried", async ({ page }) => {
  await page.goto("/people");
  const dana = page.locator(".person-card", { hasText: "Dana" });
  await expect(dana.locator(".person-face")).toHaveCount(1);
  await dana.getByLabel("Add photos").setInputFiles({ name: "dana.png", mimeType: "image/png", buffer: PIXEL });
  await expect(dana.locator(".person-face")).toHaveCount(2);
  const upload = sent("POST", "/api/v2/people/1/faces")[0];
  expect(upload.type).toBe("image/jpeg");
  expect([...upload.body.subarray(0, 3)]).toEqual([0xff, 0xd8, 0xff]);

  const trial = page.locator(".people-try");
  await trial.getByLabel("Choose a photo").setInputFiles({ name: "who.png", mimeType: "image/png", buffer: PIXEL });
  await expect(trial.locator(".event-person")).toHaveText("Dana · 74% alike");
});

test("recognition that is off says so and is switched on from the People screen", async ({ page }) => {
  watch.recognize = false;
  await page.goto("/people");
  const status = page.locator(".people-status");
  await expect(status).toContainText("Recognising people is off.");
  await expect(page.locator(".people-try")).toHaveCount(0);
  await status.getByRole("button", { name: "Switch on" }).click();
  await expect(status).toContainText("Nothing leaves it.");
  expect(json(sent("PATCH", "/api/v2/watch")[0])).toEqual({ recognize: true });
  await expect(page.locator(".people-try")).toBeVisible();
});

test("smart alerts and phone alerts are set up in Settings", async ({ page }) => {
  watch.enabled = false;
  await page.goto("/settings");
  const smart = page.locator(".notif-panel", { hasText: "Smart alerts" }).first();
  await expect(smart).toContainText("Smart alerts are off.");
  await smart.getByRole("switch", { name: "Enable smart alerts" }).click();
  await expect(smart).toContainText("looked at by the built-in detector for person");
  expect(json(sent("PATCH", "/api/v2/watch")[0])).toEqual({ enabled: true });

  // What to watch for and what to add are saved together.
  await smart.getByPlaceholder("person, car, dog").fill("person, Dog ,");
  await smart.getByRole("switch", { name: "Describe what is happening" }).click();
  await smart.getByRole("button", { name: "Save" }).click();
  await expect(smart.getByRole("button", { name: "Save" })).toBeDisabled();
  expect(json(sent("PATCH", "/api/v2/watch")[1])).toMatchObject({
    classes: ["person", "Dog"], describe: true, only_confirmed: true, recognize: true, frames_required: 2,
  });

  // The phone: a topic nobody could guess, the address to subscribe to, a test.
  const phone = page.locator(".notif-panel", { hasText: "Phone alerts" });
  await expect(phone.getByRole("button", { name: "Send test" })).toBeDisabled();
  await phone.getByPlaceholder("tailcam-…").fill("not a topic!");
  await expect(phone).toContainText("Letters, numbers, - and _ only.");
  await expect(phone.getByRole("button", { name: "Save" })).toBeDisabled();
  await phone.getByRole("button", { name: "Suggest one" }).click();
  const topic = await phone.getByPlaceholder("tailcam-…").inputValue();
  expect(topic).toMatch(/^tailcam-[a-z0-9]{12}$/);
  await phone.getByPlaceholder("tk_…").fill("tk_secret");
  await phone.getByRole("button", { name: "Save" }).click();
  await expect(phone.locator(".push-subscribe .url-code")).toHaveText(`https://ntfy.sh/${topic}`);
  expect(json(sent("PATCH", "/api/v2/watch")[2])).toEqual({
    push: { topic, server: "", link_base: "", token: "tk_secret" },
  });
  // The token is never shown again; it can only be replaced or removed.
  await expect(phone.getByPlaceholder("A token is saved. Type a new one to replace it")).toHaveValue("");
  await phone.getByRole("button", { name: "Send test" }).click();
  await expect(page.locator(".toast", { hasText: "Test sent to push" })).toBeVisible();
  await phone.getByRole("button", { name: "Remove token" }).click();
  await expect(phone.getByRole("button", { name: "Remove token" })).toHaveCount(0);
});

test("a phone topic with notifications off says why nothing arrives", async ({ page }) => {
  watch.push.topic = "tailcam-abc";
  notifications.enabled = false;
  await page.goto("/settings");
  const phone = page.locator(".notif-panel", { hasText: "Phone alerts" });
  await expect(phone).toContainText("Notifications are switched off, so nothing is sent yet.");
  await expect(phone.getByRole("button", { name: "Send test" })).toBeDisabled();
  await phone.getByRole("button", { name: "Switch notifications on" }).click();
  await expect(phone.getByRole("button", { name: "Send test" })).toBeEnabled();
});

test("a TailCam 1 server shows none of it", async ({ page }) => {
  version = "1.9.2";
  await page.goto("/events");
  await expect(page.locator(".event-row")).toHaveCount(3);
  await expect(page.locator(".event-state, .event-person, .event-evidence")).toHaveCount(0);
  await expect(page.locator(".event-row").first().locator(".event-desc")).toHaveText("Dana — walking down the hallway");
  await expect(page.locator(".side-link", { hasText: "People" })).toHaveCount(0);
  // An older node is asked what it concluded once, not every few seconds.
  await page.waitForTimeout(6500);
  expect(requests.filter((r) => r.url.startsWith("/api/v2/events/insights"))).toHaveLength(1);

  await page.goto("/settings");
  await expect(page.locator(".panel-title", { hasText: "Notifications" })).toBeVisible();
  await expect(page.locator(".panel-title", { hasText: "Smart alerts" })).toHaveCount(0);
  await expect(page.locator(".panel-title", { hasText: "Phone alerts" })).toHaveCount(0);

  await page.goto("/people");
  await expect(page.locator(".empty-title")).toHaveText("People need TailCam 2");
});
