// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 (#4958) — a test that cannot decide on this run says so where CI
//! shows it.
//!
//! libtest captures a passing test's stderr, and the CI lanes run without
//! `--nocapture`, so a test that skips reads there as a bare `ok`: on a runner
//! that is always too slow, its property would never be tested again and
//! nothing would say so. The run's summary page is a file the job renders as
//! written (`$GITHUB_STEP_SUMMARY`), out of capture's reach, so a skip shows
//! there.
//!
//! It lives outside the media path on purpose: the FR-135 ratchet
//! (`scripts/rc-media-ratchet.sh`) counts env reads in `capture/`, `encode/`
//! and the pumps, and test plumbing is no reason for that count to grow.

/// Appends one `⚠️ SKIP` line naming `test` and `why` to the run's step
/// summary, when CI set one. Best effort: a summary that cannot be written
/// leaves the caller's own stderr line as the only record.
#[cfg_attr(not(windows), allow(dead_code))] // its only caller today is a Windows test
pub(crate) fn ci_skip_note(test: &str, why: &str) {
    use std::io::Write as _;
    let Some(summary) = std::env::var_os("GITHUB_STEP_SUMMARY") else {
        return;
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(summary)
    {
        let _ = writeln!(
            file,
            "⚠️ SKIP `{test}`: {why}, the property was NOT tested on this run"
        );
    }
}
