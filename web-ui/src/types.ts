// Mirrors TailCam's FastAPI schemas (src/tailcam/web/schemas.py).

export type CameraStatus = "online" | "degraded" | "offline";

export interface Transform {
  rotation: number; // 0 | 90 | 180 | 270
  flip_h: boolean;
  flip_v: boolean;
}

// Device-wide stream settings — what every viewer of a camera gets.
export interface StreamSettings {
  fps: number;
  quality: number;
  max_width: number; // 0 = native
}

// Per-camera overrides; null = inherit the global default.
export interface StreamOverrides {
  fps: number | null;
  quality: number | null;
  max_width: number | null;
}

export interface StreamingDefaults {
  fps: number;
  quality: number;
  max_width: number;
}

export interface CameraInfo {
  id: string;
  name: string;
  backend: string; // "v4l2" | "avfoundation" | "synthetic"
  status: CameraStatus;
  fps: number;
  width: number;
  height: number;
  recording: boolean;
  motion_enabled: boolean;
  properties: Record<string, number | null>;
  transform: Transform;
  stream: StreamSettings;
  stream_overrides: StreamOverrides;
  // Object detection for this camera (effective) and the raw override (null = global).
  detection_enabled: boolean;
  detection_override: boolean | null;
  // Why the camera is offline/degraded, if the server knows (e.g. permissions).
  last_error: string | null;
  // Multi-host: which node owns this camera, and the prefix to reach its
  // stream/controls through the node you're viewing ("" = local).
  host: string;
  proxy_prefix: string;
}

export interface HostInfo {
  host: string;
  node_key: string; // "local" for this node, else the peer key used in /proxy/<key>
  kind: "local" | "peer";
  online: boolean;
  version: string | null;
  camera_count: number;
  proxy_prefix: string;
  // Older peers do not advertise node metadata. Missing roles are unknown,
  // whereas an empty list explicitly means a hub with no local workloads.
  node_id?: string | null;
  node_name?: string | null;
  node_roles?: string[] | null;
}

export type NodeRole = "capture" | "storage" | "analysis" | "training";

export interface NodeConfig {
  node_id: string;
  name: string;
  configured_roles: string[];
  active_roles: string[];
  restart_required: boolean;
}

export interface NodeConfigUpdate {
  name?: string;
  roles?: string[];
}

export type ReadinessState = "ready" | "unavailable" | "disabled" | "unchecked";

export interface NodeReadinessTask {
  id: string;
  label: string;
  state: ReadinessState;
  code: string;
  detail: string;
  checked_at: number;
}

export interface NodeReadiness {
  checked_at: number;
  capacity: {
    cpu_count: number;
    total_ram_bytes: number;
    media_free_bytes: number | null;
    media_total_bytes: number | null;
    media_writable: boolean | null;
  };
  tasks: NodeReadinessTask[];
  probe_supported: boolean;
}

export interface NodeCapabilities {
  api_version: string;
  capabilities: string[];
  actions: string[];
  principal: {
    actor: string;
    display_name: string | null;
    source: string;
    verified: boolean;
    roles: string[];
  };
  node_id?: string | null;
  node_name?: string | null;
  node_roles?: string[] | null;
  readiness?: NodeReadiness | null;
}

export interface CameraSettingsUpdate {
  name?: string;
  properties?: {
    width?: number;
    height?: number;
    fps?: number;
    brightness?: number;
    contrast?: number;
    saturation?: number;
  };
  transform?: Transform;
  motion_enabled?: boolean;
  // Explicit null on a field clears that camera override (inherit global).
  stream?: Partial<StreamOverrides>;
  detection_enabled?: boolean;
  clear_detection_override?: boolean;
}

export interface MediaInfo {
  id: number;
  camera_id: string;
  media_type: "snapshot" | "recording";
  created_ts: number;
  trigger: "manual" | "motion";
  size_bytes: number;
  has_thumbnail: boolean;
  host: string;
  proxy_prefix: string;
  // Node whose camera produced this when a storage node recorded it ("" = own camera).
  source_host: string;
}

