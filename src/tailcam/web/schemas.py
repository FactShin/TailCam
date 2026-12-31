"""Pydantic request/response models for the REST API."""

from __future__ import annotations

from typing import Literal

from pydantic import BaseModel, ConfigDict, Field, field_validator

from tailcam.node import validate_node_name, validate_roles
from tailcam.training.labels import validate_class_label


class TransformModel(BaseModel):
    rotation: int = 0
    flip_h: bool = False
    flip_v: bool = False


class PropertiesModel(BaseModel):
    width: int | None = None
    height: int | None = None
    fps: int | None = None
    brightness: float | None = None
    contrast: float | None = None
    saturation: float | None = None


class StreamSettingsModel(BaseModel):
    """Device-wide stream settings for a camera (what every viewer gets)."""

    fps: int = Field(default=15, ge=1, le=60)
    quality: int = Field(default=80, ge=1, le=100)
    max_width: int = Field(default=1280, ge=0, le=3840)  # 0 = native


class StreamOverrides(BaseModel):
    """Per-camera overrides; ``null`` for a field means "use the global default"."""

    fps: int | None = Field(default=None, ge=1, le=60)
    quality: int | None = Field(default=None, ge=1, le=100)
    max_width: int | None = Field(default=None, ge=0, le=3840)


class CameraSettingsUpdate(BaseModel):
    name: str | None = None
    properties: PropertiesModel | None = None
    transform: TransformModel | None = None
    motion_enabled: bool | None = None
    # Explicit ``null`` for a stream field clears that override (inherit global).
    stream: StreamOverrides | None = None
    # Explicit ``null`` = follow the global object-detection switch.
    detection_enabled: bool | None = None
    clear_detection_override: bool = False


class StreamingDefaults(BaseModel):
    """Global stream defaults ([stream] in config.toml) — every camera without
    its own override uses these."""

    fps: int = Field(ge=1, le=60)
    quality: int = Field(ge=1, le=100)
    max_width: int = Field(ge=0, le=3840)


class StreamingDefaultsUpdate(BaseModel):
    fps: int | None = Field(default=None, ge=1, le=60)
    quality: int | None = Field(default=None, ge=1, le=100)
    max_width: int | None = Field(default=None, ge=0, le=3840)


class CameraInfo(BaseModel):
    id: str
    name: str
    backend: str
    status: str
    fps: float
    width: int
    height: int
    recording: bool
    motion_enabled: bool
    properties: dict
    transform: TransformModel
    # Effective device-wide stream settings + which fields are camera overrides.
    stream: StreamSettingsModel = Field(default_factory=StreamSettingsModel)
    stream_overrides: StreamOverrides = Field(default_factory=StreamOverrides)
    # Object detection for this camera (effective) and whether it's an override.
    detection_enabled: bool = False
    detection_override: bool | None = None
    # Why the camera is offline/degraded (e.g. "failed to open device"), if known.
    last_error: str | None = None
    # Multi-host: which node owns this camera, and the prefix to reach its
    # stream/controls through this node ("" = local, "/proxy/<key>" = remote).
    host: str = ""
    proxy_prefix: str = ""


class HostInfo(BaseModel):
    host: str
    node_key: str
    kind: str  # "local" | "peer"
    online: bool
    version: str | None = None
    camera_count: int = 0
    proxy_prefix: str = ""
    node_id: str | None = None
    node_name: str | None = None
    node_roles: list[str] | None = None


class MediaInfo(BaseModel):
    id: int
    camera_id: str
    media_type: str
    created_ts: float
    trigger: str
    size_bytes: int
    has_thumbnail: bool
    # Multi-host: owning node + prefix to reach the file/thumbnail/delete through
    # the node you're viewing ("" = local).
    host: str = ""
    proxy_prefix: str = ""
    # The node whose camera produced this, when a storage node recorded it on
    # that node's behalf ("" = the owning node's own camera).
    source_host: str = ""


