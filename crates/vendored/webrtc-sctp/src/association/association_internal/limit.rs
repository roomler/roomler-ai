//! roomler (#5485): a rate limit that loss turns on, off unless the
//! caller asks for it (`Association::limit_by_loss`), and only beside loss
//! recovery by time, whose findings it reads.
//!
//! Some paths drop what comes faster than they let through instead of holding
//! it: an access network with a rate limit, or a short queue many share. The
//! congestion window answers that badly on a short path. Its least is four
//! packets, and four packets every 14 ms are 2.7 Mbit/s; whatever waits leaves
//! back to back, a window at a time. Such a path lost 15 to 30 % of what an
//! agent sent it, at half a megabit a second, and next to nothing of the same
//! bytes evenly spaced.
//!
//! So once a path loses much, what leaves is spaced to a rate, and the rate
//! follows the loss:
//!
//! - **It starts** at [`START_LOSS`] of at least [`START_LEAST`] chunks lost
//!   in [`START_SPAN`], seen twice in [`START_WITHIN`], or once at
//!   [`START_GROSS`], while data waited. The first rate is what arrived while
//!   it waited. Until then nothing is held, and every byte and every timer is
//!   as before.
//! - **It judges by the path's own loss.** Many a path loses a few percent
//!   whatever is sent. What counts is the loss above what the path lost in the
//!   last minute at a clearly lower rate ([`Run::own`]).
//! - **It cuts** to what got through, and **climbs** while data waits for it
//!   and the loss is not above the path's own: slowly near the rate that last
//!   lost, faster past it.
//! - **A loss that three cuts do not halve is not the rate's.** The rate goes
//!   back to what it was before them, or, where they are the first, the limit
//!   goes. For [`IN_VAIN_FOR`] as much loss moves nothing, and longer each
//!   time: a path that loses a sixth for seconds and then little shows cures
//!   that were none.
//! - **An outage says nothing of the rate.** Where all of a stretch was lost
//!   and next to nothing beside it ([`RateLimit::outage`]), the stretch counts
//!   for nothing: a rate that is too high loses some all along.
//! - **It lets go** at [`FAST`] once no more was lost than the path loses for
//!   [`CALM`], or a minute after the last such loss at three times what is asked
//!   of it. It then starts again at the first sight of loss.
//!
//! Repairs come first and pay as new data does; T3-rtx's own packet pays and
//! never waits. Between two messages a small one of another stream goes ahead
//! of what waits ([`PendingQueue::small_one_first`]), so a pointer or a
//! control message does not wait for a picture.

use std::collections::VecDeque;
use std::time::Duration;

use super::*;

/// The loss, and the chunks it takes to say so, that start the limit.
const START_LOSS: f64 = 0.05;
const START_LEAST: u32 = 100;
const START_SPAN: Duration = Duration::from_secs(2);
const START_WITHIN: Duration = Duration::from_secs(10);
/// A loss that one sight of is enough.
const START_GROSS: f64 = 0.15;
/// Rates, bytes a second: the least first one, the least of all, and one at
/// which no limit is needed.
const FIRST_LEAST: u64 = 125_000;
const LEAST: u64 = 62_500;
const FAST: u64 = 2_500_000;
/// Any path is tried up to this, whatever little was asked of it; and up to
/// four times what was asked once it lost no more than the path does for
/// [`CALM`], half as much again until then.
const TRIED: u64 = 250_000;
const CALM: Duration = Duration::from_secs(10);
/// How long, and over how many chunks, a rate is judged; of these a fifth
/// lost above the path's own is judged at once.
const PERIOD: Duration = Duration::from_millis(500);
const PERIOD_LEAST: u32 = 50;
const GROSS_LEAST: u32 = 20;
const GROSS: f64 = 0.2;
/// What a path is taken to lose by itself until it shows less or more.
const OWN: f64 = 0.02;
/// A cut is judged over as many chunks as would have lost this many without
/// it: over fewer, a lucky stretch reads as a cure.
const CUT_WEIGHT: f64 = 16.0;
/// Cuts in a row that do not halve the loss: it is not the rate's.
const IN_VAIN: u32 = 3;
/// How long such a loss moves nothing, and the limit stays away where it had
/// just started; twice as long each time, [`VAIN_MOST`] times at most.
const IN_VAIN_FOR: Duration = Duration::from_secs(60);
const VAIN_MOST: u32 = 3;
/// How far back the path's own loss, and what it carried, are read; one block
/// of that memory.
const MEMORY: Duration = Duration::from_secs(60);
const BLOCK: Duration = Duration::from_secs(2);
const OWN_LEAST: u32 = 200;
/// The most it climbs at once, percent.
const STEEPEST: u64 = 25;
/// The chunks of a period that waited for the limit, for it to climb.
const HELD_LEAST: u32 = 10;
/// Packets that leave at once, and the time a late wake makes good.
const BURST: u64 = 2;
const LATE: Duration = Duration::from_millis(4);
/// What a chunk costs beside its data: its header, and the packet's.
const HEADERS: u64 = 28;
/// An outage: this many chunks in a row lost, over as long at least, and of the
/// next this many no more than the path loses. A burst that a full queue drops
/// is as many, but it left at once. The next are waited for this long.
const OUTAGE_LEAST: usize = 10;
const OUTAGE_SPAN: Duration = Duration::from_millis(50);
const OUTAGE_AFTER: usize = 20;
const OUTAGE_WAIT: Duration = Duration::from_secs(1);
/// The most chunks of one time whose fates are kept.
const FATES: usize = 8_192;

