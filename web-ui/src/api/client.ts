// Same-origin fetch client + URL builders for TailCam.
//
// Camera ids may contain slashes (e.g. "/dev/video0"); we never url-encode the
// slashes — the backend uses a path matcher. Remote cameras carry a
// `proxy_prefix` ("/proxy/<key>") that must be prepended to every URL so the
// request is reverse-proxied to the node that owns the camera.

import type {
  CameraInfo,
  CameraSettingsUpdate,
  HostInfo,
  MediaInfo,
  MotionEventInfo,
  PostprocessInfo,
  SystemInfo,
  TimelapseAnalysisEvent,
  TimelapseInfo,
  TimelapsePreset,
  TimelapsePreflight,
  TimelapseSmoothParams,
  TimelapseStartParams,
  ViewParams,
} from "../types";

export class ApiError extends Error {
  constructor(message: string, public readonly status: number) {
    super(message);
    this.name = "ApiError";
  }
}

export async function jsonFetch<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await fetch(url, {
    ...init,
    headers: init?.body ? { "Content-Type": "application/json" } : undefined,
  });
  if (!res.ok) {
    let detail = `HTTP ${res.status}`;
    try {
      const body = await res.json();
      if (body?.detail) detail = body.detail;
    } catch {
      /* ignore */
    }
    throw new ApiError(detail, res.status);
  }
  return res.json() as Promise<T>;
}

const qs = (params: Record<string, string | number | undefined>) => {
  const parts = Object.entries(params)
    .filter(([, v]) => v !== undefined && v !== null && v !== "")
    .map(([k, v]) => `${k}=${v}`);
  return parts.length ? `?${parts.join("&")}` : "";
};

// ---- URL builders (used in <img>/<video>/<a>, prefixed for remote hosts) ----

// Absent fps/q/w → the camera's device-wide stream settings apply.
function viewParams(v: ViewParams, withFps: boolean): Record<string, string | number | undefined> {
  return {
    fps: withFps && v.fps ? Math.round(v.fps) : undefined,
    zoom: v.zoom > 1 ? v.zoom.toFixed(1) : undefined,
    pan_x: v.zoom > 1 ? v.panX.toFixed(2) : undefined,
    pan_y: v.zoom > 1 ? v.panY.toFixed(2) : undefined,
    w: v.w || undefined,
    q: v.quality,
  };
}

export function streamUrl(prefix: string, id: string, v: ViewParams): string {
  return `${prefix}/stream/${id}.mjpg${qs(viewParams(v, true))}`;
}

// Single frame with the same view (zoom/pan/w/q) as the MJPEG stream — used by
// snapshot-polling viewers (WebKit) so zoom/pan work there too. fps is a
// stream-only concept; the poller sets its own cadence.
export function snapshotUrl(prefix: string, id: string, v?: ViewParams): string {
  return `${prefix}/stream/${id}/snapshot.jpg${v ? qs(viewParams(v, false)) : ""}`;
}
export const mediaFileUrl = (prefix: string, mid: number) => `${prefix}/media/${mid}/file`;
export const mediaThumbUrl = (prefix: string, mid: number) => `${prefix}/media/${mid}/thumbnail`;
export const cacheBust = () => `_=${Date.now()}`;

// ---- REST ----

export const getCameras = () => jsonFetch<CameraInfo[]>("/api/cameras");
export const getCamera = (prefix: string, id: string) =>
  jsonFetch<CameraInfo>(`${prefix}/api/cameras/${id}`);
export const refreshCameras = () =>
  jsonFetch<CameraInfo[]>("/api/cameras/refresh", { method: "POST" });
export const getHosts = () => jsonFetch<HostInfo[]>("/api/hosts");
export const getSystem = () => jsonFetch<SystemInfo>("/api/system");
export const getNodeConfig = () => jsonFetch<import("../types").NodeConfig>("/api/v1/node/config");
export const getNodeCapabilities = (nodeKey: string, probe = false) => {
  const path = nodeKey === "local"
    ? "/api/v1/node/capabilities"
    : `/api/v1/fleet/nodes/${encodeURIComponent(nodeKey)}/capabilities`;
  return jsonFetch<import("../types").NodeCapabilities>(`${path}${probe ? "?probe=true" : ""}`, { cache: "no-store" });
};
export const updateNodeConfig = (body: import("../types").NodeConfigUpdate) =>
  jsonFetch<import("../types").NodeConfig>("/api/v1/node/config", {
    method: "PATCH",
    body: JSON.stringify(body),
  });