class MotionEventInfo(BaseModel):
    id: int
    camera_id: str
    start_ts: float
    end_ts: float | None
    peak_score: float
    recording_id: int | None
    # The clip's owner and viewer-relative route, independent of event ownership.
    recording_host: str = ""
    recording_proxy_prefix: str | None = None
    label: str | None = None  # AI: person/animal/vehicle/… (None = not analyzed)
    description: str | None = None
    confidence: float | None = None
    has_thumb: bool = False
    host: str = ""
    proxy_prefix: str = ""


class PipelineInfo(BaseModel):
    """What actually analyzes frames right now — the single source of truth the
    UI shows (a selected local model silently falling back to Ollama was
    previously invisible)."""

    mode: str = "off"  # local | ollama | off
    model_name: str = ""
    task: str = ""  # classification | detection
    error: str = ""  # why a selected local model isn't running, if so


class AIInfo(BaseModel):
    enabled: bool
    reachable: bool
    model: str
    model_present: bool
    base_url: str = ""
    provider: str = "ollama"
    pipeline: PipelineInfo = Field(default_factory=PipelineInfo)


class AITestRequest(BaseModel):
    camera_id: str


class AITestResult(BaseModel):
    ok: bool
    engine: str = ""  # local | ollama
    label: str | None = None
    confidence: float | None = None
    description: str | None = None
    error: str = ""


class AIUpdate(BaseModel):
    enabled: bool | None = None
    model: str | None = None
    base_url: str | None = None
    provider: str | None = None


class PluginEntry(BaseModel):
    id: str
    name: str
    kind: str  # ai | notification | other
    description: str = ""
    version: str = ""
    builtin: bool = False


class ProviderEntry(BaseModel):
    id: str
    name: str
    description: str = ""


class ChannelEntry(BaseModel):
    id: str
    name: str


class PluginsInfo(BaseModel):
    plugins: list[PluginEntry] = Field(default_factory=list)
    analyzer_providers: list[ProviderEntry] = Field(default_factory=list)
    notification_channels: list[ChannelEntry] = Field(default_factory=list)
    active_provider: str = "ollama"
    errors: list[str] = Field(default_factory=list)


class MarketPluginEntry(BaseModel):
    """One plugin in the curated marketplace registry."""

    id: str
    name: str
    version: str
    description: str = ""
    author: str = ""
    kinds: list[str] = Field(default_factory=list)  # ai | notification | event | other
    homepage: str = ""
    settings_example: str = ""
    installed: bool = False
    installed_version: str = ""
    update_available: bool = False


class InstalledPluginEntry(BaseModel):
    """A drop-in plugin file on this node."""

    id: str  # file stem — used for enable/disable/uninstall
    file: str
    version: str = ""
    source: str = "manual"  # market | manual
    market_id: str = ""
    enabled: bool = True
    loaded: bool = False  # actually running in the current registry
    update_available: str = ""


class PluginsMarketInfo(BaseModel):
    registry_url: str
    error: str = ""  # registry fetch problem, if any (stale cache may still show)
    market: list[MarketPluginEntry] = Field(default_factory=list)
    installed: list[InstalledPluginEntry] = Field(default_factory=list)
    load_errors: list[str] = Field(default_factory=list)


class PluginInstallRequest(BaseModel):
    id: str


class PluginToggleRequest(BaseModel):
    enabled: bool


# -- home-automation integrations --


class IntegrationCamera(BaseModel):
    id: str
    name: str


class HomeKitStatus(BaseModel):
    enabled: bool
    available: bool  # HAP-python installed
    ffmpeg_present: bool  # needed on the host for live video
    running: bool
    paired: bool
    pin: str = ""
    setup_uri: str | None = None
    setup_qr: str | None = None  # inline SVG of the pairing QR
    bridge_name: str = "TailCam"
    port: int = 51826
    error: str = ""  # why the bridge isn't running (e.g. port in use), if enabled
    selected: list[str] = Field(default_factory=list)  # configured subset; [] = all
    cameras: list[IntegrationCamera] = Field(default_factory=list)  # all available cameras


