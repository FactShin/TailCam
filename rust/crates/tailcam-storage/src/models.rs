//! Wire contracts. Filesystem paths belong only to a node's local location records.
//!
//! Ported from `src/tailcam/storage/models.py`. These types are three things
//! at once: the bodies of the storage routes, the protocol between nodes, and
//! the JSON stored in the database's `data` columns, which SQL filters with
//! `json_extract`. So their JSON is exactly pydantic's: the same field names
//! in the same order, every field always present (`null` when unset),
//! booleans as `true`/`false`. A row written by either implementation is read
//! by the other.
//!
//! Reading is deliberately not `#[derive(Deserialize)]`: the Python models
//! accept more than one spelling of a value (see [`crate::lax`]) and reject
//! unknown fields, and both are reproduced by hand in each `check`.

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::lax::{self, Check, Fields};

pub const MAX_INTEGER: i64 = i64::MAX;
pub const MAX_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// A value with a fixed set of spellings (a Python `Literal`).
macro_rules! literal {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $text),+
                }
            }

            pub fn parse(text: &str) -> Option<Self> {
                match text {
                    $($text => Some($name::$variant),)+
                    _ => None,
                }
            }

            fn check(value: &Value) -> Check<Self> {
                value
                    .as_str()
                    .and_then(Self::parse)
                    .ok_or_else(|| concat!("not a valid ", stringify!($name)).to_string())
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }
    };
}

literal! {
    /// What an artifact holds.
    ContentKind {
        Recording => "recording",
        Snapshot => "snapshot",
        Thumbnail => "thumbnail",
        TimelapseFrame => "timelapse_frame",
        TimelapseVideo => "timelapse_video",
        TimelapseSmooth => "timelapse_smooth",
        AnalysisEvidence => "analysis_evidence",
        TrainingSample => "training_sample",
        Annotation => "annotation",
        ModelOutput => "model_output",
        Export => "export",
    }
}

literal! {
    /// What a producer does when the selected owner cannot take the bytes.
    OutagePolicy {
        DestinationRequired => "destination_required",
        LocalSpool => "local_spool",
        Secondary => "secondary",
    }
}

literal! {
    ArtifactState {
        PendingTransfer => "pending_transfer",
        Committed => "committed",
        Replicated => "replicated",
        Failed => "failed",
        Deleted => "deleted",
    }
}

literal! {
    SourceCleanup {
        AfterPrimaryCommit => "after_primary_commit",
        Retain => "retain",
    }
}

literal! {
    LocationState {
        Ready => "ready",
        Missing => "missing",
        Changed => "changed",
        Unwritable => "unwritable",
    }
}

literal! {
    TransferState {
        Receiving => "receiving",
        Verifying => "verifying",
        Committed => "committed",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

literal! {
    TransferDirection {
        Receiver => "receiver",
        Outbound => "outbound",
    }
}

impl ArtifactState {
    /// The bytes are at their owner and verified.
    pub fn is_settled(self) -> bool {
        matches!(self, ArtifactState::Committed | ArtifactState::Replicated)
    }
}

/// Reading a model the way pydantic does.
pub trait Validate: Sized {
    /// The model's name, for log messages.
    const NAME: &'static str;

    /// Build the model from a decoded JSON value, or say what was wrong.
    #[doc(hidden)]
    fn check(value: &Value) -> std::result::Result<Self, String>;

    /// `Model.model_validate(value)`.
    fn validate(value: &Value) -> Result<Self> {
        Self::check(value).map_err(|why| Error::Value(format!("{}: {why}", Self::NAME)))
    }

    /// `Model.model_validate_json(text)`.
    fn from_json(text: &str) -> Result<Self> {
        Self::from_slice(text.as_bytes())
    }

    fn from_slice(bytes: &[u8]) -> Result<Self> {
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|err| Error::Value(format!("{}: invalid JSON: {err}", Self::NAME)))?;
        Self::validate(&value)
    }
}

/// Writing a model the way pydantic does.
pub trait Contract: Validate + Serialize {
    /// `model.model_dump_json()`: compact, every field present.
    fn to_json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }

    /// `model.model_dump(mode="json")`.
    fn to_value(&self) -> Result<Value> {
        Ok(serde_json::to_value(self)?)
    }

    /// Run the model's own rules over a value built in code. The Python
    /// models validate on construction and on assignment, so an instance can
    /// never hold, say, a MIME type with a line break in it; a Rust struct
    /// with public fields can, until it passes through here.
    fn revalidated(&self) -> Result<Self> {
        Self::validate(&self.to_value()?)
    }
}

impl<T: Validate + Serialize> Contract for T {}

// -- destinations and retention ----------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct DestinationRef {
    pub node_id: String,
    pub location_id: Option<String>,
}

impl DestinationRef {
    /// A node's default location.
    pub fn node(node_id: impl Into<String>) -> Self {
        Self { node_id: node_id.into(), location_id: None }
    }

    pub fn new(node_id: impl Into<String>, location_id: Option<String>) -> Self {
        Self { node_id: node_id.into(), location_id }
    }
}

impl Validate for DestinationRef {
    const NAME: &'static str = "DestinationRef";

    fn check(value: &Value) -> Check<Self> {
        let fields = Fields::new(value, &["node_id", "location_id"])?;
        Ok(Self {
            node_id: fields.need("node_id", lax::uuid_string)?,
            location_id: fields.opt("location_id", lax::uuid_string)?,
        })
    }
}

impl<'de> Deserialize<'de> for DestinationRef {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Self::check(&value).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetentionPolicy {
    pub enabled: bool,
    pub max_age_seconds: i64,
    pub min_replicas: i64,
    pub protect: bool,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self { enabled: false, max_age_seconds: 0, min_replicas: 1, protect: false }
    }
}

fn bounded(min: i64, max: i64) -> impl Fn(&Value) -> Check<i64> {
    move |value| lax::int_between(value, i128::from(min), i128::from(max)).map(|n| n as i64)
}

impl Validate for RetentionPolicy {
    const NAME: &'static str = "RetentionPolicy";

    fn check(value: &Value) -> Check<Self> {
        let fields =
            Fields::new(value, &["enabled", "max_age_seconds", "min_replicas", "protect"])?;
        Ok(Self {
            enabled: fields.or("enabled", false, lax::boolean)?,
            max_age_seconds: fields.or("max_age_seconds", 0, bounded(0, MAX_INTEGER))?,
            min_replicas: fields.or("min_replicas", 1, bounded(1, 10))?,
            protect: fields.or("protect", false, lax::boolean)?,
        })
    }
}

