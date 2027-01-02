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
//! Each viewer's own cap is [`Pace`]'s, stepped by its reports as they arrive, and
//! the link's part is rc.188's divisor as before. The lowest of them paces.
//!
//! [`ViewerPace`] is owned by [`super::governor::RateGovernor`], which every
//! data-channel loop already hands its viewer windows. Off, every answer here is
//! the caller's own.

use std::time::{Duration, Instant};

use bson::oid::ObjectId;

use crate::capture::stage::FrameCadence;

/// Reports that took a rate before it counts as one the viewer can take. A rate
/// that is too high shows itself in the second or third.
const JUDGED: u32 = 3;
/// So many clean reports in a row that did not take the cap are a still screen.
/// One alone may be the first bad window of a spell, which the web does not say.
const STILL: u32 = 2;
/// So many movements in a row that open with a spell are a limit.
const OPENINGS: u32 = 4;
/// The longest wait before a try above the rest, in reports that took it: with the
/// try and its verdict, about a minute of motion.
const LONGEST_WAIT: u32 = 48;
/// So many clean reports in a row that did not take the cap, and a limit from before
/// them is old: about five minutes, since a still screen has its reports too.
const OLD: u32 = 300;

/// A sixteenth of a rate, and at least one frame.
fn sixteenth(fps: u32) -> u32 {
    (fps / 16).max(1)
}

fn under(fps: u32) -> u32 {
    fps.saturating_sub(sixteenth(fps))
}

/// The lowest cap for a capture at `full`: what the divisor sends under `floor`.
fn lowest(full: u32, floor: u32) -> u32 {
    full / full.div_ceil(floor.clamp(1, full))
}

/// How many frames a second one viewer's decoder is to get.
///
/// It is stepped by that viewer's reports as they arrive, once each, and by nothing
/// else: a second in which none came says nothing. A report that arrives after the
/// cap moved speaks of the time before, in part or whole, and its `struggling` of the
/// window before that one too, so the first after a move counts for nothing bad. The
/// one after it covers only time at the new cap, however old it is on arrival, if
/// that is under a second. Older, it may be of the time before too, and then it can
/// raise a cut: 45 decoded before it puts a cap of 30 at 43. The next one cuts again.
///
/// What a viewer decoded while it dropped frames is no measure of what it can take:
/// the web's sheds at 67 ms of backlog and then waits for a key frame, and reads half
/// its limit or less. So no limit is ever read from such a number. It is found by
/// trying:
///
/// - Behind, the cap halves, and where that is still too much it goes just under
///   what the viewer managed. The first clean report that took the cap, or a still
///   screen, brings it straight back.
/// - A rate that fails before [`JUDGED`] reports took it is a limit, and the cap
///   comes to rest at half of it. From there it tries: the surer the limit, the longer
///   the wait before it and the smaller the step. A try that holds is the new rest,
///   and the next step is twice as large; one that fails doubles the wait, and the
///   rest gives up a sixteenth.
/// - A rate that fails after it had held is a stutter, and the cap comes back to it. At
///   a rest it leaves a quarter of the wait, and with none left there is no limit.
/// - A spell as a movement opens says neither: a viewer is often slow to take one up
///   (its decoder wakes, a large key frame comes). At a rest it counts as a stutter,
///   since the viewer was offered no more than it takes. At the full rate it is a
///   limit once [`OPENINGS`] movements in a row opened with one, with no report
///   between them that the viewer got every frame; and never by one in which it
///   decoded nothing at all.
/// - A wait counts seconds of motion, so a limit would outlive any still screen. After
///   [`OLD`] reports of one the cap tries the full rate, once. If that holds, there is
///   no limit. If it fails, all that was known of the limit stands as it was, and a try
///   that was under way starts anew. A trial that fails as a movement opens may have met
///   no more than a slow start: it gets one more, with the next still screen.
#[derive(Debug)]
pub struct Pace {
    /// The capture's rate, which is no cap.
    full: u32,
    /// The lowest cap: what the divisor sends at its lowest.
    min: u32,
    /// Frames a second, now.
    cap: u32,
    /// Where the cap stands while the viewer keeps up: the full rate, or a rest under
    /// a limit. Under it the cap is cut, above it it tries.
    rest: u32,
    /// Reports that are to take the rest before the next try; 0 while there is no
    /// limit.
    wait: u32,
    /// Reports that took the cap since it came to this rate.
    held: u32,
    /// Clean reports in a row that did not take it.
    still: u32,
    /// The screen was still since the last spell at the rest or over it, so the next
    /// one opens a movement.
    opens: bool,
    /// Movements in a row that opened with a spell.
    openings: u32,
    /// The cap has moved since the last report.
    settling: bool,
    /// Reports that are still to take the full rate before an old limit is forgotten; 0
    /// while none is on trial.
    trial: u32,
    /// A second trial is owed for a slow start, or under way.
    again: bool,
}

impl Pace {
    pub fn new(full: u32, floor: u32) -> Self {
        let full = full.max(1);
        Self {
            full,
            min: lowest(full, floor),
            cap: full,
            rest: full,
            wait: 0,
            held: JUDGED,
            still: 0,
            opens: false,
            openings: 0,
            settling: false,
            trial: 0,
            again: false,
        }
    }

