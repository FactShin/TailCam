//! The route table, in the order the Python server tries its routes.
//!
//! Order is behaviour: when two patterns fit one URL the earlier wins. Keep
//! this list in the order of `contract/golden/routes.json`; a test compares
//! them entry by entry.

use http::Method;

use crate::api::{ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::router::{asynch, sync, Router};
use crate::spa;

pub mod active;
pub mod ai;
pub mod cameras;
pub mod fleet;
pub mod mcp;
pub mod media;
pub mod node_v1;
pub mod notify;
pub mod plugins;
pub mod remote;
pub mod storage;
pub mod storage_v1;
pub mod stream;
pub mod system;
pub mod timelapse;
pub mod training;
pub mod v2;
pub mod v2_ai;
pub mod v2_people;
pub mod v2_watch;

fn gone(_ctx: &AppContext, _req: &Req) -> HandlerResult {
    Err(ApiError::not_found("Not Found"))
}

pub fn table() -> Router {
    let mut r = Router::new();
    let proxy_methods = [Method::DELETE, Method::GET, Method::PATCH, Method::POST, Method::PUT];

    // New in 2.0, and first so nothing older can shadow it: one settings
    // document per camera and the AI setup view. Fixed paths come before the
    // camera path, which swallows slashes.
    r.get("/api/v2/cameras", asynch(v2::list));
    r.get("/api/v2/defaults", sync(v2::defaults));
    r.patch("/api/v2/defaults", sync(v2::update_defaults));
    r.get("/api/v2/ai", sync(v2_ai::status));
    r.post("/api/v2/ai/check", sync(v2_ai::check));
    r.get("/api/v2/people", sync(v2_people::list));
    r.post("/api/v2/people", sync(v2_people::create));
    r.post("/api/v2/people/{person_id}/faces", sync(v2_people::add_face));
    r.patch("/api/v2/people/{person_id}", sync(v2_people::rename));
    r.delete("/api/v2/people/{person_id}", sync(v2_people::forget));
    r.get("/api/v2/faces", sync(v2_people::faces_list));
    r.get("/api/v2/faces/{face_id}/image", sync(v2_people::face_image));
    r.post("/api/v2/faces/{face_id}/assign", sync(v2_people::assign));
    r.delete("/api/v2/faces/{face_id}", sync(v2_people::delete_face));
    r.post("/api/v2/recognize", sync(v2_people::recognize));
    r.get("/api/v2/watch", sync(v2_watch::get));
    r.patch("/api/v2/watch", sync(v2_watch::update));
    r.get("/api/v2/events/insights", sync(v2_watch::insights));
    r.get("/api/v2/events/{event_id}/evidence", asynch(media::event_evidence));
    r.post("/api/v2/events/{event_id}/describe", sync(v2_watch::describe));
    r.get("/api/v2/events", sync(v2_watch::events));
    r.get(
        "/api/v2/nodes/{node_key}/cameras/{camera_id:path}/capabilities",
        asynch(v2::capabilities),
    );
    r.get("/api/v2/nodes/{node_key}/cameras/{camera_id:path}", asynch(v2::get));
    r.patch("/api/v2/nodes/{node_key}/cameras/{camera_id:path}", asynch(v2::update));

    // Interactive API documentation. The schema is served; the two viewer
    // pages loaded their scripts from a CDN that the content security policy
    // blocks, so they never rendered and are not reproduced.
    r.get("/openapi.json", sync(system::openapi));
    r.get("/api-docs", sync(gone));
    r.get("/docs/oauth2-redirect", sync(gone));
    r.get("/api-redoc", sync(gone));
    r.mount("/static", sync(spa::statics));

    // Streams and files.
    r.get("/stream/{camera_id:path}.mjpg", asynch(stream::mjpeg));
    r.get("/stream/{camera_id:path}/snapshot.jpg", asynch(stream::snapshot));
    r.get("/media/{media_id}/file", asynch(media::media_file));
    r.get("/media/{media_id}/thumbnail", asynch(media::media_thumbnail));
    r.get("/events/{event_id}/thumbnail", asynch(media::event_thumbnail));
    r.get("/timelapse/{tl_id}/file", asynch(media::timelapse_file));
    r.get("/timelapse/{tl_id}/thumbnail", asynch(media::timelapse_thumbnail));
    r.get("/timelapse/{tl_id}/smooth", asynch(media::timelapse_smooth));
    r.get("/timelapse/{tl_id}/frame/{frame_number}", asynch(media::timelapse_frame));
    r.get("/datasets/sample/{sample_id}/thumbnail", asynch(training::sample_thumbnail));
    r.get("/datasets/sample/{sample_id}/image", asynch(training::sample_image));

    // Node management.
    r.get("/api/v1/node/capabilities", sync(node_v1::capabilities));
    r.get("/api/v1/node/config", sync(node_v1::config));
    r.patch("/api/v1/node/config", sync(node_v1::update_config));
    r.get("/api/v1/node/health", sync(node_v1::health));
    r.get("/api/v1/node/audit", sync(node_v1::audit));
    r.post("/api/v1/node/actions/reload", sync(node_v1::reload));

    // Unified storage.
    r.get("/api/v1/storage/policy", sync(storage_v1::get_policy));
    r.patch("/api/v1/storage/policy", sync(storage_v1::set_policy));
    r.get("/api/v1/storage/locations", sync(storage_v1::locations));
    r.get("/api/v1/storage/destinations", asynch(storage_v1::destinations));
    r.post(
        "/api/v1/storage/peer-identities/{node_id}/reset",
        sync(storage_v1::reset_peer_identity),
    );
    r.post("/api/v1/storage/locations", sync(storage_v1::register_location));
    r.patch("/api/v1/storage/locations/{location_id}", sync(storage_v1::update_location));
    r.post("/api/v1/storage/admission", sync(storage_v1::preview_admission));
    r.get("/api/v1/artifacts/changes", sync(storage_v1::artifact_changes));
    r.get("/api/v1/fleet/artifacts", asynch(storage_v1::fleet_artifacts));
    r.get("/api/v1/artifacts", sync(storage_v1::artifacts));
    r.get("/api/v1/artifacts/{artifact_id}", sync(storage_v1::artifact));
    r.get("/api/v1/artifacts/{artifact_id}/file", asynch(storage_v1::content));
    r.get("/api/v1/artifacts/{artifact_id}/content", asynch(storage_v1::content));
    r.delete("/api/v1/artifacts/{artifact_id}", sync(storage_v1::delete_artifact));
    r.patch("/api/v1/artifacts/{artifact_id}/retention", sync(storage_v1::artifact_retention));
    r.post("/api/v1/artifacts/{artifact_id}/transfer", sync(storage_v1::transfer_artifact));
    r.get("/api/v1/transfers", sync(storage_v1::transfers));
    r.post("/api/v1/transfers", sync(storage_v1::begin_transfer));
    r.get("/api/v1/transfers/{transfer_id}", sync(storage_v1::transfer_status));
    r.put("/api/v1/transfers/{transfer_id}/chunks", sync(storage_v1::transfer_chunk));
    r.post("/api/v1/transfers/{transfer_id}/commit", sync(storage_v1::commit_transfer));
    r.post("/api/v1/transfers/{transfer_id}/cancel", sync(storage_v1::cancel_transfer));
    r.post("/api/v1/transfers/{transfer_id}/retry", sync(storage_v1::retry_transfer));
    r.post("/api/v1/storage/migrations/preview", sync(storage_v1::migration_preview));
    r.post("/api/v1/storage/migrations", sync(storage_v1::migration_start));
    r.get("/api/v1/storage/migrations", sync(storage_v1::migrations));
    r.get("/api/v1/storage/migrations/{migration_id}", sync(storage_v1::migration));
    r.post(
        "/api/v1/storage/migrations/{migration_id}/{action}",
        sync(storage_v1::migration_action),
    );

    // Fleet management and the reverse proxy.
    r.get("/api/v1/fleet/nodes/{node_key}/capabilities", asynch(fleet::capabilities));
    r.get("/api/v1/fleet/nodes/{node_key}/health", asynch(fleet::health));
    r.get("/api/v1/fleet/nodes/{node_key}/audit", asynch(fleet::audit));
    r.post("/api/v1/fleet/nodes/{node_key}/actions/reload", asynch(fleet::reload));
    r.route(&proxy_methods, "/proxy/{key}/{path:path}", asynch(fleet::proxy));

    // Active learning.
    r.get("/api/active-learning", sync(active::info));
    r.post("/api/active-learning/settings", sync(active::update_settings));
    r.post("/api/active-learning/start", sync(active::start));
    r.post("/api/active-learning/stop", sync(active::stop));
    r.get("/api/active-learning/backends", sync(active::labeling_backends));
    r.get("/api/active-learning/finetune-backends", sync(active::finetune_backends));
    r.post("/api/active-learning/labelstudio/test", sync(active::test_label_studio));
    r.get("/api/active-learning/labelstudio/projects", sync(active::label_studio_projects));
    r.post("/api/active-learning/sync", sync(active::sync));
    r.post("/api/active-learning/train", sync(active::train));
    r.post("/api/active-learning/runs/{run_id}/stop", sync(active::stop_run));

    // Recording on behalf of another node.
    r.post(
        "/api/remote/{source_key}/cameras/{camera_id:path}/recording/start",
        asynch(remote::recording_start),
    );
    r.post(
        "/api/remote/{source_key}/cameras/{camera_id:path}/recording/stop",
        sync(remote::recording_stop),
    );
    r.get(
        "/api/remote/{source_key}/cameras/{camera_id:path}/recording",
        sync(remote::recording_status),
    );
    r.post(
        "/api/remote/{source_key}/cameras/{camera_id:path}/timelapse/start",
        asynch(timelapse::remote_start),
    );

    // Cameras.
    r.get("/api/cameras", asynch(cameras::list));
    r.post("/api/cameras/refresh", asynch(cameras::refresh));
    r.post("/api/cameras/restore-hidden", asynch(cameras::restore_hidden));
    r.get("/api/hosts", asynch(fleet::hosts));
    r.get("/api/cameras/{camera_id:path}/timelapse/preflight", asynch(timelapse::preflight));
    r.get("/api/cameras/{camera_id:path}", sync(cameras::get));
    r.patch("/api/cameras/{camera_id:path}", sync(cameras::update));
    r.post("/api/cameras/{camera_id:path}/restart", sync(cameras::restart));
    r.delete("/api/cameras/{camera_id:path}", sync(cameras::delete));
    r.post("/api/cameras/{camera_id:path}/snapshot", sync(cameras::snapshot));
    r.post("/api/cameras/{camera_id:path}/recording/start", sync(cameras::start_recording));
    r.post("/api/cameras/{camera_id:path}/recording/stop", sync(cameras::stop_recording));
    r.post("/api/cameras/{camera_id:path}/detect", sync(ai::camera_detect));
    r.post("/api/detect-image", sync(ai::detect_image));
    r.get("/api/detection", sync(ai::detection_info));
    r.post("/api/detection", sync(ai::update_detection));

    // Media, events, timelapse.
    r.get("/api/media", asynch(media::list_media));
    r.get("/api/media/{media_id}", sync(media::get_media));
    r.delete("/api/media/{media_id}", sync(media::delete_media));
    r.get("/api/events", asynch(media::list_events));
    r.get("/api/timelapse-presets", sync(timelapse::presets));
    r.get("/api/timelapse-capabilities", sync(timelapse::capabilities));
    r.get("/api/timelapse", asynch(media::list_timelapses));
    r.post("/api/cameras/{camera_id:path}/timelapse/start", asynch(timelapse::start));
    r.get("/api/timelapse/{tl_id}/analysis-events", sync(timelapse::analysis_events));
    r.get("/api/timelapse/{tl_id}", sync(media::get_timelapse));
    r.post("/api/timelapse/{tl_id}/stop", sync(timelapse::stop));
    r.post("/api/timelapse/{tl_id}/encode", sync(timelapse::encode));
    r.post("/api/timelapse/{tl_id}/smooth", sync(timelapse::smooth));
    r.delete("/api/timelapse/{tl_id}", sync(timelapse::delete));
    r.get("/api/postprocess", sync(timelapse::postprocess));
    r.post("/api/postprocess", sync(timelapse::set_postprocess));

    // Training.
    r.get("/api/training", sync(training::info));
    r.post("/api/training/collection", sync(training::update_collection));
    r.get("/api/datasets", sync(training::list_datasets));
    r.post("/api/datasets", sync(training::create_dataset));
    r.get("/api/datasets/{dataset_id}", sync(training::get_dataset));
    r.delete("/api/datasets/{dataset_id}", sync(training::delete_dataset));
    r.post("/api/datasets/{dataset_id}/import-events", sync(training::import_events));
    r.get("/api/datasets/{dataset_id}/samples", sync(training::list_samples));
    r.patch("/api/samples/{sample_id}", sync(training::relabel_sample));
    r.delete("/api/samples/{sample_id}", sync(training::delete_sample));
    r.get("/api/samples/{sample_id}/annotations", sync(training::get_annotations));
    r.put("/api/samples/{sample_id}/annotations", sync(training::set_annotations));
    r.get("/api/models", sync(training::list_models));
    r.post("/api/models", sync(training::register_model));
    r.post("/api/models/{model_id}/activate", sync(training::activate_model));
    r.post("/api/models/deactivate", sync(training::deactivate_model));
    r.delete("/api/models/{model_id}", sync(training::delete_model));
    r.post("/api/training/runs", sync(training::start_run));
    r.get("/api/training/runs", sync(training::list_runs));
    r.get("/api/training/runs/{run_id}", sync(training::get_run));
    r.post("/api/training/runs/{run_id}/stop", sync(training::stop_run));

    // Settings.
    r.get("/api/system", sync(system::info));
    r.get("/api/streaming", sync(cameras::streaming));
    r.post("/api/streaming", sync(cameras::update_streaming));
    r.post("/api/system/reload", asynch(cameras::system_reload));
    r.get("/api/ai", sync(ai::info));
    r.post("/api/ai", sync(ai::update));
    r.post("/api/ai/test", sync(ai::test));
    r.get("/api/ai/models", sync(ai::models));
    r.post("/api/ai/pull", sync(ai::pull));
    r.get("/api/ai/pull", sync(ai::pull_status));
    r.post("/api/ai/load", sync(ai::load));
    r.get("/api/notifications", sync(notify::notifications));
    r.post("/api/notifications", sync(notify::update_notifications));
    r.post("/api/notifications/test", asynch(notify::test_notification));
    r.get("/api/plugins", sync(plugins::info));
    r.get("/api/mcp", sync(mcp::settings));
    r.post("/api/mcp", sync(mcp::update_settings));
    r.get("/api/plugins/market", sync(plugins::market));
    r.post("/api/plugins/market/install", sync(plugins::install));
    r.delete("/api/plugins/installed/{stem}", sync(plugins::uninstall));
    r.post("/api/plugins/installed/{stem}/toggle", sync(plugins::toggle));
    r.post("/api/plugins/reload", sync(plugins::reload));
    r.get("/api/integrations", sync(notify::integrations));
    r.post("/api/integrations/homekit", sync(notify::update_homekit));
    r.post("/api/integrations/homekit/reset", sync(notify::reset_homekit));
    r.post("/api/integrations/homeassistant", sync(notify::update_homeassistant));
    r.post("/api/integrations/homeassistant/find", sync(notify::find_homeassistant));
    r.post("/api/integrations/homeassistant/connect", sync(notify::connect_homeassistant));
    r.get("/api/integrations/homeassistant/callback", sync(notify::homeassistant_callback));
    r.post("/api/integrations/homeassistant/sync", sync(notify::sync_homeassistant));
    r.post("/api/integrations/homeassistant/disconnect", sync(notify::disconnect_homeassistant));
    r.get("/api/storage", asynch(storage::info));
    r.post("/api/storage", asynch(storage::update));
    r.get("/api/fs/browse", sync(storage::browse));
    r.get("/api/update", sync(storage::update_check));

    // Agents.
    r.get("/mcp", sync(system::mcp_get));
    r.delete("/mcp", sync(mcp::not_post));
    r.post("/mcp", asynch(mcp::post));

    // The dashboard.
    r.mount("/assets", sync(spa::assets));
    r.get("/{full_path:path}", sync(spa::fallback));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::Entry;

    #[test]
    fn the_table_is_the_python_route_table_in_order() {
        let golden: serde_json::Value =
            serde_json::from_str(include_str!("../../../../../contract/golden/routes.json"))
                .unwrap();
        let golden: Vec<String> = golden
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| match entry["kind"].as_str().unwrap() {
                "mount" => format!("MOUNT {}", entry["path"].as_str().unwrap()),
                _ => {
                    let methods: Vec<&str> = entry["methods"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|m| m.as_str().unwrap())
                        .collect();
                    format!("{} {}", methods.join(","), entry["path"].as_str().unwrap())
                }
            })
            .collect();
        let ours: Vec<String> = table()
            .entries()
            .iter()
            .map(|entry| match entry {
                Entry::Mount(mount) => format!("MOUNT {}", mount.prefix),
                Entry::Route(route) => {
                    let mut methods: Vec<&str> = route.methods.iter().map(|m| m.as_str()).collect();
                    methods.sort_unstable();
                    format!("{} {}", methods.join(","), route.pattern.template())
                }
            })
            // The 2.0 additions are not in the 1.x table.
            .filter(|entry: &String| !entry.contains(" /api/v2/"))
            // Nor, yet, are the routes of 1.11's Home Assistant link: this build
            // has them before the reference on `main` does. When `main` is 1.11
            // they are in the golden table, in this order, and this line goes.
            .filter(|entry: &String| !entry.contains(" /api/integrations/homeassistant/"))
            .collect();
        for (index, (expected, actual)) in golden.iter().zip(&ours).enumerate() {
            assert_eq!(expected, actual, "route {index}");
        }
        assert_eq!(golden.len(), ours.len());
    }
}