// -- policy ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PolicyOverride {
    pub origin_node_id: Option<String>,
    pub camera_id: Option<String>,
    pub content_kind: Option<ContentKind>,
    pub destination: DestinationRef,
}

impl Validate for PolicyOverride {
    const NAME: &'static str = "PolicyOverride";

    fn check(value: &Value) -> Check<Self> {
        let fields =
            Fields::new(value, &["origin_node_id", "camera_id", "content_kind", "destination"])?;
        let mut origin_node_id =
            fields.opt("origin_node_id", |v| lax::string(v).map(str::to_string))?;
        let camera_id = fields.opt("camera_id", |v| {
            let text = lax::string_max(v, 256)?;
            if text.is_empty() {
                return Err("string is empty".to_string());
            }
            Ok(text.to_string())
        })?;
        let content_kind = fields.opt("content_kind", ContentKind::check)?;
        let destination = fields.need("destination", DestinationRef::check)?;
        // An empty origin is kept as it is, and then never matches anything:
        // only a non-empty one is normalised. That is what Python does.
        let has_origin = origin_node_id.as_deref().is_some_and(|origin| !origin.is_empty());
        if camera_id.is_some() && !has_origin {
            return Err("camera overrides require origin_node_id".to_string());
        }
        if has_origin {
            origin_node_id =
                Some(origin_node_id.as_deref().and_then(lax::py_uuid).ok_or_else(|| {
                    "origin_node_id: badly formed hexadecimal UUID string".to_string()
                })?);
        }
        if camera_id.is_none() && content_kind.is_none() {
            return Err("an override requires camera_id or content_kind".to_string());
        }
        Ok(Self { origin_node_id, camera_id, content_kind, destination })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoragePolicy {
    pub revision: i64,
    pub default_destination: DestinationRef,
    pub overrides: Vec<PolicyOverride>,
    pub outage_policy: OutagePolicy,
    pub secondary_destination: Option<DestinationRef>,
    pub zero_local_media: bool,
    pub spool_max_bytes: i64,
    pub spool_max_age_seconds: i64,
    pub workspace_max_bytes: i64,
    pub artifact_max_bytes: i64,
    pub source_cleanup: SourceCleanup,
    pub retention: RetentionPolicy,
}

impl StoragePolicy {
    /// The policy of a node nobody has configured: everything stays here.
    pub fn local(node_id: impl Into<String>) -> Self {
        Self {
            revision: 1,
            default_destination: DestinationRef::node(node_id),
            overrides: Vec::new(),
            outage_policy: OutagePolicy::DestinationRequired,
            secondary_destination: None,
            zero_local_media: false,
            spool_max_bytes: 0,
            spool_max_age_seconds: 86400,
            workspace_max_bytes: 1024 * 1024 * 1024,
            artifact_max_bytes: 16 * 1024 * 1024 * 1024,
            source_cleanup: SourceCleanup::AfterPrimaryCommit,
            retention: RetentionPolicy::default(),
        }
    }

    /// `policy.model_dump(exclude_none=True)` as a TOML table, the form the
    /// in-memory configuration keeps (TOML has no null).
    pub fn to_toml(&self) -> Result<toml::Table> {
        fn without_nulls(value: Value) -> Value {
            match value {
                Value::Object(map) => Value::Object(
                    map.into_iter()
                        .filter(|(_, item)| !item.is_null())
                        .map(|(key, item)| (key, without_nulls(item)))
                        .collect(),
                ),
                Value::Array(items) => Value::Array(items.into_iter().map(without_nulls).collect()),
                other => other,
            }
        }
        Ok(serde_json::from_value(without_nulls(self.to_value()?))?)
    }

    /// A policy written under `[storage.policy]` in `config.toml`.
    pub fn from_toml(table: &toml::Table) -> Result<Self> {
        Self::validate(&serde_json::to_value(table)?)
    }
}

fn list<T>(max: usize, item: impl Fn(&Value) -> Check<T>) -> impl Fn(&Value) -> Check<Vec<T>> {
    move |value| {
        let items = value.as_array().ok_or_else(|| "expected a list".to_string())?;
        if items.len() > max {
            return Err(format!("list has more than {max} items"));
        }
        items.iter().map(&item).collect()
    }
}

impl Validate for StoragePolicy {
    const NAME: &'static str = "StoragePolicy";

    fn check(value: &Value) -> Check<Self> {
        let fields = Fields::new(
            value,
            &[
                "revision",
                "default_destination",
                "overrides",
                "outage_policy",
                "secondary_destination",
                "zero_local_media",
                "spool_max_bytes",
                "spool_max_age_seconds",
                "workspace_max_bytes",
                "artifact_max_bytes",
                "source_cleanup",
                "retention",
            ],
        )?;
        let defaults = Self::local(String::new());
        let policy = Self {
            revision: fields.or("revision", 1, bounded(1, MAX_INTEGER))?,
            default_destination: fields.need("default_destination", DestinationRef::check)?,
            overrides: fields.or("overrides", Vec::new(), list(256, PolicyOverride::check))?,
            outage_policy: fields.or(
                "outage_policy",
                defaults.outage_policy,
                OutagePolicy::check,
            )?,
            secondary_destination: fields.opt("secondary_destination", DestinationRef::check)?,
            zero_local_media: fields.or("zero_local_media", false, lax::boolean)?,
            spool_max_bytes: fields.or("spool_max_bytes", 0, bounded(0, MAX_INTEGER))?,
            spool_max_age_seconds: fields.or(
                "spool_max_age_seconds",
                defaults.spool_max_age_seconds,
                bounded(1, MAX_INTEGER),
            )?,
            workspace_max_bytes: fields.or(
                "workspace_max_bytes",
                defaults.workspace_max_bytes,
                bounded(0, MAX_INTEGER),
            )?,
            artifact_max_bytes: fields.or(
                "artifact_max_bytes",
                defaults.artifact_max_bytes,
                bounded(1, MAX_INTEGER),
            )?,
            source_cleanup: fields.or(
                "source_cleanup",
                defaults.source_cleanup,
                SourceCleanup::check,
            )?,
            retention: fields.or(
                "retention",
                RetentionPolicy::default(),
                RetentionPolicy::check,
            )?,
        };
        if policy.outage_policy == OutagePolicy::Secondary && policy.secondary_destination.is_none()
        {
            return Err("secondary outage policy requires a destination".to_string());
        }
        if policy.outage_policy == OutagePolicy::LocalSpool && policy.spool_max_bytes == 0 {
            return Err("local spool policy requires a positive spool budget".to_string());
        }
        if policy.zero_local_media && policy.outage_policy == OutagePolicy::LocalSpool {
            return Err("zero local media cannot use a local spool".to_string());
        }
        for (index, rule) in policy.overrides.iter().enumerate() {
            let selector = (&rule.origin_node_id, &rule.camera_id, &rule.content_kind);
            if policy.overrides[..index]
                .iter()
                .any(|seen| (&seen.origin_node_id, &seen.camera_id, &seen.content_kind) == selector)
            {
                return Err("duplicate storage override".to_string());
            }
        }
        Ok(policy)
    }
}

// -- locations -------------------------------------------------------------------

/// A registered storage root, as its own node sees it.
///
/// `device` and `inode` identify the root directory itself, so a different
/// disk mounted at the same path is recognised as different. On Unix they are
/// `st_dev` and `st_ino`; on Windows the volume serial number and the file
/// id, which is 128 bits wide on ReFS, hence the width of `inode`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StorageLocation {
    pub location_id: String,
    pub node_id: String,
    pub label: String,
    pub path: String,
    pub marker: String,
    pub device: u64,
    pub inode: u128,
    pub created_at: f64,
    pub quota_bytes: i64,
    pub reserve_bytes: i64,
    pub is_default: bool,
    pub state: LocationState,
    pub used_bytes: i64,
    pub reserved_bytes: i64,
    pub free_bytes: Option<i64>,
    pub allocatable_bytes: Option<i64>,
}

fn timestamp(value: &Value) -> Check<f64> {
    let parsed = lax::float(value)?;
    // `-0.0 >= 0` holds, as in Python.
    if parsed < 0.0 {
        return Err("timestamp is negative".to_string());
    }
    Ok(parsed)
}

/// Integer literals for the identity fields, read from the JSON text itself.
/// A general JSON value cannot hold an integer wider than 64 bits exactly.
#[derive(Deserialize)]
struct ExactIdentity<'a> {
    #[serde(borrow, default)]
    device: Option<&'a RawValue>,
    #[serde(borrow, default)]
    inode: Option<&'a RawValue>,
}