/// Why the limit went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum LetGo {
    /// The loss was not the rate's.
    NotOurs = 1,
    /// The path carries [`FAST`] and loses no more than it does by itself.
    Fast = 2,
    /// A minute without more loss than the path's own, and little asked.
    Quiet = 3,
    /// The caller lets it no longer.
    Held = 4,
}

impl LetGo {
    pub(crate) fn of(v: u32) -> Option<Self> {
        [Self::NotOurs, Self::Fast, Self::Quiet, Self::Held]
            .into_iter()
            .find(|&w| w as u32 == v)
    }
}

/// What became of the chunks sent from `since` on.
#[derive(Debug, Clone, Copy)]
struct Seen {
    since: Instant,
    came: u32,
    lost: u32,
    /// Those that waited for the limit.
    held: u32,
    /// Bytes that arrived in this time, whenever they were sent.
    bytes: u64,
    /// Data waited for the window or the limit.
    waited: bool,
}

impl Seen {
    fn from(since: Instant) -> Self {
        Self {
            since,
            came: 0,
            lost: 0,
            held: 0,
            bytes: 0,
            waited: false,
        }
    }

    fn all(&self) -> u32 {
        self.came + self.lost
    }

    fn loss(&self) -> f64 {
        f64::from(self.lost) / f64::from(self.all().max(1))
    }

    fn carried(&self, now: Instant) -> u64 {
        per_second(self.bytes, now.saturating_duration_since(self.since))
    }

    /// Whether more was lost than a path that loses `own` loses by chance.
    fn lost_more_than(&self, own: f64) -> bool {
        more_than(self.lost, self.all(), own, 0.02)
    }
}

/// Whether `lost` of `all` is more than `own` explains, chance included, and
/// `slack` for what is not known of `own`.
fn more_than(lost: u32, all: u32, own: f64, slack: f64) -> bool {
    let n = f64::from(all);
    let most = own * n + 2.0 * (own * (1.0 - own) * n).sqrt() + slack * n;
    lost >= 3 && f64::from(lost) > most
}

/// A few seconds of the run: the highest rate in them, what was lost, and the
/// most the path carried.
#[derive(Debug, Clone, Copy)]
struct Block {
    at: Instant,
    rate: u64,
    came: u32,
    lost: u32,
    most: u64,
}

/// Cuts under judgement: the rate and the loss before the first of them
/// (`None`: no limit), and how many.
#[derive(Debug, Clone, Copy)]
struct Cuts {
    rate: Option<u64>,
    loss: f64,
    n: u32,
}

/// While the limit is on.
#[derive(Debug)]
struct Run {
    rate: u64,
    /// Bytes that may leave now: a chunk leaves while this is above 0.
    tokens: i64,
    at: Instant,
    held: bool,
    wake: Option<Instant>,