export interface MotionEventInfo {
  id: number;
  camera_id: string;
  start_ts: number;
  end_ts: number | null;
  peak_score: number;
  recording_id: number | null;
  recording_host?: string;
  recording_proxy_prefix?: string | null;
  label: string | null;
  description: string | null;
  confidence: number | null;
  has_thumb: boolean;
  host: string;
  proxy_prefix: string;
}

export interface PipelineInfo {
  mode: "local" | "builtin" | "ollama" | "off";
  model_name: string;
  task: string;
  error: string;
}

export interface AIInfo {
  enabled: boolean;
  reachable: boolean;
  model: string;
  model_present: boolean;
  base_url: string;
  pipeline: PipelineInfo;
}

export interface AITestResult {
  ok: boolean;
  engine: string;
  label: string | null;
  confidence: number | null;
  description: string | null;
  error: string;
}

export interface AIUpdate {
  enabled?: boolean;
  model?: string;
  base_url?: string;
}

export interface OllamaModelsInfo {
  reachable: boolean;
  base_url: string;
  active_model: string;
  installed: string[];
}

export interface AIPullStatus {
  model: string;
  active: boolean;
  status: "idle" | "pulling" | "success" | "error";
  completed: number;
  total: number;
  percent: number;
  detail: string;
  error: string | null;
}

// -- plugins --

export interface PluginEntry {
  id: string;
  name: string;
  kind: string;
  description: string;
  version: string;
  builtin: boolean;
}

export interface PluginsInfo {
  plugins: PluginEntry[];
  analyzer_providers: { id: string; name: string; description: string }[];
  notification_channels: { id: string; name: string }[];
  active_provider: string;
  errors: string[];
}

// -- storage / recording / retention --

export interface StorageNodeInfo {
  node_key: string; // "local" or the peer key
  host: string;
  online: boolean;
  media_dir: string;
  disk_total: number;
  disk_free: number;
  version: string | null;
  storage_enabled?: boolean | null;
}

export interface FsEntry {
  name: string;
  path: string;
  writable: boolean;
}

export interface FsBrowseInfo {
  path: string;
  parent: string | null;
  exists: boolean;
  writable: boolean;
  disk_total: number;
  disk_free: number;
  entries: FsEntry[];
  roots: FsEntry[];
  error: string;
}

export interface StorageInfo {
  media_dir: string;
  custom_dir: string;
  is_default: boolean;
  writable: boolean;
  storage_enabled?: boolean | null;
  disk_total: number;
  disk_free: number;
  disk_used: number;
  media_bytes: number;
  media_count: number;
  timelapse_bytes: number;
  // Storage node: where THIS node's cameras are recorded ("" = here).
  node: string;
  node_online: boolean;
  node_error: string;
  nodes: StorageNodeInfo[];
  low_power_host: boolean;
  auto_record: boolean;
  record_tail_seconds: number;
  retention_enabled: boolean;
  max_gb: number;
  max_age_days: number;
}

export interface StorageUpdate {
  media_dir?: string;
  node?: string;
  auto_record?: boolean;
  record_tail_seconds?: number;
  retention_enabled?: boolean;
  max_gb?: number;
  max_age_days?: number;
}

// -- home-automation integrations --

export interface HomeKitStatus {
  enabled: boolean;
  available: boolean;
  ffmpeg_present: boolean;
  running: boolean;
  paired: boolean;
  pin: string;
  setup_uri: string | null;
  setup_qr: string | null;
  bridge_name: string;
  port: number;
  error: string;
  selected: string[];
  cameras: { id: string; name: string }[];
}

export interface HomeKitUpdate {
  enabled?: boolean;
  bridge_name?: string;
  port?: number;
  cameras?: string[];
  regenerate_pin?: boolean;
}

export interface HACameraEntry {
  camera_id: string;
  name: string;
  mjpeg_url: string;
  still_image_url: string;
}

export interface HomeAssistantStatus {
  enabled: boolean;
  mqtt_available: boolean;
  mqtt_configured: boolean;
  mqtt_connected: boolean;
  mqtt_host: string;
  mqtt_port: number;
  mqtt_username: string;
  mqtt_tls: boolean;
  discovery_prefix: string;
  node_id: string;
  publish_motion: boolean;
  publish_status: boolean;
  base_url: string;
  cameras: HACameraEntry[];
  yaml: string;
  link: HomeAssistantLink;
}