export const getUpdate = () =>
  jsonFetch<{ current: string; latest: string | null; available: boolean }>("/api/update");
export const getAi = () => jsonFetch<import("../types").AIInfo>("/api/ai");
export const aiTest = (cameraId: string) =>
  jsonFetch<import("../types").AITestResult>("/api/ai/test", {
    method: "POST",
    body: JSON.stringify({ camera_id: cameraId }),
  });
export const updateAi = (body: import("../types").AIUpdate) =>
  jsonFetch<import("../types").AIInfo>("/api/ai", { method: "POST", body: JSON.stringify(body) });
export const getOllamaModels = () =>
  jsonFetch<import("../types").OllamaModelsInfo>("/api/ai/models");
export const pullModel = (model: string) =>
  jsonFetch<import("../types").AIPullStatus>("/api/ai/pull", {
    method: "POST",
    body: JSON.stringify({ model }),
  });
export const getPullProgress = () =>
  jsonFetch<import("../types").AIPullStatus>("/api/ai/pull");
export const loadModel = (model: string) =>
  jsonFetch<import("../types").AIInfo>("/api/ai/load", {
    method: "POST",
    body: JSON.stringify({ model }),
  });

// ---- plugins ----

export const getPlugins = () => jsonFetch<import("../types").PluginsInfo>("/api/plugins");

// ---- streaming defaults (global) ----

export const getStreaming = () => jsonFetch<import("../types").StreamingDefaults>("/api/streaming");
export const updateStreaming = (body: Partial<import("../types").StreamingDefaults>) =>
  jsonFetch<import("../types").StreamingDefaults>("/api/streaming", {
    method: "POST",
    body: JSON.stringify(body),
  });

// ---- storage / recording / retention ----

export const getStorage = () => jsonFetch<import("../types").StorageInfo>("/api/storage");
export const updateStorage = (body: import("../types").StorageUpdate) =>
  jsonFetch<import("../types").StorageInfo>("/api/storage", {
    method: "POST",
    body: JSON.stringify(body),
  });

// Folder picker: lists sub-folders on a node (prefix "" = this node, or a peer's
// "/proxy/<key>" so the save location can be browsed on the storage node).
export const browseFs = (prefix: string, path: string, showHidden = false) =>
  jsonFetch<import("../types").FsBrowseInfo>(
    `${prefix}/api/fs/browse?path=${encodeURIComponent(path)}${showHidden ? "&show_hidden=true" : ""}`,
  );
// A peer's own storage settings (through the proxy) — used to set the save
// folder on the storage node from here.
export const getStorageAt = (prefix: string) =>
  jsonFetch<import("../types").StorageInfo>(`${prefix}/api/storage?scope=local`);
export const updateStorageAt = (prefix: string, body: import("../types").StorageUpdate) =>
  jsonFetch<import("../types").StorageInfo>(`${prefix}/api/storage`, {
    method: "POST",
    body: JSON.stringify(body),
  });

// ---- integrations (HomeKit / Home Assistant) ----

export const getIntegrations = () =>
  jsonFetch<import("../types").IntegrationsInfo>("/api/integrations");
export const updateHomeKit = (body: import("../types").HomeKitUpdate) =>
  jsonFetch<import("../types").HomeKitStatus>("/api/integrations/homekit", {
    method: "POST",
    body: JSON.stringify(body),
  });
export const resetHomeKit = () =>
  jsonFetch<import("../types").HomeKitStatus>("/api/integrations/homekit/reset", {
    method: "POST",
  });
export const updateHomeAssistant = (body: import("../types").HomeAssistantUpdate) =>
  jsonFetch<import("../types").HomeAssistantStatus>("/api/integrations/homeassistant", {
    method: "POST",
    body: JSON.stringify(body),
  });
const haPost = <T>(action: string, body: object) =>
  jsonFetch<T>(`/api/integrations/homeassistant/${action}`, {
    method: "POST",
    body: JSON.stringify(body),
  });
export const findHomeAssistant = (body: { deep?: boolean; url?: string }) =>
  haPost<import("../types").HomeAssistantStatus>("find", body);
export const connectHomeAssistant = (url: string) =>
  haPost<{ authorize_url: string }>("connect", { url, origin: window.location.origin });
export const syncHomeAssistant = (body: { restore?: boolean }) =>
  haPost<import("../types").HomeAssistantStatus>("sync", body);
