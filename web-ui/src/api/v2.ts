// The 2.0 API: one settings document per camera, device controls, and the
// AI setup view. See docs/rust-port/V2_API.md.
//
// A node that still runs 1.x has none of this. Every query here resolves to
// `null` for such a node instead of failing, so a screen can fall back to
// the 1.x controls.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

export interface V2Delivering {
  format: string;
  width: number;
  height: number;
}

export interface V2Camera {
  api: 2;
  id: string;
  href: string;
  node: { key: string; host: string; name: string | null };
  name: string;
  backend: string;
  status: { state: "online" | "degraded" | "offline"; fps: number; error: string | null; recording: boolean };
  capture: { width: number; height: number; fps: number; format: "auto" | "raw"; delivering: V2Delivering | null };
  orientation: { rotation: number; flip_h: boolean; flip_v: boolean };
  /** Device controls set for this camera, by key. */
  controls: Record<string, number>;
  stream: { fps: number; quality: number; max_width: number };
  motion: {
    enabled: boolean;
    sensitivity: number;
    min_area: number;
    sample_fps: number;
    cooldown_seconds: number;
    auto_record: boolean;
    record_tail_seconds: number;
  };
  detection: { enabled: boolean; confidence: number; classes: string[] };
  /** Smart alerts for this camera. Absent on a node older than they are. */
  watch?: { enabled: boolean; classes: string[] };
  /** Dotted paths of the values nobody has set for this camera. */
  following_defaults: string[];
}

export interface V2Control {
  name: string;
  label: string;
  type: "integer" | "boolean" | "menu";
  min: number;
  max: number;
  step: number;
  default: number;
  value: number | null;
  /** False while another control (an "auto" mode) holds this one. */
  active: boolean;
  read_only: boolean;
  options: { value: number; label: string }[];
}

export interface V2Format {
  format: string;
  description: string;
  compressed: boolean;
  sizes: { width: number; height: number; fps: number[] }[];
}

export interface V2Capabilities {
  available: boolean;
  reason: string | null;
  formats: V2Format[];
  controls: V2Control[];
}

type Nullable<T> = { [K in keyof T]?: T[K] | null };

/** A partial document: only what is named changes; `null` resets a value. */
export interface V2Patch {
  name?: string;
  capture?: Nullable<{ width: number; height: number; fps: number; format: "auto" | "raw" }>;
  orientation?: Partial<V2Camera["orientation"]>;
  controls?: Record<string, number | boolean | null>;
  stream?: Nullable<V2Camera["stream"]>;
  motion?: Nullable<V2Camera["motion"]>;
  detection?: Nullable<V2Camera["detection"]>;
  watch?: Nullable<NonNullable<V2Camera["watch"]>>;
}

export type AiSourceName = "builtin" | "node" | "ollama" | "model" | "none";

export interface AiSource {
  state: string;
  next_step: string | null;
  [key: string]: unknown;
}

export interface AiSetup {
  summary: string;
  analysis_role: boolean;
  boxes: { source: AiSourceName; note: string };
  labels: { source: AiSourceName };
  sources: {
    builtin: AiSource & { enabled: boolean; engine: string; model: string; progress: number; detail: string; error: string; confidence: number; classes: string[] };
    node: AiSource & { configured: string; base_url: string; error: string };
    ollama: AiSource & { provider?: string; enabled: boolean; base_url: string; model: string; model_present: boolean; installed: string[] };
    model: AiSource & { selected_id: number | null; name: string; task: string };
  };
  cameras: {
    id: string;
    name: string;
    boxes: boolean;
    labels: boolean;
    motion: boolean;
    confidence: number;
    classes: string[];
    note: string | null;
  }[];
}

export interface AiCheck {
  camera_id: string;
  ok: boolean;
  error: string;
  frame: { width: number; height: number } | null;
  boxes: {
    ran: boolean;
    source: AiSourceName;
    took_ms: number | null;
    confidence: number;
    found: { label: string; confidence: number; cx: number; cy: number; w: number; h: number }[];
    note: string;
  } | null;
  label: {
    ran: boolean;
    source: AiSourceName;
    took_ms: number | null;
    label: string | null;
    description: string | null;
    confidence: number | null;
    note: string;
  } | null;
}

