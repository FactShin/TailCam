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
    ollama: AiSource & { provider?: "ollama" | "openai"; enabled: boolean; base_url: string; model: string; model_present: boolean; installed: string[] };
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
