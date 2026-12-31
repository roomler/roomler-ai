// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 §7.1 — which media path a session runs, its old code or its new one,
//! decided once at the session's open from two temporary keys.
//!
//! - `rc_media_legacy` sends a session BACK to a path's old code. Pushable
//!   through remote config: it can only ever take a new path away, which is why
//!   `MANAGE_AGENTS` is enough (FR-132 decision 1's reasoning).
//! - `rc_media_canary` turns a path's new code ON before its built-in default
//!   does. Local only, and absent from `DesiredConfig`: turning a path on stays
//!   a decision made on the device or by a release, as `zero_copy` is.
//!
//! Precedence: legacy beats canary, which beats the built-in default. Both are
//! comma lists matched by EQUALITY, never by prefix, and `none` names nothing.
//! An entry this build does not know is ignored and named once in the session's
//! log line, so a later phase's name in a push changes nothing on an older
//! agent.
//!
//! Live, with no restart: `RemoteConfigServices` holds the two keys, and its
//! one read site is a session's open. A session never changes path mid-flight,
//! so a push applies from the device's next session.
//!
//! Some new paths stand on others (§7.1's second table). An old-path entry
//! therefore forces the paths that need it onto the old path too, and a canary
//! entry whose requirement is on the old path is refused. The session's
//! `rc:media-plan` names both, so a reader sees what the keys did.
//!
//! ⚠️ The vocabulary is the spec's, all eighteen names, though only the paths
//! [`MediaPath::built`] says exist have new code to choose. A name stays on the
//! list until its phase's delete gate retires the old code (§7.1), and is never
//! reused.

use std::fmt;

/// One media path whose new code a phase of FR-135 adds beside the old.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MediaPath {
    /// R0 — the per-window struct and the session summary.
    Stats,
    /// R2 — `rc:media-plan`.
    MediaPlan,
    /// R4a — capture waits for a frame instead of the pump polling.
    CaptureWait,
    /// R4b — capture owns pacing on a stage of its own.
    CaptureStage,
    /// R5 — two devices with a shared surface pool.
    ZeroCopyShared,
    /// R7 — the data-channel sink without the mutex.
    DcSink,
    /// R14 — the SCTP retransmission floor per association.
    SctpRto,
    /// R8 — the one encode loop.
    EncodeStage,
    /// R10 — the readers of `CellTable`.
    CellTable,
    /// R11 — RTP as a sink of the encode loop.
    RtpSink,
    /// R11b — recording through the one encoder door.
    RecordingDoor,
    /// FR-167 D34 — one clock wherever a stage paces the capture, at every
    /// rate: a data-channel pump's paced open that a stage paces drops the
    /// capture's own gate and hands its pace to the stage
    /// (`capture::pace::Open::paced_by_stage`). Old code: each backend keeps
    /// its own gate behind the stage's cadence, two clocks.
    OneClock,
    /// R12 — the high-refresh ladder and gate.
    HighRefresh,
    /// R17 — the frame carried across adapters to NVENC's (PR 3): the
    /// `gpu-cross` proof run, and, on a host in the route's class with
    /// `zero_copy` on, the SYSTEM arm's frames landed on the NVIDIA adapter's
    /// device where that proof passed (`system_context::cross_adapter`). A
    /// session it claims hands out no GPU frame on the panel's adapter. Old
    /// code: the panel adapter's frames, which every cell there refuses as GPU
    /// input, read back on that adapter.
    CrossAdapter,
    /// R17 — the COPY queue's readback of a SYSTEM-context DXGI frame (PR 2):
    /// the `gpu-cross` proof run, and the DXGI-direct arm's native CPU frames
    /// read through the panel adapter's COPY queue where that proof passed
    /// (`system_context::copy_readback`). Old code: D3D11's `CopyResource` and
    /// `Map`.
    CopyReadback,
    /// FR-167 D36 (#5043) — the data channels' SCTP packet sized for the
    /// smallest relayed path and counted as it marshals: at most 1,188 B
    /// (`crate::rc_transport::SCTP_PACKET`), so a full DATA packet crosses a
    /// 1,280 B IPv6 path through TURN under AES-GCM DTLS. Old code:
    /// webrtc-sctp's fixed 1,228 and its upstream count, byte for byte, whose
    /// full packet is a 1,265 B DTLS record that no such path carries.
    DcPacket,
    /// FR-167 D37 — on a relayed path, R7's park also waits out the frame on
    /// the wire, so no frame waits encoded behind a slow send
    /// (`crate::media_sink::DcSink::wire_empty`). It stands on `dc_sink`. Old
    /// code: `dc_sink`'s park, which ends once nothing is queued, one frame
    /// still on the wire.
    FreshPark,
    /// #5424 (FR-148) — the data channels' association finds a lost packet by
    /// time, copies included, and probes for one that nothing sent later can
    /// show, so a lossy path is repaired within a few round trips
    /// (webrtc-sctp's `Config::loss_recovery`). Old code: webrtc-sctp's own
    /// recovery, byte for byte, where a copy that is lost as well waits for
    /// T3-rtx's second. `sctp_rto` was another idea, a lower floor for that
    /// timer, and was dropped; here the floor stays.
    SctpRecovery,
    /// #5485 — once a path loses much, what the data channels' association
    /// sends is spaced to a rate that follows the loss, and a direct session's
    /// ceiling follows that rate (webrtc-sctp's
    /// `Association::limit_by_loss`). It stands on `sctp_recovery`, whose
    /// findings it reads. Old code: the congestion window alone, whose least
    /// is four packets a round trip, back to back.
    SctpPace,
    /// #5466 — on a direct path, what may wait before the next picture is made
    /// is 150 ms at the rate the path was measured to carry, SCTP's queue
    /// counted (`crate::media_queue`), what leaves behind that shut gate is a
    /// reading of the rate, and the target's floor goes under it too. Without a
    /// live reading, and on a relay, the old code. Old code: 150 ms of the
    /// ceiling, and a floor of the picture's size alone.
    QueueTime,
    /// #5466 — the queue's half of it on a relayed path, behind QSV that is rebuilt for
    /// a new rate (`rate_profile::relay_counts_queue_behind`): 150 ms at the rate the
    /// path was measured to carry, or at the ceiling without a reading
    /// (`RateGovernor::queue_bps`). What came through behind that shut gate stands for
    /// the relay's blocked sends (`RateGovernor::sent_bps`). Old code: the relay's own
    /// budget, which does not count SCTP's queue of 128 KiB.
    RelayQueueTime,
    /// #5466 — once that shut gate has read a relay, no blocked send stands for it any
    /// more in this session, and the pair keeps the gate's last reading
    /// (`RateGovernor::sent_bps`). It stands on `relay_queue_time`, whose gate reads. Old
    /// code: a minute after that reading a blocked send stands for the relay again.
    RelayHeldRate,
    /// #5466 — a pair remembered as slow opens with fewer pixels only for a viewer whose
    /// Priority is Smoother, read at every pass (`rate_profile::slow_link_opening`). The
    /// 15 pictures a second and no idle refine stay for every Priority. Old code: fewer
    /// pixels for the whole session, whatever the Priority.
    SlowLinkDial,
}

use MediaPath::*;

impl MediaPath {
    /// Every path, in §7.1's order. A path comes after every path it stands
    /// on, which [`resolve`] relies on: it decides each one after its
    /// requirements.
    pub const ALL: [MediaPath; 23] = [
        Stats,
        MediaPlan,
        CaptureWait,
        CaptureStage,
        ZeroCopyShared,
        DcSink,
        SctpRto,
        EncodeStage,
        CellTable,
        RtpSink,
        RecordingDoor,
        OneClock,
        HighRefresh,
        CrossAdapter,
        CopyReadback,
        DcPacket,
        FreshPark,
        SctpRecovery,
        SctpPace,
        QueueTime,
        RelayQueueTime,
        RelayHeldRate,
        SlowLinkDial,
    ];

    /// The entry the two keys take, and the name `rc:media-plan` reports.
    pub const fn wire(self) -> &'static str {
        match self {
            Stats => "stats",
            MediaPlan => "media_plan",
            CaptureWait => "capture_wait",
            CaptureStage => "capture_stage",
            ZeroCopyShared => "zero_copy_shared",
            DcSink => "dc_sink",
            SctpRto => "sctp_rto",
            EncodeStage => "encode_stage",
            CellTable => "cell_table",
            RtpSink => "rtp_sink",
            RecordingDoor => "recording_door",
            OneClock => "one_clock",
            HighRefresh => "high_refresh",
            CrossAdapter => "cross_adapter",
            CopyReadback => "copy_readback",
            DcPacket => "dc_packet",
            FreshPark => "fresh_park",
            SctpRecovery => "sctp_recovery",
            SctpPace => "sctp_pace",
            QueueTime => "queue_time",
            RelayQueueTime => "relay_queue_time",
            RelayHeldRate => "relay_held_rate",
            SlowLinkDial => "slow_link_dial",
        }
    }

    /// The path an entry names, by EQUALITY: `stat` and `stats_v2` are not
    /// `stats`.
    pub fn from_wire(entry: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.wire() == entry)
    }

    /// The paths whose new code stands on this one's (§7.1's second table). An
    /// old-path entry for `self` forces each of them onto the old path.
    const fn needed_by(self) -> &'static [MediaPath] {
        match self {
            CaptureWait => &[CaptureStage, EncodeStage, OneClock, HighRefresh],
            CaptureStage => &[EncodeStage, OneClock, HighRefresh],
            // FR-167 D37: `fresh_park` changes `dc_sink`'s park, so it stands
            // on `dc_sink`.
            DcSink => &[EncodeStage, HighRefresh, FreshPark],
            // FR-167 D34: `high_refresh` lifts the rate where one clock paces
            // the capture, so it stands on `one_clock`.
            OneClock => &[HighRefresh],
            // FR-167 D33: the cell table's DataChannel open is the stage's
            // opener, so `cell_table` stands on `encode_stage`.
            EncodeStage => &[CellTable, RtpSink],
            // #5485: the rate follows the losses that the recovery by time finds.
            SctpRecovery => &[SctpPace],
            // #5466: what is held is what the shut gate read.
            RelayQueueTime => &[RelayHeldRate],
            _ => &[],
        }
    }

    /// The paths this one's new code stands on.
    fn requires(self) -> impl Iterator<Item = MediaPath> {
        Self::ALL
            .into_iter()
            .filter(move |p| p.needed_by().contains(&self))
    }

    /// Whether this build has the path's new code ([`Rules::THIS_BUILD`]).
    pub fn built(self) -> bool {
        Rules::THIS_BUILD.built & self.bit() != 0
    }

    /// FR-167 D23 — whether this build runs the path's new code with no entry
    /// asking ([`Rules::THIS_BUILD`]): a canary entry for such a path changes
    /// nothing, and the crash guard does not record it.
    pub fn new_by_default(self) -> bool {
        Rules::THIS_BUILD.new_by_default & self.bit() != 0
    }

    /// Sixteen names filled a `u16` (FR-167 D36); the seventeenth, D37's
    /// `fresh_park`, widened this, [`Rules`] and [`MediaPaths`]' `old` to `u32`,
    /// which has room for nine more after `slow_link_dial`.
    const fn bit(self) -> u32 {
        1 << self as u32
    }
}

