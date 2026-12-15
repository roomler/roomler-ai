// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 R8 part 1 (#5008's review, M6) — the FR-80 notice a pipeline keeps
//! for its followers and for the viewers that join later
//! ([`Pipeline::tell_unavailable`]), read by the encode stage's shell tests
//! (`peer::encode_stage`), as [`Pipeline::kept_wait`] reads FR-93's wait.

use super::*;

/// The capture's reason the pipeline keeps, or `None` when it keeps none (or
/// keeps a wait instead).
pub(crate) fn kept_unavailable(p: &Pipeline) -> Option<crate::capture::CaptureUnavailable> {
    match p.inner.lock().unwrap().notice {
        Some(OwnerNotice::Unavailable(ref reason)) => Some(reason.clone()),
        _ => None,
    }
}