export const disconnectHomeAssistant = (body: { remove?: boolean }) =>
  haPost<import("../types").HomeAssistantStatus>("disconnect", body);

// ---- notifications ----

export const getNotifications = () =>
  jsonFetch<import("../types").NotificationsInfo>("/api/notifications");
export const updateNotifications = (body: import("../types").NotificationsUpdate) =>
  jsonFetch<import("../types").NotificationsInfo>("/api/notifications", {
    method: "POST",
    body: JSON.stringify(body),
  });
export const testNotification = () =>
  jsonFetch<{ ok: boolean; detail?: string }>("/api/notifications/test", { method: "POST" });

// ---- model training ----

export const getTraining = () => jsonFetch<import("../types").TrainingInfo>("/api/training");
export const updateCollection = (body: import("../types").CollectionUpdate) =>
  jsonFetch<import("../types").TrainingInfo>("/api/training/collection", {
    method: "POST",
    body: JSON.stringify(body),
  });

export const getDatasets = () => jsonFetch<import("../types").DatasetInfo[]>("/api/datasets");
export const createDataset = (body: {
  name: string;
  note?: string;
  task?: import("../types").DatasetTask;
}) =>
  jsonFetch<import("../types").DatasetInfo>("/api/datasets", {
    method: "POST",
    body: JSON.stringify(body),
  });
export const deleteDataset = (id: number) =>
  jsonFetch<{ ok: boolean }>(`/api/datasets/${id}`, { method: "DELETE" });
export const importEvents = (id: number) =>
  jsonFetch<import("../types").DatasetInfo>(`/api/datasets/${id}/import-events`, { method: "POST" });

export const getSamples = (datasetId: number, label?: string, limit = 200) =>
  jsonFetch<import("../types").SampleInfo[]>(
    `/api/datasets/${datasetId}/samples${qs({ label, limit })}`,
  );
export const relabelSample = (id: number, label: string | null) =>
  jsonFetch<import("../types").SampleInfo>(`/api/samples/${id}`, {
    method: "PATCH",
    body: JSON.stringify({ label }),
  });
export const deleteSample = (id: number) =>
  jsonFetch<{ ok: boolean }>(`/api/samples/${id}`, { method: "DELETE" });
export const sampleThumbUrl = (id: number) => `/datasets/sample/${id}/thumbnail`;
export const sampleImageUrl = (id: number) => `/datasets/sample/${id}/image`;

export const getAnnotations = (sampleId: number) =>
  jsonFetch<import("../types").SampleAnnotations>(`/api/samples/${sampleId}/annotations`);
export const setAnnotations = (sampleId: number, boxes: import("../types").AnnotationBox[]) =>
  jsonFetch<import("../types").SampleAnnotations>(`/api/samples/${sampleId}/annotations`, {
    method: "PUT",
    body: JSON.stringify({ boxes }),
  });
export const detectObjects = (prefix: string, id: string) =>
  jsonFetch<import("../types").DetectionResult>(`${prefix}/api/cameras/${id}/detect`, {
    method: "POST",
  });

export const getDetection = () =>
  jsonFetch<import("../types").DetectionInfo>("/api/detection");
export const updateDetection = (body: import("../types").DetectionUpdate) =>
  jsonFetch<import("../types").DetectionInfo>("/api/detection", {
    method: "POST",
    body: JSON.stringify(body),
  });

export const getMcp = () => jsonFetch<import("../types").McpInfo>("/api/mcp");
export const updateMcp = (body: { enabled?: boolean; http_enabled?: boolean }) =>
  jsonFetch<import("../types").McpInfo>("/api/mcp", { method: "POST", body: JSON.stringify(body) });

export const getPluginsMarket = (refresh = false) =>
  jsonFetch<import("../types").PluginsMarketInfo>(`/api/plugins/market${refresh ? "?refresh=true" : ""}`);
export const installPlugin = (id: string) =>
  jsonFetch<import("../types").PluginsMarketInfo>("/api/plugins/market/install", {
    method: "POST",
    body: JSON.stringify({ id }),
  });
export const uninstallPlugin = (stem: string) =>
  jsonFetch<import("../types").PluginsMarketInfo>(`/api/plugins/installed/${encodeURIComponent(stem)}`, {
    method: "DELETE",
  });
export const togglePlugin = (stem: string, enabled: boolean) =>
  jsonFetch<import("../types").PluginsMarketInfo>(
    `/api/plugins/installed/${encodeURIComponent(stem)}/toggle`,
    { method: "POST", body: JSON.stringify({ enabled }) },
  );