/// Which paths a build has new code for, and which of them it runs by default.
/// One per build, [`Rules::THIS_BUILD`]; a parameter only so the tests can walk
/// builds that do not exist yet, where the requirement rules can fire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rules {
    /// Paths with new code. A canary entry for a path without it is refused,
    /// so a later phase's name reads on an earlier agent as a typo does.
    pub built: u32,
    /// Paths whose built-in default is the new code: a phase that has flipped.
    pub new_by_default: u32,
}

impl Rules {
    /// This build: R2's plan and R0's instruments have new code, both on by
    /// default. `stats` is instruments and nothing else (FR-135 §7.1: R0's
    /// fields only add to what the reads parse), so it is on from its first
    /// release, with `rc_media_legacy=stats` as its switch.
    ///
    /// R4a's capture wait has new code too, and runs the old by default: the
    /// first of §7.1's three steps for a change to what an agent does. A device
    /// turns it on with `rc_media_canary=capture_wait`, and its flip is a
    /// release of its own (#3275).
    ///
    /// R4b's capture stage likewise (#4769), on the FFmpeg DataChannel pump.
    /// It stands on the capture wait, so a device turns it on with
    /// `rc_media_canary=capture_wait,capture_stage`.
    ///
    /// R17's two names are built and off by default (D19 = C). Either one
    /// turns on the `gpu-cross` proof run at a consented session's start
    /// (`encode::gpu_cross::trigger`). `copy_readback` also turns on the
    /// SYSTEM arm's COPY-queue readback where that proof passed (PR 2,
    /// `system_context::copy_readback`), and `cross_adapter` the route across
    /// adapters there, on a host in its class (PR 3,
    /// `system_context::cross_adapter`).
    ///
    /// R7's data-channel sink likewise (#4985), on the FFmpeg DataChannel
    /// pump (`crate::media_sink`): built and off by default, on with
    /// `rc_media_canary=dc_sink`. It stands on nothing, and `encode_stage` and
    /// `high_refresh` stand on it, so `rc_media_legacy=dc_sink` keeps those on
    /// their old paths too.
    ///
    /// R12's `high_refresh` is built and off by default too (FR-167, #4995).
    /// It stands on `capture_wait`, `capture_stage` and `dc_sink` (§7.1's
    /// second table), so a device turns it on with
    /// `rc_media_canary=capture_wait,capture_stage,dc_sink,high_refresh`, and
    /// its default, once flipped, takes only where the three under it are new:
    /// R12's flip waits for R7's by construction. Its first part is the ladder
    /// above 25 M (`encode::aimd::Ladder`) and VideoToolbox's low-delay flag
    /// above 60 fps.
    ///
    /// FR-135 R8 (#5003, FR-167 D25) — `encode_stage` is built and off by
    /// default: the FFmpeg data-channel pump's frame path on a stage thread,
    /// with the rate law on a controller task. It stands on the same three as
    /// `high_refresh`, so a canary takes it only with all three, and
    /// `rc_media_legacy=encode_stage` sends a session back to the old pump.
    ///
    /// R5's `zero_copy_shared` is built and off by default too (FR-167, #4987,
    /// PR 2). It stands on nothing and nothing stands on it. On, a session's
    /// open in the SYSTEM worker's DXGI arm asks the `gpu-shared` proof once a
    /// process, and the sessions after it take device B where the proof covers
    /// every proven cell of the panel's vendor
    /// (`system_context::zero_copy_shared`). Its canary is
    /// `rc_media_canary=capture_wait,zero_copy_shared`: with the wait, such a
    /// session waits in the capture, since its frames go out on B.
    ///
    /// FR-135 R10 (#5028, FR-167 D33) — `cell_table` is built and off by
    /// default: the hello, the pick, the RTP bind and the RTP open read the
    /// cell table's rows, with no Media Foundation row (D3). It stands on
    /// `encode_stage`, so its canary is
    /// `rc_media_canary=capture_wait,capture_stage,dc_sink,encode_stage,cell_table`,
    /// and `rc_media_legacy=encode_stage` sends it back too. A session runs it
    /// only when the hello in force was rendered from the rows as well
    /// (`encode::cell_table::arm`).
    ///
    /// FR-167 D34 (#5035) — `one_clock` is built and off by default: a
    /// data-channel pump's paced open that a stage paces hands its pace to
    /// the stage at every rate, one clock (`capture::pace::dc_open`). It
    /// stands on `capture_wait` and `capture_stage`, and `high_refresh`
    /// stands on it, so its canary is
    /// `rc_media_canary=capture_wait,capture_stage,one_clock`, and
    /// `rc_media_legacy=one_clock` sends `high_refresh` back with it. Where
    /// `high_refresh` takes only with `one_clock`, it brings it unless the
    /// canary names it, whether by its canary entry or by a flipped default
    /// ([`resolve_guarded`]): R12's canary strings keep working as they are,
    /// and a release that flips `high_refresh`'s default alone takes it where
    /// the three under it are new (#5040's review, m1).
    ///
    /// FR-167 D36 (#5043) — `dc_packet` is built and ON by default: the
    /// data channels' SCTP packet at 1,188 B, counted exactly
    /// (`crate::rc_transport::Policy::for_paths`), where the old code's
    /// 1,228 B packet crosses no 1,280 B IPv6 path through TURN. It stands on
    /// nothing and nothing stands on it. `rc_media_legacy=dc_packet` sends a
    /// session back to webrtc-sctp's own packet and count, byte for byte, and
    /// is pushable: it only takes the new size away.
    ///
    /// FR-167 D37 — `fresh_park` is built and off by default: on a relayed
    /// path, R7's pump takes its next frame only once nothing it handed to the
    /// sink is unsent (`crate::media_sink::DcSink::wire_empty`). It stands on
    /// `dc_sink`, so its canary is `rc_media_canary=dc_sink,fresh_park`, and
    /// `rc_media_legacy=dc_sink` sends it back too. Nothing stands on it.
    ///
    /// #5424 (FR-148) — `sctp_recovery` is built and ON by default: it repairs
    /// a fault that freezes a session for seconds on a path that loses
    /// packets, and does what the old code does on one that loses none
    /// (`crate::rc_transport::Policy::for_paths`). It stands on nothing, and
    /// `sctp_pace` stands on it. `rc_media_legacy=sctp_recovery` sends a session
    /// back to webrtc-sctp's own recovery, byte for byte, and is pushable: it
    /// only takes the new code away.
    ///
    /// #5485 — `sctp_pace` is built and ON by default: it starts only
    /// after a path lost much for seconds, and until then every byte and timer
    /// is the old code's. `rc_media_legacy=sctp_pace` sends the next session
    /// back, and is pushable: it only takes the new code away.
    ///
    /// #5466 — `queue_time` is built and ON by default: with no reading of a
    /// slow direct path younger than a minute it does what the old code does.
    /// It stands on nothing and nothing stands on it.
    /// `rc_media_legacy=queue_time` sends the next session back, and is
    /// pushable: it only takes the new code away.
    ///
    /// #5466 — `relay_queue_time` is built and ON by default: on a relay that is
    /// fast enough for the picture nothing waits 150 ms, and it does what the old
    /// code does. It stands on nothing, `queue_time` included, and `relay_held_rate`
    /// stands on it. `rc_media_legacy=relay_queue_time` sends the next session back, and
    /// is pushable: it only takes the new code away.
    ///
    /// #5466 — `relay_held_rate` and `slow_link_dial` are built and ON by default: the
    /// first says what a pair keeps of a relay, the second what a session opens with from
    /// that. The second stands on nothing. Each goes back by itself, with
    /// `rc_media_legacy=relay_held_rate` or `=slow_link_dial`, and is pushable: it only
    /// takes the new code away.
    pub const THIS_BUILD: Rules = Rules {
        built: Stats.bit()
            | MediaPlan.bit()
            | CaptureWait.bit()
            | CaptureStage.bit()
            | ZeroCopyShared.bit()
            | DcSink.bit()
            | EncodeStage.bit()
            | CellTable.bit()
            | OneClock.bit()
            | HighRefresh.bit()
            | CrossAdapter.bit()
            | CopyReadback.bit()
            | DcPacket.bit()
            | FreshPark.bit()
            | SctpRecovery.bit()
            | SctpPace.bit()
            | QueueTime.bit()
            | RelayQueueTime.bit()
            | RelayHeldRate.bit()
            | SlowLinkDial.bit(),
        new_by_default: Stats.bit()
            | MediaPlan.bit()
            | DcPacket.bit()
            | SctpRecovery.bit()
            | SctpPace.bit()
            | QueueTime.bit()
            | RelayQueueTime.bit()
            | RelayHeldRate.bit()
            | SlowLinkDial.bit(),
    };
}

impl fmt::Display for MediaPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.wire())
    }
}

/// Why a canary entry did not turn its path on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `rc_media_legacy` sends the path back, by naming it or a path it stands
    /// on, and legacy beats canary.
    Legacy,
    /// This build has no new code for the path.
    NotBuilt,
    /// A path it stands on is on the old path.
    Requires(MediaPath),
    /// FR-167 D23 — the crash guard holds the entry: this daemon did not
    /// survive a session that ran it (`canary_guard`). Every session refuses
    /// it until `rc_media_canary` stops naming it.
    Crashed,
    /// FR-167 D23 — the crash guard could not write this session's record
    /// before the session ran the entry, so the session does not run it: a
    /// crash under it would leave nothing to hold it by.
    Unguarded,
    /// FR-167 D33 — `cell_table` only: the last hello this process sent was
    /// not rendered from the rows (`encode::cell_table::arm`), so the session
    /// keeps the old readers rather than bind from rows no hello offered.
    Hello,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Legacy => f.write_str("legacy"),
            Refusal::NotBuilt => f.write_str("not_built"),
            Refusal::Requires(p) => write!(f, "requires:{p}"),
            Refusal::Crashed => f.write_str("crashed"),
            Refusal::Unguarded => f.write_str("unguarded"),
            Refusal::Hello => f.write_str("hello"),
        }
    }
}

/// One key's value, read as entries. `none` and blank read as no entries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entries {
    pub paths: Vec<MediaPath>,
    /// Entries no path of this build is named: ignored, and logged.
    pub unknown: Vec<String>,
    /// Paths in `paths` that came from the environment, not from a key
    /// (`ROOMLERD_MEDIA_PLAN=0`, R2's first switch). They send a path back as
    /// a key's entry does, and alone they are not worth a log line per session.
    pub from_env: Vec<MediaPath>,
}

/// Read a key's comma list. Entries are trimmed and matched whole, by equality
/// and case-sensitively, as `fps_deny`'s are; a repeated entry counts once.
pub fn parse(value: Option<&str>) -> Entries {
    let mut out = Entries::default();
    for entry in value.unwrap_or("").split(',').map(str::trim) {
        if entry.is_empty() || entry == "none" {
            continue;
        }
        match MediaPath::from_wire(entry) {
            Some(p) if !out.paths.contains(&p) => out.paths.push(p),
            Some(_) => {}
            None if !out.unknown.iter().any(|u| u == entry) => out.unknown.push(entry.to_string()),
            None => {}
        }
    }
    out
}