export type HomeAssistantLinkState =
  | "searching"
  | "not_found"
  | "found"
  | "connecting"
  | "connected"
  | "needs_approval"
  | "unreachable";

export interface HomeAssistantServer {
  name: string;
  url: string;
  version: string;
}

export interface HomeAssistantLinkCamera {
  camera_id: string;
  name: string;
  state: "added" | "pending" | "failed" | "removed";
  problem: string;
}

/** The one-click connection to a Home Assistant on the network. */
export interface HomeAssistantLink {
  state: HomeAssistantLinkState;
  /** TailCam looks for one without being asked. */
  auto_search: boolean;
  found: (HomeAssistantServer & { id: string })[];
  home: HomeAssistantServer | null;
  problem: string;
  route: "" | "this_computer" | "tailscale" | "local_network";
  feed_port: number;
  sensors: boolean;
  last_sync: string | null;
  cameras: HomeAssistantLinkCamera[];
}

export interface HomeAssistantUpdate {
  enabled?: boolean;
  mqtt_host?: string;
  mqtt_port?: number;
  mqtt_username?: string;
  mqtt_password?: string;
  mqtt_tls?: boolean;
  discovery_prefix?: string;
  node_id?: string;
  publish_motion?: boolean;
  publish_status?: boolean;
}

export interface IntegrationsInfo {
  homekit: HomeKitStatus;
  homeassistant: HomeAssistantStatus;
}

// -- notifications --

export interface NotificationsInfo {
  enabled: boolean;
  discord_webhook: string;
  telegram_token: string;
  telegram_chat_id: string;
  webhook_url: string;
  notify_motion: boolean;
  notify_camera_offline: boolean;
  notify_training: boolean;
  min_confidence: number;
  labels: string[];
  cooldown_seconds: number;
  channels: string[];
}

export type NotificationsUpdate = Partial<Omit<NotificationsInfo, "channels">>;

// -- model training --

export interface TrainingInfo {
  engine_available: boolean;
  framework: string;
  version: string | null;
  device: string;
  collecting: boolean;
  collect_enabled: boolean;
  collect_interval_seconds: number;
  auto_label: boolean;
  active_dataset_id: number;
  active_model_id: number;
  classes: string[];
  total_samples: number;
  dataset_count: number;
  model_count: number;
  collected_session: number;
}

export interface CollectionUpdate {
  enabled?: boolean;
  interval_seconds?: number;
  auto_label?: boolean;
  active_dataset_id?: number;
}

export type DatasetTask = "classification" | "detection";

export interface DatasetInfo {
  id: number;
  name: string;
  task: DatasetTask;
  created_ts: number;
  note: string;
  sample_count: number;
  label_counts: Record<string, number>;
  annotated_count: number;
  box_label_counts: Record<string, number>;
}

export interface SampleInfo {
  id: number;
  dataset_id: number;
  label: string | null;
  source: string;
  camera_id: string;
  host: string;
  created_ts: number;
  confidence: number | null;
  has_thumb: boolean;
  annotation_count: number;
}

// A bounding box, normalized 0..1 (center + size) — matches the backend.
export interface AnnotationBox {
  label: string;
  cx: number;
  cy: number;
  w: number;
  h: number;
}

export interface SampleAnnotations {
  sample_id: number;
  boxes: AnnotationBox[];
}

export interface DetectionBox extends AnnotationBox {
  confidence: number;
}

export interface DetectionResult {
  camera_id: string;
  detector_active: boolean;
  model_name: string | null;
  boxes: DetectionBox[];
  /** Provisioning status ("downloading model 42%") — empty when running. */
  note?: string;
}

/** Built-in plug-and-play object detection (COCO boxes + labels). */
export interface DetectionInfo {
  enabled: boolean;
  engine: string;
  model: string;
  status: "off" | "idle" | "downloading" | "ready" | "error" | "remote";
  percent: number;
  detail: string;
  error: string;
  confidence: number;
  classes: string[];
  overlay_default: boolean;
  // Where detection runs: "" = this device, else a peer key / host / URL.
  node: string;
  node_reachable: boolean;
  node_error: string;
  low_power_host: boolean;
}

