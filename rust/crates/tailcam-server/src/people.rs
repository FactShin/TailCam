//! Recognising people in what the cameras see.
//!
//! New in 2.0, and off unless `[watch] recognize` switches it on. A face is
//! found, turned upright and read into a signature (`tailcam_ai::faces`),
//! and the signature is compared with those of the people enrolled on this
//! node. A face that is like nobody's is kept for a while, so that someone
//! can say whose it is; a face that is like one already waiting is not kept
//! twice.
//!
//! Everything stays on this node. Nothing here names anyone who was not
//! enrolled by the people running it.

use serde_json::{json, Value};
use tailcam_ai::faces::{self, Face, Signature};
use tailcam_ai::people::{who, Known, Match};
use tailcam_ai::Detection;
use tailcam_imaging::{jpeg, RgbImage};
use tailcam_store::NewFace;

use crate::context::AppContext;

/// How sure the finder must be that something is a face.
const FACE_SCORE: f32 = 0.7;
/// Faces narrower than this hold too little to tell people apart by.
const MIN_FACE: f32 = 28.0;
/// The most faces read in one picture.
const MAX_FACES: usize = 6;
/// How many waiting faces a new one is compared with before it is kept.
const RECENT_UNKNOWN: i64 = 300;
const PICTURE_QUALITY: u8 = 90;

/// One face seen in a picture.
pub struct Seen {
    pub face: Face,
    /// The face upright, as a small JPEG.
    pub picture: Vec<u8>,
    pub signature: Signature,
    pub who: Option<Match>,
}

/// Everyone enrolled, as signatures to compare against.
pub fn enrolled(ctx: &AppContext) -> Vec<Known> {
    ctx.store
        .enrolled_signatures()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(person_id, name, bytes)| {
            Some(Known { person_id, name, signature: faces::from_bytes(&bytes)? })
        })
        .collect()
}

/// A part of a picture, as its own picture.
fn cut(image: &RgbImage, x: u32, y: u32, width: u32, height: u32) -> RgbImage {
    let mut out = RgbImage::new(width, height);
    let stride = width as usize * 3;
    for row in 0..height {
        let from = image.row(y + row);
        out.row_mut(row).copy_from_slice(&from[x as usize * 3..x as usize * 3 + stride]);
    }
    out
}

/// Where to look closer for a face when the whole picture shows none: the
/// upper part of the biggest person in it, with a margin.
fn closer_look(image: &RgbImage, found: &[Detection]) -> Option<(u32, u32, u32, u32)> {
    let person = found
        .iter()
        .filter(|d| d.label.eq_ignore_ascii_case("person") && d.w < 0.98)
        .max_by(|a, b| (a.w * a.h).total_cmp(&(b.w * b.h)))?;
    let (width, height) = (f64::from(image.width), f64::from(image.height));
    let margin = 0.1 * person.w;
    let left = ((person.cx - person.w / 2.0 - margin) * width).max(0.0);
    let right = ((person.cx + person.w / 2.0 + margin) * width).min(width);
    let top = ((person.cy - person.h / 2.0 - margin) * height).max(0.0);
    // A head is in the upper part of a standing or sitting person.
    let bottom = ((person.cy - person.h / 2.0 + 0.6 * person.h) * height).min(height);
    // To the nearest pixel, and never past the picture's edge.
    let (x, y) = ((left.round() as u32).min(image.width), (top.round() as u32).min(image.height));
    let w = ((right - left).round() as u32).min(image.width - x);
    let h = ((bottom - top).round() as u32).min(image.height - y);
    (w >= 32 && h >= 32).then_some((x, y, w, h))
}

/// Find and read the faces in a picture and say whose each is. `found` is
/// what the detector saw in it, used to look closer at a person whose face
/// is too small to find in the whole frame. `None` while the face models
/// are off, still arriving, or failed.
pub fn look(ctx: &AppContext, image: &RgbImage, found: &[Detection]) -> Option<Vec<Seen>> {
    let threshold = ctx.config.read().watch.match_threshold as f32;
    let known = enrolled(ctx);
    ctx.ai.faces.with(|models| {
        let mut faces_found = models.find(image, FACE_SCORE).unwrap_or_default();
        if faces_found.is_empty() {
            if let Some((x, y, w, h)) = closer_look(image, found) {
                let part = cut(image, x, y, w, h);
                faces_found = models.find(&part, FACE_SCORE).unwrap_or_default();
                for face in &mut faces_found {
                    face.x += x as f32;
                    face.y += y as f32;
                    for point in &mut face.points {
                        *point = (point.0 + x as f32, point.1 + y as f32);
                    }
                }
            }
        }
        faces_found
            .into_iter()
            .filter(|face| face.w >= MIN_FACE)
            .take(MAX_FACES)
            .filter_map(|face| {
                let upright = faces::crop(image, &face);
                let signature = models.read(&upright).ok()?;
                let picture = jpeg::encode(&upright, PICTURE_QUALITY).ok()?;
                Some(Seen { who: who(&signature, &known, threshold), face, picture, signature })
            })
            .collect()
    })
}

/// What recognising an event came to.
#[derive(Default)]
pub struct Recognised {
    /// The names of the people recognised, surest first.
    pub names: Vec<String>,
    /// Whether a face was seen that is nobody's enrolled.
    pub stranger: bool,
    /// For the event's insight: one entry per person or stranger.
    pub people: Value,
}