/// What one session runs, decided at its open.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaPaths {
    /// The paths on their old code, one bit each.
    old: u32,
    /// `rc_media_legacy`'s entries this build knows, in [`MediaPath::ALL`]'s
    /// order (the environment's included, which `from_env` names apart).
    legacy: Vec<MediaPath>,
    /// Those of `legacy` that came from the environment alone.
    from_env: Vec<MediaPath>,
    /// Paths on their old code because a path they stand on is, and that
    /// `rc_media_legacy` does not list itself.
    implied: Vec<MediaPath>,
    /// `rc_media_canary`'s entries that turned their path on.
    canary: Vec<MediaPath>,
    /// FR-167 D34 — paths on their new code that no entry named: brought by
    /// a path that takes only with them, by its canary entry or its flipped
    /// default (`high_refresh` brings `one_clock`, [`resolve_guarded`]). Not
    /// in `canary`, so the crash guard records the entry that brought them,
    /// and a held entry brings nothing while its path's default is off.
    brought: Vec<MediaPath>,
    /// `rc_media_canary`'s entries that did not, and why.
    refused: Vec<(MediaPath, Refusal)>,
    /// Entries of either key that name no path in this build.
    unknown: Vec<String>,
    /// FR-167 D23 (review F6) — the crash guard's record of the canary
    /// entries this session runs, carried by every clone of the session's
    /// paths: the peer, the pump and each task or thread it hands them to. The
    /// record goes [`crate::canary_guard::RELEASE_GRACE`] after the LAST
    /// holder drops, so a crash anywhere the session's media code still runs
    /// holds the entries. Not part of what the paths ARE: equality and the
    /// log ignore it.
    mark: SessionMark,
}

/// The session's canary mark, shared by the clones of its [`MediaPaths`].
/// Every two are equal, and it prints only whether it holds a mark, so the
/// paths compare and print as the decision they are.
#[derive(Clone, Default)]
struct SessionMark(Option<std::sync::Arc<crate::canary_guard::CanaryMark>>);

impl PartialEq for SessionMark {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for SessionMark {}

impl std::fmt::Debug for SessionMark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "marked"
        } else {
            "unmarked"
        })
    }
}

impl Default for MediaPaths {
    /// What a device runs with neither key set: every built-in default.
    fn default() -> Self {
        resolve(&Entries::default(), &Entries::default())
    }
}

impl MediaPaths {
    /// Whether this session runs `path`'s new code.
    pub fn is_new(&self, path: MediaPath) -> bool {
        self.old & path.bit() == 0
    }

    /// #5466 — whether this session counts what waits through SCTP's queue too, on a
    /// direct path or on a relay.
    pub fn counts_the_queue(&self) -> bool {
        self.is_new(MediaPath::QueueTime) || self.is_new(MediaPath::RelayQueueTime)
    }

    /// Whether either key said anything this session should be told about. The
    /// environment's own entries do not count: a host that set
    /// `ROOMLERD_MEDIA_PLAN=0` before the keys existed logs nothing new.
    pub fn any_key(&self) -> bool {
        self.legacy.iter().any(|p| !self.from_env.contains(p))
            || !(self.implied.is_empty()
                && self.canary.is_empty()
                && self.refused.is_empty()
                && self.unknown.is_empty())
    }

    /// The paths `rc_media_legacy` sent back, listed or implied, for
    /// `rc:media-plan`: what this session runs on its old code because a key
    /// said so, which a default alone never puts here.
    pub fn legacy_wire(&self) -> Vec<&'static str> {
        self.legacy
            .iter()
            .chain(&self.implied)
            .map(|p| p.wire())
            .collect()
    }

    /// FR-167 D23 — `rc_media_canary`'s entries that turned their path on in
    /// this session: what the crash guard records before the session runs
    /// them.
    pub fn canary(&self) -> &[MediaPath] {
        &self.canary
    }

    /// FR-167 D23 (review F6) — these paths, carrying the crash guard's
    /// record of the session's canary entries: every clone keeps the record
    /// open, and it goes after the last of them drops (see the field).
    pub fn with_mark(mut self, mark: crate::canary_guard::CanaryMark) -> Self {
        self.mark = SessionMark(Some(std::sync::Arc::new(mark)));
        self
    }

    /// Whether these paths carry a crash guard's mark.
    pub fn is_marked(&self) -> bool {
        self.mark.0.is_some()
    }

    /// FR-167 D33 — these paths, with `cell_table` held to the hello's arm:
    /// a session runs it only when its own arm and `hello`, the arm of the
    /// last hello this process sent, are both on. Held back, it runs the old
    /// readers, leaves `new`, and `refused` names it `cell_table:hello`. No
    /// path stands on `cell_table`, so nothing else moves.
    pub fn with_hello_arm(mut self, hello: bool) -> Self {
        if hello || !self.is_new(CellTable) {
            return self;
        }
        debug_assert!(CellTable.needed_by().is_empty());
        self.old |= CellTable.bit();
        self.canary.retain(|p| *p != CellTable);
        self.refused.push((CellTable, Refusal::Hello));
        self
    }

    /// The paths this session runs on their NEW code, by a canary entry or a
    /// built-in default, in [`MediaPath::ALL`]'s order, for `rc:media-plan`'s
    /// `new` (FR-167 #4995): the word a viewer's half of a phase follows, so
    /// one switch turns the whole phase on or off, the viewer's side included.
    pub fn new_wire(&self) -> Vec<&'static str> {
        MediaPath::ALL
            .into_iter()
            .filter(|p| self.is_new(*p))
            .map(MediaPath::wire)
            .collect()
    }

    /// `rc_media_canary`'s refused entries, `path:why`, for `rc:media-plan`.
    pub fn refused_wire(&self) -> Vec<String> {
        self.refused
            .iter()
            .map(|(p, why)| format!("{p}:{why}"))
            .collect()
    }

    /// One line in the session's log when either key spoke, and nothing when
    /// neither did, so the common session logs nothing new.
    pub fn log(&self, session_id: bson::oid::ObjectId) {
        if !self.any_key() {
            return;
        }
        let names = |v: &[MediaPath]| v.iter().map(|p| p.wire()).collect::<Vec<_>>();
        tracing::info!(
            %session_id,
            legacy = ?names(&self.legacy),
            from_env = ?names(&self.from_env),
            implied = ?names(&self.implied),
            canary = ?names(&self.canary),
            refused = ?self.refused_wire(),
            unknown = ?self.unknown,
            // FR-167 D34, appended after the fields a reader already parses.
            brought = ?names(&self.brought),
            "FR-135 media paths: rc_media_legacy and rc_media_canary decided this session"
        );
    }
}

/// Decide each path, in [`MediaPath::ALL`]'s order: legacy, then canary, then
/// the built-in default, under this build's [`Rules`].
pub fn resolve(legacy: &Entries, canary: &Entries) -> MediaPaths {
    resolve_with(legacy, canary, Rules::THIS_BUILD)
}

/// [`resolve`] under any [`Rules`]. Pure, so every combination is testable.
pub fn resolve_with(legacy: &Entries, canary: &Entries, rules: Rules) -> MediaPaths {
    resolve_guarded(legacy, canary, &[], rules)
}

/// FR-167 D23 — [`resolve_with`], with canary entries the crash guard
/// withholds, each with its refusal ([`Refusal::Crashed`] or
/// [`Refusal::Unguarded`]). A withheld entry is refused at its place in the
/// pass, after `rc_media_legacy` (which still beats it, and names itself) and
/// after a path with no new code; so a path that stands on it is refused
/// `requires:` it, as on any path left on its old code. The path itself goes
/// to its built-in default, as with no entry: the guard takes the ENTRY away,
/// a flipped default is the release's.
///
/// FR-167 D34 (#5035, n3) — `high_refresh` brings `one_clock`, which it
/// stands on, when the canary does not name it and `high_refresh` takes only
/// with it, whether a canary entry asks for `high_refresh` or a release has
/// flipped its default (#5040's review, m1): the paths resolve again with
/// `one_clock` added, and that answer stands only if `high_refresh` is new in
/// it. The brought path is `brought`, never `canary`, so the crash guard
/// records only the entries the list names (`high_refresh`), and a held
/// `high_refresh` entry brings nothing while its default is off. So R12's
/// canary strings keep working as they are, and a release that flips
/// `high_refresh`'s default alone takes where the three under it are new, as
/// it did before `one_clock` existed. One exception to D23's "as with no
/// entry", in the old code's direction (#5040's review, n5): under a flipped
/// `high_refresh` default, a held `one_clock` entry holds the flip back (the
/// list names `one_clock`, so nothing is brought, and the held entry goes to
/// its default, off), where no entry would bring `one_clock` and run the
/// flip. A list that names neither, under this
/// build, resolves as before `one_clock` existed, apart from `one_clock`
/// itself among the paths a legacy entry for `capture_wait` or
/// `capture_stage` implies: `one_clock` comes last of `high_refresh`'s
/// requirements in [`MediaPath::ALL`]'s order, and stands on a subset of
/// them, so an older refusal is named first and unchanged.
pub fn resolve_guarded(
    legacy: &Entries,
    canary: &Entries,
    withheld: &[(MediaPath, Refusal)],
    rules: Rules,
) -> MediaPaths {
    let plain = resolve_pass(legacy, canary, withheld, rules);
    let asks_high_refresh =
        canary.paths.contains(&HighRefresh) || rules.new_by_default & HighRefresh.bit() != 0;
    if !asks_high_refresh || canary.paths.contains(&OneClock) || plain.is_new(HighRefresh) {
        return plain;
    }
    let mut brings = canary.clone();
    brings.paths.push(OneClock);
    let mut out = resolve_pass(legacy, &brings, withheld, rules);
    if !out.is_new(HighRefresh) {
        return plain;
    }
    out.canary.retain(|p| *p != OneClock);
    out.brought.push(OneClock);
    out
}

