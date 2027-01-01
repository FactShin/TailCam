BEGIN TRANSACTION;
CREATE TABLE al_review_items (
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
CREATE TABLE audit_events (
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
INSERT INTO "audit_events" VALUES(1,1790000500.0,'local','local','node.config','node','ok','roles updated','{}');
CREATE TABLE cameras (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL,
        backend TEXT NOT NULL,
        settings_json TEXT NOT NULL,
        last_seen REAL NOT NULL
    );
INSERT INTO "cameras" VALUES('synthetic-0','Workshop','synthetic','{"properties": {"width": 1280, "height": 720, "fps": 30}, "transform": {"rotation": 180, "flip_h": false, "flip_v": false}, "motion_enabled": false, "stream": {"fps": 12}}',1790000000.0);
CREATE TABLE dataset_samples (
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
CREATE TABLE datasets (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        task TEXT NOT NULL DEFAULT 'classification',
        created_ts REAL NOT NULL,
        note TEXT NOT NULL DEFAULT '',
        version INTEGER NOT NULL DEFAULT 1
    );
INSERT INTO "datasets" VALUES(1,'Workshop set','detection',1790000400.0,'',1);
CREATE TABLE media (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        camera_id TEXT NOT NULL,
        media_type TEXT NOT NULL,
        path TEXT NOT NULL,
        thumbnail TEXT,
        created_ts REAL NOT NULL,
        trigger TEXT NOT NULL DEFAULT 'manual',
        size_bytes INTEGER NOT NULL DEFAULT 0
    , source_host TEXT NOT NULL DEFAULT '');
INSERT INTO "media" VALUES(1,'synthetic-0','snapshot','{MEDIA}/synthetic-0_20260921-100000-000.jpg','{MEDIA}/thumbnails/synthetic-0_20260921-100000-000.jpg',1790000010.0,'manual',2048,'');
INSERT INTO "media" VALUES(2,'synthetic-0','recording','{MEDIA}/synthetic-0_20260921-100100.mp4','{MEDIA}/thumbnails/synthetic-0_20260921-100100.mp4.jpg',1790000070.0,'motion',4096,'');
CREATE TABLE models (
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
CREATE TABLE motion_events (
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
    , recording_host TEXT NOT NULL DEFAULT '');
INSERT INTO "motion_events" VALUES(1,'synthetic-0',1790000070.0,1790000082.0,0.37,2,'person','a person at the workbench',0.91,'{MEDIA}/thumbnails/event_synthetic-0_20260921-100100-000.jpg','');
INSERT INTO "motion_events" VALUES(2,'synthetic-0',1790000300.0,NULL,0.12,NULL,NULL,NULL,NULL,NULL,'');
CREATE TABLE node_identity (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        node_id TEXT NOT NULL UNIQUE
    );
INSERT INTO "node_identity" VALUES(1,'0f7c1b9e-52a4-4d1b-9c3e-7a6f2e8d4b10');
CREATE TABLE sample_annotations (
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
CREATE TABLE schema_version (version INTEGER NOT NULL);
INSERT INTO "schema_version" VALUES(13);
CREATE TABLE timelapse_analysis_events (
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
CREATE TABLE timelapses (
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
    , source_host TEXT NOT NULL DEFAULT '');
CREATE TABLE training_runs (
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
CREATE INDEX idx_media_camera_ts ON media (camera_id, created_ts DESC);
CREATE INDEX idx_events_camera_ts ON motion_events (camera_id, start_ts DESC);
CREATE INDEX idx_timelapses_camera_ts
        ON timelapses (camera_id, created_ts DESC);
CREATE INDEX idx_timelapse_analysis_frame
        ON timelapse_analysis_events (timelapse_id, frame_number);
CREATE INDEX idx_review_status ON al_review_items (status, created_ts DESC);
CREATE INDEX idx_samples_dataset ON dataset_samples (dataset_id, created_ts DESC);
CREATE INDEX idx_annotations_sample ON sample_annotations (sample_id);
CREATE INDEX idx_runs_created ON training_runs (created_ts DESC);
CREATE INDEX idx_audit_ts ON audit_events (created_ts DESC);
DELETE FROM "sqlite_sequence";
COMMIT;