/// Keep a face nobody is enrolled for, unless one like it is already
/// waiting. The id of the row that stands for it either way.
pub fn keep_unknown(
    ctx: &AppContext,
    seen: &Seen,
    camera_id: &str,
    event_id: Option<i64>,
) -> Option<i64> {
    let threshold = ctx.config.read().watch.match_threshold as f32;
    let waiting = ctx.store.unknown_signatures(RECENT_UNKNOWN).unwrap_or_default();
    for (face_id, bytes) in waiting {
        let alike = faces::from_bytes(&bytes)
            .is_some_and(|other| faces::similarity(&seen.signature, &other) >= threshold);
        if alike {
            return Some(face_id);
        }
    }
    ctx.store
        .add_face(&NewFace {
            person_id: None,
            signature: &faces::to_bytes(&seen.signature),
            picture: &seen.picture,
            event_id,
            camera_id,
            score: f64::from(seen.face.score),
            source: "event",
        })
        .ok()
}

fn round3(value: f32) -> f64 {
    (f64::from(value) * 1000.0).round() / 1000.0
}

/// Sum up the faces seen in an event's best frame: who was recognised, and
/// which faces wait to be named.
pub fn of_event(ctx: &AppContext, camera_id: &str, event_id: i64, seen: &[Seen]) -> Recognised {
    let mut matched: Vec<&Match> = Vec::new();
    let mut entries = Vec::new();
    let mut stranger = false;
    for face in seen {
        match &face.who {
            Some(person) => {
                // One entry per person, at their surest.
                match matched.iter_mut().find(|kept| kept.person_id == person.person_id) {
                    Some(kept) if person.similarity > kept.similarity => *kept = person,
                    Some(_) => {}
                    None => matched.push(person),
                }
            }
            None => {
                stranger = true;
                entries.push(json!({
                    "person_id": null,
                    "name": "",
                    "similarity": 0.0,
                    "face_id": keep_unknown(ctx, face, camera_id, Some(event_id)),
                }));
            }
        }
    }
    matched.sort_by(|a, b| b.similarity.total_cmp(&a.similarity));
    let mut people: Vec<Value> = matched
        .iter()
        .map(|person| {
            json!({
                "person_id": person.person_id,
                "name": person.name,
                "similarity": round3(person.similarity),
                "face_id": null,
            })
        })
        .collect();
    people.extend(entries);
    Recognised {
        names: matched.iter().map(|person| person.name.clone()).collect(),
        stranger,
        people: Value::Array(people),
    }
}

/// The reply of `/api/v2/recognize` for one face.
pub fn seen_json(seen: &Seen) -> Value {
    json!({
        "box": {
            "x": seen.face.x, "y": seen.face.y, "w": seen.face.w, "h": seen.face.h,
        },
        "score": round3(seen.face.score),
        "person_id": seen.who.as_ref().map(|person| person.person_id),
        "name": seen.who.as_ref().map(|person| person.name.clone()),
        "similarity": seen.who.as_ref().map(|person| round3(person.similarity)),
    })
}

/// Drop faces nobody named once they are older than the settings allow.
pub fn prune_unknown(ctx: &AppContext) -> usize {
    let days = ctx.config.read().watch.keep_unknown_days;
    if days <= 0 {
        return 0;
    }
    let cutoff = tailcam_store::now() - days as f64 * 86_400.0;
    ctx.store.prune_unknown_faces(cutoff).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(cx: f64, cy: f64, w: f64, h: f64) -> Detection {
        Detection { label: "person".to_string(), confidence: 0.9, cx, cy, w, h }
    }

    #[test]
    fn a_closer_look_is_the_upper_part_of_the_biggest_person() {
        let image = RgbImage::new(1000, 500);
        let found = [
            person(0.2, 0.5, 0.1, 0.4),
            person(0.6, 0.5, 0.2, 0.8),
            Detection { label: "dog".to_string(), ..person(0.5, 0.5, 0.9, 0.9) },
        ];
        // The second person: x from 0.48 to 0.72 of 1000, y from 0.08 of
        // 500 down to six tenths of their height.
        assert_eq!(closer_look(&image, &found), Some((480, 40, 240, 250)));
        // Clamped at the edges of the picture.
        let edge = [person(0.05, 0.5, 0.1, 1.0)];
        let (x, y, w, h) = closer_look(&image, &edge).unwrap();
        assert_eq!((x, y), (0, 0));
        assert!(x + w <= 1000 && y + h <= 500);
        // Nobody, or only a "person" that is the whole frame (a label, not
        // a box): nowhere closer to look.
        assert_eq!(closer_look(&image, &[]), None);
        assert_eq!(closer_look(&image, &[person(0.5, 0.5, 1.0, 1.0)]), None);
    }

    #[test]
    fn a_part_of_a_picture_is_cut_out_whole() {
        let mut image = RgbImage::new(6, 4);
        for (index, pixel) in image.data.chunks_exact_mut(3).enumerate() {
            pixel.copy_from_slice(&[index as u8, 0, 0]);
        }
        let part = cut(&image, 2, 1, 3, 2);
        assert_eq!((part.width, part.height), (3, 2));
        assert_eq!(part.pixel(0, 0), [8, 0, 0]);
        assert_eq!(part.pixel(2, 1), [16, 0, 0]);
    }
}