fn exact_integer(raw: Option<&RawValue>) -> Option<u128> {
    let text = raw?.get();
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok())?
}

impl StorageLocation {
    fn check_with(value: &Value, device: Option<u128>, inode: Option<u128>) -> Check<Self> {
        let fields = Fields::new(
            value,
            &[
                "location_id",
                "node_id",
                "label",
                "path",
                "marker",
                "device",
                "inode",
                "created_at",
                "quota_bytes",
                "reserve_bytes",
                "is_default",
                "state",
                "used_bytes",
                "reserved_bytes",
                "free_bytes",
                "allocatable_bytes",
            ],
        )?;
        let device = match device.and_then(|exact| u64::try_from(exact).ok()) {
            Some(exact) if fields.get("device").is_some() => exact,
            _ => fields.need("device", |v| {
                lax::int_between(v, 0, i128::from(u64::MAX)).map(|n| n as u64)
            })?,
        };
        let inode = match inode {
            Some(exact) if fields.get("inode").is_some() => exact,
            _ => fields.need("inode", |v| lax::int_between(v, 0, i128::MAX).map(|n| n as u128))?,
        };
        Ok(Self {
            location_id: fields.need("location_id", lax::uuid_string)?,
            node_id: fields.need("node_id", lax::uuid_string)?,
            label: fields
                .or("label", String::new(), |v| lax::string_max(v, 128).map(str::to_string))?,
            path: fields.need("path", |v| lax::string(v).map(str::to_string))?,
            marker: fields.need("marker", lax::uuid_string)?,
            device,
            inode,
            created_at: fields.need("created_at", timestamp)?,
            quota_bytes: fields.or("quota_bytes", 0, bounded(0, MAX_INTEGER))?,
            reserve_bytes: fields.or("reserve_bytes", 0, bounded(0, MAX_INTEGER))?,
            is_default: fields.or("is_default", false, lax::boolean)?,
            state: fields.or("state", LocationState::Ready, LocationState::check)?,
            used_bytes: fields.or("used_bytes", 0, bounded(0, MAX_INTEGER))?,
            reserved_bytes: fields.or("reserved_bytes", 0, bounded(0, MAX_INTEGER))?,
            free_bytes: fields.opt("free_bytes", bounded(0, MAX_INTEGER))?,
            allocatable_bytes: fields.opt("allocatable_bytes", bounded(0, MAX_INTEGER))?,
        })
    }
}

impl Validate for StorageLocation {
    const NAME: &'static str = "StorageLocation";

    fn check(value: &Value) -> Check<Self> {
        Self::check_with(value, None, None)
    }

    fn from_slice(bytes: &[u8]) -> Result<Self> {
        let invalid = |why: String| Error::Value(format!("{}: {why}", Self::NAME));
        let value: Value =
            serde_json::from_slice(bytes).map_err(|err| invalid(format!("invalid JSON: {err}")))?;
        let exact = serde_json::from_slice::<ExactIdentity<'_>>(bytes).ok();
        let exact = exact.as_ref();
        Self::check_with(
            &value,
            exact.and_then(|exact| exact_integer(exact.device)),
            exact.and_then(|exact| exact_integer(exact.inode)),
        )
        .map_err(invalid)
    }
}

impl<'de> Deserialize<'de> for StorageLocation {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        Self::from_json(raw.get()).map_err(serde::de::Error::custom)
    }
}

/// The entries of a peer's `GET /api/v1/storage/locations` answer
/// (`{"items": [...]}`, or a bare list where `allow_bare_list`), each still as
/// the text the peer sent so that [`StorageLocation::from_json`] reads wide
/// identities exactly. `None` if the answer has another shape.
pub(crate) fn location_items(body: &[u8], allow_bare_list: bool) -> Option<Vec<Box<RawValue>>> {
    #[derive(Deserialize)]
    struct Page {
        items: Vec<Box<RawValue>>,
    }
    match body.iter().find(|byte| !byte.is_ascii_whitespace())? {
        b'{' => serde_json::from_slice::<Page>(body).ok().map(|page| page.items),
        b'[' if allow_bare_list => serde_json::from_slice(body).ok(),
        _ => None,
    }
}