export const reloadPlugins = () =>
  jsonFetch<import("../types").PluginsMarketInfo>("/api/plugins/reload", { method: "POST" });

export const getModels = () => jsonFetch<import("../types").ModelInfo[]>("/api/models");
export const registerModel = (body: {
  name: string;
  path: string;
  task?: import("../types").DatasetTask;
}) =>
  jsonFetch<import("../types").ModelInfo>("/api/models", {
    method: "POST",
    body: JSON.stringify(body),
  });
export const activateModel = (id: number) =>
  jsonFetch<import("../types").ModelInfo>(`/api/models/${id}/activate`, { method: "POST" });
export const deactivateModel = () =>
  jsonFetch<{ ok: boolean }>("/api/models/deactivate", { method: "POST" });
export const deleteModel = (id: number) =>
  jsonFetch<{ ok: boolean }>(`/api/models/${id}`, { method: "DELETE" });

// ---- active learning ----

export const getActiveLearning = () =>
  jsonFetch<import("../types").ActiveLearningInfo>("/api/active-learning");
export const updateActiveLearning = (body: import("../types").ActiveLearningSettings) =>
  jsonFetch<import("../types").ActiveLearningInfo>("/api/active-learning/settings", {
    method: "POST",
    body: JSON.stringify(body),
  });
export const startActiveLearning = () =>
  jsonFetch<import("../types").ActiveLearningInfo>("/api/active-learning/start", {
    method: "POST",
  });
export const stopActiveLearning = () =>
  jsonFetch<import("../types").ActiveLearningInfo>("/api/active-learning/stop", {
    method: "POST",
  });
export const getLabelingBackends = () =>
  jsonFetch<import("../types").LabelingBackendInfo[]>("/api/active-learning/backends");
export const getFinetuneBackends = () =>
  jsonFetch<import("../types").FinetuneBackendInfo[]>("/api/active-learning/finetune-backends");
export const testLabelStudio = () =>
  jsonFetch<import("../types").LabelStudioStatusInfo>("/api/active-learning/labelstudio/test", {
    method: "POST",
  });
export const getLabelStudioProjects = () =>
  jsonFetch<import("../types").LabelStudioProjectInfo[]>(
    "/api/active-learning/labelstudio/projects",
  );
export const syncActiveLearning = () =>
  jsonFetch<import("../types").ActiveLearningSyncResult>("/api/active-learning/sync", {
    method: "POST",
  });
export const startActiveLearningTrain = (body: { epochs?: number }) =>
  jsonFetch<import("../types").TrainingRunInfo>("/api/active-learning/train", {
    method: "POST",
    body: JSON.stringify(body),
  });

export const getRuns = () => jsonFetch<import("../types").TrainingRunInfo[]>("/api/training/runs");
export const startRun = (body: {
  dataset_id: number;
  base_model?: string;
  epochs?: number;
  image_size?: number;
}) =>
  jsonFetch<import("../types").TrainingRunInfo>("/api/training/runs", {
    method: "POST",
    body: JSON.stringify(body),
  });
export const stopRun = (id: number) =>
  jsonFetch<import("../types").TrainingRunInfo>(`/api/training/runs/${id}/stop`, { method: "POST" });
export const eventThumbUrl = (prefix: string, eventId: number) =>
  `${prefix}/events/${eventId}/thumbnail`;
export const reloadSystem = () =>
  jsonFetch<CameraInfo[]>("/api/system/reload", { method: "POST" });
export const restoreHidden = () =>
  jsonFetch<CameraInfo[]>("/api/cameras/restore-hidden", { method: "POST" });

export const restartCamera = (prefix: string, id: string) =>
  jsonFetch<{ ok: boolean }>(`${prefix}/api/cameras/${id}/restart`, { method: "POST" });
export const deleteCamera = (prefix: string, id: string) =>
  jsonFetch<{ ok: boolean }>(`${prefix}/api/cameras/${id}`, { method: "DELETE" });

export const patchCamera = (prefix: string, id: string, update: CameraSettingsUpdate) =>
  jsonFetch<CameraInfo>(`${prefix}/api/cameras/${id}`, {
    method: "PATCH",
    body: JSON.stringify(update),
  });

export const postSnapshot = (prefix: string, id: string) =>
  jsonFetch<{ ok: boolean; media_id: number | null }>(`${prefix}/api/cameras/${id}/snapshot`, {
    method: "POST",
  });