export interface DetectionUpdate {
  enabled?: boolean;
  confidence?: number;
  classes?: string[];
  overlay_default?: boolean;
  node?: string;
}

export interface ModelInfo {
  id: number;
  name: string;
  kind: "base" | "trained" | "byo";
  task: DatasetTask;
  active: boolean;
  base_model: string;
  classes: string[];
  metrics: Record<string, unknown>;
  created_ts: number;
  has_artifact: boolean;
}

export type RunStatus = "queued" | "preparing" | "training" | "complete" | "error" | "stopped";

export interface TrainingRunInfo {
  id: number;
  dataset_id: number;
  model_id: number | null;
  base_model: string;
  status: RunStatus;
  epochs: number;
  epoch: number;
  metrics: Record<string, number>;
  log: string;
  created_ts: number;
  started_ts: number | null;
  ended_ts: number | null;
}

// -- active learning --

export interface ActiveLearningInfo {
  running: boolean;
  started_ts: number | null;
  frames_processed: number;
  auto_labeled: number;
  sent_for_review: number;
  skipped: number;
  errors: number;
  last_error: string;
  review_pending: number;
  review_completed: number;
  label_studio_url: string;
  token_set: boolean;
  project_id: number;
  project_name: string;
  labeling_model: string;
  finetune_model: string;
  source: string;
  interval_seconds: number;
  confidence_threshold: number;
  review_empty_frames: boolean;
  dataset_id: number;
  max_review_per_session: number;
  platform: { os: string; device: string; cuda: boolean; mps: boolean };
  annotated_samples: number;
  dataset_version: number;
  training_ready: boolean;
}

export interface ActiveLearningSettings {
  label_studio_url?: string;
  label_studio_token?: string;
  project_id?: number;
  project_name?: string;
  labeling_model?: string;
  finetune_model?: string;
  source?: string;
  interval_seconds?: number;
  confidence_threshold?: number;
  review_empty_frames?: boolean;
  dataset_id?: number;
  max_review_per_session?: number;
}

export interface LabelingBackendInfo {
  id: string;
  name: string;
  kind: "detector" | "vlm" | "classifier";
  available: boolean;
  detail: string;
  boxes: boolean;
}

export interface FinetuneBackendInfo {
  id: string;
  name: string;
  available: boolean;
  detail: string;
}

export interface LabelStudioStatusInfo {
  sdk_installed: boolean;
  configured: boolean;
  connected: boolean;
  url: string;
  project_id: number;
  project_name: string;
  error: string;
}

export interface LabelStudioProjectInfo {
  id: number;
  title: string;
  task_count: number;
}

export interface ActiveLearningSyncResult {
  completed: number;
  pending: number;
  dataset_version: number;
}

export type TimelapseState = "capturing" | "encoding" | "complete" | "interrupted" | "error";

export interface TimelapseInfo {
  id: number;
  camera_id: string;
  name: string;
  state: TimelapseState;
  mode: string; // "interval" (future: "layer")
  interval_seconds: number;
  output_fps: number;
  frames_captured: number;
  created_ts: number;
  start_ts: number;
  end_ts: number | null;
  size_bytes: number;
  width: number;
  height: number;
  has_video: boolean;
  has_thumb: boolean;
  smooth_state: "none" | "processing" | "complete" | "error";
  has_smooth: boolean;
  smooth_size_bytes: number;
  smooth_engine: string; // "ffmpeg" | "rife"
  jpeg_quality: number;
  max_frames: number;
  auto_smooth: boolean;
  smooth_target_fps: number;
  smooth_interpolate: boolean;
  smooth_deflicker: boolean;
  smooth_quality: "standard" | "high" | "maximum";
  analysis_enabled: boolean;
  analysis_cadence_seconds: number;
  analysis_event_count: number;
  analysis_latest_state: string;
  host: string;
  proxy_prefix: string;
  // Node whose camera is captured when a storage node runs the job ("" = own camera).
  source_host: string;
}