// -- artifacts -------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArtifactRef {
    pub artifact_id: String,
    pub owner_node_id: String,
}

impl Validate for ArtifactRef {
    const NAME: &'static str = "ArtifactRef";

    fn check(value: &Value) -> Check<Self> {
        let fields = Fields::new(value, &["artifact_id", "owner_node_id"])?;
        Ok(Self {
            artifact_id: fields.need("artifact_id", |v| lax::string(v).map(str::to_string))?,
            owner_node_id: fields.need("owner_node_id", |v| lax::string(v).map(str::to_string))?,
        })
    }
}

/// One stored object and where it lives. Its id never changes, whichever node
/// or location holds the bytes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Artifact {
    pub artifact_id: String,
    pub owner_node_id: String,
    pub origin_node_id: String,
    pub camera_id: String,
    pub kind: ContentKind,
    pub mime_type: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub created_at: f64,
    pub updated_at: f64,
    pub state: ArtifactState,
    pub location_id: Option<String>,
    pub requested_destination: DestinationRef,
    pub policy_revision: i64,
    pub parent_id: Option<String>,
    pub metadata: Map<String, Value>,
    pub retention: RetentionPolicy,
    pub replicas: Vec<DestinationRef>,
    pub owner_online: Option<bool>,
    pub last_seen: Option<f64>,
}

pub const DEFAULT_MIME_TYPE: &str = "application/octet-stream";

/// `^[A-Za-z0-9!#$&^_.+-]+/[A-Za-z0-9!#$&^_.+-]+$`. The MIME type becomes a
/// response header, so nothing that could end the header line may pass.
fn valid_mime_type(text: &str) -> bool {
    let token = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
    };
    text.split_once('/').is_some_and(|(kind, subtype)| token(kind) && token(subtype))
}

fn valid_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Validate for Artifact {
    const NAME: &'static str = "Artifact";

    fn check(value: &Value) -> Check<Self> {
        let fields = Fields::new(
            value,
            &[
                "artifact_id",
                "owner_node_id",
                "origin_node_id",
                "camera_id",
                "kind",
                "mime_type",
                "size_bytes",
                "sha256",
                "created_at",
                "updated_at",
                "state",
                "location_id",
                "requested_destination",
                "policy_revision",
                "parent_id",
                "metadata",
                "retention",
                "replicas",
                "owner_online",
                "last_seen",
            ],
        )?;
        Ok(Self {
            artifact_id: fields.need("artifact_id", lax::uuid_string)?,
            owner_node_id: fields.need("owner_node_id", lax::uuid_string)?,
            origin_node_id: fields.need("origin_node_id", lax::uuid_string)?,
            camera_id: fields
                .or("camera_id", String::new(), |v| lax::string_max(v, 256).map(str::to_string))?,
            kind: fields.need("kind", ContentKind::check)?,
            mime_type: fields.or("mime_type", DEFAULT_MIME_TYPE.to_string(), |v| {
                let text = lax::string_max(v, 256)?;
                if !valid_mime_type(text) {
                    return Err("not a MIME type".to_string());
                }
                Ok(text.to_string())
            })?,
            size_bytes: fields.need("size_bytes", bounded(0, MAX_INTEGER))?,
            sha256: fields.need("sha256", |v| {
                let text = lax::string(v)?;
                if !valid_sha256(text) {
                    return Err("not a SHA-256 digest".to_string());
                }
                Ok(text.to_string())
            })?,
            created_at: fields.need("created_at", timestamp)?,
            updated_at: fields.need("updated_at", timestamp)?,
            state: fields.or("state", ArtifactState::Committed, ArtifactState::check)?,
            location_id: fields.opt("location_id", lax::uuid_string)?,
            requested_destination: fields.need("requested_destination", DestinationRef::check)?,
            policy_revision: fields.need("policy_revision", bounded(1, MAX_INTEGER))?,
            parent_id: fields.opt("parent_id", lax::uuid_string)?,
            metadata: fields.or("metadata", Map::new(), |v| {
                let map = v.as_object().ok_or_else(|| "expected an object".to_string())?;
                if lax::py_json_len(v) > 65536 {
                    return Err("artifact metadata exceeds 64 KiB".to_string());
                }
                Ok(map.clone())
            })?,
            retention: fields.or(
                "retention",
                RetentionPolicy::default(),
                RetentionPolicy::check,
            )?,
            replicas: fields.or("replicas", Vec::new(), list(10, DestinationRef::check))?,
            owner_online: fields.opt("owner_online", lax::boolean)?,
            last_seen: fields.opt("last_seen", lax::float)?,
        })
    }
}

/// Whether two records describe the same content. Only delivery observations
/// (who holds it, where, in what state, when it was last touched or seen, how
/// long it is kept) may change when the same transfer is retried.
pub fn same_content(a: &Artifact, b: &Artifact) -> bool {
    a.artifact_id == b.artifact_id
        && a.origin_node_id == b.origin_node_id
        && a.camera_id == b.camera_id
        && a.kind == b.kind
        && a.mime_type == b.mime_type
        && a.size_bytes == b.size_bytes
        && a.sha256 == b.sha256
        && a.created_at == b.created_at
        && a.requested_destination == b.requested_destination
        && a.policy_revision == b.policy_revision
        && a.parent_id == b.parent_id
        && a.metadata.len() == b.metadata.len()
        && a.metadata
            .iter()
            .all(|(key, value)| b.metadata.get(key).is_some_and(|other| lax::py_eq(value, other)))
}

// -- transfers -------------------------------------------------------------------

/// What a sender declares before the first byte: the artifact as it will be,
/// where it should land, and a key that makes the declaration repeatable.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TransferManifest {
    pub artifact: Artifact,
    pub destination: DestinationRef,
    pub idempotency_key: String,
    pub retain_source: bool,
}

impl Validate for TransferManifest {
    const NAME: &'static str = "TransferManifest";

    fn check(value: &Value) -> Check<Self> {
        let fields =
            Fields::new(value, &["artifact", "destination", "idempotency_key", "retain_source"])?;
        Ok(Self {
            artifact: fields.need("artifact", Artifact::check)?,
            destination: fields.need("destination", DestinationRef::check)?,
            idempotency_key: fields.need("idempotency_key", |v| {
                let text = lax::string_max(v, 256)?;
                if text.is_empty() {
                    return Err("string is empty".to_string());
                }
                Ok(text.to_string())
            })?,
            retain_source: fields.or("retain_source", false, lax::boolean)?,
        })
    }
}