/// One pass of [`resolve_guarded`] over the lists as they are.
fn resolve_pass(
    legacy: &Entries,
    canary: &Entries,
    withheld: &[(MediaPath, Refusal)],
    rules: Rules,
) -> MediaPaths {
    let built = |p: MediaPath| rules.built & p.bit() != 0;
    let new_by_default = |p: MediaPath| rules.new_by_default & p.bit() != 0;
    // Old because `rc_media_legacy` says so, directly or through a path it
    // stands on. ALL's order puts every requirement first, so one pass closes
    // the set.
    let mut forced = 0u32;
    for p in MediaPath::ALL {
        if legacy.paths.contains(&p) || p.requires().any(|r| forced & r.bit() != 0) {
            forced |= p.bit();
        }
    }
    let mut out = MediaPaths {
        old: 0,
        legacy: MediaPath::ALL
            .into_iter()
            .filter(|p| legacy.paths.contains(p))
            .collect(),
        from_env: MediaPath::ALL
            .into_iter()
            .filter(|p| legacy.from_env.contains(p))
            .collect(),
        implied: MediaPath::ALL
            .into_iter()
            .filter(|p| forced & p.bit() != 0 && !legacy.paths.contains(p))
            .collect(),
        canary: Vec::new(),
        brought: Vec::new(),
        refused: Vec::new(),
        mark: SessionMark::default(),
        unknown: legacy.unknown.iter().chain(&canary.unknown).fold(
            Vec::new(),
            |mut acc: Vec<String>, u| {
                if !acc.contains(u) {
                    acc.push(u.clone());
                }
                acc
            },
        ),
    };
    for p in MediaPath::ALL {
        let asked = canary.paths.contains(&p);
        let new = if forced & p.bit() != 0 {
            if asked {
                out.refused.push((p, Refusal::Legacy));
            }
            false
        } else if asked {
            let held = withheld.iter().find(|(w, _)| *w == p).map(|(_, why)| *why);
            // A requirement decided earlier in this pass, by any of the three.
            match (
                built(p),
                held,
                p.requires().find(|r| out.old & r.bit() != 0),
            ) {
                (false, _, _) => {
                    out.refused.push((p, Refusal::NotBuilt));
                    false
                }
                // FR-167 D23 — withheld: the built-in default decides, as
                // with no entry, and the refusal says why.
                (true, Some(why), _) => {
                    out.refused.push((p, why));
                    new_by_default(p) && p.requires().all(|r| out.old & r.bit() == 0)
                }
                (true, None, Some(r)) => {
                    out.refused.push((p, Refusal::Requires(r)));
                    false
                }
                (true, None, None) => {
                    out.canary.push(p);
                    true
                }
            }
        } else {
            // A default stands on its requirements too, so a phase that flips
            // one path's default before the path under it cannot put new code
            // over old.
            new_by_default(p) && p.requires().all(|r| out.old & r.bit() == 0)
        };
        if !new {
            out.old |= p.bit();
        }
    }
    out
}