    cuts: Option<Cuts>,
    /// The loss that cuts did not cure, and until when that counts.
    in_vain: Option<(Instant, f64)>,
    past: VecDeque<Block>,
    /// The rate that last lost more than the path does, and when.
    top: Option<(Instant, u64)>,
    /// The climbs since then that were not near it, each twice as steep.
    free: u32,
    lost_at: Instant,
}

#[derive(Debug)]
pub(crate) struct RateLimit {
    on: bool,
    packet: u64,
    seen: Seen,
    /// What became of each of them: when it left, microseconds after
    /// `seen.since`, and whether it was lost. Out of order, and to [`FATES`].
    fates: Vec<(u32, bool)>,
    /// What arrived while data waited: over how long, and how much, and when
    /// that was last.
    busy: (Duration, u64),
    busy_at: Option<Instant>,
    /// The last SACK, and whether data waited then.
    last: Option<(Instant, bool)>,
    sighted: Option<Instant>,
    /// It was on before, and the path is one it helped.
    knows: bool,
    rests_until: Option<Instant>,
    /// How often cuts were in vain, up to [`VAIN_MOST`].
    vain: u32,
    run: Option<Run>,
}

impl RateLimit {
    pub(crate) fn new(packet: u32) -> Self {
        Self {
            on: false,
            packet: u64::from(packet),
            seen: Seen::from(Instant::now()),
            fates: Vec::new(),
            busy: (Duration::ZERO, 0),
            busy_at: None,
            last: None,
            sighted: None,
            knows: false,
            rests_until: None,
            vain: 0,
            run: None,
        }
    }

    pub(crate) fn turn_on(&mut self) {
        self.on = true;
    }

    /// A chunk sent at `sent_at` arrived, or was found lost.
    pub(crate) fn note(&mut self, sent_at: Instant, lost: bool) {
        if sent_at >= self.seen.since {
            if lost {
                self.seen.lost += 1;
            } else {
                self.seen.came += 1;
            }
            if self.on && self.fates.len() < FATES {
                let us = sent_at.duration_since(self.seen.since).as_micros();
                self.fates.push((us.min(u32::MAX.into()) as u32, lost));
            }
        }
    }

    /// What is seen from `now` on is another time's.
    fn see_anew(&mut self, now: Instant) {
        self.seen = Seen::from(now);
        self.fates.clear();
    }

    /// How many of the lost fell to an outage, which says nothing of the rate:
    /// a stretch of which all was lost, with next to nothing lost beside it.
    /// `None`: too little has come since to say.
    fn outage(&mut self, now: Instant, own: f64) -> Option<u32> {
        if (self.seen.lost as usize) < OUTAGE_LEAST || self.fates.len() == FATES {
            return Some(0);
        }
        self.fates.sort_by_key(|f| f.0);
        let mut runs = self.fates.split_inclusive(|f| !f.1).scan(0, |at, run| {
            let lost = run.len() - usize::from(!run[run.len() - 1].1);
            *at += run.len();
            Some((lost, *at - run.len()))
        });
        let (lost, from) = runs.by_ref().max_by_key(|r| r.0).unwrap_or((0, 0));
        if lost < OUTAGE_LEAST {
            return Some(0);
        }
        let (first, last) = (self.fates[from].0, self.fates[from + lost - 1].0);
        let rest = self.seen.lost.saturating_sub(lost as u32);
        let beside = more_than(rest, rest + self.seen.came, own, 0.02);
        if beside || Duration::from_micros((last - first).into()) < OUTAGE_SPAN {
            return Some(0);
        }
        if self.fates.len() - from - lost >= OUTAGE_AFTER {
            return Some(lost as u32);
        }
        let end = self.seen.since + Duration::from_micros(last.into());
        (now.saturating_duration_since(end) >= OUTAGE_WAIT).then_some(0)
    }

    /// The peer had `n` chunks before their copies came: they were not lost.
    pub(crate) fn note_twice(&mut self, n: u32) {
        self.seen.lost = self.seen.lost.saturating_sub(n);
    }