class HomeKitUpdate(BaseModel):
    enabled: bool | None = None
    bridge_name: str | None = None
    port: int | None = Field(default=None, ge=1, le=65535)
    cameras: list[str] | None = None
    regenerate_pin: bool | None = None


class HACameraEntry(BaseModel):
    camera_id: str
    name: str
    mjpeg_url: str
    still_image_url: str


class HomeInfo(BaseModel):
    name: str
    url: str
    version: str = ""


class FoundHome(HomeInfo):
    id: str


class HALinkCamera(BaseModel):
    camera_id: str
    name: str
    state: Literal["added", "pending", "failed", "removed"] = "pending"
    problem: str = ""


class HomeAssistantLinkInfo(BaseModel):
    """The approved connection to Home Assistant (integrations/ha_link.py)."""

    state: Literal[
        "searching", "not_found", "found", "connecting", "connected",
        "needs_approval", "unreachable",
    ] = "not_found"
    auto_search: bool = True  # looks for one without being asked
    found: list[FoundHome] = Field(default_factory=list)
    home: HomeInfo | None = None
    problem: str = ""  # plain sentence, "" when all is well
    # How Home Assistant fetches the pictures.
    route: Literal["", "this_computer", "tailscale", "local_network"] = ""
    feed_port: int = 8089
    sensors: bool = False  # motion + online sensors are in Home Assistant
    last_sync: str | None = None  # ISO time
    cameras: list[HALinkCamera] = Field(default_factory=list)


class HomeAssistantFind(BaseModel):
    deep: bool = False  # also try port 8123 on every address of the local network
    url: str | None = Field(default=None, max_length=300)  # an address typed by hand


class HomeAssistantConnect(BaseModel):
    url: str = Field(max_length=300)
    origin: str = Field(max_length=300)  # the dashboard's own window.location.origin


class HomeAssistantConnectInfo(BaseModel):
    authorize_url: str


class HomeAssistantSync(BaseModel):
    restore: bool = False  # also add back cameras someone deleted in Home Assistant


class HomeAssistantDisconnect(BaseModel):
    remove: bool = False  # also delete what TailCam added to Home Assistant


class HomeAssistantStatus(BaseModel):
    enabled: bool
    mqtt_available: bool  # paho-mqtt installed
    mqtt_configured: bool  # broker host set
    mqtt_connected: bool
    mqtt_host: str = ""
    mqtt_port: int = 1883
    mqtt_username: str = ""
    mqtt_tls: bool = False
    discovery_prefix: str = "homeassistant"
    node_id: str = "tailcam"
    publish_motion: bool = True
    publish_status: bool = True
    base_url: str = ""
    cameras: list[HACameraEntry] = Field(default_factory=list)
    yaml: str = ""
    link: HomeAssistantLinkInfo = Field(default_factory=HomeAssistantLinkInfo)


class HomeAssistantUpdate(BaseModel):
    enabled: bool | None = None
    mqtt_host: str | None = None
    mqtt_port: int | None = Field(default=None, ge=1, le=65535)
    mqtt_username: str | None = None
    mqtt_password: str | None = None
    mqtt_tls: bool | None = None
    # node_id / discovery_prefix become MQTT topic segments; reject anything
    # that isn't a safe topic token so a stray '/', '+' or '#' can't silently
    # break HA discovery (returns 422 instead of quietly publishing nothing).
    discovery_prefix: str | None = Field(default=None, pattern=r"^[a-zA-Z0-9_-]+$")
    node_id: str | None = Field(default=None, pattern=r"^[a-zA-Z0-9_-]+$")
    publish_motion: bool | None = None
    publish_status: bool | None = None


class IntegrationsInfo(BaseModel):
    homekit: HomeKitStatus
    homeassistant: HomeAssistantStatus


# -- storage / recording / retention --


class StorageNodeInfo(BaseModel):
    """A fleet node as a candidate storage target (this device or a peer)."""

    node_key: str  # "local" or the peer key
    host: str
    online: bool = True
    media_dir: str = ""
    disk_total: int = 0
    disk_free: int = 0
    version: str | None = None
    storage_enabled: bool | None = None