export class V2Error extends Error {
  constructor(message: string, public readonly status: number) {
    super(message);
    this.name = "V2Error";
  }
}

/** Turn an error body into one readable sentence. A 422 names its fields. */
function describe(body: unknown, status: number): string {
  const detail = (body as { detail?: unknown } | null)?.detail;
  if (typeof detail === "string") return detail;
  if (Array.isArray(detail)) {
    return detail
      .map((problem: { loc?: unknown[]; msg?: string }) => {
        const where = (problem.loc ?? []).slice(1).join(" › ");
        const what = (problem.msg ?? "not accepted").replace(/^Value error, /, "");
        return where ? `${where}: ${what}` : what;
      })
      .join(" · ");
  }
  return `HTTP ${status}`;
}

async function call<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    ...init,
    headers: init?.body ? { "Content-Type": "application/json" } : undefined,
  });
  if (!res.ok) {
    let body: unknown = null;
    try {
      body = await res.json();
    } catch {
      /* not JSON */
    }
    throw new V2Error(describe(body, res.status), res.status);
  }
  return res.json() as Promise<T>;
}

/** `null` when the node behind the URL has no v2 API (it runs 1.x). */
async function optional<T>(url: string): Promise<T | null> {
  try {
    return await call<T>(url);
  } catch (e) {
    if (e instanceof V2Error && [404, 405, 501].includes(e.status)) return null;
    throw e;
  }
}

/** The node key a 1.x camera entry belongs to: `local`, or the peer's key. */
export function nodeKey(proxyPrefix: string): string {
  return proxyPrefix.startsWith("/proxy/") ? proxyPrefix.slice("/proxy/".length) : "local";
}

// Camera ids may contain slashes and are sent as they are, like the 1.x routes.
const cameraUrl = (node: string, id: string) => `/api/v2/nodes/${node}/cameras/${id}`;

export function useCameraDocument(node: string, id: string) {
  return useQuery({
    queryKey: ["v2-camera", node, id],
    queryFn: () => optional<V2Camera>(cameraUrl(node, id)),
    refetchInterval: 5000,
    retry: false,
  });
}

export function useCameraCapabilities(node: string, id: string, enabled: boolean) {
  return useQuery({
    queryKey: ["v2-capabilities", node, id],
    queryFn: () => optional<V2Capabilities>(`${cameraUrl(node, id)}/capabilities`),
    enabled,
    // Values and "held by auto" flags change as the camera adjusts itself.
    refetchInterval: 4000,
    retry: false,
  });
}

export function usePatchCameraDocument(node: string, id: string) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (patch: V2Patch) =>
      call<V2Camera>(cameraUrl(node, id), { method: "PATCH", body: JSON.stringify(patch) }),
    onSuccess: (document) => {
      qc.setQueryData(["v2-camera", node, id], document);
      qc.invalidateQueries({ queryKey: ["v2-capabilities", node, id] });
      qc.invalidateQueries({ queryKey: ["cameras"] });
      qc.invalidateQueries({ queryKey: ["v2-ai"] });
    },
  });
}

export function useAiSetup() {
  return useQuery({
    queryKey: ["v2-ai"],
    queryFn: () => optional<AiSetup>("/api/v2/ai"),
    // Quick while a model downloads, so the progress bar moves.
    refetchInterval: (q) => (q.state.data?.sources.builtin.state === "downloading" ? 1500 : 6000),
    retry: false,
  });
}

export function useAiCheck() {
  return useMutation({
    mutationFn: (cameraId: string) =>
      call<AiCheck>("/api/v2/ai/check", { method: "POST", body: JSON.stringify({ camera_id: cameraId }) }),
  });
}

// -- smart alerts, event insights, people -------------------------------------

export interface WatchSettings {
  enabled: boolean;
  classes: string[];
  frames_required: number;
  window_seconds: number;
  min_confidence: number;
  only_confirmed: boolean;
  recognize: boolean;
  match_threshold: number;
  keep_unknown_days: number;
  describe: boolean;
  follow_up: boolean;
  push: { server: string; topic: string; token_set: boolean; link_base: string };
  status: { looks_with: string; ready: boolean; note: string; next_step: string };
}