    /// A SACK acknowledged `bytes`; `waits`: data waits to leave. While this
    /// is off nothing is seen to wait, so nothing starts it.
    pub(crate) fn note_sack(&mut self, now: Instant, bytes: u64, waits: bool) {
        if !self.on {
            return;
        }
        self.seen.bytes += bytes;
        self.seen.waited |= waits;
        if let Some((at, true)) = self.last {
            let span = now.saturating_duration_since(at);
            if waits && span <= Duration::from_millis(200) {
                // Of another load, and maybe of another path.
                if self.busy_at.is_some_and(|at| now - at > START_WITHIN) {
                    self.busy = (Duration::ZERO, 0);
                }
                self.busy_at = Some(now);
                self.busy.0 += span;
                self.busy.1 += bytes;
                if self.busy.0 >= Duration::from_secs(1) {
                    self.busy = (self.busy.0 / 2, self.busy.1 / 2);
                }
            }
        }
        self.last = Some((now, waits));
    }

    /// The rate now, bytes a second; `None` while nothing is limited.
    pub(crate) fn rate(&self) -> Option<u64> {
        self.run.as_ref().map(|r| r.rate)
    }

    /// Judges what the last chunks showed. What it did, for the gauges.
    pub(crate) fn judge(&mut self, now: Instant) -> Option<Change> {
        match self.run.is_some() {
            false => self.look(now),
            true => self.steer(now),
        }
    }

    /// The caller does not let it: what runs goes, and nothing seen now starts
    /// it later, on what is then another path.
    fn hold(&mut self, now: Instant) -> Option<Change> {
        self.see_anew(now);
        self.sighted = None;
        self.knows = false;
        self.run.take().map(|_| Change::LetGo(LetGo::Held))
    }

    /// While nothing is limited: whether the path loses much.
    fn look(&mut self, now: Instant) -> Option<Change> {
        let mut seen = self.seen;
        let span = now.saturating_duration_since(seen.since);
        let full = seen.all() >= START_LEAST;
        if span < START_SPAN && !(self.knows && full) {
            return None;
        }
        if full && seen.loss() >= START_LOSS {
            seen.lost = seen.lost.saturating_sub(self.outage(now, OWN)?);
        }
        self.see_anew(now);
        let sees = full && seen.waited && seen.loss() >= START_LOSS;
        if !sees || self.rests_until.is_some_and(|t| now < t) {
            return None;
        }
        let before = self.sighted.replace(now);
        let first = per_second(self.busy.1, self.busy.0);
        let sure = self.knows
            || seen.loss() >= START_GROSS
            || before.is_some_and(|b| now - b <= START_WITHIN);
        if first >= FAST || !sure {
            return None;
        }
        self.sighted = None;
        let rate = first.max(FIRST_LEAST);
        self.run = Some(Run {
            rate,
            tokens: 0,
            at: now,
            held: false,
            wake: None,
            cuts: Some(Cuts {
                rate: None,
                loss: seen.loss(),
                n: 1,
            }),
            in_vain: None,
            past: VecDeque::new(),
            top: None,
            free: 2,
            lost_at: now,
        });
        Some(Change::Started(seen.loss()))
    }

    fn steer(&mut self, now: Instant) -> Option<Change> {
        let mut seen = self.seen;
        let span = now.saturating_duration_since(seen.since);
        let own = self.run.as_ref()?.own(now);
        let gross = seen.all() >= GROSS_LEAST && seen.loss() >= own + GROSS;
        let least = match self.run.as_ref()?.cuts {
            Some(c) => PERIOD_LEAST.max((CUT_WEIGHT / c.loss) as u32),
            None => PERIOD_LEAST,
        };
        if !gross && (seen.all() < least || span < PERIOD) {
            return None;
        }
        if seen.lost_more_than(own) {
            seen.lost = seen.lost.saturating_sub(self.outage(now, own)?);
        }
        self.see_anew(now);
        let run = self.run.as_mut()?;
        run.remember(now, &seen);
        let more = seen.lost_more_than(own);
        if more || run.loses(now, own) {
            run.lost_at = now;
        }
        // A cut cured it where the loss halved, and nothing less.
        let again = run.cuts.filter(|c| seen.loss() > c.loss / 2.0);
        if let Some(cuts) = again.filter(|c| c.n >= IN_VAIN) {
            return self.in_vain(now, cuts);
        }
        run.cuts = again;
        if more || again.is_some() {
            let arrives = per_second(self.busy.1, self.busy.0) as f64;
            run.cut(now, &seen, own, arrives / (1.0 - own));
        } else if seen.held >= HELD_LEAST {
            run.climb(now);
        }
        let most = run.most(now);
        let quiet = now - run.lost_at >= MEMORY && run.rate >= 3 * most;
        let why = if run.rate >= FAST && now - run.lost_at >= CALM {
            LetGo::Fast
        } else if quiet {
            LetGo::Quiet
        } else {
            return None;
        };
        self.knows = true;
        self.run = None;
        Some(Change::LetGo(why))
    }