class StorageInfo(BaseModel):
    storage_enabled: bool | None = None
    media_dir: str  # resolved absolute path media is written to
    custom_dir: str = ""  # configured custom path ("" = app default)
    is_default: bool = True
    writable: bool = True
    disk_total: int = 0
    disk_free: int = 0
    disk_used: int = 0
    media_bytes: int = 0
    media_count: int = 0
    timelapse_bytes: int = 0
    # Storage node: where THIS node's cameras are recorded ("" = here).
    node: str = ""
    node_online: bool = True
    node_error: str = ""
    nodes: list[StorageNodeInfo] = Field(default_factory=list)
    low_power_host: bool = False
    # recording (motion auto-save)
    auto_record: bool = False
    record_tail_seconds: float = 5.0
    # retention budget (auto-cleanup is opt-in; nothing is deleted when off)
    retention_enabled: bool = False
    max_gb: float = 10.0
    max_age_days: int = 30


class StorageUpdate(BaseModel):
    media_dir: str | None = None  # custom save dir; "" reverts to default
    node: str | None = Field(default=None, max_length=300)  # storage node; "" = here
    auto_record: bool | None = None
    record_tail_seconds: float | None = None
    retention_enabled: bool | None = None
    max_gb: float | None = None
    max_age_days: int | None = None


class OllamaModelsInfo(BaseModel):
    reachable: bool
    base_url: str = ""
    active_model: str = ""
    installed: list[str] = Field(default_factory=list)


class AIModelRequest(BaseModel):
    model: str = Field(min_length=1, max_length=200)


class AIPullStatus(BaseModel):
    model: str = ""
    active: bool = False  # a download is in progress
    status: str = "idle"  # idle | pulling | success | error
    completed: int = 0
    total: int = 0
    percent: float = 0.0
    detail: str = ""
    error: str | None = None


class TimelapseStartRequest(BaseModel):
    name: str | None = None
    interval_seconds: float | None = Field(default=None, ge=0.1, le=3600)
    output_fps: int | None = Field(default=None, ge=1, le=120)
    duration_seconds: float = Field(default=0.0, ge=0, le=604800)
    jpeg_quality: int | None = Field(default=None, ge=1, le=100)
    max_frames: int | None = Field(default=None, ge=0, le=10_000_000)
    auto_smooth: bool | None = None
    smooth_target_fps: int | None = Field(default=None, ge=1, le=120)
    smooth_interpolate: bool | None = None
    smooth_deflicker: bool | None = None
    smooth_engine: Literal["ffmpeg", "rife"] | None = None
    smooth_quality: Literal["standard", "high", "maximum"] | None = None
    analysis_enabled: bool | None = None
    analysis_cadence_seconds: float | None = Field(default=None, ge=1, le=3600)


class FsEntry(BaseModel):
    name: str
    path: str
    writable: bool = True


class FsBrowseInfo(BaseModel):
    """A directory listing for the save-location picker (folders only)."""

    path: str  # resolved absolute path being listed ("" = roots/mounts)
    parent: str | None = None
    exists: bool = True
    writable: bool = False
    disk_total: int = 0
    disk_free: int = 0
    entries: list[FsEntry] = Field(default_factory=list)
    roots: list[FsEntry] = Field(default_factory=list)  # drives / mounts / home
    error: str = ""


class RemoteRecordingStart(BaseModel):
    """Body a source node sends when it asks this storage node to record one of
    its cameras."""

    trigger: str = Field(default="manual", pattern="^(manual|motion)$")
    fps: int = Field(default=15, ge=1, le=60)
    camera_name: str = ""
    source_host: str = ""


class RemoteRecordingStatus(BaseModel):
    recording: bool


class RemoteTimelapseStart(TimelapseStartRequest):
    camera_name: str = ""
    source_host: str = ""
    source_fps: int | None = Field(default=None, ge=1, le=60)


