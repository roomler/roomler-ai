// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 R8 part 1 (#5008's review, M6) — a session's plan for the encode
//! stage's shell tests (`peer::encode_stage`): registered with no emitter, as
//! [`super::start`] registers one, and read back whole. The shell's writers
//! ([`super::encoder_fault`], [`super::no_encoder`], [`super::capture_stopped`])
//! do nothing for a session with no plan, so a test that checks what reached
//! `rc:media-plan` registers one first.

use super::*;

/// Register `session_id`'s plan, as a data-channel H.264 session's start does.
#[cfg_attr(
    not(any(feature = "vp9-444", feature = "ffmpeg-encoder")),
    allow(dead_code)
)]
pub(crate) fn register(session_id: ObjectId) {
    let plan = Arc::new(SessionPlan {
        started: Instant::now(),
        plan: Mutex::new(Plan::new(Some("data-channel-h264"), "h264")),
        changed: tokio::sync::Notify::new(),
    });
    registry().insert(session_id, plan);
}

/// The plan as it stands now, or `None` with none registered.
pub(crate) fn read(session_id: ObjectId) -> Option<Plan> {
    let plan = registry().get(&session_id).map(|p| p.clone())?;
    let plan = plan.plan.lock().unwrap_or_else(|e| e.into_inner()).clone();
    Some(plan)
}

/// [`read`], and the session's plan leaves the registry.
pub(crate) fn take(session_id: ObjectId) -> Option<Plan> {
    let plan = read(session_id);
    registry().remove(&session_id);
    plan
}