    /// The last cuts did not cure the loss: the rate they took is given back.
    fn in_vain(&mut self, now: Instant, cuts: Cuts) -> Option<Change> {
        let run = self.run.as_mut()?;
        run.cuts = None;
        let until = now + IN_VAIN_FOR * (1 << self.vain);
        self.vain = (self.vain + 1).min(VAIN_MOST - 1);
        run.in_vain = Some((until, cuts.loss));
        if let Some(rate) = cuts.rate {
            run.rate = rate;
            return None;
        }
        self.run = None;
        self.knows = false;
        self.rests_until = Some(until);
        Some(Change::LetGo(LetGo::NotOurs))
    }

    /// At the start of a send: brings the tokens to `now`.
    pub(crate) fn begin(&mut self, now: Instant) {
        let burst = BURST * self.packet;
        if let Some(r) = &mut self.run {
            let most = burst.max(bytes_in(r.rate, LATE)) as i64;
            let more = bytes_in(r.rate, now.saturating_duration_since(r.at)) as i64;
            r.tokens = r.tokens.saturating_add(more).min(most);
            r.at = now;
            r.wake = None;
        }
    }

    /// Whether a chunk may leave now. Where it may not, the write loop wakes
    /// when it may ([`RateLimit::wake`]).
    pub(crate) fn lets(&mut self) -> bool {
        let Some(r) = &mut self.run else {
            return true;
        };
        if r.tokens > 0 {
            return true;
        }
        r.held = true;
        let us = ((1 - r.tokens) as u64 * 1_000_000).div_ceil(r.rate.max(1));
        r.wake = Some(r.at + Duration::from_micros(us));
        false
    }

    /// A chunk with `len` bytes of data leaves.
    pub(crate) fn pay(&mut self, len: usize) {
        if let Some(r) = &mut self.run {
            r.tokens -= (len as u64 + HEADERS) as i64;
            self.seen.held += u32::from(std::mem::take(&mut r.held));
        }
    }

    pub(crate) fn wake(&self) -> Option<Instant> {
        self.run.as_ref().and_then(|r| r.wake)
    }
}

impl Run {
    /// The loss of the path itself: what it lost in the last minute at a
    /// clearly lower rate, or what cuts did not cure. What it loses at about
    /// this rate says nothing: the rate may be the cause.
    fn own(&self, now: Instant) -> f64 {
        let slow = self.rate * 17 / 20;
        let past = self.past.iter();
        let past = past.filter(|b| b.rate <= slow && b.fresh(now));
        let (came, lost) = past.fold((0, 0), |(c, l), b| (c + b.came, l + b.lost));
        let own = if came + lost < OWN_LEAST {
            OWN
        } else {
            (f64::from(lost) / f64::from(came + lost)).max(OWN)
        };
        match self.in_vain {
            Some((until, loss)) if now < until => own.max(loss),
            _ => own,
        }
    }

    /// Whether the periods since the last loss, of [`CALM`] at most, lost more
    /// than the path does: a loss too small for one of them to show.
    fn loses(&self, now: Instant, own: f64) -> bool {
        let since = self.lost_at.max(now.checked_sub(CALM).unwrap_or(self.lost_at));
        let past = self.past.iter().filter(|b| b.at >= since);
        let (came, lost) = past.fold((0, 0), |(c, l), b| (c + b.came, l + b.lost));
        more_than(lost, came + lost, own, 0.01)
    }

    /// The most the path carried over a period of the last minute.
    fn most(&self, now: Instant) -> u64 {
        let past = self.past.iter().filter(|b| b.fresh(now));
        past.map(|b| b.most).max().unwrap_or(0)
    }