class TimelapseInfo(BaseModel):
    id: int
    camera_id: str
    name: str
    state: str  # capturing | encoding | complete | interrupted | error
    mode: str
    interval_seconds: float
    output_fps: int
    frames_captured: int
    created_ts: float
    start_ts: float
    end_ts: float | None = None
    size_bytes: int = 0
    width: int = 0
    height: int = 0
    has_video: bool = False
    has_thumb: bool = False
    # Smoothed (interpolated) variant.
    smooth_state: str = "none"  # none | processing | complete | error
    has_smooth: bool = False
    smooth_size_bytes: int = 0
    smooth_engine: str = ""  # ffmpeg | rife
    jpeg_quality: int = 90
    max_frames: int = 0
    auto_smooth: bool = False
    smooth_target_fps: int = 60
    smooth_interpolate: bool = True
    smooth_deflicker: bool = True
    smooth_quality: str = "high"
    analysis_enabled: bool = False
    analysis_cadence_seconds: float = 60.0
    analysis_event_count: int = 0
    analysis_latest_state: str = ""
    host: str = ""
    proxy_prefix: str = ""
    # The node whose camera is captured ("" = the owning node's own camera).
    source_host: str = ""


class TimelapseAnalysisEventInfo(BaseModel):
    id: int
    timelapse_id: int
    frame_number: int
    state: Literal["healthy", "possible_failure", "failure", "uncertain"]
    confidence: float
    description: str
    created_ts: float


class TimelapseSmoothRequest(BaseModel):
    target_fps: int | None = Field(default=None, ge=1, le=120)
    interpolate: bool | None = None
    deflicker: bool | None = None
    engine: Literal["ffmpeg", "rife"] | None = None
    quality: Literal["standard", "high", "maximum"] | None = None


class EngineInfo(BaseModel):
    id: str  # ffmpeg | rife
    label: str
    available: bool
    source: str  # system | bundled | missing
    version: str | None = None


class PostprocessInfo(BaseModel):
    available: bool  # at least one engine usable (ffmpeg is always there)
    default_engine: str  # ffmpeg | rife
    default_target_fps: int = 60
    engines: list[EngineInfo] = []


class PostprocessSettings(BaseModel):
    default_engine: str | None = None  # ffmpeg | rife


class PrinterAnalyzerInfo(BaseModel):
    enabled: bool
    endpoint: str
    model: str
    # Configuration is not a successful model call or a model-presence check.
    reachability: Literal["unchecked"] = "unchecked"


class TimelapseCapabilities(BaseModel):
    host: str
    capture_enabled: bool = True
    capture_reason: str = ""
    printer_analyzer: PrinterAnalyzerInfo
    postprocess: PostprocessInfo


class TimelapsePreflight(BaseModel):
    camera_host: str
    capture_host: str
    configured_storage: str = ""
    route_status: Literal["local", "reachable", "unreachable", "unknown"]
    message: str = ""
    capabilities: TimelapseCapabilities | None = None


# -- model training --------------------------------------------------------


class DatasetInfo(BaseModel):
    id: int
    name: str
    task: str  # classification | detection
    created_ts: float
    note: str = ""
    sample_count: int = 0
    label_counts: dict[str, int] = {}
    # Detection datasets: how many samples carry boxes + boxes-per-class.
    annotated_count: int = 0
    box_label_counts: dict[str, int] = {}


class DatasetCreate(BaseModel):
    name: str
    note: str = ""
    task: Literal["classification", "detection"] = "classification"


class SampleInfo(BaseModel):
    id: int
    dataset_id: int
    label: str | None = None
    source: str
    camera_id: str
    host: str = ""
    created_ts: float
    confidence: float | None = None
    has_thumb: bool = False
    annotation_count: int = 0  # detection: number of boxes drawn on this sample


class SampleRelabel(BaseModel):
    label: str | None = None  # None clears the label

    _safe_class_label = field_validator("label")(validate_class_label)