export type WatchPatch = Partial<
  Omit<WatchSettings, "push" | "status">
> & { push?: { server?: string; topic?: string; token?: string; link_base?: string } };

export interface EventPerson {
  person_id: number | null;
  name: string;
  similarity: number;
  face_id: number | null;
}

export interface EventInsight {
  state: "confirmed" | "unconfirmed" | "unjudged";
  source: string;
  objects: { label: string; confidence: number; cx: number; cy: number; w: number; h: number }[];
  people: EventPerson[];
  activity: string;
  has_evidence: boolean;
  frames_seen: number;
  frames_with: number;
  confirm_ms: number;
  notified: boolean;
}

export interface Person {
  id: number;
  name: string;
  created_ts: number;
  faces: number;
  last_face_ts: number | null;
}

export interface FaceInfo {
  id: number;
  person_id: number | null;
  event_id: number | null;
  camera_id: string;
  score: number;
  source: string;
  created_ts: number;
}

export interface PeopleInfo {
  people: Person[];
  unknown: number;
  status: { state: string; percent: number; note: string; next_step: string };
}

export interface RecognizedFace {
  box: { x: number; y: number; w: number; h: number };
  score: number;
  person_id: number | null;
  name: string | null;
  similarity: number | null;
}

export function useWatch() {
  return useQuery({
    queryKey: ["v2-watch"],
    queryFn: () => optional<WatchSettings>("/api/v2/watch"),
    refetchInterval: 8000,
    retry: false,
  });
}

export function useUpdateWatch() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: (patch: WatchPatch) =>
      call<WatchSettings>("/api/v2/watch", { method: "PATCH", body: JSON.stringify(patch) }),
    onSuccess: (settings) => {
      qc.setQueryData(["v2-watch"], settings);
      qc.invalidateQueries({ queryKey: ["v2-people"] });
      qc.invalidateQueries({ queryKey: ["notifications"] });
    },
  });
}

/** The key an event's insight is filed under: events repeat ids across nodes. */
export const insightKey = (proxyPrefix: string, eventId: number) => `${proxyPrefix}#${eventId}`;

/**
 * Nodes that said they have no such address: 1.x, which concludes nothing
 * about its events. They are not asked again until the page is reloaded, so
 * a fleet with older nodes in it is not asked the same question every few
 * seconds for nothing.
 */
const withoutInsights = new Set<string>();

/**
 * What each node learned about its own events. A fleet's event list comes
 * from every node; each node is asked for the insights of the events it
 * owns. A 1.x node has none, and is simply left out.
 */
export function useEventInsights(events: { proxy_prefix: string; id: number }[]) {
  const byNode = new Map<string, number[]>();
  for (const event of events) {
    byNode.set(event.proxy_prefix, [...(byNode.get(event.proxy_prefix) ?? []), event.id]);
  }
  const wanted = [...byNode.entries()]
    .filter(([prefix]) => !withoutInsights.has(prefix))
    .map(([prefix, ids]) => [prefix, [...ids].sort((a, b) => a - b)] as const)
    .sort(([a], [b]) => a.localeCompare(b));
  return useQuery({
    queryKey: ["v2-insights", wanted],
    enabled: wanted.length > 0,
    queryFn: async () => {
      const found = new Map<string, EventInsight>();
      await Promise.all(
        // Checked again here: this runs on a timer, between renders.
        wanted.filter(([prefix]) => !withoutInsights.has(prefix)).map(async ([prefix, ids]) => {
          const reply = await optional<Record<string, EventInsight>>(
            `${prefix}/api/v2/events/insights?ids=${ids.join(",")}`,
          ).catch(() => undefined);
          if (reply === null) withoutInsights.add(prefix);
          for (const [id, insight] of Object.entries(reply ?? {})) {
            found.set(insightKey(prefix, Number(id)), insight);
          }
        }),
      );
      return found;
    },
    refetchInterval: 5000,
    retry: false,
  });
}

export const evidenceUrl = (proxyPrefix: string, eventId: number) =>
  `${proxyPrefix}/api/v2/events/${eventId}/evidence`;

export const faceImageUrl = (faceId: number) => `/api/v2/faces/${faceId}/image`;