/// The receiver's durable record of one upload. `offset` is how many bytes it
/// has acknowledged, which is where a sender resumes.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Transfer {
    pub transfer_id: String,
    pub artifact_id: String,
    pub location_id: String,
    pub offset: i64,
    pub size_bytes: i64,
    pub state: TransferState,
    pub created_at: f64,
    pub updated_at: f64,
    pub error_code: Option<String>,
    pub direction: TransferDirection,
    pub requested_destination: Option<DestinationRef>,
    pub actual_owner_node_id: Option<String>,
}

impl Validate for Transfer {
    const NAME: &'static str = "Transfer";

    fn check(value: &Value) -> Check<Self> {
        let fields = Fields::new(
            value,
            &[
                "transfer_id",
                "artifact_id",
                "location_id",
                "offset",
                "size_bytes",
                "state",
                "created_at",
                "updated_at",
                "error_code",
                "direction",
                "requested_destination",
                "actual_owner_node_id",
            ],
        )?;
        Ok(Self {
            transfer_id: fields.need("transfer_id", lax::uuid_string)?,
            artifact_id: fields.need("artifact_id", lax::uuid_string)?,
            location_id: fields.need("location_id", lax::uuid_string)?,
            offset: fields.or("offset", 0, bounded(0, MAX_INTEGER))?,
            size_bytes: fields.need("size_bytes", bounded(0, MAX_INTEGER))?,
            state: fields.need("state", TransferState::check)?,
            created_at: fields.need("created_at", timestamp)?,
            updated_at: fields.need("updated_at", timestamp)?,
            error_code: fields.opt("error_code", |v| lax::string(v).map(str::to_string))?,
            direction: fields.or(
                "direction",
                TransferDirection::Receiver,
                TransferDirection::check,
            )?,
            requested_destination: fields.opt("requested_destination", DestinationRef::check)?,
            actual_owner_node_id: fields
                .opt("actual_owner_node_id", |v| lax::string(v).map(str::to_string))?,
        })
    }
}

// -- admission -------------------------------------------------------------------

/// A plan for one piece of content, fixed when work starts: where it goes and
/// under which limits. A producer that holds one is not affected by a policy
/// change made while it runs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Admission {
    pub allowed: bool,
    pub kind: ContentKind,
    pub destination: DestinationRef,
    pub requested_destination: DestinationRef,
    pub policy_revision: i64,
    pub outage_policy: OutagePolicy,
    pub max_bytes: i64,
    pub spooled: bool,
    pub workspace_allowed: bool,
    pub workspace_max_bytes: i64,
    pub spool_max_bytes: i64,
    pub spool_max_age_seconds: i64,
    pub source_cleanup: SourceCleanup,
    pub retention: RetentionPolicy,
    pub secondary_destination: Option<DestinationRef>,
}

impl Validate for Admission {
    const NAME: &'static str = "Admission";

    fn check(value: &Value) -> Check<Self> {
        let fields = Fields::new(
            value,
            &[
                "allowed",
                "kind",
                "destination",
                "requested_destination",
                "policy_revision",
                "outage_policy",
                "max_bytes",
                "spooled",
                "workspace_allowed",
                "workspace_max_bytes",
                "spool_max_bytes",
                "spool_max_age_seconds",
                "source_cleanup",
                "retention",
                "secondary_destination",
            ],
        )?;
        let any = || bounded(i64::MIN, i64::MAX);
        Ok(Self {
            allowed: fields.or("allowed", true, lax::boolean)?,
            kind: fields.need("kind", ContentKind::check)?,
            destination: fields.need("destination", DestinationRef::check)?,
            requested_destination: fields.need("requested_destination", DestinationRef::check)?,
            policy_revision: fields.need("policy_revision", any())?,
            outage_policy: fields.need("outage_policy", OutagePolicy::check)?,
            max_bytes: fields.need("max_bytes", any())?,
            spooled: fields.or("spooled", false, lax::boolean)?,
            workspace_allowed: fields.or("workspace_allowed", false, lax::boolean)?,
            workspace_max_bytes: fields.or("workspace_max_bytes", 0, any())?,
            spool_max_bytes: fields.or("spool_max_bytes", 0, any())?,
            spool_max_age_seconds: fields.or("spool_max_age_seconds", 86400, any())?,
            source_cleanup: fields.or(
                "source_cleanup",
                SourceCleanup::AfterPrimaryCommit,
                SourceCleanup::check,
            )?,
            retention: fields.or(
                "retention",
                RetentionPolicy::default(),
                RetentionPolicy::check,
            )?,
            secondary_destination: fields.opt("secondary_destination", DestinationRef::check)?,
        })
    }
}

// -- request bodies of the storage routes -------------------------------------------

/// The bodies defined beside the routes in `web/routes_storage_v1.py`. They
/// live here because they follow the same reading rules as the contracts.
pub mod requests {
    use super::*;