    /// The cap for a capture at `full`. At another rate than before, no cap stays no
    /// cap, and a cap or a rest stands while it is under the new rate.
    pub fn at(&mut self, full: u32, floor: u32) -> u32 {
        let full = full.max(1);
        if full != self.full {
            let min = lowest(full, floor);
            let moved = |rate: u32| {
                let rate = if rate >= self.full { full } else { rate };
                rate.clamp(min, full)
            };
            let (cap, rest) = (moved(self.cap), moved(self.rest));
            self.settling |= cap != self.cap;
            (self.full, self.min, self.cap, self.rest) = (full, min, cap, rest);
            if rest >= full {
                self.wait = 0;
            }
        }
        self.cap
    }

    /// The viewer's report arrived: what it decoded a second, and whether it fell
    /// behind.
    pub fn report(&mut self, decoded: u32, struggling: bool) {
        if struggling {
            self.fell_behind(decoded);
        } else {
            self.kept_up(decoded);
        }
    }

    fn fell_behind(&mut self, decoded: u32) {
        self.still = 0;
        if std::mem::take(&mut self.settling) || self.cap <= self.min {
            return;
        }
        if self.cap < self.rest {
            // The cut was not deep enough. (A report over a second old may say what was
            // decoded before the cut, and this is then a step up.)
            return self.go_to(under(decoded));
        }
        let half = (self.rest / 2).max(self.min);
        let opens = std::mem::take(&mut self.opens);
        let trial = std::mem::take(&mut self.trial) > 0;
        self.again = trial && opens && !self.again;
        if trial {
            // The old limit is still there, or this was a slow start.
        } else if self.cap > self.rest {
            // The try failed. The way back to the rest is no news of the rest.
            self.wait = (self.wait * 2).min(LONGEST_WAIT);
            self.rest = under(self.rest).max(self.min);
            self.held = JUDGED;
        } else {
            if self.held >= JUDGED || (opens && self.wait > 0) {
                // A stutter.
                self.wait /= 4;
                if self.wait == 0 {
                    self.rest = self.full;
                }
            } else if opens && (decoded == 0 || self.openings + 1 < OPENINGS) {
                self.openings += 1;
            } else {
                // A limit.
                self.wait = (self.wait * 2).clamp(1, LONGEST_WAIT);
                self.rest = half;
                self.openings = 0;
            }
            self.held = 0;
        }
        self.go_to(half);
    }

    fn kept_up(&mut self, decoded: u32) {
        self.settling = false;
        let took = decoded.saturating_mul(4) >= self.cap * 3;
        self.still = if took { 0 } else { self.still + 1 };
        let still = self.still >= STILL;
        self.opens |= still;
        if self.cap < self.rest {
            if took || still {
                self.go_to(self.rest);
            }
            return;
        }
        if !took {
            let old = self.still == OLD;
            let again = self.again && self.trial == 0 && still;
            if (old || again) && self.rest < self.full {
                self.again = again;
                if self.cap > self.rest && self.trial == 0 {
                    // A try was under way: it starts anew if the trial fails.
                    self.held = self.wait;
                }
                self.trial = JUDGED;
                self.go_to(self.full);
            }
            return;
        }
        if self.trial > 0 {
            // A spell after this one opens no movement.
            self.opens = false;
            self.trial -= 1;
            if self.trial > 0 {
                return;
            }
            self.held = JUDGED;
        }
        self.held += 1;
        if decoded >= under(self.cap) {
            self.openings = 0;
        }
        if self.held < JUDGED || self.rest >= self.full {
            return;
        }
        let step = if self.cap > self.rest {
            // The try holds.
            let step = (self.cap - self.rest) * 2;
            self.rest = self.cap;
            if self.rest >= self.full {
                self.wait = 0;
                return;
            }
            step
        } else if self.held >= self.wait {
            let gap = self.full - self.rest;
            (gap / self.wait.max(1)).max(sixteenth(self.rest))
        } else {
            return;
        };
        self.held = 0;
        self.go_to(self.rest + step);
    }

    fn go_to(&mut self, cap: u32) {
        let cap = cap.clamp(self.min, self.full);
        self.settling = cap != self.cap;
        self.cap = cap;
    }
}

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
    /// This viewer's decoder's cap, as the last pass read it ([`Pace`]).
    decoder: Option<u32>,
    /// This session's cap at the last viewer window.
    told: Option<u32>,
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

    /// A viewer window closed, and the link's part of the cap is `link`: this session's
    /// cap, and whether it moved since the last one. `None` off the path.
    pub fn window(&mut self, link: u32) -> Option<(u32, bool)> {
        self.session?;
        let own = self.decoder.map_or(link, |cap| cap.min(link)).max(1);
        let moved = self.told.replace(own).is_some_and(|told| told != own);
        Some((own, moved))
    }

    /// A pass of the pump: `decoder` is what this viewer's decoder is to get, `link`
    /// the link's part, `followers` the lowest of the other viewers' caps, and
    /// `staged` says a capture stage paces the asks. The slowest viewer counts, as the
    /// largest divisor did. Answers [`Self::rate`].
    ///
    /// The grid moves in place ([`FrameCadence::set_fps`]): a new cap restarts
    /// nothing, so a change of one frame a second is worth passing on.
    pub fn follow(
        &mut self,
        (decoder, link): (u32, u32),
        followers: impl FnOnce() -> Option<u32>,
        capture_fps: u32,
        staged: bool,
    ) -> Option<u32> {
        let session_id = self.session?;
        self.decoder = Some(decoder);
        let own = decoder.min(link);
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
