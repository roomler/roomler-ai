// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D33 — the two arms of `cell_table`: the hello's, for the process,
//! and a session's.
//!
//! The hello is rendered at each send, for the process: its arm is read from
//! `rc_media_legacy` and `rc_media_canary` with no session's mark
//! (`RemoteConfigServices::cell_table_hello`), and the arm of the last hello or
//! heartbeat caps sent is kept here. A session runs ON only when its own arm
//! (`media_paths_for_session`) and this one are both on, so no session binds
//! from rows that a hello it was offered did not render. A process that never
//! sends a hello (a delegated GUI worker) keeps this off, and its sessions run
//! the old readers.

use std::sync::atomic::{AtomicBool, Ordering};

/// The arm of the last hello or heartbeat caps this process sent.
static HELLO: AtomicBool = AtomicBool::new(false);

/// The caps about to be sent were rendered with `on` as the hello's arm.
pub fn announced(on: bool) {
    HELLO.store(on, Ordering::Release);
}

/// Whether the last hello this process sent was rendered from the rows.
pub fn hello() -> bool {
    HELLO.load(Ordering::Acquire)
}