class AnnotationBox(BaseModel):
    """A bounding box on a detection sample, normalized 0..1 (center + size)."""

    label: str = Field(min_length=1, max_length=64)
    cx: float = Field(ge=0.0, le=1.0)
    cy: float = Field(ge=0.0, le=1.0)
    w: float = Field(gt=0.0, le=1.0)
    h: float = Field(gt=0.0, le=1.0)


class SampleAnnotations(BaseModel):
    sample_id: int
    boxes: list[AnnotationBox] = []


class SampleAnnotationsUpdate(BaseModel):
    boxes: list[AnnotationBox] = Field(default_factory=list, max_length=200)


class DetectionBox(AnnotationBox):
    confidence: float = Field(ge=0.0, le=1.0)


class DetectionResult(BaseModel):
    camera_id: str
    detector_active: bool  # False = no detection model is active
    model_name: str | None = None
    boxes: list[DetectionBox] = []
    # Overlay badge status while the built-in detector provisions itself
    # ("downloading model 42%") or fails — empty when detection is just running.
    note: str = ""


class DetectionInfo(BaseModel):
    """Built-in plug-and-play object detection (boxes + labels, COCO classes)."""

    enabled: bool
    engine: str = ""  # ultralytics | opencv
    model: str = ""
    status: str = "off"  # off | idle | downloading | ready | error
    percent: float = 0.0
    detail: str = ""
    error: str = ""
    confidence: float = 0.45
    classes: list[str] = []
    overlay_default: bool = True
    # Where detection runs: "" = this device, else a peer key / host / URL.
    node: str = ""
    node_reachable: bool = True
    node_error: str = ""
    # Whether this host is low-power (Pi / <2 GB): the UI explains the default.
    low_power_host: bool = False


class DetectionUpdate(BaseModel):
    enabled: bool | None = None
    confidence: float | None = Field(default=None, ge=0.0, le=1.0)
    classes: list[str] | None = None
    overlay_default: bool | None = None
    node: str | None = Field(default=None, max_length=300)


class ImageAnalysisResult(BaseModel):
    """Result of ``POST /api/detect-image`` — detection boxes and/or a label
    for one uploaded JPEG (used by peers that route detection here)."""

    detector_active: bool
    model_name: str | None = None
    boxes: list[DetectionBox] = []
    label: str | None = None
    description: str | None = None
    confidence: float | None = None


class ModelInfo(BaseModel):
    id: int
    name: str
    kind: str  # base | trained | byo
    task: str = "classification"  # classification | detection
    active: bool = False
    base_model: str = ""
    classes: list[str] = []
    metrics: dict = {}
    created_ts: float
    has_artifact: bool = False


class ModelRegister(BaseModel):
    name: str
    path: str
    task: Literal["classification", "detection"] = "classification"


class CollectionUpdate(BaseModel):
    enabled: bool | None = None
    interval_seconds: float | None = None
    auto_label: bool | None = None
    active_dataset_id: int | None = None


class TrainRequest(BaseModel):
    dataset_id: int
    base_model: str | None = None
    epochs: int | None = None
    image_size: int | None = None


class TrainingRunInfo(BaseModel):
    id: int
    dataset_id: int
    model_id: int | None = None
    base_model: str
    status: str  # queued | preparing | training | complete | error | stopped
    epochs: int
    epoch: int
    metrics: dict = {}
    log: str = ""
    created_ts: float
    started_ts: float | None = None
    ended_ts: float | None = None


class TrainingInfo(BaseModel):
    engine_available: bool
    framework: str = "ultralytics"
    version: str | None = None
    device: str = "none"
    collecting: bool = False
    collect_enabled: bool = False
    collect_interval_seconds: float = 30.0
    auto_label: bool = True
    active_dataset_id: int = 0
    active_model_id: int = 0
    classes: list[str] = []
    total_samples: int = 0
    dataset_count: int = 0
    model_count: int = 0
    collected_session: int = 0


class LabelingBackendInfo(BaseModel):
    id: str
    name: str
    kind: str  # detector | vlm | classifier
    available: bool
    detail: str = ""
    boxes: bool = True


