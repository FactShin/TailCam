//! Camera listing and control. Placeholder until the capture crate lands.

use serde_json::json;

use crate::context::AppContext;
use crate::api::{json, ApiError, HandlerResult, Req};
use crate::validate::{text, Fields, Problems};

#[derive(Debug, Default, Clone, Copy)]
pub struct CameraCounts {
    pub total: usize,
    pub online: usize,
    pub offline: usize,
    pub degraded: usize,
    pub recording: usize,
}

pub fn counts(_ctx: &AppContext) -> CameraCounts {
    CameraCounts::default()
}

pub fn online_count(ctx: &AppContext) -> usize {
    counts(ctx).online
}

/// Restart every capture worker and re-scan for cameras.
pub fn reload(_ctx: &AppContext) -> Result<(), ApiError> {
    Ok(())
}

pub fn list(_ctx: &AppContext, req: &Req) -> HandlerResult {
    let problems = Problems::new();
    Fields::query(req, &problems).str_or("scope", "all", text().pattern("^(all|local)$"));
    problems.finish()?;
    Ok(json(&json!([])))
}

pub fn refresh(_ctx: &AppContext, req: &Req) -> HandlerResult {
    list(_ctx, req)
}
