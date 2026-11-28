-- Verbatim from src/tailcam/persistence/store.py (_SCHEMA), release 1.10.0.
-- Statement text is kept identical so a database created by either
-- implementation has the same sqlite_master contents.
CREATE TABLE IF NOT EXISTS node_identity (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    node_id TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);

CREATE TABLE IF NOT EXISTS cameras (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    backend TEXT NOT NULL,
    settings_json TEXT NOT NULL,
    last_seen REAL NOT NULL
);

CREATE TABLE IF NOT EXISTS media (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    camera_id TEXT NOT NULL,
    media_type TEXT NOT NULL,
    path TEXT NOT NULL,
    thumbnail TEXT,
    created_ts REAL NOT NULL,
    trigger TEXT NOT NULL DEFAULT 'manual',
    size_bytes INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_media_camera_ts ON media (camera_id, created_ts DESC);

CREATE TABLE IF NOT EXISTS motion_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    camera_id TEXT NOT NULL,
    start_ts REAL NOT NULL,
    end_ts REAL,
    peak_score REAL NOT NULL DEFAULT 0,
    recording_id INTEGER,
    label TEXT,
    description TEXT,
    confidence REAL,
    thumb_path TEXT
);

CREATE INDEX IF NOT EXISTS idx_events_camera_ts ON motion_events (camera_id, start_ts DESC);

CREATE TABLE IF NOT EXISTS timelapses (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    camera_id TEXT NOT NULL,
    name TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'capturing',
    mode TEXT NOT NULL DEFAULT 'interval',
    interval_seconds REAL NOT NULL,
    output_fps INTEGER NOT NULL,
    frames_captured INTEGER NOT NULL DEFAULT 0,
    created_ts REAL NOT NULL,
    start_ts REAL NOT NULL,
    end_ts REAL,
    frames_dir TEXT NOT NULL,
    video_path TEXT,
    thumb_path TEXT,
    size_bytes INTEGER NOT NULL DEFAULT 0,
    width INTEGER NOT NULL DEFAULT 0,
    height INTEGER NOT NULL DEFAULT 0,
    smooth_state TEXT NOT NULL DEFAULT 'none',
    smooth_path TEXT,
    smooth_size_bytes INTEGER NOT NULL DEFAULT 0,
    smooth_engine TEXT NOT NULL DEFAULT '',
    jpeg_quality INTEGER NOT NULL DEFAULT 90,
    max_frames INTEGER NOT NULL DEFAULT 0,
    auto_smooth INTEGER NOT NULL DEFAULT 0,
    smooth_target_fps INTEGER NOT NULL DEFAULT 60,
    smooth_interpolate INTEGER NOT NULL DEFAULT 1,
    smooth_deflicker INTEGER NOT NULL DEFAULT 1,
    smooth_quality TEXT NOT NULL DEFAULT 'high',
    analysis_enabled INTEGER NOT NULL DEFAULT 0,
    analysis_cadence_seconds REAL NOT NULL DEFAULT 60
);

CREATE INDEX IF NOT EXISTS idx_timelapses_camera_ts
    ON timelapses (camera_id, created_ts DESC);

CREATE TABLE IF NOT EXISTS timelapse_analysis_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    timelapse_id INTEGER NOT NULL,
    frame_number INTEGER NOT NULL,
    state TEXT NOT NULL,
    confidence REAL NOT NULL,
    description TEXT NOT NULL,
    evidence_path TEXT NOT NULL,
    created_ts REAL NOT NULL,
    FOREIGN KEY(timelapse_id) REFERENCES timelapses(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_timelapse_analysis_frame
    ON timelapse_analysis_events (timelapse_id, frame_number);

CREATE TABLE IF NOT EXISTS datasets (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    task TEXT NOT NULL DEFAULT 'classification',
    created_ts REAL NOT NULL,
    note TEXT NOT NULL DEFAULT '',
    version INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS al_review_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sample_id INTEGER NOT NULL,
    dataset_id INTEGER NOT NULL,
    ls_project_id INTEGER NOT NULL,
    ls_task_id INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    labeling_model TEXT NOT NULL DEFAULT '',
    confidence REAL,
    created_ts REAL NOT NULL,
    completed_ts REAL,
    FOREIGN KEY(sample_id) REFERENCES dataset_samples(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_review_status ON al_review_items (status, created_ts DESC);

CREATE TABLE IF NOT EXISTS dataset_samples (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    dataset_id INTEGER NOT NULL,
    path TEXT NOT NULL,
    thumb TEXT,
    label TEXT,
    source TEXT NOT NULL DEFAULT 'collect',
    camera_id TEXT NOT NULL DEFAULT '',
    host TEXT NOT NULL DEFAULT '',
    created_ts REAL NOT NULL,
    confidence REAL
);

CREATE INDEX IF NOT EXISTS idx_samples_dataset ON dataset_samples (dataset_id, created_ts DESC);

CREATE TABLE IF NOT EXISTS sample_annotations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    sample_id INTEGER NOT NULL,
    label TEXT NOT NULL,
    cx REAL NOT NULL,
    cy REAL NOT NULL,
    w REAL NOT NULL,
    h REAL NOT NULL,
    created_ts REAL NOT NULL,
    FOREIGN KEY(sample_id) REFERENCES dataset_samples(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_annotations_sample ON sample_annotations (sample_id);

CREATE TABLE IF NOT EXISTS models (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'trained',
    path TEXT NOT NULL DEFAULT '',
    classes_json TEXT NOT NULL DEFAULT '[]',
    base_model TEXT NOT NULL DEFAULT '',
    metrics_json TEXT NOT NULL DEFAULT '{}',
    created_ts REAL NOT NULL,
    active INTEGER NOT NULL DEFAULT 0,
    task TEXT NOT NULL DEFAULT 'classification'
);

CREATE TABLE IF NOT EXISTS training_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    dataset_id INTEGER NOT NULL,
    model_id INTEGER,
    base_model TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'queued',
    params_json TEXT NOT NULL DEFAULT '{}',
    metrics_json TEXT NOT NULL DEFAULT '{}',
    log TEXT NOT NULL DEFAULT '',
    epochs INTEGER NOT NULL DEFAULT 0,
    epoch INTEGER NOT NULL DEFAULT 0,
    created_ts REAL NOT NULL,
    started_ts REAL,
    ended_ts REAL
);

CREATE INDEX IF NOT EXISTS idx_runs_created ON training_runs (created_ts DESC);

CREATE TABLE IF NOT EXISTS audit_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_ts REAL NOT NULL,
    actor TEXT NOT NULL,
    source TEXT NOT NULL,
    action TEXT NOT NULL,
    target TEXT NOT NULL,
    result TEXT NOT NULL,
    detail TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}'
);

CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_events (created_ts DESC);