/// FR-135 R8 (#5003, review M1) — why a session its paths put on
/// `encode_stage` cannot stand on it, from what its FFmpeg data-channel pump
/// set up, in this order: no capture stage (a Mac, GPU frames, or a capture
/// the stage cannot take); `bg_rebuild` or `bg_rebuild_constrained` off
/// (`bg_rebuild` is both), since the stage never rebuilds inline; no R7 sink.
/// `None`: it stands. The words are `refused`'s `path:why` after the path.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn encode_stage_refusal(
    capture_stage: bool,
    bg_rebuild: bool,
    dc_sink: bool,
) -> Option<&'static str> {
    if !capture_stage {
        Some("no_capture_stage")
    } else if !bg_rebuild {
        Some("requires:bg_rebuild")
    } else if !dc_sink {
        Some("requires:dc_sink")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(paths: &[MediaPath]) -> Entries {
        Entries {
            paths: paths.to_vec(),
            ..Entries::default()
        }
    }

    /// #5466 — either of the two counts what waits; each is sent back by itself.
    #[test]
    fn a_session_counts_the_queue_for_a_direct_path_or_for_a_relay() {
        for (legacy, counts) in [
            (&[][..], true),
            (&[QueueTime], true),
            (&[RelayQueueTime], true),
            (&[QueueTime, RelayQueueTime], false),
        ] {
            let s = resolve(&entries(legacy), &Entries::default());
            assert_eq!(s.counts_the_queue(), counts, "{legacy:?}");
        }
    }

    /// #5466 — each of the relay's three rules goes back by itself, but that what a relay
    /// is held to goes with the gate that reads it.
    #[test]
    fn a_pair_s_memory_and_its_opening_go_back_apart() {
        let rest = [RelayQueueTime, RelayHeldRate, SlowLinkDial];
        for (legacy, new) in [
            (&[][..], [true, true, true]),
            (&[RelayHeldRate], [true, false, true]),
            (&[SlowLinkDial], [true, true, false]),
            (&[RelayQueueTime], [false, false, true]),
        ] {
            let s = resolve(&entries(legacy), &Entries::default());
            assert_eq!(rest.map(|p| s.is_new(p)), new, "{legacy:?}");
        }
    }

    fn default_new(rules: Rules, p: MediaPath) -> bool {
        rules.new_by_default & p.bit() != 0
    }

    /// The closure of `listed` under `needed_by`, computed apart from
    /// `resolve`, by fixpoint rather than by ALL's order.
    fn closure(listed: &[MediaPath]) -> u32 {
        let mut set = listed.iter().fold(0u32, |a, p| a | p.bit());
        loop {
            let next = MediaPath::ALL.into_iter().fold(set, |a, p| {
                if set & p.bit() != 0 {
                    p.needed_by().iter().fold(a, |b, q| b | q.bit())
                } else {
                    a
                }
            });
            if next == set {
                return set;
            }
            set = next;
        }
    }

    const EVERY: u32 = (1 << MediaPath::ALL.len()) - 1;

    fn subset(mask: u32) -> Vec<MediaPath> {
        MediaPath::ALL
            .into_iter()
            .filter(|p| mask & p.bit() != 0)
            .collect()
    }

    /// The vocabulary is twenty-one whole names, each one way round, and none is a
    /// prefix of another: the match is equality, so a prefix would still not
    /// match, but a reader of a list must not have to know that.
    #[test]
    fn every_name_reads_back_as_its_path_and_none_prefixes_another() {
        for p in MediaPath::ALL {
            assert_eq!(MediaPath::from_wire(p.wire()), Some(p), "{p}");
            for q in MediaPath::ALL {
                if p != q {
                    assert!(!q.wire().starts_with(p.wire()), "{p} prefixes {q}");
                }
            }
        }
        assert_eq!(MediaPath::from_wire("stat"), None);
        assert_eq!(MediaPath::from_wire("stats_v2"), None);
        assert_eq!(MediaPath::from_wire("STATS"), None);
        assert_eq!(
            MediaPath::from_wire(" stats"),
            None,
            "parse trims; this does not"
        );
    }

    /// ALL lists a path after every path it stands on, which is what lets
    /// `resolve` decide them in one pass.
    #[test]
    fn every_requirement_comes_first() {
        for (i, p) in MediaPath::ALL.into_iter().enumerate() {
            for r in p.requires() {
                let j = MediaPath::ALL.iter().position(|q| *q == r).unwrap();
                assert!(j < i, "{p} stands on {r}, listed after it");
            }
        }
    }

    /// §7.1's second table, read back from the requirements.
    #[test]
    fn the_dependency_table_is_the_specs() {
        let need = |p: MediaPath| p.requires().collect::<Vec<_>>();
        assert_eq!(need(CaptureStage), vec![CaptureWait]);
        assert_eq!(need(EncodeStage), vec![CaptureWait, CaptureStage, DcSink]);
        assert_eq!(
            need(HighRefresh),
            vec![CaptureWait, CaptureStage, DcSink, OneClock],
            "FR-167 D34: last, so an older refusal is named first"
        );
        assert_eq!(
            need(OneClock),
            vec![CaptureWait, CaptureStage],
            "FR-167 D34"
        );
        assert_eq!(need(RtpSink), vec![EncodeStage]);
        assert_eq!(need(CellTable), vec![EncodeStage], "FR-167 D33");
        for p in [
            Stats,
            MediaPlan,
            CaptureWait,
            ZeroCopyShared,
            DcSink,
            SctpRto,
            RecordingDoor,
            CrossAdapter,
            CopyReadback,
        ] {
            assert!(need(p).is_empty(), "{p}");
        }
        // R17's two names stand on nothing, and nothing stands on them, so
        // neither forces another path (FR-135 §6.3, "Switches").
        for p in [CrossAdapter, CopyReadback] {
            assert!(p.needed_by().is_empty(), "{p}");
        }
    }

    #[test]
    fn a_list_reads_whole_entries_and_skips_none_blanks_and_repeats() {
        let e = parse(Some(
            " media_plan, ,stats,none, media_plan ,later_phase,later_phase",
        ));
        assert_eq!(e.paths, vec![MediaPlan, Stats]);
        assert_eq!(e.unknown, vec!["later_phase".to_string()]);
        assert_eq!(parse(Some("none")), Entries::default());
        assert_eq!(parse(Some("")), Entries::default());
        assert_eq!(parse(None), Entries::default());
    }

    /// With neither key set a session runs the built-in defaults, and says
    /// nothing about keys.
    #[test]
    fn no_key_is_the_defaults() {
        let d = MediaPaths::default();
        for p in MediaPath::ALL {
            assert_eq!(d.is_new(p), default_new(Rules::THIS_BUILD, p), "{p}");
        }
        assert!(!d.any_key());
        assert!(d.legacy_wire().is_empty() && d.refused_wire().is_empty());
        assert_eq!(
            d.new_wire(),
            MediaPath::ALL
                .into_iter()
                .filter(|p| default_new(Rules::THIS_BUILD, *p))
                .map(MediaPath::wire)
                .collect::<Vec<_>>(),
            "a session with no key names its defaults"
        );
        assert!(!d.new_wire().contains(&"high_refresh"));
    }

    /// `new` names what a canary turned on beside the defaults, in ALL's order,
    /// and never a path a key sent back or a canary entry that was refused.
    #[test]
    fn new_names_the_paths_on_their_new_code() {
        let s = resolve(
            &entries(&[MediaPlan]),
            &entries(&[CopyReadback, CaptureWait, EncodeStage]),
        );
        assert_eq!(
            s.new_wire(),
            vec![
                "stats",
                "capture_wait",
                "copy_readback",
                "dc_packet",
                "sctp_recovery",
                "sctp_pace",
                "queue_time",
                "relay_queue_time",
                "relay_held_rate",
                "slow_link_dial"
            ]
        );
    }

    /// The push this R0 build exists to carry: `media_plan` off for the next
    /// session, named on nothing because the plan itself is what it stops.
    #[test]
    fn legacy_media_plan_sends_the_plan_back() {
        let s = resolve(&entries(&[MediaPlan]), &Entries::default());
        assert!(!s.is_new(MediaPlan));
        assert_eq!(s.legacy_wire(), vec!["media_plan"]);
        assert!(s.any_key());
    }

    /// Legacy beats canary, and the canary entry says why it lost.
    #[test]
    fn legacy_beats_canary() {
        let s = resolve(&entries(&[MediaPlan]), &entries(&[MediaPlan]));
        assert!(!s.is_new(MediaPlan));
        assert_eq!(s.refused, vec![(MediaPlan, Refusal::Legacy)]);
        assert_eq!(s.refused_wire(), vec!["media_plan:legacy"]);
    }

    /// An old-path entry forces the paths that stand on it, and names them.
    #[test]
    fn an_old_path_forces_what_stands_on_it() {
        let s = resolve(&entries(&[CaptureWait]), &Entries::default());
        assert_eq!(s.legacy, vec![CaptureWait]);
        assert_eq!(
            s.implied,
            vec![
                CaptureStage,
                EncodeStage,
                CellTable,
                RtpSink,
                OneClock,
                HighRefresh
            ]
        );
        for p in [
            CaptureWait,
            CaptureStage,
            EncodeStage,
            CellTable,
            RtpSink,
            OneClock,
            HighRefresh,
        ] {
            assert!(!s.is_new(p), "{p}");
        }
        let s = resolve(&entries(&[DcSink]), &Entries::default());
        assert_eq!(
            s.implied,
            vec![EncodeStage, CellTable, RtpSink, HighRefresh, FreshPark]
        );
    }

    /// FR-135 R7 (#4985) — `dc_sink` is built and off by default. A device's
    /// canary turns it on alone, since it stands on nothing; a pushed legacy
    /// entry wins, and sends back what stands on it.
    #[test]
    fn dc_sink_is_built_and_off_until_a_device_s_canary_asks() {
        assert!(DcSink.built());
        assert!(!MediaPaths::default().is_new(DcSink));

        let s = resolve(&Entries::default(), &entries(&[DcSink]));
        assert!(s.is_new(DcSink));
        assert!(
            !s.is_new(FreshPark),
            "FR-167 D37: its own word, never dc_sink's"
        );
        assert_eq!(s.canary, vec![DcSink]);
        assert!(s.refused_wire().is_empty() && s.any_key());

        let s = resolve(&entries(&[DcSink]), &entries(&[DcSink]));
        assert!(!s.is_new(DcSink));
        assert_eq!(s.refused_wire(), vec!["dc_sink:legacy"]);
        assert_eq!(
            s.legacy_wire(),
            vec![
                "dc_sink",
                "encode_stage",
                "cell_table",
                "rtp_sink",
                "high_refresh",
                "fresh_park"
            ]
        );
    }

    /// FR-167 D37 — `fresh_park` is built and off by default, and stands on
    /// `dc_sink`: a canary takes it only beside `dc_sink`, `rc_media_legacy`
    /// naming `dc_sink` sends it back too, and naming `fresh_park` alone keeps
    /// `dc_sink`. Its name is whole: neither `dc_sink` nor a prefix of it
    /// turns it on.
    #[test]
    fn fresh_park_is_built_and_off_and_takes_only_beside_dc_sink() {
        assert!(FreshPark.built());
        assert!(!FreshPark.new_by_default());
        assert!(!MediaPaths::default().is_new(FreshPark));
        assert_eq!(MediaPath::from_wire("fresh_park"), Some(FreshPark));
        for not_it in ["fresh", "fresh_park_v2", "dc_sink_fresh", "FRESH_PARK"] {
            assert_eq!(MediaPath::from_wire(not_it), None, "{not_it}");
        }
        assert_eq!(FreshPark.requires().collect::<Vec<_>>(), vec![DcSink]);

        let s = resolve(&Entries::default(), &entries(&[DcSink, FreshPark]));
        assert!(s.is_new(DcSink) && s.is_new(FreshPark));
        assert_eq!(s.canary, vec![DcSink, FreshPark]);
        assert!(s.refused_wire().is_empty());

        let s = resolve(&Entries::default(), &entries(&[FreshPark]));
        assert!(!s.is_new(FreshPark) && !s.is_new(DcSink));
        assert_eq!(s.refused_wire(), vec!["fresh_park:requires:dc_sink"]);

        let s = resolve(&entries(&[DcSink]), &entries(&[DcSink, FreshPark]));
        assert!(!s.is_new(FreshPark) && !s.is_new(DcSink));
        assert_eq!(
            s.refused_wire(),
            vec!["dc_sink:legacy", "fresh_park:legacy"]
        );

        let s = resolve(&entries(&[FreshPark]), &entries(&[DcSink, FreshPark]));
        assert!(s.is_new(DcSink) && !s.is_new(FreshPark));
        assert_eq!(s.canary, vec![DcSink]);
        assert_eq!(s.refused_wire(), vec!["fresh_park:legacy"]);
        assert!(s.implied.is_empty(), "nothing stands on fresh_park");
    }

    /// FR-167 R5 PR 2 (#4987, the hub's condition 5) — `zero_copy_shared` is
    /// built and off by default. A device's canary turns it on, alone or with
    /// the wait its flip is canaried with; a pushed legacy entry wins, and
    /// sends back nothing else, since nothing stands on it.
    #[test]
    fn zero_copy_shared_is_built_and_off_until_a_device_s_canary_asks() {
        assert!(ZeroCopyShared.built());
        assert!(!MediaPaths::default().is_new(ZeroCopyShared));

        let s = resolve(&Entries::default(), &entries(&[ZeroCopyShared]));
        assert!(s.is_new(ZeroCopyShared));
        assert!(s.refused_wire().is_empty() && s.any_key());

        let canary = [CaptureWait, ZeroCopyShared];
        let s = resolve(&Entries::default(), &entries(&canary));
        assert!(s.is_new(ZeroCopyShared) && s.is_new(CaptureWait));
        assert_eq!(s.canary, canary.to_vec());

        let s = resolve(&entries(&[ZeroCopyShared]), &entries(&canary));
        assert!(!s.is_new(ZeroCopyShared), "legacy beats a canary");
        assert!(s.is_new(CaptureWait));
        assert_eq!(s.refused_wire(), vec!["zero_copy_shared:legacy"]);
        assert_eq!(s.legacy_wire(), vec!["zero_copy_shared"]);
    }

    /// A canary entry for a path this build has no new code for is refused.
    #[test]
    fn a_canary_entry_is_refused_without_its_code() {
        assert!(!SctpRto.built());
        let s = resolve(&Entries::default(), &entries(&[SctpRto]));
        assert!(!s.is_new(SctpRto));
        assert_eq!(s.refused, vec![(SctpRto, Refusal::NotBuilt)]);
        assert_eq!(s.refused_wire(), vec!["sctp_rto:not_built"]);
    }

    /// FR-135 R4a (#3275) — this build has `capture_wait`'s new code and runs
    /// the old by default. The device's canary key turns it on, a pushed legacy
    /// entry sends the session back and wins. Of what stands on it R4b's
    /// `capture_stage` (#4769), R12's `high_refresh` (#4995) and R8's
    /// `encode_stage` (#5003) have code; R11's `rtp_sink` has none yet.
    #[test]
    fn capture_wait_is_built_and_off_until_a_device_s_canary_asks() {
        assert!(CaptureWait.built());
        assert!(!MediaPaths::default().is_new(CaptureWait));

        let s = resolve(&Entries::default(), &entries(&[CaptureWait]));
        assert!(s.is_new(CaptureWait));
        assert_eq!(s.canary, vec![CaptureWait]);
        assert!(s.refused_wire().is_empty() && s.any_key());

        let s = resolve(&entries(&[CaptureWait]), &entries(&[CaptureWait]));
        assert!(!s.is_new(CaptureWait));
        assert_eq!(s.refused_wire(), vec!["capture_wait:legacy"]);

        assert!(EncodeStage.built() && HighRefresh.built() && !RtpSink.built());
        assert!(CellTable.built(), "R10 (FR-167 D33), above encode_stage");
    }

    /// FR-135 R10 (#5028, FR-167 D33) — `cell_table` is built and off by
    /// default. It stands on `encode_stage`, so a device's canary takes it
    /// only with the stage and the three under it, and
    /// `rc_media_legacy=cell_table`, `encode_stage` or any path under them
    /// sends a session back to the old readers.
    #[test]
    fn cell_table_is_built_and_off_until_a_canary_asks_with_the_stage_below() {
        assert!(CellTable.built());
        assert!(!MediaPaths::default().is_new(CellTable));

        let all = [CaptureWait, CaptureStage, DcSink, EncodeStage, CellTable];
        let s = resolve(&Entries::default(), &entries(&all));
        assert!(s.is_new(CellTable), "with the stage below it, it takes");
        assert!(s.refused.is_empty());

        let s = resolve(
            &Entries::default(),
            &entries(&[CaptureWait, CaptureStage, DcSink, CellTable]),
        );
        assert!(!s.is_new(CellTable));
        assert_eq!(s.refused_wire(), vec!["cell_table:requires:encode_stage"]);

        for legacy in all {
            let s = resolve(&entries(&[legacy]), &entries(&all));
            assert!(!s.is_new(CellTable), "{legacy} sends it back");
        }
        let s = resolve(&entries(&[EncodeStage]), &Entries::default());
        assert_eq!(
            s.legacy_wire(),
            vec!["encode_stage", "cell_table", "rtp_sink"]
        );
    }

    /// FR-167 D33 — a session runs `cell_table` only when the last hello was
    /// rendered from the rows too. Held back by the hello, it leaves `new` and
    /// the canary list, `refused` names `cell_table:hello`, and nothing else
    /// moves, since no path stands on it. A session that was not running it
    /// is left exactly as it was.
    #[test]
    fn cell_table_waits_for_a_hello_rendered_from_the_rows() {
        assert!(CellTable.needed_by().is_empty());
        let all = [CaptureWait, CaptureStage, DcSink, EncodeStage, CellTable];
        let on = resolve(&Entries::default(), &entries(&all));
        assert_eq!(on.clone().with_hello_arm(true), on);

        let held = on.clone().with_hello_arm(false);
        assert!(!held.is_new(CellTable));
        for p in [CaptureWait, CaptureStage, DcSink, EncodeStage] {
            assert!(held.is_new(p), "{p} keeps its own arm");
        }
        assert_eq!(
            held.canary(),
            &[CaptureWait, CaptureStage, DcSink, EncodeStage]
        );
        assert_eq!(held.refused_wire(), vec!["cell_table:hello"]);
        assert!(!held.new_wire().contains(&"cell_table"));

        let off = MediaPaths::default();
        assert_eq!(off.clone().with_hello_arm(false), off);
        let legacy = resolve(&entries(&[CellTable]), &entries(&all));
        assert_eq!(legacy.clone().with_hello_arm(false), legacy);
    }

    /// FR-135 R8 (FR-167 #5003) — `encode_stage` is built and off by default.
    /// It stands on the same three as `high_refresh`, so a device's canary
    /// takes it only with all three, the one left out named in its refusal, and
    /// `rc_media_legacy=encode_stage`, or a legacy entry for any path under it,
    /// sends the session back to the old pump.
    #[test]
    fn encode_stage_is_built_and_off_until_a_canary_asks_with_all_three_below() {
        assert!(EncodeStage.built());
        assert!(!MediaPaths::default().is_new(EncodeStage));

        let all_below = [CaptureWait, CaptureStage, DcSink, EncodeStage];
        let s = resolve(&Entries::default(), &entries(&all_below));
        assert!(s.is_new(EncodeStage), "with all three below it, it takes");
        assert!(s.refused.is_empty());
        assert_eq!(s.canary, all_below.to_vec());

        let s = resolve(
            &Entries::default(),
            &entries(&[CaptureWait, CaptureStage, EncodeStage]),
        );
        assert!(!s.is_new(EncodeStage));
        assert_eq!(s.refused_wire(), vec!["encode_stage:requires:dc_sink"]);

        // The kill switch: a pushed legacy entry for it, or for any path under
        // it, sends the session back to the old pump.
        for legacy in all_below {
            let s = resolve(&entries(&[legacy]), &entries(&all_below));
            assert!(!s.is_new(EncodeStage), "{legacy} sends it back");
        }
    }

    /// FR-135 R12 (FR-167 #4995) — `high_refresh` is built and off by default.
    /// It stands on the wait, the stage and R7's sink (#4994), so a device's
    /// canary takes it only with all three, and one left out is the
    /// requirement its refusal names. A pushed legacy entry for it, or for any
    /// path under it, sends it back. Its default, once flipped, stands on the
    /// three as well: it takes only where they are new, so R12's flip waits
    /// for R7's. FR-167 D34: it stands on `one_clock` too, which its canary
    /// entry brings (`r12_s_canary_strings_resolve_as_before_and_bring_one_clock`),
    /// and so does its flipped default
    /// (`a_flipped_high_refresh_default_brings_one_clock_where_the_three_under_it_are_new`).
    #[test]
    fn high_refresh_is_built_and_off_until_a_canary_asks_with_all_three_below() {
        assert!(HighRefresh.built());
        assert!(DcSink.built(), "R7's sink is in this build");
        assert!(!MediaPaths::default().is_new(HighRefresh));

        let all_below = [CaptureWait, CaptureStage, DcSink, HighRefresh];
        let s = resolve(&Entries::default(), &entries(&all_below));
        assert!(s.is_new(HighRefresh), "with all three below it, it takes");
        assert!(s.refused.is_empty());
        assert_eq!(s.canary, all_below.to_vec());

        let s = resolve(
            &Entries::default(),
            &entries(&[CaptureWait, CaptureStage, HighRefresh]),
        );
        assert!(!s.is_new(HighRefresh));
        assert_eq!(s.refused_wire(), vec!["high_refresh:requires:dc_sink"]);

        for legacy in all_below.into_iter().chain([OneClock]) {
            let s = resolve(&entries(&[legacy]), &entries(&all_below));
            assert!(!s.is_new(HighRefresh), "{legacy} sends it back");
        }

        let flipped = Rules {
            new_by_default: Rules::THIS_BUILD.new_by_default | HighRefresh.bit(),
            ..Rules::THIS_BUILD
        };
        let s = resolve_with(&Entries::default(), &Entries::default(), flipped);
        assert!(
            !s.is_new(HighRefresh),
            "a flipped default waits for the sink's"
        );
        let s = resolve_with(
            &Entries::default(),
            &entries(&[CaptureWait, CaptureStage, DcSink]),
            flipped,
        );
        assert!(
            s.is_new(HighRefresh),
            "with the three, it takes (D34: bringing one_clock)"
        );
        let s = resolve_with(
            &Entries::default(),
            &entries(&[CaptureWait, CaptureStage, DcSink, OneClock]),
            flipped,
        );
        assert!(s.is_new(HighRefresh));
    }

    /// FR-167 D34 (#5040's review, m1), red without the default's bring: a
    /// release that flips `high_refresh`'s default alone, with `one_clock`'s
    /// still off, takes it where the three under it are new, as before
    /// `one_clock` existed, and brings `one_clock` there (`brought`, never
    /// `canary`). Everything that held the default back holds it still: a
    /// sink still off, a legacy entry for `one_clock`, `high_refresh` or a
    /// path under them, and a crash guard's hold on a `one_clock` entry. A
    /// held `high_refresh` entry falls to its default, which brings, as any
    /// withheld entry's path goes to its default (D23).
    #[test]
    fn a_flipped_high_refresh_default_brings_one_clock_where_the_three_under_it_are_new() {
        let none = Entries::default();
        let three = [CaptureWait, CaptureStage, DcSink];
        let flipped = Rules {
            new_by_default: Rules::THIS_BUILD.new_by_default | HighRefresh.bit(),
            ..Rules::THIS_BUILD
        };
        let all_four = Rules {
            new_by_default: flipped.new_by_default | three.iter().fold(0, |a, p| a | p.bit()),
            ..Rules::THIS_BUILD
        };
        assert_eq!(all_four.new_by_default & OneClock.bit(), 0);

        // The three under it off: nothing takes, nothing is brought.
        let s = resolve_with(&none, &none, flipped);
        assert!(!s.is_new(HighRefresh) && !s.is_new(OneClock));
        assert!(s.brought.is_empty() && s.refused.is_empty());

        // The three by a canary, or by their own flipped defaults: it takes,
        // and brings `one_clock`.
        for (rules, canary) in [(flipped, entries(&three)), (all_four, none.clone())] {
            let s = resolve_with(&none, &canary, rules);
            assert!(s.is_new(HighRefresh) && s.is_new(OneClock), "{rules:?}");
            assert_eq!(s.brought, vec![OneClock], "{rules:?}");
            assert_eq!(
                s.canary(),
                &canary.paths[..],
                "{rules:?}: one_clock is no entry"
            );
            assert!(
                s.refused.is_empty() && s.legacy_wire().is_empty(),
                "{rules:?}"
            );
        }

        // What holds the default back holds it still, and brings nothing.
        for legacy in [OneClock, HighRefresh, DcSink, CaptureStage, CaptureWait] {
            let s = resolve_with(&entries(&[legacy]), &none, all_four);
            assert!(!s.is_new(HighRefresh) && !s.is_new(OneClock), "{legacy}");
            assert!(s.brought.is_empty() && s.refused.is_empty(), "{legacy}");
        }
        let s = resolve_with(&parse(Some("one_clock")), &none, all_four);
        assert_eq!(s.legacy_wire(), vec!["one_clock", "high_refresh"]);

        // A list that names `one_clock` resolves it as an entry.
        let s = resolve_with(&none, &entries(&[OneClock]), all_four);
        assert!(s.is_new(HighRefresh) && s.canary() == [OneClock]);
        assert!(s.brought.is_empty());

        // A crash guard's hold: on `one_clock`, the default waits for it; on
        // `high_refresh`, the entry is refused and its default brings.
        for why in [Refusal::Crashed, Refusal::Unguarded] {
            let s = resolve_guarded(&none, &entries(&[OneClock]), &[(OneClock, why)], all_four);
            assert!(!s.is_new(OneClock) && !s.is_new(HighRefresh), "{why}");
            assert_eq!(s.refused_wire(), vec![format!("one_clock:{why}")]);
            assert!(s.brought.is_empty(), "{why}");

            let s = resolve_guarded(
                &none,
                &entries(&[HighRefresh]),
                &[(HighRefresh, why)],
                all_four,
            );
            assert!(s.is_new(HighRefresh) && s.is_new(OneClock), "{why}");
            assert_eq!(s.refused_wire(), vec![format!("high_refresh:{why}")]);
            assert!(s.canary().is_empty() && s.brought == [OneClock], "{why}");
        }
    }

    /// FR-167 D34 (#5035) — `one_clock` is built and off by default. It
    /// stands on the wait and the stage alone, so its canary is the three,
    /// with no sink; `high_refresh` stays off with it. A pushed legacy entry
    /// for it, or for either path under it, sends it back, and
    /// `rc_media_legacy=one_clock` sends `high_refresh` back with it, named
    /// among the paths it implies.
    #[test]
    fn one_clock_is_built_and_off_until_a_canary_asks_with_the_wait_and_the_stage() {
        assert!(OneClock.built());
        assert!(!OneClock.new_by_default());
        assert!(!MediaPaths::default().is_new(OneClock));

        let three = [CaptureWait, CaptureStage, OneClock];
        let s = resolve(
            &Entries::default(),
            &parse(Some("capture_wait,capture_stage,one_clock")),
        );
        assert!(s.is_new(OneClock) && !s.is_new(HighRefresh) && !s.is_new(DcSink));
        assert_eq!(s.canary(), &three);
        assert!(s.brought.is_empty() && s.refused.is_empty());
        assert!(s.new_wire().contains(&"one_clock"));

        let s = resolve(&Entries::default(), &entries(&[CaptureWait, OneClock]));
        assert!(!s.is_new(OneClock));
        assert_eq!(s.refused_wire(), vec!["one_clock:requires:capture_stage"]);

        for legacy in three {
            let s = resolve(&entries(&[legacy]), &entries(&three));
            assert!(!s.is_new(OneClock), "{legacy} sends it back");
        }

        let r12 = parse(Some("capture_wait,capture_stage,dc_sink,high_refresh"));
        let s = resolve(&entries(&[OneClock]), &r12);
        assert!(!s.is_new(OneClock) && !s.is_new(HighRefresh));
        assert!(s.is_new(DcSink) && s.is_new(CaptureStage));
        assert_eq!(s.legacy_wire(), vec!["one_clock", "high_refresh"]);
        assert_eq!(s.refused_wire(), vec!["high_refresh:legacy"]);
        assert!(s.brought.is_empty());
    }

    /// FR-167 D34 (#5035, #5034's review n3), red without the migration: R12's
    /// canary strings, which name `high_refresh` and not `one_clock`, keep
    /// working as they are. Where `high_refresh` takes only with `one_clock`,
    /// its entry brings it: `one_clock` is new, named `brought` and never
    /// `canary`, so the crash guard records `high_refresh` alone. Every other
    /// string resolves as it did before, its refusals included: one missing
    /// the sink, one a legacy entry sends back, one the crash guard holds.
    #[test]
    fn r12_s_canary_strings_resolve_as_before_and_bring_one_clock() {
        let none = Entries::default();
        let r12 = parse(Some("capture_wait,capture_stage,dc_sink,high_refresh"));
        let s = resolve(&none, &r12);
        assert!(s.is_new(HighRefresh) && s.is_new(OneClock));
        assert_eq!(
            s.canary(),
            &[CaptureWait, CaptureStage, DcSink, HighRefresh]
        );
        assert_eq!(s.brought, vec![OneClock]);
        assert!(s.refused.is_empty() && s.legacy_wire().is_empty());
        assert_eq!(
            s.new_wire(),
            vec![
                "stats",
                "media_plan",
                "capture_wait",
                "capture_stage",
                "dc_sink",
                "one_clock",
                "high_refresh",
                "dc_packet",
                "sctp_recovery",
                "sctp_pace",
                "queue_time",
                "relay_queue_time",
                "relay_held_rate",
                "slow_link_dial",
            ]
        );

        let no_sink = parse(Some("capture_wait,capture_stage,high_refresh"));
        let s = resolve(&none, &no_sink);
        assert!(!s.is_new(HighRefresh) && !s.is_new(OneClock));
        assert_eq!(s.refused_wire(), vec!["high_refresh:requires:dc_sink"]);
        assert!(s.brought.is_empty());

        let s = resolve(&none, &parse(Some("high_refresh")));
        assert_eq!(s.refused_wire(), vec!["high_refresh:requires:capture_wait"]);
        assert!(s.brought.is_empty() && !s.is_new(OneClock));

        let s = resolve(&parse(Some("high_refresh")), &r12);
        assert!(!s.is_new(HighRefresh) && !s.is_new(OneClock));
        assert_eq!(s.refused_wire(), vec!["high_refresh:legacy"]);
        assert_eq!(s.legacy_wire(), vec!["high_refresh"]);
        assert!(s.brought.is_empty());

        for why in [Refusal::Crashed, Refusal::Unguarded] {
            let s = resolve_guarded(&none, &r12, &[(HighRefresh, why)], Rules::THIS_BUILD);
            assert!(!s.is_new(HighRefresh) && !s.is_new(OneClock), "{why}");
            assert_eq!(s.refused_wire(), vec![format!("high_refresh:{why}")]);
            assert_eq!(s.canary(), &[CaptureWait, CaptureStage, DcSink], "{why}");
            assert!(s.brought.is_empty(), "a held entry brings nothing");
        }

        // A list that names `one_clock` itself resolves it as an entry.
        let s = resolve(
            &none,
            &parse(Some(
                "capture_wait,capture_stage,dc_sink,one_clock,high_refresh",
            )),
        );
        assert!(s.is_new(HighRefresh) && s.canary().contains(&OneClock));
        assert!(s.brought.is_empty());
    }

    /// FR-135 §7.1 before FR-167 D34, as a model apart from [`resolve_pass`]:
    /// the same pass with no `one_clock` (no path, no requirement). The new
    /// paths as a mask, the refusals in order, and the implied paths.
    fn before_d34(
        rules: Rules,
        legacy: &[MediaPath],
        canary: &[MediaPath],
    ) -> (u32, Vec<(MediaPath, Refusal)>, Vec<MediaPath>) {
        let req = |p: MediaPath| p.requires().filter(|r| *r != OneClock).collect::<Vec<_>>();
        let all = || MediaPath::ALL.into_iter().filter(|p| *p != OneClock);
        let mut forced = 0u32;
        for p in all() {
            if legacy.contains(&p) || req(p).iter().any(|r| forced & r.bit() != 0) {
                forced |= p.bit();
            }
        }
        let (mut old, mut refused) = (0u32, Vec::new());
        for p in all() {
            let asked = canary.contains(&p);
            let new = if forced & p.bit() != 0 {
                if asked {
                    refused.push((p, Refusal::Legacy));
                }
                false
            } else if asked {
                if rules.built & p.bit() == 0 {
                    refused.push((p, Refusal::NotBuilt));
                    false
                } else if let Some(r) = req(p).into_iter().find(|r| old & r.bit() != 0) {
                    refused.push((p, Refusal::Requires(r)));
                    false
                } else {
                    true
                }
            } else {
                rules.new_by_default & p.bit() != 0 && req(p).iter().all(|r| old & r.bit() == 0)
            };
            if !new {
                old |= p.bit();
            }
        }
        let implied = all()
            .filter(|p| forced & p.bit() != 0 && !legacy.contains(p))
            .collect();
        let new = all().fold(
            0u32,
            |a, p| if old & p.bit() == 0 { a | p.bit() } else { a },
        );
        (new, refused, implied)
    }

    /// FR-167 D34 (n3), the proof: under this build, every pair of lists that
    /// names no `one_clock` (every subset of the others as the canary against no
    /// legacy, and as the legacy against no canary and against R12's canary; but
    /// `queue_time`, `slow_link_dial` and `relay_queue_time` with the
    /// `relay_held_rate` on it, which stand on nothing else with nothing else on them,
    /// and would only double the walk each: [`every_combination_keeps_the_rules`] has
    /// each subset of their groups, and
    /// [`a_pair_s_memory_and_its_opening_go_back_apart`] the last three by name)
    /// resolves every other path as it did
    /// before D34, with the same refusals, the same canary entries taken and the same
    /// implied paths apart from `one_clock`. `one_clock` itself is new exactly where it was
    /// brought, which is exactly where `high_refresh` is new. And so under two
    /// builds that flip `high_refresh`'s default with `one_clock`'s still off
    /// (#5040's review, m1): alone, and with the three under it.
    #[test]
    fn every_list_without_one_clock_resolves_as_before_d34() {
        let r12 = [CaptureWait, CaptureStage, DcSink, HighRefresh];
        let flip = |paths: &[MediaPath]| Rules {
            new_by_default: paths
                .iter()
                .fold(Rules::THIS_BUILD.new_by_default, |a, p| a | p.bit()),
            ..Rules::THIS_BUILD
        };
        let flipped = [flip(&[HighRefresh]), flip(&r12)];
        let check = |rules: Rules, legacy: &[MediaPath], canary: &[MediaPath]| {
            let s = resolve_with(&entries(legacy), &entries(canary), rules);
            let (new, refused, implied) = before_d34(rules, legacy, canary);
            for p in MediaPath::ALL.into_iter().filter(|p| *p != OneClock) {
                assert_eq!(
                    s.is_new(p),
                    new & p.bit() != 0,
                    "{legacy:?} {canary:?}: {p}"
                );
            }
            assert_eq!(s.refused, refused, "{legacy:?} {canary:?}");
            let implied_now: Vec<_> = s
                .implied
                .iter()
                .copied()
                .filter(|p| *p != OneClock)
                .collect();
            assert_eq!(implied_now, implied, "{legacy:?} {canary:?}");
            let taken: Vec<_> = MediaPath::ALL
                .into_iter()
                .filter(|p| canary.contains(p) && new & p.bit() != 0)
                .collect();
            assert_eq!(s.canary(), &taken[..], "{legacy:?} {canary:?}");
            assert_eq!(
                s.is_new(OneClock),
                s.is_new(HighRefresh),
                "{legacy:?} {canary:?}"
            );
            assert_eq!(
                s.brought,
                s.is_new(OneClock)
                    .then_some(OneClock)
                    .into_iter()
                    .collect::<Vec<_>>()
            );
        };
        let apart = [
            OneClock,
            QueueTime,
            RelayQueueTime,
            RelayHeldRate,
            SlowLinkDial,
        ];
        let apart = apart.iter().fold(0, |a, p| a | p.bit());
        for mask in 0u32..=EVERY {
            if mask & apart != 0 {
                continue;
            }
            let paths = subset(mask);
            check(Rules::THIS_BUILD, &[], &paths);
            check(Rules::THIS_BUILD, &paths, &[]);
            check(Rules::THIS_BUILD, &paths, &r12);
            for rules in flipped {
                check(rules, &[], &paths);
                check(rules, &paths, &[]);
            }
        }
    }

    /// FR-135 R4b (#4769) — `capture_stage` is built and off by default. It
    /// takes only with the wait it stands on, and a pushed legacy entry for
    /// either sends it back.
    #[test]
    fn capture_stage_is_built_and_off_until_a_device_s_canary_asks_with_the_wait() {
        assert!(CaptureStage.built());
        assert!(!MediaPaths::default().is_new(CaptureStage));

        let s = resolve(&Entries::default(), &entries(&[CaptureWait, CaptureStage]));
        assert!(s.is_new(CaptureWait) && s.is_new(CaptureStage));
        assert!(s.refused_wire().is_empty());

        let s = resolve(&Entries::default(), &entries(&[CaptureStage]));
        assert!(!s.is_new(CaptureStage));
        assert_eq!(
            s.refused_wire(),
            vec!["capture_stage:requires:capture_wait"]
        );

        for legacy in [CaptureWait, CaptureStage] {
            let s = resolve(&entries(&[legacy]), &entries(&[CaptureWait, CaptureStage]));
            assert!(!s.is_new(CaptureStage), "{legacy}");
            assert!(
                s.refused_wire()
                    .contains(&"capture_stage:legacy".to_string())
            );
        }
    }

    /// FR-135 R17 (D19 = C): `cross_adapter` and `copy_readback` are built and
    /// off by default. A device's canary turns either on, and a pushed legacy
    /// entry sends it back and wins, each name alone.
    #[test]
    fn the_r17_names_are_built_and_off_until_a_device_s_canary_asks() {
        for p in [CrossAdapter, CopyReadback] {
            assert!(p.built(), "{p}");
            assert!(!MediaPaths::default().is_new(p), "{p} is off by default");
            let s = resolve(&Entries::default(), &entries(&[p]));
            assert!(s.is_new(p), "{p}");
            assert_eq!(s.canary, vec![p]);
            let s = resolve(&entries(&[p]), &entries(&[p]));
            assert!(!s.is_new(p), "{p}: legacy wins");
            assert_eq!(s.refused_wire(), vec![format!("{p}:legacy")]);
        }
        let s = resolve(&Entries::default(), &parse(Some("cross_adapter")));
        assert!(!s.is_new(CopyReadback), "one name turns on one path");
        assert_eq!(parse(Some("cross_adapters")).paths, vec![]);
        assert_eq!(parse(Some("copy_read")).paths, vec![]);
    }

    /// On a build where a path has new code but a path under it is still old
    /// by default, its canary entry is refused for that requirement, and a
    /// default stands on its requirements. In this build only the first can
    /// fire, for `capture_stage` over `capture_wait`
    /// (`capture_stage_is_built_and_off_until_a_device_s_canary_asks_with_the_wait`):
    /// no path that is new by default stands on another.
    #[test]
    fn a_requirement_on_the_old_path_holds_a_canary_and_a_default_back() {
        let built_all = Rules {
            built: EVERY,
            new_by_default: 0,
        };
        let s = resolve_with(&Entries::default(), &entries(&[EncodeStage]), built_all);
        assert!(!s.is_new(EncodeStage));
        assert_eq!(
            s.refused,
            vec![(EncodeStage, Refusal::Requires(CaptureWait))]
        );
        assert_eq!(s.refused_wire(), vec!["encode_stage:requires:capture_wait"]);

        let s = resolve_with(
            &Entries::default(),
            &entries(&[CaptureWait, CaptureStage, DcSink, EncodeStage]),
            built_all,
        );
        assert!(s.is_new(EncodeStage), "with what it stands on, it takes");
        assert!(s.refused.is_empty());

        let early_flip = Rules {
            built: EVERY,
            new_by_default: EncodeStage.bit(),
        };
        let s = resolve_with(&Entries::default(), &Entries::default(), early_flip);
        assert!(
            !s.is_new(EncodeStage),
            "a default over old requirements stays old"
        );
    }

    /// `ROOMLERD_MEDIA_PLAN=0` sends the plan back as a key's entry does, and
    /// alone it is not a log line: such a host logged nothing new before.
    #[test]
    fn the_environments_entry_alone_is_not_a_key() {
        let env_only = Entries {
            paths: vec![MediaPlan],
            from_env: vec![MediaPlan],
            ..Entries::default()
        };
        let s = resolve(&env_only, &Entries::default());
        assert!(!s.is_new(MediaPlan));
        assert!(!s.any_key(), "the environment alone logs nothing");
        let with_key = Entries {
            paths: vec![MediaPlan, Stats],
            from_env: vec![MediaPlan],
            ..Entries::default()
        };
        assert!(resolve(&with_key, &Entries::default()).any_key());
    }

    /// Unknown names are reported once, from either key, and change nothing.
    #[test]
    fn an_unknown_entry_changes_nothing_and_is_named_once() {
        let s = resolve(&parse(Some("later,stats_v2")), &parse(Some("later")));
        assert_eq!(s.unknown, vec!["later".to_string(), "stats_v2".to_string()]);
        for p in MediaPath::ALL {
            assert_eq!(s.is_new(p), default_new(Rules::THIS_BUILD, p), "{p}");
        }
        assert!(s.any_key(), "it is still worth a log line");
    }

    /// §7.1's walk over the combinations of entries. Under this build's rules and
    /// under four builds that do not exist yet (every path built and none on,
    /// every path built and on, one where a path flips before the paths it
    /// stands on, and one where `high_refresh` flips with the three under it
    /// and `one_clock` does not, so it brings `one_clock` by its default,
    /// FR-167 D34): a legacy subset against no canary and against each single
    /// canary entry, and the same subset as a canary against no legacy, each
    /// held to the rules.
    ///
    /// Which subsets: every one of each [`groups`] group, beside none of the
    /// other paths and beside all of them, and the group resolves the same
    /// beside both. Then one in 1009 of all, whatever the groups. Every subset
    /// of all doubled with each name, and #5485's nineteenth would have made it
    /// 55 million sessions and a quarter of an hour in CI.
    #[test]
    fn every_combination_keeps_the_rules() {
        let builds = [
            Rules::THIS_BUILD,
            Rules {
                built: EVERY,
                new_by_default: 0,
            },
            Rules {
                built: EVERY,
                new_by_default: EVERY,
            },
            Rules {
                built: EVERY,
                new_by_default: EncodeStage.bit() | RtpSink.bit() | MediaPlan.bit(),
            },
            Rules {
                built: EVERY,
                new_by_default: CaptureWait.bit()
                    | CaptureStage.bit()
                    | DcSink.bit()
                    | HighRefresh.bit(),
            },
        ];
        for rules in builds {
            check_all(rules);
        }
    }

    /// FR-167 D23 — an entry the crash guard holds is refused `crashed` and
    /// runs no new code: its path goes to its default, as with no entry, and a
    /// path that stands on it is refused `requires:` it. A legacy entry still
    /// beats it and names itself. `unguarded` reads the same way.
    #[test]
    fn a_withheld_canary_entry_is_refused_and_its_path_goes_to_its_default() {
        let none = Entries::default();
        for why in [Refusal::Crashed, Refusal::Unguarded] {
            let s = resolve_guarded(
                &none,
                &entries(&[CaptureWait]),
                &[(CaptureWait, why)],
                Rules::THIS_BUILD,
            );
            assert!(!s.is_new(CaptureWait), "{why}");
            assert!(s.canary().is_empty(), "{why}");
            assert_eq!(s.refused_wire(), vec![format!("capture_wait:{why}")]);
            assert!(s.any_key(), "the session's line names it");

            // What stands on it is held back with it.
            let s = resolve_guarded(
                &none,
                &entries(&[CaptureWait, CaptureStage]),
                &[(CaptureWait, why)],
                Rules::THIS_BUILD,
            );
            assert!(!s.is_new(CaptureWait) && !s.is_new(CaptureStage), "{why}");
            assert_eq!(
                s.refused_wire(),
                vec![
                    format!("capture_wait:{why}"),
                    "capture_stage:requires:capture_wait".to_string()
                ]
            );

            // Legacy still beats it, and says so in its own word.
            let s = resolve_guarded(
                &entries(&[CaptureWait]),
                &entries(&[CaptureWait]),
                &[(CaptureWait, why)],
                Rules::THIS_BUILD,
            );
            assert_eq!(s.refused_wire(), vec!["capture_wait:legacy"]);

            // An entry the guard holds that the list does not name is nothing.
            let s = resolve_guarded(
                &none,
                &entries(&[CopyReadback]),
                &[(CaptureWait, why)],
                Rules::THIS_BUILD,
            );
            assert!(s.is_new(CopyReadback) && s.refused_wire().is_empty());

            // R12's `high_refresh` stands on `dc_sink` (and the two capture
            // paths): a held sink holds it back, and a held `high_refresh`
            // leaves the three under it running.
            let all_four = entries(&[CaptureWait, CaptureStage, DcSink, HighRefresh]);
            let s = resolve_guarded(&none, &all_four, &[(DcSink, why)], Rules::THIS_BUILD);
            assert!(!s.is_new(DcSink) && !s.is_new(HighRefresh), "{why}");
            assert!(s.is_new(CaptureWait) && s.is_new(CaptureStage), "{why}");
            assert_eq!(
                s.refused_wire(),
                vec![
                    format!("dc_sink:{why}"),
                    "high_refresh:requires:dc_sink".to_string()
                ]
            );
            let s = resolve_guarded(&none, &all_four, &[(HighRefresh, why)], Rules::THIS_BUILD);
            assert!(!s.is_new(HighRefresh), "{why}");
            assert_eq!(s.canary(), &[CaptureWait, CaptureStage, DcSink]);
            assert_eq!(s.refused_wire(), vec![format!("high_refresh:{why}")]);
        }
        // A path new by default stays on its default: the guard takes the
        // entry away, never the release's flip.
        let s = resolve_guarded(
            &none,
            &entries(&[MediaPlan]),
            &[(MediaPlan, Refusal::Crashed)],
            Rules::THIS_BUILD,
        );
        assert!(MediaPlan.new_by_default() && s.is_new(MediaPlan));
        assert_eq!(s.refused_wire(), vec!["media_plan:crashed"]);
    }

    /// FR-167 D23 — with nothing withheld the guarded resolve IS the old one,
    /// for every single entry of either key; and a withheld entry never takes,
    /// is refused once, and leaves its path where the default does.
    #[test]
    fn nothing_withheld_resolves_as_before_and_a_withheld_entry_never_takes() {
        let rules = Rules {
            built: EVERY,
            new_by_default: EncodeStage.bit() | RtpSink.bit() | MediaPlan.bit(),
        };
        for l in MediaPath::ALL {
            for c in MediaPath::ALL {
                let (legacy, canary) = (entries(&[l]), entries(&[c]));
                assert_eq!(
                    resolve_guarded(&legacy, &canary, &[], rules),
                    resolve_with(&legacy, &canary, rules)
                );
                let s = resolve_guarded(&legacy, &canary, &[(c, Refusal::Crashed)], rules);
                assert!(!s.canary().contains(&c), "{l} {c}");
                assert_eq!(
                    s.refused.iter().filter(|(q, _)| *q == c).count(),
                    1,
                    "{l} {c}"
                );
                let alone = resolve_with(&legacy, &Entries::default(), rules);
                assert_eq!(s.is_new(c), alone.is_new(c), "{l} {c}");
            }
        }
    }

    /// The paths by what stands on what, near or far: a path that stands on
    /// nothing and carries nothing is a group of its own. [`resolve_with`]
    /// reads a path's own entries and those of what it stands on, so no
    /// group's entries reach another's.
    fn groups() -> Vec<u32> {
        let mut groups: Vec<u32> = Vec::new();
        for p in MediaPath::ALL {
            let mut group = p.requires().fold(p.bit(), |a, r| a | r.bit());
            groups.retain(|g| {
                let apart = g & group == 0;
                if !apart {
                    group |= g;
                }
                apart
            });
            groups.push(group);
        }
        groups
    }

    #[test]
    fn the_groups_hold_every_path_once_and_what_it_stands_on() {
        let groups = groups();
        assert_eq!(groups.iter().sum::<u32>(), EVERY, "each path once");
        for p in MediaPath::ALL {
            let own = groups.iter().find(|g| *g & p.bit() != 0).unwrap();
            assert!(p.requires().all(|r| own & r.bit() != 0), "{p}");
        }
        let pace = SctpRecovery.bit() | SctpPace.bit();
        assert!(groups.contains(&pace) && groups.contains(&Stats.bit()));
    }

    fn check_all(rules: Rules) {
        let check = |legacy: &[MediaPath], canary: &[MediaPath]| {
            let s = resolve_with(&entries(legacy), &entries(canary), rules);
            // 6. What the plan names is exactly the closure of the listed
            // entries: every forced path reported, and nothing else.
            let reported = s
                .legacy
                .iter()
                .chain(&s.implied)
                .fold(0u32, |a, p| a | p.bit());
            assert_eq!(reported, closure(legacy), "{rules:?} {legacy:?}");
            for p in MediaPath::ALL {
                // 1. A listed legacy entry is always on the old path.
                if legacy.contains(&p) {
                    assert!(!s.is_new(p), "{legacy:?} {canary:?}: {p} listed");
                }
                // 2. Nothing runs new code over an old requirement.
                if s.is_new(p) {
                    for r in p.requires() {
                        assert!(s.is_new(r), "{legacy:?} {canary:?}: {p} over old {r}");
                    }
                }
                // 3. New code needs either the default or a canary that took,
                // or a path that took only with it, by its entry or its
                // default (FR-167 D34: `one_clock`, brought by `high_refresh`).
                if s.is_new(p) {
                    let brought_by = s.canary.contains(&HighRefresh)
                        || (default_new(rules, HighRefresh) && s.is_new(HighRefresh));
                    assert!(
                        default_new(rules, p)
                            || s.canary.contains(&p)
                            || (s.brought.contains(&p) && brought_by),
                        "{rules:?} {legacy:?} {canary:?}: {p} new for no reason"
                    );
                }
                // 7. Only `one_clock` is ever brought, and never beside its
                // own entry.
                if s.brought.contains(&p) {
                    assert!(p == OneClock && !canary.contains(&p) && s.is_new(p));
                }
                // 4. A canary entry either took or says why not, never both.
                if canary.contains(&p) {
                    let took = s.canary.contains(&p);
                    let refused = s.refused.iter().any(|(q, _)| *q == p);
                    assert!(took != refused, "{legacy:?} {canary:?}: {p}");
                    assert_eq!(took, s.is_new(p), "{legacy:?} {canary:?}: {p}");
                }
                // 5. Implied means forced and unlisted.
                if s.implied.contains(&p) {
                    assert!(!legacy.contains(&p) && !s.is_new(p));
                }
            }
            MediaPath::ALL
                .into_iter()
                .filter(|p| s.is_new(*p))
                .fold(0u32, |a, p| a | p.bit())
        };
        // What of `within` runs new code, for each list a mask goes on.
        let walk = |mask: u32, within: u32| {
            let paths = subset(mask);
            let singles = MediaPath::ALL.into_iter().map(|c| (&paths[..], vec![c]));
            [(&paths[..], vec![]), (&[][..], paths.clone())]
                .into_iter()
                .chain(singles.filter(|(_, c)| within & c[0].bit() != 0))
                .map(|(legacy, canary)| check(legacy, &canary) & within)
                .collect::<Vec<u32>>()
        };
        for group in groups() {
            for mask in (0..=group).filter(|m| m & !group == 0) {
                let alone = walk(mask, group);
                let beside_all = walk(mask | (EVERY & !group), group);
                assert_eq!(alone, beside_all, "{rules:?} {:?}", subset(mask));
            }
        }
        for mask in (0..=EVERY).step_by(1009) {
            walk(mask, EVERY);
        }
    }

    /// FR-135 R8 (#5003, review M1) — the refusals in their order, each with
    /// its word, and none when the session stands on all three.
    #[test]
    fn encode_stage_is_refused_in_order_with_its_reason() {
        assert_eq!(encode_stage_refusal(true, true, true), None);
        assert_eq!(
            encode_stage_refusal(false, false, false),
            Some("no_capture_stage"),
            "no capture stage comes first"
        );
        assert_eq!(
            encode_stage_refusal(true, false, false),
            Some("requires:bg_rebuild"),
            "then a `bg_rebuild` knob off, ahead of the sink"
        );
        assert_eq!(
            encode_stage_refusal(true, true, false),
            Some("requires:dc_sink")
        );
    }
}