    fn pydantic_uuid(value: &Value) -> Check<String> {
        lax::strict_uuid(lax::string(value)?)
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct PolicyUpdate {
        pub expected_revision: i64,
        pub policy: StoragePolicy,
    }

    impl Validate for PolicyUpdate {
        const NAME: &'static str = "PolicyUpdate";

        fn check(value: &Value) -> Check<Self> {
            let fields = Fields::new(value, &["expected_revision", "policy"])?;
            Ok(Self {
                expected_revision: fields.need("expected_revision", bounded(1, MAX_INTEGER))?,
                policy: fields.need("policy", StoragePolicy::check)?,
            })
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct LocationCreate {
        pub path: String,
        pub label: String,
        pub quota_bytes: i64,
        pub reserve_bytes: i64,
        pub make_default: bool,
    }

    impl Validate for LocationCreate {
        const NAME: &'static str = "LocationCreate";

        fn check(value: &Value) -> Check<Self> {
            let fields = Fields::new(
                value,
                &["path", "label", "quota_bytes", "reserve_bytes", "make_default"],
            )?;
            Ok(Self {
                path: fields.need("path", |v| {
                    let text = lax::string_max(v, 4096)?;
                    if text.is_empty() {
                        return Err("string is empty".to_string());
                    }
                    Ok(text.to_string())
                })?,
                label: fields
                    .or("label", String::new(), |v| lax::string_max(v, 128).map(str::to_string))?,
                quota_bytes: fields.or("quota_bytes", 0, bounded(0, MAX_INTEGER))?,
                reserve_bytes: fields.or("reserve_bytes", 0, bounded(0, MAX_INTEGER))?,
                make_default: fields.or("make_default", true, lax::boolean)?,
            })
        }
    }

    /// Every field optional; a field left out or sent as null is unchanged.
    #[derive(Debug, Clone, PartialEq, Default)]
    pub struct LocationUpdate {
        pub label: Option<String>,
        pub quota_bytes: Option<i64>,
        pub reserve_bytes: Option<i64>,
        pub make_default: Option<bool>,
    }

    impl Validate for LocationUpdate {
        const NAME: &'static str = "LocationUpdate";

        fn check(value: &Value) -> Check<Self> {
            let fields =
                Fields::new(value, &["label", "quota_bytes", "reserve_bytes", "make_default"])?;
            Ok(Self {
                label: fields.opt("label", |v| lax::string_max(v, 128).map(str::to_string))?,
                quota_bytes: fields.opt("quota_bytes", bounded(0, MAX_INTEGER))?,
                reserve_bytes: fields.opt("reserve_bytes", bounded(0, MAX_INTEGER))?,
                make_default: fields.opt("make_default", lax::boolean)?,
            })
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct AdmissionRequest {
        pub origin_node_id: Option<String>,
        pub camera_id: String,
        pub kind: ContentKind,
        pub size_bytes: i64,
        pub requires_workspace: bool,
    }

    impl Validate for AdmissionRequest {
        const NAME: &'static str = "AdmissionRequest";

        fn check(value: &Value) -> Check<Self> {
            let fields = Fields::new(
                value,
                &["origin_node_id", "camera_id", "kind", "size_bytes", "requires_workspace"],
            )?;
            Ok(Self {
                origin_node_id: fields.opt("origin_node_id", pydantic_uuid)?,
                camera_id: fields.or("camera_id", String::new(), |v| {
                    lax::string_max(v, 256).map(str::to_string)
                })?,
                kind: fields.need("kind", ContentKind::check)?,
                size_bytes: fields.or("size_bytes", 0, bounded(0, MAX_INTEGER))?,
                requires_workspace: fields.or("requires_workspace", false, lax::boolean)?,
            })
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct MigrationPreviewRequest {
        pub source_location_id: String,
        pub destination: DestinationRef,
        pub content_kinds: Option<Vec<ContentKind>>,
        pub remove_source: bool,
    }

    impl Validate for MigrationPreviewRequest {
        const NAME: &'static str = "MigrationPreviewRequest";

        fn check(value: &Value) -> Check<Self> {
            let fields = Fields::new(
                value,
                &["source_location_id", "destination", "content_kinds", "remove_source"],
            )?;
            Ok(Self {
                source_location_id: fields.need("source_location_id", pydantic_uuid)?,
                destination: fields.need("destination", DestinationRef::check)?,
                content_kinds: fields.opt("content_kinds", list(11, ContentKind::check))?,
                remove_source: fields.or("remove_source", false, lax::boolean)?,
            })
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct ArtifactTransfer {
        pub destination: DestinationRef,
        pub remove_source: bool,
    }

    impl Validate for ArtifactTransfer {
        const NAME: &'static str = "ArtifactTransfer";

        fn check(value: &Value) -> Check<Self> {
            let fields = Fields::new(value, &["destination", "remove_source"])?;
            Ok(Self {
                destination: fields.need("destination", DestinationRef::check)?,
                remove_source: fields.or("remove_source", false, lax::boolean)?,
            })
        }
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct MigrationStart {
        pub preview_id: String,
    }

    impl Validate for MigrationStart {
        const NAME: &'static str = "MigrationStart";

        fn check(value: &Value) -> Check<Self> {
            let fields = Fields::new(value, &["preview_id"])?;
            Ok(Self { preview_id: fields.need("preview_id", pydantic_uuid)? })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::requests::*;
    use super::*;
    use serde_json::json;

    const NODE: &str = "3fd954c3-536f-4088-be66-55e81216f16b";
    const OTHER: &str = "0f7c1b9e-52a4-4d1b-9c3e-7a6f2e8d4b10";

    fn artifact(extra: Value) -> Value {
        let mut base = json!({
            "artifact_id": NODE, "owner_node_id": NODE, "origin_node_id": NODE,
            "kind": "snapshot", "size_bytes": 1, "sha256": "a".repeat(64),
            "created_at": 1, "updated_at": 1,
            "requested_destination": {"node_id": NODE}, "policy_revision": 1,
        });
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            base[key] = value;
        }
        base
    }

    fn policy(extra: Value) -> Value {
        let mut base = json!({"default_destination": {"node_id": NODE}});
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            base[key] = value;
        }
        base
    }

    #[test]
    fn an_artifact_serializes_exactly_as_pydantic_writes_it() {
        // `Artifact(...).model_dump_json()` from Python 1.10 for the same input.
        let parsed = Artifact::validate(&artifact(json!({
            "created_at": 1790000000.1234567,
            "metadata": {"f": 1e16, "g": 1e-7, "h": 123456789.12345679, "i": 1e22, "j": 0.1,
                         "k": 5e-324, "l": 1.7976931348623157e308, "m": 100.0, "n": 1e5},
        })))
        .unwrap();
        assert_eq!(
            parsed.to_json().unwrap(),
            format!(
                "{{\"artifact_id\":\"{NODE}\",\"owner_node_id\":\"{NODE}\",\"origin_node_id\":\"{NODE}\",\
                 \"camera_id\":\"\",\"kind\":\"snapshot\",\"mime_type\":\"application/octet-stream\",\
                 \"size_bytes\":1,\"sha256\":\"{sha}\",\"created_at\":1790000000.1234567,\
                 \"updated_at\":1.0,\"state\":\"committed\",\"location_id\":null,\
                 \"requested_destination\":{{\"node_id\":\"{NODE}\",\"location_id\":null}},\
                 \"policy_revision\":1,\"parent_id\":null,\
                 \"metadata\":{{\"f\":1e+16,\"g\":1e-7,\"h\":123456789.12345679,\"i\":1e+22,\"j\":0.1,\
                 \"k\":5e-324,\"l\":1.7976931348623157e+308,\"m\":100.0,\"n\":100000.0}},\
                 \"retention\":{{\"enabled\":false,\"max_age_seconds\":0,\"min_replicas\":1,\"protect\":false}},\
                 \"replicas\":[],\"owner_online\":null,\"last_seen\":null}}",
                sha = "a".repeat(64)
            )
        );
        // And it reads its own output back unchanged.
        assert_eq!(Artifact::from_json(&parsed.to_json().unwrap()).unwrap(), parsed);
    }

    #[test]
    fn ids_are_normalised_and_unknown_fields_refused() {
        let parsed = Artifact::validate(&artifact(json!({
            "location_id": NODE.to_uppercase(), "parent_id": format!("{{{NODE}}}"),
        })))
        .unwrap();
        assert_eq!(parsed.location_id.as_deref(), Some(NODE));
        assert_eq!(parsed.parent_id.as_deref(), Some(NODE));
        assert!(Artifact::validate(&artifact(json!({"local_path": "/private"}))).is_err());
        assert!(DestinationRef::validate(&json!({"node_id": NODE, "location_id": ""})).is_err());
        assert!(DestinationRef::validate(&json!({"node_id": 5})).is_err());
        assert!(DestinationRef::validate(&json!([])).is_err());
        assert!(DestinationRef::from_json("").is_err());
        assert!(DestinationRef::from_json("{} trailing").is_err());
    }

    #[test]
    fn mime_header_injection_rejected() {
        for bad in ["image/jpeg\r\nX-Injection: yes", "image/jpeg\n", "image", "image/", "a/b/c"] {
            assert!(Artifact::validate(&artifact(json!({"mime_type": bad}))).is_err(), "{bad:?}");
        }
        assert!(Artifact::validate(&artifact(json!({"mime_type": "video/mp4"}))).is_ok());
        assert!(Artifact::validate(&artifact(json!({"sha256": format!("{}\n", "a".repeat(64))})))
            .is_err());
        assert!(Artifact::validate(&artifact(json!({"sha256": "A".repeat(64)}))).is_err());
    }

    #[test]
    fn artifact_limits_match_the_python_model() {
        let ok = |extra| Artifact::validate(&artifact(extra)).is_ok();
        assert!(ok(json!({"created_at": "1.5", "size_bytes": "12", "owner_online": 1})));
        assert!(ok(json!({"created_at": true, "last_seen": "5", "owner_online": "true"})));
        assert!(!ok(json!({"created_at": -1})));
        assert!(!ok(json!({"size_bytes": -1})));
        assert!(!ok(json!({"size_bytes": 9223372036854775808u64})));
        assert!(!ok(json!({"policy_revision": 0})));
        assert!(!ok(json!({"state": "gone"})));
        assert!(!ok(json!({"kind": "nonsense"})));
        assert!(!ok(json!({"metadata": []})));
        assert!(!ok(json!({"metadata": null})));
        assert!(!ok(json!({"camera_id": "c".repeat(257)})));
        assert!(ok(json!({"replicas": vec![json!({"node_id": NODE}); 10]})));
        assert!(!ok(json!({"replicas": vec![json!({"node_id": NODE}); 11]})));
        // The 64 KiB bound is on Python's default JSON text: `{"k": "..."}`
        // is 9 bytes of framing, and "é" is escaped to six.
        assert!(ok(json!({"metadata": {"k": "x".repeat(65527)}})));
        assert!(!ok(json!({"metadata": {"k": "x".repeat(65528)}})));
        assert!(ok(json!({"metadata": {"k": "é".repeat(10921)}})));
        assert!(!ok(json!({"metadata": {"k": "é".repeat(10922)}})));
    }

    #[test]
    fn retried_content_is_the_same_despite_delivery_changes() {
        let first =
            Artifact::validate(&artifact(json!({"metadata": {"n": 1, "ok": true}}))).unwrap();
        let mut retried =
            Artifact::validate(&artifact(json!({"metadata": {"ok": 1, "n": 1.0}}))).unwrap();
        retried.owner_node_id = OTHER.to_string();
        retried.location_id = Some(OTHER.to_string());
        retried.state = ArtifactState::Replicated;
        retried.updated_at = 99.0;
        retried.replicas = vec![DestinationRef::node(OTHER)];
        retried.owner_online = Some(true);
        retried.last_seen = Some(5.0);
        retried.retention.protect = true;
        assert!(same_content(&first, &retried));
        for change in [
            json!({"sha256": "b".repeat(64)}),
            json!({"size_bytes": 2}),
            json!({"camera_id": "cam"}),
            json!({"created_at": 2}),
            json!({"policy_revision": 2}),
            json!({"parent_id": OTHER}),
            json!({"metadata": {"n": 2, "ok": true}}),
            json!({"requested_destination": {"node_id": OTHER}}),
        ] {
            let mut changed = artifact(json!({"metadata": {"n": 1, "ok": true}}));
            for (key, value) in change.as_object().unwrap() {
                changed[key] = value.clone();
            }
            assert!(!same_content(&first, &Artifact::validate(&changed).unwrap()), "{change}");
        }
    }

    #[test]
    fn invalid_policies_rejected() {
        for update in [
            json!({"outage_policy": "secondary"}),
            json!({"outage_policy": "local_spool"}),
            json!({"outage_policy": "local_spool", "spool_max_bytes": 10, "zero_local_media": true}),
            json!({"spool_max_bytes": -1}),
            json!({"workspace_max_bytes": -1}),
            json!({"artifact_max_bytes": 0}),
            json!({"overrides": [{"camera_id": "cam", "destination": {"node_id": NODE}}]}),
            json!({"revision": 0}),
            json!({"spool_max_age_seconds": 0}),
            json!({"overrides": [{"camera_id": "", "content_kind": "snapshot",
                                  "destination": {"node_id": NODE}}]}),
            json!({"overrides": [{"origin_node_id": "zz", "content_kind": "snapshot",
                                  "destination": {"node_id": NODE}}]}),
            json!({"overrides": [{"destination": {"node_id": NODE}}]}),
            // The same selector twice, once the ids are normalised.
            json!({"overrides": [
                {"origin_node_id": NODE.to_uppercase(), "content_kind": "snapshot",
                 "destination": {"node_id": NODE}},
                {"origin_node_id": NODE, "content_kind": "snapshot",
                 "destination": {"node_id": NODE}},
            ]}),
        ] {
            assert!(StoragePolicy::validate(&policy(update.clone())).is_err(), "{update}");
        }
    }

    #[test]
    fn policy_defaults_and_the_toml_form() {
        let parsed = StoragePolicy::validate(&policy(json!({}))).unwrap();
        assert_eq!(parsed, StoragePolicy::local(NODE));
        assert_eq!(
            parsed.to_json().unwrap(),
            format!(
                "{{\"revision\":1,\"default_destination\":{{\"node_id\":\"{NODE}\",\"location_id\":null}},\
                 \"overrides\":[],\"outage_policy\":\"destination_required\",\
                 \"secondary_destination\":null,\"zero_local_media\":false,\"spool_max_bytes\":0,\
                 \"spool_max_age_seconds\":86400,\"workspace_max_bytes\":1073741824,\
                 \"artifact_max_bytes\":17179869184,\"source_cleanup\":\"after_primary_commit\",\
                 \"retention\":{{\"enabled\":false,\"max_age_seconds\":0,\"min_replicas\":1,\"protect\":false}}}}"
            )
        );
        // The configuration copy drops nulls, and reads back as the same policy.
        let table = parsed.to_toml().unwrap();
        assert!(!table.contains_key("secondary_destination"));
        assert!(!table["default_destination"].as_table().unwrap().contains_key("location_id"));
        assert_eq!(StoragePolicy::from_toml(&table).unwrap(), parsed);
        // An empty origin is kept and an upper-case one normalised.
        let odd = StoragePolicy::validate(&policy(json!({"overrides": [
            {"origin_node_id": "", "content_kind": "snapshot", "destination": {"node_id": NODE}},
            {"origin_node_id": OTHER.to_uppercase(), "camera_id": "c", "destination": {"node_id": NODE}},
        ]})))
        .unwrap();
        assert_eq!(odd.overrides[0].origin_node_id.as_deref(), Some(""));
        assert_eq!(odd.overrides[1].origin_node_id.as_deref(), Some(OTHER));
    }

    #[test]
    fn lax_scalars_in_a_model() {
        let parsed = RetentionPolicy::validate(&json!({
            "enabled": "yes", "max_age_seconds": "12", "min_replicas": 2.0, "protect": 1,
        }))
        .unwrap();
        assert_eq!(
            parsed,
            RetentionPolicy { enabled: true, max_age_seconds: 12, min_replicas: 2, protect: true }
        );
        for bad in [
            json!({"max_age_seconds": 12.5}),
            json!({"max_age_seconds": null}),
            json!({"enabled": null}),
            json!({"enabled": 2}),
            json!({"min_replicas": 11}),
            json!({"x": 1}),
        ] {
            assert!(RetentionPolicy::validate(&bad).is_err(), "{bad}");
        }
        assert_eq!(RetentionPolicy::from_json(" {} ").unwrap(), RetentionPolicy::default());
        // A repeated key keeps its last value.
        assert!(RetentionPolicy::from_json(r#"{"protect": 5, "protect": true}"#).unwrap().protect);
    }

    #[test]
    fn a_location_keeps_identities_wider_than_64_bits() {
        let text = format!(
            "{{\"location_id\":\"{NODE}\",\"node_id\":\"{OTHER}\",\"label\":\"\",\"path\":\"D:\\\\media\",\
             \"marker\":\"{NODE}\",\"device\":18446744073709551615,\
             \"inode\":340282366920938463463374607431768211455,\"created_at\":1790000000.5,\
             \"quota_bytes\":0,\"reserve_bytes\":0,\"is_default\":true,\"state\":\"ready\",\
             \"used_bytes\":0,\"reserved_bytes\":0,\"free_bytes\":null,\"allocatable_bytes\":null}}"
        );
        let location = StorageLocation::from_json(&text).unwrap();
        assert_eq!(location.device, u64::MAX);
        assert_eq!(location.inode, u128::MAX);
        assert_eq!(location.to_json().unwrap(), text);
        // Inside another document too.
        #[derive(Deserialize)]
        struct Holder {
            identity: StorageLocation,
        }
        let held: Holder = serde_json::from_str(&format!("{{\"identity\":{text}}}")).unwrap();
        assert_eq!(held.identity, location);
        assert!(StorageLocation::from_json(&text.replace("\"ready\"", "\"gone\"")).is_err());
        assert!(StorageLocation::from_json(&text.replace("1790000000.5", "-1")).is_err());
    }

    #[test]
    fn request_bodies_follow_their_models() {
        assert!(LocationCreate::validate(&json!({"path": ""})).is_err());
        assert!(LocationCreate::validate(&json!({"path": "/x", "create": true})).is_err());
        let created =
            LocationCreate::validate(&json!({"path": "/x", "make_default": "no"})).unwrap();
        assert!(!created.make_default && created.label.is_empty());
        assert_eq!(
            LocationUpdate::validate(&json!({"label": null, "quota_bytes": null})).unwrap(),
            LocationUpdate::default()
        );
        // `UUID` fields use the strict parser; `str` fields with a validator use Python's.
        let upper = NODE.to_uppercase();
        assert_eq!(
            MigrationStart::validate(&json!({"preview_id": upper})).unwrap().preview_id,
            NODE
        );
        let loose = format!("0x{}", "a".repeat(30));
        assert!(MigrationStart::validate(&json!({"preview_id": loose})).is_err());
        assert!(DestinationRef::validate(&json!({"node_id": loose})).is_ok());
        assert!(AdmissionRequest::validate(&json!({"kind": "nonsense"})).is_err());
        assert!(
            AdmissionRequest::validate(&json!({"kind": "snapshot", "origin_node_id": 5})).is_err()
        );
        let admission = AdmissionRequest::validate(&json!({"kind": "snapshot", "size_bytes": "5"}));
        assert_eq!(admission.unwrap().size_bytes, 5);
        let kinds = |n: usize| {
            json!({"source_location_id": NODE, "destination": {"node_id": NODE},
                                      "content_kinds": vec!["snapshot"; n]})
        };
        assert!(MigrationPreviewRequest::validate(&kinds(11)).is_ok());
        assert!(MigrationPreviewRequest::validate(&kinds(12)).is_err());
        assert!(PolicyUpdate::validate(
            &json!({"expected_revision": "1", "policy": policy(json!({}))})
        )
        .is_ok());
        assert!(PolicyUpdate::validate(
            &json!({"expected_revision": 0, "policy": policy(json!({}))})
        )
        .is_err());
        assert!(TransferManifest::validate(&json!({"nope": 1})).is_err());
        assert!(TransferManifest::validate(&json!({
            "artifact": artifact(json!({})), "destination": {"node_id": NODE}, "idempotency_key": "",
        }))
        .is_err());
    }
}