class FinetuneBackendInfo(BaseModel):
    id: str
    name: str
    available: bool
    detail: str = ""


class LabelStudioStatusInfo(BaseModel):
    sdk_installed: bool
    configured: bool
    connected: bool
    url: str
    project_id: int = 0
    project_name: str = ""
    error: str = ""


class LabelStudioProjectInfo(BaseModel):
    id: int
    title: str
    task_count: int = 0


class ActiveLearningSettings(BaseModel):
    """PATCH-style update; every field optional. The token is write-only —
    ActiveLearningInfo only reports whether one is set."""

    label_studio_url: str | None = None
    label_studio_token: str | None = None
    project_id: int | None = None
    project_name: str | None = None
    labeling_model: str | None = None
    finetune_model: str | None = None
    source: str | None = None
    interval_seconds: float | None = None
    confidence_threshold: float | None = Field(default=None, ge=0.0, le=1.0)
    review_empty_frames: bool | None = None
    dataset_id: int | None = None
    max_review_per_session: int | None = None


class ActiveLearningInfo(BaseModel):
    """Everything the Active Learning tab renders in one call."""

    running: bool
    started_ts: float | None = None
    frames_processed: int = 0
    auto_labeled: int = 0
    sent_for_review: int = 0
    skipped: int = 0
    errors: int = 0
    last_error: str = ""
    # review queue across sessions (persisted)
    review_pending: int = 0
    review_completed: int = 0
    # settings (token itself never leaves the server)
    label_studio_url: str = ""
    token_set: bool = False
    project_id: int = 0
    project_name: str = ""
    labeling_model: str = ""
    finetune_model: str = ""
    source: str = ""
    interval_seconds: float = 10.0
    confidence_threshold: float = 0.6
    review_empty_frames: bool = False
    dataset_id: int = 0
    max_review_per_session: int = 200
    # environment
    platform: dict = {}
    # training readiness
    annotated_samples: int = 0
    dataset_version: int = 1
    training_ready: bool = False


class ActiveLearningTrainRequest(BaseModel):
    epochs: int | None = Field(default=None, ge=1, le=300)


class ActiveLearningSyncResult(BaseModel):
    completed: int
    pending: int
    dataset_version: int = 0


class McpInfo(BaseModel):
    """Everything the MCP page needs to show plug-and-play setup."""

    enabled: bool
    http_enabled: bool
    http_live: bool  # the /mcp endpoint answers right now (enabled + http_enabled)
    tools_count: int
    stdio_command: str  # e.g. "tailcam mcp stdio"
    stdio_args: list[str] = []  # command args for JSON/TOML client configs
    recommended_tools: list[str] = []  # safe starter tool set for autoEnableTools
    tailcam_url: str  # TAILCAM_URL env for stdio (this node's local API)
    http_url_tailnet: str = ""  # https://<magicdns>:8443/mcp when Tailscale is up
    http_url_local: str = ""  # http://localhost:<port>/mcp
    tailscale_running: bool = False
    protocol_version: str = ""  # MCP revision this server speaks by default
    supported_protocol_versions: list[str] = []  # revisions a client may negotiate
    stateless: bool = True  # no sessions: /mcp never issues an Mcp-Session-Id


class McpUpdate(BaseModel):
    enabled: bool | None = None
    http_enabled: bool | None = None


class SystemInfo(BaseModel):
    version: str
    host: str = ""  # this node's identity (used for peer discovery)
    tailscale_installed: bool
    tailscale_running: bool
    access_url: str
    local_url: str
    media_bytes: int
    hidden_count: int = 0  # cameras the user has deleted/forgotten
    # Host profile (Settings shows it; low-power hosts get lighter defaults).
    host_model: str = ""
    ram_gb: float = 0.0
    cpu_count: int = 0
    low_power: bool = False
    node_id: str | None = None
    node_name: str | None = None
    node_roles: list[str] | None = None


class NodeConfigInfo(BaseModel):
    node_id: str
    name: str
    configured_roles: list[str]
    active_roles: list[str]
    restart_required: bool