export const startRecording = (prefix: string, id: string) =>
  jsonFetch<{ ok: boolean }>(`${prefix}/api/cameras/${id}/recording/start`, { method: "POST" });

export const stopRecording = (prefix: string, id: string) =>
  jsonFetch<{ ok: boolean; media_id: number | null }>(
    `${prefix}/api/cameras/${id}/recording/stop`,
    { method: "POST" },
  );

export const getMedia = (params: { camera_id?: string; media_type?: string; limit?: number }) =>
  jsonFetch<MediaInfo[]>(
    `/api/media${qs({
      camera_id: params.camera_id,
      media_type: params.media_type,
      limit: params.limit ?? 50,
    })}`,
  );

export const deleteMedia = (prefix: string, mid: number) =>
  jsonFetch<{ ok: boolean }>(`${prefix}/api/media/${mid}`, { method: "DELETE" });

export const getMediaItem = async (prefix: string, mid: number) => {
  // Gallery links are URL input: permit only one known proxy route, never a
  // different origin, arbitrary path, or a traversal into another API.
  if ((prefix !== "" && !/^\/proxy\/[a-z0-9-]+$/.test(prefix)) || !Number.isSafeInteger(mid) || mid < 1) {
    throw new Error("Invalid recording link");
  }
  const item = await jsonFetch<MediaInfo>(`${prefix}/api/media/${mid}`);
  return { ...item, proxy_prefix: prefix };
};

export const getEvents = (params: { camera_id?: string; limit?: number }) =>
  jsonFetch<MotionEventInfo[]>(
    `/api/events${qs({ camera_id: params.camera_id, limit: params.limit ?? 50 })}`,
  );

// ---- timelapse ----

export const getTimelapses = (params: { camera_id?: string; limit?: number } = {}) =>
  jsonFetch<TimelapseInfo[]>(
    `/api/timelapse${qs({ camera_id: params.camera_id, limit: params.limit ?? 100 })}`,
  );

export const getTimelapsePresets = () => jsonFetch<TimelapsePreset[]>("/api/timelapse-presets");

export const getTimelapsePreflight = (prefix: string, cameraId: string) =>
  jsonFetch<TimelapsePreflight>(`${prefix}/api/cameras/${cameraId}/timelapse/preflight`);

export const getTimelapseAnalysisEvents = (prefix: string, tlId: number) =>
  jsonFetch<TimelapseAnalysisEvent[]>(`${prefix}/api/timelapse/${tlId}/analysis-events`);

export const startTimelapse = (prefix: string, id: string, body: TimelapseStartParams) =>
  jsonFetch<TimelapseInfo>(`${prefix}/api/cameras/${id}/timelapse/start`, {
    method: "POST",
    body: JSON.stringify(body),
  });

export const stopTimelapse = (prefix: string, tlId: number) =>
  jsonFetch<TimelapseInfo>(`${prefix}/api/timelapse/${tlId}/stop`, { method: "POST" });

export const encodeTimelapse = (prefix: string, tlId: number) =>
  jsonFetch<TimelapseInfo>(`${prefix}/api/timelapse/${tlId}/encode`, { method: "POST" });

export const deleteTimelapse = (prefix: string, tlId: number) =>
  jsonFetch<{ ok: boolean }>(`${prefix}/api/timelapse/${tlId}`, { method: "DELETE" });

export const smoothTimelapse = (prefix: string, tlId: number, body: TimelapseSmoothParams = {}) =>
  jsonFetch<TimelapseInfo>(`${prefix}/api/timelapse/${tlId}/smooth`, {
    method: "POST",
    body: JSON.stringify(body),
  });

export const getPostprocess = (prefix = "") => jsonFetch<PostprocessInfo>(`${prefix}/api/postprocess`);

export const setPostprocess = (body: { default_engine?: string }) =>
  jsonFetch<PostprocessInfo>("/api/postprocess", { method: "POST", body: JSON.stringify(body) });

export const timelapseFileUrl = (prefix: string, tlId: number) => `${prefix}/timelapse/${tlId}/file`;
export const timelapseSmoothUrl = (prefix: string, tlId: number) =>
  `${prefix}/timelapse/${tlId}/smooth`;
export const timelapseThumbUrl = (prefix: string, tlId: number) =>
  `${prefix}/timelapse/${tlId}/thumbnail`;
export const timelapseFrameUrl = (prefix: string, tlId: number, frame: number) =>
  `${prefix}/timelapse/${tlId}/frame/${frame}`;