    fn remember(&mut self, now: Instant, seen: &Seen) {
        while self.past.front().is_some_and(|b| !b.fresh(now)) {
            self.past.pop_front();
        }
        let carried = seen.carried(now);
        match self.past.back_mut() {
            Some(b) if now - b.at < BLOCK && b.rate.abs_diff(self.rate) <= self.rate / 20 => {
                b.rate = b.rate.max(self.rate);
                b.came += seen.came;
                b.lost += seen.lost;
                b.most = b.most.max(carried);
            }
            _ => self.past.push_back(Block {
                at: seen.since,
                rate: self.rate,
                came: seen.came,
                lost: seen.lost,
                most: carried,
            }),
        }
    }

    /// To nine tenths of what this rate got through, or to `through`, what
    /// arrived while data waited, where that is less: a cut that stays over
    /// what the path lets through cures nothing.
    fn cut(&mut self, now: Instant, seen: &Seen, own: f64, through: f64) {
        let loss = seen.loss();
        self.cuts = Some(match self.cuts {
            Some(c) => Cuts { n: c.n + 1, ..c },
            None => Cuts {
                rate: Some(self.rate),
                loss,
                n: 1,
            },
        });
        self.top = Some((now, self.rate));
        self.free = 0;
        let part = self.rate as f64 * (1.0 - (loss - own).max(0.0));
        let least = seen.carried(now) as f64;
        let rate = (0.9 * part.max(least)).min(through.max(0.9 * least)) as u64;
        // At most half at a time: an outage of a moment loses all that was out,
        // and says nothing of the rate. Such a cut is not one of the three that
        // cure nothing: the next goes on from it.
        let half = (self.rate / 2).max(LEAST);
        if rate < half && half > LEAST {
            self.cuts = self.cuts.map(|c| Cuts { n: c.n - 1, ..c });
        }
        self.rate = rate.min(self.rate).max(half);
    }

    fn climb(&mut self, now: Instant) {
        let asked = self.most(now);
        let calm = now - self.lost_at >= CALM;
        let most = if calm { asked * 4 } else { asked * 3 / 2 };
        if self.rate >= most.max(TRIED) {
            return; // Nothing asked for so much.
        }
        let near = self.top.is_some_and(|(at, top)| {
            now - at <= MEMORY && self.rate > top / 100 * 85 && self.rate < top / 100 * 115
        });
        self.free = if near { 0 } else { self.free + 1 };
        let percent = match self.free {
            0 => 2,
            n => STEEPEST.min(3 << n.min(8)),
        };
        self.rate += self.rate * percent / 100;
    }
}

impl Block {
    fn fresh(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.at) <= MEMORY
    }
}

/// What a judgement changed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Change {
    Started(f64),
    LetGo(LetGo),
}

fn per_second(bytes: u64, span: Duration) -> u64 {
    (bytes as f64 / span.as_secs_f64().max(1e-3)) as u64
}

fn bytes_in(rate: u64, span: Duration) -> u64 {
    (rate as f64 * span.as_secs_f64()) as u64
}

impl AssociationInternal {
    /// From now on loss may limit the rate, while the reader of the gauges lets
    /// it ([`gauges::GaugeReader::let_limit`]). Without recovery by time nothing
    /// says what is lost, and it stays off.
    pub(crate) fn limit_by_loss(&mut self) {
        if self.recovery.on() {
            self.limit.turn_on();
            self.pending_queue.gauges().set_loss_limit();
        }
    }

    /// What the last SACK says about the rate. Only a SACK calls it: in an
    /// outage nothing is judged until the path is back.
    pub(crate) fn judge_the_rate(&mut self, now: Instant) {
        let gauges = self.pending_queue.gauges();
        let change = match gauges.limit_let() {
            true => self.limit.judge(now),
            false => self.limit.hold(now),
        };
        gauges.store_limit(self.limit.rate().unwrap_or(0));
        match change {
            Some(Change::Started(loss)) => gauges.on_limit_started(loss),
            Some(Change::LetGo(why)) => gauges.on_limit_let_go(why),
            None => {}
        }
    }
}

#[cfg(test)]
#[path = "limit_test.rs"]
mod limit_test;