class NodeConfigUpdate(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    name: str = ""
    roles: list[str] = Field(default_factory=list)

    @field_validator("name", mode="before")
    @classmethod
    def valid_name(cls, value: object) -> str:
        return validate_node_name(value)

    @field_validator("roles", mode="before")
    @classmethod
    def valid_roles(cls, value: object) -> list[str]:
        return validate_roles(value)


class UpdateInfo(BaseModel):
    current: str
    latest: str | None = None
    available: bool = False


class PrincipalInfo(BaseModel):
    actor: str
    display_name: str | None = None
    source: str
    verified: bool
    roles: list[str] = Field(default_factory=list)


class NodeIssueInfo(BaseModel):
    code: str
    severity: str
    summary: str
    detail: str | None = None


class TaskReadinessInfo(BaseModel):
    id: str
    label: str
    state: Literal["ready", "unavailable", "disabled", "unchecked"]
    code: str
    detail: str
    checked_at: float = Field(ge=0, allow_inf_nan=False)


class ReadinessCapacityInfo(BaseModel):
    cpu_count: int = Field(ge=0)
    total_ram_bytes: int = Field(ge=0)
    media_free_bytes: int | None = Field(default=None, ge=0)
    media_total_bytes: int | None = Field(default=None, ge=0)
    media_writable: bool | None = None


class NodeReadinessInfo(BaseModel):
    checked_at: float = Field(ge=0, allow_inf_nan=False)
    capacity: ReadinessCapacityInfo
    tasks: list[TaskReadinessInfo]
    probe_supported: bool = False


class NodeCapabilitiesInfo(BaseModel):
    api_version: str
    capabilities: list[str]
    actions: list[str]
    principal: PrincipalInfo
    node_id: str | None = None
    node_name: str | None = None
    node_roles: list[str] | None = None
    readiness: NodeReadinessInfo | None = None


class NodeHealthInfo(BaseModel):
    host: str
    version: str
    platform: str
    python_version: str
    uptime_seconds: float
    tailscale_installed: bool
    tailscale_running: bool
    tailscale_served: bool
    access_url: str
    local_url: str
    camera_total: int
    camera_online: int
    camera_offline: int
    camera_degraded: int
    camera_recording: int
    media_bytes: int
    timelapse_bytes: int
    update_current: str
    update_latest: str | None = None
    update_available: bool
    ai_enabled: bool
    ai_reachable: bool
    ai_model: str
    ai_model_present: bool
    issues: list[NodeIssueInfo] = Field(default_factory=list)


class AuditEventInfo(BaseModel):
    id: int
    created_ts: float
    actor: str
    source: str
    action: str
    target: str
    result: str
    detail: str | None = None
    metadata: dict = Field(default_factory=dict)


class NodeActionResponse(BaseModel):
    action: str
    target: str
    result: str
    detail: str
    health: NodeHealthInfo


class NotificationsInfo(BaseModel):
    enabled: bool = False
    discord_webhook: str = ""
    telegram_token: str = ""
    telegram_chat_id: str = ""
    webhook_url: str = ""
    notify_motion: bool = True
    notify_camera_offline: bool = True
    notify_training: bool = True
    min_confidence: float = 0.0
    labels: list[str] = Field(default_factory=list)
    cooldown_seconds: float = 60.0
    channels: list[str] = Field(default_factory=list)  # which channels are configured


class NotificationsUpdate(BaseModel):
    enabled: bool | None = None
    discord_webhook: str | None = None
    telegram_token: str | None = None
    telegram_chat_id: str | None = None
    webhook_url: str | None = None
    notify_motion: bool | None = None
    notify_camera_offline: bool | None = None
    notify_training: bool | None = None
    min_confidence: float | None = None
    labels: list[str] | None = None
    cooldown_seconds: float | None = None


class OkResponse(BaseModel):
    ok: bool = True
    detail: str | None = None


class MediaCreatedResponse(BaseModel):
    ok: bool = True
    media_id: int | None = None
