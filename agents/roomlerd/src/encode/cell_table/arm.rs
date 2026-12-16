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
//!
//! ⚠️ Precondition: the ON hello is a strict subset of the OFF one, under
//! every preference (`the_on_hello_is_the_off_hello_less_media_foundation`;
//! `the_on_hello_never_offers_what_the_off_one_lacks` since R10b's hello
//! reads the preference, the #5029 review's n1). The arm is per
//! process and set when the caps are built, not when a viewer read them, so a
//! secondary org's session can run ON before its own beat re-sent an ON hello,
//! and a viewer page opened on the OFF hello can start an ON session. Both are
//! safe only because ON offers nothing OFF lacks. A reader whose ON hello
//! advertises more makes this arm per connection first (FR-167 D33, R10b).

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