export interface TimelapseStartParams {
  name?: string;
  interval_seconds?: number;
  output_fps?: number;
  duration_seconds?: number;
  jpeg_quality?: number;
  max_frames?: number;
  auto_smooth?: boolean;
  smooth_target_fps?: number;
  smooth_interpolate?: boolean;
  smooth_deflicker?: boolean;
  smooth_engine?: "ffmpeg" | "rife";
  smooth_quality?: "standard" | "high" | "maximum";
  analysis_enabled?: boolean;
  analysis_cadence_seconds?: number;
}

export interface TimelapseSmoothParams {
  target_fps?: number;
  interpolate?: boolean;
  deflicker?: boolean;
  engine?: string; // "ffmpeg" | "rife"
  quality?: "standard" | "high" | "maximum";
}

export interface TimelapsePreset {
  name: string;
  settings: TimelapseStartParams;
}

export interface TimelapseAnalysisEvent {
  id: number;
  timelapse_id: number;
  frame_number: number;
  state: "healthy" | "possible_failure" | "failure" | "uncertain";
  confidence: number;
  description: string;
  created_ts: number;
}

export interface EngineInfo {
  id: "ffmpeg" | "rife";
  label: string;
  available: boolean;
  source: "system" | "bundled" | "missing";
  version: string | null;
}

export interface PostprocessInfo {
  available: boolean;
  default_engine: "ffmpeg" | "rife";
  default_target_fps: number;
  engines: EngineInfo[];
}

export interface TimelapseCapabilities {
  host: string;
  capture_enabled?: boolean;
  capture_reason?: string;
  printer_analyzer: {
    enabled: boolean;
    endpoint: string;
    model: string;
    reachability: "unchecked";
  };
  postprocess: PostprocessInfo;
}

export interface TimelapsePreflight {
  camera_host: string;
  capture_host: string;
  configured_storage: string;
  route_status: "local" | "reachable" | "unreachable" | "unknown";
  message: string;
  capabilities: TimelapseCapabilities | null;
}

export interface SystemInfo {
  version: string;
  host: string;
  node_id?: string | null;
  node_name?: string | null;
  node_roles?: string[] | null;
  tailscale_installed: boolean;
  tailscale_running: boolean;
  access_url: string;
  local_url: string;
  media_bytes: number;
  hidden_count: number;
  host_model: string;
  ram_gb: number;
  cpu_count: number;
  low_power: boolean;
}

// How one viewer looks at a stream. Zoom/pan are a viewing gesture (per tab);
// fps/quality/w are optional *caps* used by low-bandwidth tiles — the camera's
// device-wide stream settings apply whenever they're absent, and the server
// never lets a viewer exceed those settings.
export interface ViewParams {
  zoom: number;
  panX: number;
  panY: number;
  fps?: number;
  quality?: number;
  w?: number;
}

export const VIEW_DEFAULT: ViewParams = {
  zoom: 1,
  panX: 0.5,
  panY: 0.5,
};

/** One plugin in the curated marketplace registry. */
export interface MarketPluginEntry {
  id: string;
  name: string;
  version: string;
  description: string;
  author: string;
  kinds: string[];
  homepage: string;
  settings_example: string;
  installed: boolean;
  installed_version: string;
  update_available: boolean;
}

/** A drop-in plugin file installed on this node. */
export interface InstalledPluginEntry {
  id: string;
  file: string;
  version: string;
  source: "market" | "manual";
  market_id: string;
  enabled: boolean;
  loaded: boolean;
  update_available: string;
}

export interface PluginsMarketInfo {
  registry_url: string;
  error: string;
  market: MarketPluginEntry[];
  installed: InstalledPluginEntry[];
  load_errors: string[];
}

/** MCP server status + connection info for the MCP page. */
export interface McpInfo {
  enabled: boolean;
  http_enabled: boolean;
  http_live: boolean;
  tools_count: number;
  stdio_command: string;
  stdio_args: string[];
  recommended_tools: string[];
  tailcam_url: string;
  http_url_tailnet: string;
  http_url_local: string;
  tailscale_running: boolean;
  protocol_version: string;
  supported_protocol_versions: string[];
  stateless: boolean;
}
