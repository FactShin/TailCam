//! Pure policy selection; no network, filesystem, model or camera work.
//!
//! Ported from `src/tailcam/storage/policy.py`.

use crate::models::{ContentKind, DestinationRef, StoragePolicy};

/// Where content of `kind` from `camera_id` on `origin_node_id` should go.
pub fn destination_for(
    policy: &StoragePolicy,
    kind: ContentKind,
    origin_node_id: &str,
    camera_id: &str,
) -> DestinationRef {
    // Camera+kind > camera > kind. Origin-scoped kinds beat a fleet-wide kind.
    // Among equally specific rules the first one listed wins.
    let mut selected: Option<(&DestinationRef, (u8, bool))> = None;
    for rule in &policy.overrides {
        let matches = rule.origin_node_id.as_deref().is_none_or(|origin| origin == origin_node_id)
            && rule.camera_id.as_deref().is_none_or(|camera| camera == camera_id)
            && rule.content_kind.is_none_or(|rule_kind| rule_kind == kind);
        if !matches {
            continue;
        }
        let has = |text: &Option<String>| text.as_deref().is_some_and(|text| !text.is_empty());
        let rank = (
            2 * u8::from(has(&rule.camera_id)) + u8::from(rule.content_kind.is_some()),
            has(&rule.origin_node_id),
        );
        if selected.is_none_or(|(_, best)| rank > best) {
            selected = Some((&rule.destination, rank));
        }
    }
    selected
        .map_or_else(|| policy.default_destination.clone(), |(destination, _)| destination.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{PolicyOverride, Validate};
    use serde_json::json;

    fn node(n: u8) -> String {
        format!("00000000-0000-4000-8000-0000000000{n:02x}")
    }

    #[test]
    fn policy_specificity_and_origin_camera_identity() {
        let (origin, other) = (node(0xa0), node(0xb0));
        let destinations: Vec<DestinationRef> =
            (0..4).map(|n| DestinationRef::node(node(n))).collect();
        let policy = StoragePolicy::validate(&json!({
            "default_destination": destinations[0],
            "overrides": [
                {"content_kind": "snapshot", "destination": destinations[1]},
                {"origin_node_id": origin, "camera_id": "cam", "destination": destinations[2]},
                {"origin_node_id": origin, "camera_id": "cam", "content_kind": "snapshot",
                 "destination": destinations[3]},
            ],
        }))
        .unwrap();
        let pick = |kind, origin: &str| destination_for(&policy, kind, origin, "cam");
        assert_eq!(pick(ContentKind::Snapshot, &origin), destinations[3]);
        assert_eq!(pick(ContentKind::Recording, &origin), destinations[2]);
        assert_eq!(pick(ContentKind::Snapshot, &other), destinations[1]);
        assert_eq!(pick(ContentKind::Recording, &other), destinations[0]);
        // Another camera on the same origin falls back to the kind rule.
        assert_eq!(
            destination_for(&policy, ContentKind::Snapshot, &origin, "elsewhere"),
            destinations[1]
        );
    }

    #[test]
    fn an_origin_scoped_kind_beats_a_fleet_wide_kind_and_ties_keep_the_first() {
        let origin = node(0xa0);
        let rule = |origin: Option<&str>, n: u8| PolicyOverride {
            origin_node_id: origin.map(str::to_string),
            camera_id: None,
            content_kind: Some(ContentKind::Recording),
            destination: DestinationRef::node(node(n)),
        };
        let mut policy = StoragePolicy::local(node(0));
        policy.overrides = vec![rule(None, 1), rule(Some(&origin), 2)];
        let pick = |policy: &StoragePolicy| {
            destination_for(policy, ContentKind::Recording, &origin, "cam").node_id
        };
        assert_eq!(pick(&policy), node(2));
        // An empty origin is a rule that matches no node at all.
        policy.overrides = vec![rule(Some(""), 3), rule(None, 1)];
        assert_eq!(pick(&policy), node(1));
    }
}
