// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-167 D35a (#5551) — the media path `viewer_pace`: the viewers' cap paces
//! the capture.
//!
//! rc.188's cap ([`super::viewer_rate`]) says how many frames a second a viewer
//! can take. Without this path the pump turns it into a whole number and drops
//! that share of its frames after the capture, so a cap of 50 at 60 sends 30 and
//! one of 96 at 120 sends 60. With it the capture is asked at the cap itself, and
//! nothing is dropped behind it:
//!
//! - with a capture stage, the cap is one more limit on the stage's cadence
//!   (`capture::stage::Stage::viewer_cap`);
//! - with none, the pump holds its own asks to a `FrameCadence` at the cap
//!   ([`ViewerPace::ask_at`]). The backend's gate cannot do it: the DXGI arm of
//!   the SYSTEM worker and the portal have none that takes a rate, and at 60 and
//!   under the others count whole milliseconds.
//!
//! Either way the backend's gate stays at the session's rate, above the cap, so
//! it never holds an ask back, and a cap that moves never opens it anew.
//!
//! Owned by [`super::governor::RateGovernor`], which every data-channel loop
//! already hands its viewer windows. Off, every answer here is the caller's own.

use std::time::{Duration, Instant};

use bson::oid::ObjectId;

use crate::capture::stage::FrameCadence;

/// One session's `viewer_pace`.
#[derive(Debug, Default)]
pub struct ViewerPace {
    /// The session, on the path; `None` off it.
    session: Option<ObjectId>,
    /// The lowest of the viewers' caps, while one is under the capture's rate.
    rate: Option<u32>,
    /// The asks' grid, where the pump holds them itself (no capture stage).
    asks: Option<FrameCadence>,
    /// The pump's last frame: a grid that starts runs on from it.
    last: Option<Instant>,
}

impl ViewerPace {
    /// On, for this session.
    pub fn of(session: ObjectId) -> Self {
        Self {
            session: Some(session),
            ..Self::default()
        }
    }

    pub fn on(&self) -> bool {
        self.session.is_some()
    }

    /// The rate the cap holds the capture to; `None` while no viewer needs one.
    pub fn rate(&self) -> Option<u32> {
        self.rate
    }

    /// A viewer window closed: `own` is this session's cap, `followers` the
    /// lowest of theirs, and `staged` says a capture stage paces the asks. The
    /// slowest viewer counts, as the largest divisor did. Answers
    /// [`Self::rate`].
    ///
    /// The grid moves in place ([`FrameCadence::set_fps`]): a new cap restarts
    /// nothing, so a change of one frame a second is worth passing on.
    pub fn follow(
        &mut self,
        own: u32,
        followers: impl FnOnce() -> Option<u32>,
        capture_fps: u32,
        staged: bool,
    ) -> Option<u32> {
        let session_id = self.session?;
        let followers = followers();
        let rate = followers.map_or(own, |f| f.min(own)).max(1);
        let rate = (rate < capture_fps).then_some(rate);
        if rate != self.rate {
            tracing::info!(
                %session_id,
                from_fps = self.rate.unwrap_or(capture_fps),
                to_fps = rate.unwrap_or(capture_fps),
                capture_fps,
                own_cap_fps = own,
                followers_cap_fps = ?followers,
                staged,
                "FR-167 D35a: the viewer's cap paces the capture"
            );
            self.rate = rate;
        }
        match rate.filter(|_| !staged) {
            None => self.asks = None,
            Some(fps) => match self.asks.as_mut() {
                Some(asks) => asks.set_fps(fps),
                None => {
                    let mut asks = FrameCadence::new(fps);
                    if let Some(last) = self.last {
                        asks.admit(last);
                    }
                    self.asks = Some(asks);
                }
            },
        }
        self.rate
    }

    /// When the pump asks its capture, if not at once: the later of `due`, its
    /// own pace's slot, and the cap's tick.
    pub fn ask_at(&self, due: Option<Instant>, now: Instant) -> Option<Instant> {
        let tick = self.asks.as_ref().and_then(FrameCadence::next_tick);
        due.max(tick.filter(|&t| t > now))
    }

    /// The pump took a frame at `at`. An ask that came back empty takes no tick:
    /// the pump asks again at once, so motion after a still screen waits for
    /// nothing.
    pub fn took(&mut self, at: Instant) {
        if !self.on() {
            return;
        }
        self.last = Some(at);
        if let Some(asks) = self.asks.as_mut() {
            asks.admit(at);
        }
    }

    /// The keepalive's wait: `base`, or two of the paced capture's frames where
    /// those are longer. Under a cap of 34 a moving screen would otherwise be
    /// sent again between two of its frames, past what the viewer takes.
    pub fn keepalive(&self, base: Duration) -> Duration {
        self.rate
            .map_or(base, |fps| base.max(Duration::from_secs(2) / fps))
    }

    /// `paced`, the pump's own pace for a slow encoder, while it is the lower of
    /// the two; `None` where the viewers' cap is, and holds the clock alone. Two
    /// grids at once drift against each other and run slower than either.
    pub fn under(&self, paced: Option<u32>) -> Option<u32> {
        paced.filter(|&p| self.rate.is_none_or(|r| p <= r))
    }
}