export function useDescribeEvent() {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: ({ proxyPrefix, eventId }: { proxyPrefix: string; eventId: number }) =>
      call<{ activity: string; description: string }>(
        `${proxyPrefix}/api/v2/events/${eventId}/describe`,
        { method: "POST" },
      ),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["v2-insights"] });
      qc.invalidateQueries({ queryKey: ["events"] });
    },
  });
}

export function usePeople() {
  return useQuery({
    queryKey: ["v2-people"],
    queryFn: () => optional<PeopleInfo>("/api/v2/people"),
    // Quick while the face models download, so the progress moves.
    refetchInterval: (q) => (q.state.data?.status.state === "downloading" ? 1500 : 6000),
    retry: false,
  });
}

export function useFaces(whose: number | "unknown" | null) {
  const query = whose === "unknown" ? "unknown=true" : `person_id=${whose}`;
  return useQuery({
    queryKey: ["v2-faces", whose],
    enabled: whose !== null,
    queryFn: () => call<FaceInfo[]>(`/api/v2/faces?${query}`),
    refetchInterval: 8000,
    retry: false,
  });
}

function usePeopleMutation<TArgs, TResult>(run: (args: TArgs) => Promise<TResult>) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: run,
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ["v2-people"] });
      qc.invalidateQueries({ queryKey: ["v2-faces"] });
    },
  });
}

export const useCreatePerson = () =>
  usePeopleMutation((name: string) =>
    call<Person>("/api/v2/people", { method: "POST", body: JSON.stringify({ name }) }),
  );

export const useRenamePerson = () =>
  usePeopleMutation(({ id, name }: { id: number; name: string }) =>
    call<Person>(`/api/v2/people/${id}`, { method: "PATCH", body: JSON.stringify({ name }) }),
  );

export const useForgetPerson = () =>
  usePeopleMutation((id: number) => call<{ ok: boolean }>(`/api/v2/people/${id}`, { method: "DELETE" }));

export const useAssignFace = () =>
  usePeopleMutation(({ faceId, personId }: { faceId: number; personId: number | null }) =>
    call<FaceInfo>(`/api/v2/faces/${faceId}/assign`, {
      method: "POST",
      body: JSON.stringify({ person_id: personId }),
    }),
  );

export const useDeleteFace = () =>
  usePeopleMutation((faceId: number) => call<{ ok: boolean }>(`/api/v2/faces/${faceId}`, { method: "DELETE" }));

/**
 * A photo as the JPEG the server takes, whatever it was (PNG, WebP, a huge
 * phone picture): drawn onto a canvas no larger than 1600 pixels a side.
 */
export async function asJpeg(file: Blob): Promise<Blob> {
  const bitmap = await createImageBitmap(file);
  const scale = Math.min(1, 1600 / Math.max(bitmap.width, bitmap.height));
  const canvas = document.createElement("canvas");
  canvas.width = Math.max(1, Math.round(bitmap.width * scale));
  canvas.height = Math.max(1, Math.round(bitmap.height * scale));
  canvas.getContext("2d")!.drawImage(bitmap, 0, 0, canvas.width, canvas.height);
  bitmap.close();
  return new Promise((resolve, reject) =>
    canvas.toBlob((blob) => (blob ? resolve(blob) : reject(new Error("could not read the picture"))), "image/jpeg", 0.92),
  );
}

async function sendPicture<T>(url: string, file: Blob): Promise<T> {
  const res = await fetch(url, {
    method: "POST",
    headers: { "Content-Type": "image/jpeg" },
    body: await asJpeg(file),
  });
  if (!res.ok) {
    let body: unknown = null;
    try {
      body = await res.json();
    } catch {
      /* not JSON */
    }
    throw new V2Error(describe(body, res.status), res.status);
  }
  return res.json() as Promise<T>;
}

export const useEnrolPhoto = () =>
  usePeopleMutation(({ personId, file }: { personId: number; file: Blob }) =>
    sendPicture<FaceInfo>(`/api/v2/people/${personId}/faces`, file),
  );

export function useRecognizePhoto() {
  return useMutation({
    mutationFn: (file: Blob) =>
      sendPicture<{ ready: boolean; faces: RecognizedFace[] }>("/api/v2/recognize", file),
  });
}
