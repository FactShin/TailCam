//! `/api/v2/people`, `/api/v2/faces` and `/api/v2/recognize`: the people this
//! node can recognise.
//!
//! New in 2.0. A person is a name and the faces enrolled for them: photos
//! someone uploaded, or faces the cameras saw and someone put a name to.
//! Faces nobody has named wait under `/api/v2/faces?unknown=true`.
//!
//! All of it lives on this node. A face's picture and signature are in its
//! database row, so forgetting a person removes everything about them.

use http::StatusCode;
use serde_json::{json, Value};
use tailcam_ai::faces;
use tailcam_imaging::jpeg;
use tailcam_store::{FaceRecord, NewFace, PersonRecord};

use crate::api::{bytes, json as reply, ApiError, HandlerResult, Req};
use crate::context::AppContext;
use crate::people;
use crate::principal::{self, Role};
use crate::validate::{int, text, Fields, Problems};

/// The largest picture taken for enrolling or recognising.
const MAX_IMAGE_BYTES: usize = 12 * 1024 * 1024;

fn person_json(person: &PersonRecord) -> Value {
    json!({
        "id": person.id,
        "name": person.name,
        "created_ts": person.created_ts,
        "faces": person.faces,
        "last_face_ts": person.last_face_ts,
    })
}

fn face_json(face: &FaceRecord) -> Value {
    json!({
        "id": face.id,
        "person_id": face.person_id,
        "event_id": face.event_id,
        "camera_id": face.camera_id,
        "score": face.score,
        "source": face.source,
        "created_ts": face.created_ts,
    })
}

/// What recognition is doing, in words, and what to do next.
pub fn status(ctx: &AppContext) -> Value {
    let models = ctx.ai.faces.status();
    let enrolled = ctx.store.list_people().map(|people| people.len()).unwrap_or(0);
    let (note, next_step) = match models.state.as_str() {
        "off" if !ctx.has_role("analysis") => (
            "This node does not run the analysis role, so it does not recognise faces itself."
                .to_string(),
            "Recognition runs on the node that does the analysis for this one.",
        ),
        "off" => (
            "Recognising people is off.".to_string(),
            "Switch it on to have faces matched against the people you enrol here.",
        ),
        "idle" => (
            "The face models are fetched the first time they are needed (about 37 MB).".to_string(),
            "",
        ),
        "downloading" => {
            (format!("Fetching the face models: {} ({:.0}%).", models.detail, models.percent), "")
        }
        "error" => (
            format!("The face models could not be made ready: {}", models.error),
            "Check this node's internet connection. It tries again by itself.",
        ),
        _ if enrolled == 0 => (
            "Ready, with nobody enrolled yet: every face is a stranger.".to_string(),
            "Add a person and a few photos of them, or name the faces your cameras have seen.",
        ),
        _ => (
            "Faces are matched against the people enrolled on this node. Nothing leaves it."
                .to_string(),
            "",
        ),
    };
    json!({
        "state": models.state,
        "percent": models.percent,
        "note": note,
        "next_step": next_step,
    })
}

fn person_id(req: &Req) -> Result<i64, ApiError> {
    let problems = Problems::new();
    let id = Fields::path(req, &problems).req_int("person_id", int());
    problems.finish()?;
    Ok(id)
}

fn face_id(req: &Req) -> Result<i64, ApiError> {
    let problems = Problems::new();
    let id = Fields::path(req, &problems).req_int("face_id", int());
    problems.finish()?;
    Ok(id)
}

fn no_person() -> ApiError {
    ApiError::not_found("person not found")
}

fn no_face() -> ApiError {
    ApiError::not_found("face not found")
}

/// A name as it is kept: trimmed, and not empty.
fn name_of(req: &Req) -> Result<String, ApiError> {
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    body.forbid_extra(&["name"]);
    let name = body.req_str("name", text().min(1).max(80));
    problems.finish()?;
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "a name is needed"));
    }
    Ok(name)
}

/// `GET /api/v2/people`
pub fn list(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    // Looking at the page is a reason to have the models ready.
    ctx.ai.faces.ensure_ready();
    let listed = ctx.store.list_people()?;
    Ok(reply(&json!({
        "people": listed.iter().map(person_json).collect::<Vec<_>>(),
        "unknown": ctx.store.count_unknown_faces()?,
        "status": status(ctx),
    })))
}

/// `POST /api/v2/people`
pub fn create(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let name = name_of(req)?;
    let id = ctx.store.add_person(&name)?;
    let person = ctx.store.get_person(id)?.ok_or_else(no_person)?;
    Ok(reply(&person_json(&person)))
}

/// `PATCH /api/v2/people/{person_id}`
pub fn rename(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let id = person_id(req)?;
    let name = name_of(req)?;
    if !ctx.store.rename_person(id, &name)? {
        return Err(no_person());
    }
    let person = ctx.store.get_person(id)?.ok_or_else(no_person)?;
    Ok(reply(&person_json(&person)))
}

/// `DELETE /api/v2/people/{person_id}`: forget a person and every face of
/// theirs.
pub fn forget(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    if !ctx.store.delete_person(person_id(req)?)? {
        return Err(no_person());
    }
    Ok(reply(&json!({ "ok": true, "detail": "forgotten" })))
}

/// Why the face models cannot be used right now, as a 409.
fn not_ready(ctx: &AppContext) -> ApiError {
    let state = status(ctx);
    let note = state["note"].as_str().unwrap_or("The face models are not ready.");
    ApiError::conflict(note.to_string())
}

fn picture(req: &Req) -> Result<tailcam_imaging::RgbImage, ApiError> {
    if req.body.is_empty() || req.body.len() > MAX_IMAGE_BYTES {
        return Err(ApiError::bad_request("image body required (max 12 MB)"));
    }
    jpeg::decode(&req.body).map_err(|_| ApiError::bad_request("could not decode image"))
}

/// `POST /api/v2/people/{person_id}/faces`: enrol a photo (the request body,
/// a JPEG). The largest face in it is the one taken.
pub fn add_face(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let id = person_id(req)?;
    if ctx.store.get_person(id)?.is_none() {
        return Err(no_person());
    }
    let image = picture(req)?;
    let seen = people::look(ctx, &image, &[]).ok_or_else(|| not_ready(ctx))?;
    let largest = seen
        .into_iter()
        .max_by(|a, b| (a.face.w * a.face.h).total_cmp(&(b.face.w * b.face.h)))
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "No face was found in the picture. Use one where the face is clear and \
                 looking roughly at the camera.",
            )
        })?;
    let face = ctx.store.add_face(&NewFace {
        person_id: Some(id),
        signature: &faces::to_bytes(&largest.signature),
        picture: &largest.picture,
        event_id: None,
        camera_id: "",
        score: f64::from(largest.face.score),
        source: "upload",
    })?;
    let record = ctx.store.get_face(face)?.ok_or_else(no_face)?;
    Ok(reply(&face_json(&record)))
}

/// `GET /api/v2/faces`: one person's faces (`person_id=`), or the ones
/// nobody has named (`unknown=true`), newest first.
pub fn faces_list(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let person = query.opt_int("person_id", int().ge(1));
    let unknown = query.bool_or("unknown", false);
    let limit = query.int_or("limit", 100, int().ge(1).le(500));
    problems.finish()?;
    if person.is_none() && !unknown {
        return Err(ApiError::bad_request("say whose faces: person_id=, or unknown=true"));
    }
    let listed = ctx.store.list_faces(person, limit)?;
    Ok(reply(&listed.iter().map(face_json).collect::<Vec<_>>()))
}

/// `GET /api/v2/faces/{face_id}/image`: the face, upright, as a small JPEG.
pub fn face_image(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    let picture = ctx.store.face_picture(face_id(req)?)?.ok_or_else(no_face)?;
    Ok(bytes(StatusCode::OK, "image/jpeg", picture))
}

/// `POST /api/v2/faces/{face_id}/assign`: say whose a face is
/// (`{"person_id": 3}`), or that it is nobody's again (`{"person_id": null}`).
pub fn assign(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    let id = face_id(req)?;
    let problems = Problems::new();
    let body = Fields::of_request(req, &problems)?;
    body.forbid_extra(&["person_id"]);
    if !body.has("person_id") {
        problems.finish()?;
        return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "person_id is needed"));
    }
    let person = body.opt_int("person_id", int().ge(1));
    problems.finish()?;
    if let Some(person) = person {
        if ctx.store.get_person(person)?.is_none() {
            return Err(no_person());
        }
    }
    if !ctx.store.assign_face(id, person)? {
        return Err(no_face());
    }
    let record = ctx.store.get_face(id)?.ok_or_else(no_face)?;
    Ok(reply(&face_json(&record)))
}

/// `DELETE /api/v2/faces/{face_id}`
pub fn delete_face(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Admin)?;
    if !ctx.store.delete_face(face_id(req)?)? {
        return Err(no_face());
    }
    Ok(reply(&json!({ "ok": true, "detail": "deleted" })))
}

/// `POST /api/v2/recognize`: whose faces are in a picture (the request body,
/// a JPEG). The dashboard uses it to try a photo, and nothing is kept.
///
/// A node that leaves the analysis to this one sends its event frames here
/// with `keep=true` and its camera's id: then a face that is nobody's is
/// kept here, where the people are, to be named like any other.
pub fn recognize(ctx: &AppContext, req: &Req) -> HandlerResult {
    principal::require(req, Role::Viewer)?;
    ctx.require_role("analysis")?;
    let problems = Problems::new();
    let query = Fields::query(req, &problems);
    let keep = query.bool_or("keep", false);
    let camera_id = query.str_or("camera_id", "", text().max(300));
    problems.finish()?;
    let image = picture(req)?;
    let Some(seen) = people::look(ctx, &image, &[]) else {
        return Ok(reply(&json!({ "ready": false, "faces": [], "status": status(ctx) })));
    };
    if keep {
        for face in seen.iter().filter(|face| face.who.is_none()) {
            people::keep_unknown(ctx, face, &camera_id, None);
        }
    }
    Ok(reply(&json!({
        "ready": true,
        "faces": seen.iter().map(people::seen_json).collect::<Vec<_>>(),
        "status": status(ctx),
    })))
}
