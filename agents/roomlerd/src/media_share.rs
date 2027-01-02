// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! P5 (multi-org program) — shared-floor encoder for the DC video transports.
//!
//! With `rc_max_sessions` ≥ 2 (rc.302), every concurrent viewer used to run
//! its OWN capture + encoder: two viewers of one host = two DXGI
//! duplications + two HW encode streams — double the GPU cost for identical
//! pixels, and the DDA seat limit (~4) burns twice as fast. This module
//! makes DC-transport sessions with an IDENTICAL hard profile (same
//! transport + codec + chroma) share ONE capture + ONE encoder:
//!
//!   * The FIRST session's pump runs unchanged ("owner": capture, encode,
//!     AIMD, flip/settle/backstop machinery all stay per-pump).
//!   * Later same-profile sessions register as FOLLOWERS: they get every
//!     encoded packet the owner emits, via their own DC chunker task, and
//!     never open a capturer or encoder.
//!   * Per-viewer inputs merge into the owner's loop as a FLOOR: any
//!     viewer's keyframe request forces an IDR for the shared stream; the
//!     frame-skip divisor is the MAX across viewers (slowest decoder wins);
//!     the resolution/priority dials merge to the most conservative; a
//!     congested follower gates frame PRODUCTION exactly like the owner's
//!     own full send-queue (rc.111) — the AIMD then lowers the shared
//!     bitrate. Frames are never dropped per-viewer post-encode: skipping
//!     one viewer's deltas would break ITS reference chain (the 13-byte DC
//!     header has no sequence/recovery), so the floor paces the SOURCE.
//!   * A JOINER decodes nothing until a keyframe: joining sets a
//!     pipeline-wide IDR request and the follower's fan-out stays gated
//!     until the first key-flagged packet (the existing per-pump min-gap
//!     clamps still bound IDR churn).
//!   * SPILL: when one viewer's sustained rate sits far from the others
//!     (it would drag the floor down — or be dragged — indefinitely), the
//!     most deviant FOLLOWER detaches and re-dispatches into its own pump,
//!     bounded so an agent never runs more than [`MAX_PIPELINES`] encoder
//!     pipelines because of spilling.
//!   * The owner leaving closes the pipeline: followers detach and
//!     re-dispatch (first one becomes the new owner, the rest re-join) —
//!     a one-time IDR hiccup instead of fragile in-place promotion.
//!     Which of them is first is decided in [`join_or_own`], before a pump
//!     opens anything (#5081).
//!   * An owner whose capture cannot produce pixels (FR-80) tells every
//!     follower why, and every later joiner as it joins (#3260). A follower
//!     opens no capture of its own, so this is the only way its viewer
//!     learns that there is no picture, and why.
//!
//! WebRTC-track sessions are excluded by design (mediasoup-style per-track
//! REMB rate control stays per-session). Escape hatch:
//! `ROOMLERD_SHARED_ENCODER=0` (config key `shared_encoder`) restores
//! the rc.302 pump-per-session behaviour without a rebuild.
//!
//! Everything stateful here is abort-safe: both the owner's [`Pipeline`]
//! and a follower's [`FollowerGuard`] detach in `Drop`, and session
//! teardown aborts the media task — the guards run at the await point.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use webrtc::data_channel::RTCDataChannel;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;

use crate::encode::viewer_rate::ViewerRateController;
use crate::peer::TargetResolution;
use crate::session_notices;

/// Ceiling on encoder pipelines created BY SPILLING. Organic distinct
/// profiles (different codecs negotiated) still each get a pump — the
/// session cap bounds those; this bound only stops spill from re-deriving
/// one-encoder-per-viewer.
pub const MAX_PIPELINES: usize = 2;

/// Divisor ratio (max/min across the pipeline's viewers) that counts as a
/// spill-worthy deviation…
pub const SPILL_RATIO: u32 = 4;
/// …once it has held for this many consecutive viewer-rate windows (~1 s
/// each). Resets as soon as the ratio drops below [`SPILL_RESET_RATIO`].
pub const SPILL_AFTER_WINDOWS: u32 = 10;
/// Below this ratio the deviation counter resets (hysteresis: a viewer
/// hovering around the threshold never ping-pongs between shared and own).
pub const SPILL_RESET_RATIO: u32 = 2;

/// Follower DC send-queue depth. Matches the owner pump's direct-path depth;
/// a slower follower link surfaces as a full queue → the production gate +
/// AIMD floor react, so the depth is a burst buffer, not a latency budget.
const FOLLOWER_SEND_DEPTH: usize = 12;

/// Hard profile key — the part of a session's negotiated video profile that
/// CANNOT merge (the browser built its decoder for it).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum PipelineKey {
    /// FFmpeg DC pump — keyed by the codec label ("HEVC"/"AV1"/"VP9"/"H264").
    FfmpegDc(&'static str),
    /// libvpx VP9 DC pump — keyed by chroma (444 vs 420 are different VP9
    /// profiles; the viewer's decoder config differs).
    Vp9Dc { chroma_444: bool },
}

/// Whether shared pipelines are enabled (default ON;
/// `ROOMLERD_SHARED_ENCODER=0` / `false` reverts to pump-per-session).
pub fn sharing_enabled() -> bool {
    !matches!(
        tunnel_core::env::node_env("SHARED_ENCODER").as_deref(),
        Some("0") | Some("false")
    )
}

/// Why a follower's wait ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DetachReason {
    /// The owner pump exited (session closed / encoder fatal) — re-dispatch;
    /// re-joining (or becoming the new owner) is correct.
    PipelineClosed,
    /// The spill gate evicted this viewer — spawn an OWN pump; do not
    /// immediately re-join the pipeline it was just evicted from.
    Spilled,
}

/// The per-session handles a follower contributes to the shared pipeline —
/// clones of exactly the Arcs its own pump would have consumed.
pub struct FollowerSink {
    pub session_id: bson::oid::ObjectId,
    pub video_bytes_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    pub control_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    pub keyframe_requested: Arc<AtomicBool>,
    pub target_resolution: Arc<Mutex<TargetResolution>>,
    pub quality_state: Arc<AtomicU8>,
    pub viewer_report: Arc<crate::encode::viewer_rate::ViewerFeedback>,
    pub priority: Arc<AtomicU8>,
    pub capture_native_dims: Arc<AtomicU64>,
    pub encoded_dims: Arc<AtomicU64>,
    /// FR-17 — whether THIS follower's controller negotiated per-chunk
    /// framing (`chunk-framing` in `rc:session.request`). It is a per-SESSION
    /// property, so a follower can disagree with the owner; the follower
    /// chunker MUST frame exactly as this follower's browser expects, or the
    /// receiver parses a chunk header out of raw payload and decodes nothing
    /// (field 2026-08-30: every chunk-framing follower was a black screen —
    /// the owner framed, the follower chunker did not).
    pub chunk_framing: bool,
}

struct DetachState {
    notify: tokio::sync::Notify,
    reason: Mutex<Option<DetachReason>>,
    /// #5081 — set before the reason, where [`release_a_quiet_owner`] lets the
    /// follower go: its owner sent nothing for [`OWNER_QUIET_RELEASE`], so a
    /// viewer that lives has acknowledged everything by now
    /// ([`until_its_viewer_answers`]). A mark beside the reason: the session
    /// re-dispatches as after any `PipelineClosed`.
    owner_was_quiet: AtomicBool,
}

struct Follower {
    sink: FollowerSink,
    send_tx: tokio::sync::mpsc::Sender<bytes::Bytes>,
    /// #5077 — when this follower joined ([`now_ms`]): the owner's quiet is
    /// counted from here at the earliest, so a joiner's first wait for the
    /// pipeline's key frame is never read as a quiet owner.
    joined_ms: u64,
    /// #5077 — since when this follower's queue has been full, as the owner's
    /// gate read it ([`Pipeline::followers_congested`]); `None` while it has
    /// room.
    full_since_ms: Option<u64>,
    /// False until the first key-flagged packet is forwarded — the joiner
    /// gate (a delta before the first IDR is undecodable for this viewer).
    synced: bool,
    /// #5337 — how far this session's input reaches is still to be told, once
    /// a join: with the owner, or asked for afresh
    /// ([`PipelineInner::whom_to_ask_for`]).
    reach_due: bool,
    viewer_rate: ViewerRateController,
    divisor: u32,
    /// FR-167 D35a — on the owner's `viewer_pace`, this viewer's cap as the owner's
    /// last pass read it ([`Pipeline::pace_viewers`]); `None` off it.
    cap: Option<u32>,
    /// Consecutive spill-qualifying windows (see [`SPILL_AFTER_WINDOWS`]).
    spill_strikes: u32,
    detach: Arc<DetachState>,
}

impl Follower {
    fn detach(&self, reason: DetachReason) {
        let mut r = self.detach.reason.lock().unwrap();
        if r.is_none() {
            *r = Some(reason);
        }
        drop(r);
        self.detach.notify.notify_waiters();
    }

    /// #5081 — [`Self::detach`] as its quiet owner is let go.
    fn detach_from_a_quiet_owner(&self) {
        self.detach.owner_was_quiet.store(true, Relaxed);
        self.detach(DetachReason::PipelineClosed);
    }
}

/// #3260, #3423 — what the owner told its own controller about a capture with
/// no picture, kept so every follower is told too, and every viewer that joins
/// later.
#[derive(Clone)]
enum OwnerNotice {
    /// FR-80 — the capture cannot produce pixels: `rc:media-unavailable`.
    Unavailable(crate::capture::CaptureUnavailable),
    /// FR-93 — the capture waits on its host (`rc:media-waiting`), at the
    /// latest until `until`. A viewer that joins later is told the time left,
    /// not the owner's whole wait.
    Waiting {
        why: crate::capture::WaitFor,
        until: std::time::Instant,
    },
}

/// #3423 — what a viewer joining the pipeline is told, from the kept
/// [`OwnerNotice`].
enum JoinNotice {
    Unavailable(crate::capture::CaptureUnavailable),
    Waiting(crate::capture::OpenWait),
}

#[derive(Default)]
struct PipelineInner {
    followers: Vec<Follower>,
    /// Set on follower join (and on a synced follower's forced desync) —
    /// consumed by the owner's keyframe-merge point.
    kf_needed: bool,
    /// Last `rc:video-info` payload the owner published — replayed to
    /// joiners so their stats badge is honest without waiting for the next
    /// owner-side refresh.
    video_info: Option<String>,
    /// #3260 — why the owner's capture produces no pixels (FR-80), once the
    /// owner knows. Such an owner never captures a frame, so it never
    /// publishes `video_info`: without this a follower's viewer had a black
    /// canvas and a stall, and blamed the network. #3423 — or what it waits
    /// for at the host (FR-93), for as long as it waits.
    notice: Option<OwnerNotice>,
    /// #5337 — the pump's first open returned, with a capture of this arm
    /// ([`Pipeline::opened`]).
    opened: Option<Option<crate::capture::CaptureArm>>,
    /// #5337 — the owner was told how far its input reaches. Not what: a grant
    /// or a loss since then makes that untrue, so whoever joins from now on is
    /// asked for afresh ([`Self::whom_to_ask_for`]).
    reach_told: bool,
    /// Owner marks this when its pump exits; blocks late joins racing the
    /// registry removal. #3671 — `retire_all` marks it too, for a pipeline
    /// whose capture was opened on an X server that is gone: its owner and
    /// followers go on, and nobody joins it any more. #3918 — and `try_join`,
    /// for a beating owner with no picture of the virtual desktop whose
    /// capture may read the desktop's X server.
    closed: bool,
    /// #3918 — the session whose pump owns the pipeline ([`try_join`]).
    owner: Option<bson::oid::ObjectId>,
    /// #3918 — the owner's capture is known not to read an X server. One
    /// setter: [`Pipeline::publish_video_info`], from the arm of the capturer
    /// that payload was made for, and its form for a payload made on a
    /// capture stage, [`Pipeline::publish_staged_video_info`], which sets it
    /// only if no open began since the payload's arm was read (FR-135 R4b:
    /// the stage reopens on its own thread). Two clearers, back to unknown
    /// (`false`):
    /// [`Pipeline::capture_opens_again`], because a reopen's new capturer can
    /// be of another arm (an explicit arm that falls through to the X server)
    /// and publishes its arm only after its first frame went out, or, after
    /// the FFmpeg pump's error reopen, only with the next `rc:video-info` sent
    /// for another reason (a viewer leaves, a transport flip, a change of
    /// dims or rate); and [`Pipeline::tell_unavailable`], because a capture
    /// with no pixels publishes nothing. Unknown at registration too.
    /// [`try_join`] refuses the pipeline of a marked owner that is beating
    /// unless this is known, so a fact that is stale or missing never lets a
    /// joiner follow a capture of an X server that is gone; an owner silent
    /// past [`PIPELINE_STALE`] is evicted first, marked or not, as on master.
    /// What a refusal costs is the joiner's own pump: one more capture and
    /// encoder; on a portal host without a restore token, a consent dialog;
    /// and while the owner's portal request is still pending, the joiner's
    /// request takes it over (one per host) and the owner's open falls
    /// through to the virtual desktop's X server.
    capture_not_x: bool,
    /// FR-135 R4b — how many times the owner's capture was opened again
    /// ([`Pipeline::capture_opens_again`], through the pipeline or the
    /// stage's [`PipelineOpens`]). Read only by
    /// [`Pipeline::publish_staged_video_info`].
    opens_epoch: u64,
    /// Millis (process-epoch) of the owner's last loop iteration —
    /// [`Pipeline::beat`]. Joiners treat a silent owner as DEAD (rc.443):
    /// field 2026-08-21, corplap — an av1_qsv driver hang froze the owner pump
    /// INSIDE `enc.encode()` (inline-blocking, no await to time out), its
    /// session was torn down, but the never-returning task never dropped
    /// its `Pipeline`, so the registry entry survived and every subsequent
    /// same-profile viewer joined a corpse ("no video after 4 attempts")
    /// until a daemon restart.
    last_beat_ms: AtomicU64,
    /// #5077 — millis ([`now_ms`]) of the owner's last [`Pipeline::fan_out`]:
    /// every frame the owner sends, and every idle keepalive (each DC pump
    /// re-sends its last frame after 60 ms without a new one, `IDLE_KEEPALIVE`
    /// in `peer.rs`). Set at registration. #5081 — and at the frame that ends a
    /// wait or a refusal the owner told ([`Pipeline::on_frame`]).
    last_fan_out_ms: u64,
    /// #5081 — the owner fanned out at least once. Until then it is starting,
    /// not quiet: a session owns its pipeline before its pump detects its
    /// transport (up to 3 s of polling), and opens its capture and encoder, so a
    /// follower's watch lets it go only at [`OWNER_STARTUP_RELEASE`], not at
    /// [`OWNER_QUIET_RELEASE`] ([`release_a_quiet_owner`]).
    fanned_out: bool,
    /// #5081 — millis ([`now_ms`]) of the last spill of a stuck follower, by a
    /// follower's watch ([`release_a_quiet_owner`]) or the owner's gate
    /// ([`Pipeline::followers_congested`]); 0 before any. A quiet owner is let
    /// go only [`OWNER_WATCH_EVERY`] after it, at whichever follower's watch
    /// reads: each reads on its own timer, so one can read milliseconds after
    /// another's spill, before the owner, gated on that follower alone, has
    /// passed its gate and sent again.
    spilled_at_ms: u64,
    /// #5081 — the owner's own peer connection ([`Pipeline::watch_owner_peer`]),
    /// read by a follower's watch where the owner told a notice
    /// ([`a_notice_keeps_the_followers`]). `None` until the owner's pump sets
    /// it. Weak: the pipeline never keeps a peer alive, and the owner's pump
    /// holds its own for as long as the pipeline is open.
    owner_peer: Option<std::sync::Weak<RTCPeerConnection>>,
    /// #5337 — whether the owner's capture stage opens its capture again now
    /// ([`Pipeline::on_a_stage`]). `None` where the pump opens its capture
    /// itself, as with `capture_stage` off.
    stage_reopens: Option<crate::capture::stage::Reopening>,
}

impl PipelineInner {
    /// #5337 — every session that sees this pipeline's picture: the one whose
    /// pump makes it, and the ones that joined.
    fn sessions(&self) -> Vec<bson::oid::ObjectId> {
        let joined = self.followers.iter().map(|f| f.sink.session_id);
        self.owner.into_iter().chain(joined).collect()
    }

    /// #5345 — the kept notice is the desktop's own dialog.
    fn dialog_asks(&self) -> bool {
        matches!(&self.notice, Some(OwnerNotice::Waiting { why, .. }) if is_dialog(*why))
    }

    /// #5345 — the owner's open waits for the person at the screen: it holds the
    /// pump, which does not beat meanwhile, and it is no corpse for that. Only
    /// until the dialog gives up by itself, counted from when the desktop was
    /// asked (`capture::portal::pending`), and only while the owner's own viewer
    /// may still see what it waits for ([`a_notice_keeps_the_followers`]).
    fn waits_for_the_person(&self) -> bool {
        let asked = matches!(&self.notice, Some(OwnerNotice::Waiting { why, until })
            if is_dialog(*why) && std::time::Instant::now() < *until);
        asked && a_notice_keeps_the_followers(self.owner_peer_state())
    }

    /// #5081 — the state of the owner's own peer connection. `None`: none is
    /// watched. #5087 r1 — one that is gone (its session dropped it) is `Closed`.
    fn owner_peer_state(&self) -> Option<RTCPeerConnectionState> {
        self.owner_peer.as_ref().map(|peer| {
            peer.upgrade()
                .map_or(RTCPeerConnectionState::Closed, |pc| pc.connection_state())
        })
    }

    /// #5345 — no session of the pipeline waits for a dialog any more.
    fn nobody_asks(&self) {
        for session in self.sessions() {
            session_notices::asking(session, false);
        }
    }

    /// #5345 — the open that asked the person at the screen is back. Nobody who
    /// comes from now on waits for them, and a pump that hangs before its next
    /// picture is a corpse again after [`PIPELINE_STALE`], counted from here:
    /// its loop beats only once it runs.
    fn the_person_answered(&mut self) {
        if let Some(OwnerNotice::Waiting { until, .. }) = &mut self.notice {
            *until = std::time::Instant::now();
        }
        self.last_beat_ms.store(now_ms(), Relaxed);
    }

    /// #5337, #5345 — `session` may be the owner's own page, loaded again while
    /// the device still has its old session: for 25 to 30 s, until ICE has read
    /// the old viewer gone and the watchdog ends it. It takes the pump over then,
    /// and its own open finds out what holds. So it is left to that, as it would
    /// be with no pump to share. A second window or device of the same person
    /// reads the same.
    fn may_be_its_owner_again(&self, session: bson::oid::ObjectId) -> bool {
        self.owner
            .is_some_and(|owner| crate::media_pair_memory::PairFacts::one_viewer(owner, session))
    }

    /// #5337 — the followers whose input the device is asked about now, each
    /// once a join, and whether that has to wait for [`MAY_COME_BACK_FOR`].
    /// Nobody before the owner was told: they are told with it
    /// ([`tell_reach`]). After that, each at its first picture. The input route
    /// can come and go with the capture (a portal's RemoteDesktop session, the
    /// automatic `uinput`), so asked while the capture is opened again, the
    /// device answers for a desktop that nobody sees. Where the pump has said
    /// that there is no picture (FR-80), at once.
    ///
    /// ⚠️ On a capture stage, with the encode stage or without it, the pump sends
    /// the last picture again while the stage opens the capture again. Such a
    /// picture is nobody's first one ([`Self::the_stage_opens_again`]): they stay
    /// due, and are asked for at the next picture after it.
    fn whom_to_ask_for(&mut self) -> Vec<(bson::oid::ObjectId, bool)> {
        if !self.reach_told || !self.followers.iter().any(|f| f.reach_due) {
            return Vec::new();
        }
        let no_picture = matches!(self.notice, Some(OwnerNotice::Unavailable(_)));
        let sent_again = self.the_stage_opens_again();
        let mut due = Vec::new();
        for f in &mut self.followers {
            if f.reach_due && ((f.synced && !sent_again) || no_picture) {
                f.reach_due = false;
                due.push(f.sink.session_id);
            }
        }
        due.into_iter()
            .map(|session| (session, self.may_be_its_owner_again(session)))
            .collect()
    }

    /// #5337 — what goes out now is the last picture, sent again: the owner's
    /// stage opens its capture again. `false` with no stage, whose pump sends
    /// nothing while it opens its capture itself.
    fn the_stage_opens_again(&self) -> bool {
        self.stage_reopens
            .as_ref()
            .is_some_and(crate::capture::stage::Reopening::now)
    }

    /// #5337 — whether `session` still shares this pipeline's picture; if so,
    /// whether the device can be asked for it as a second window now: the owner's
    /// own viewer is there to see the picture too, and a picture goes out, or the
    /// pump has said that there is none (as in [`Self::whom_to_ask_for`]).
    fn shares_with_a_viewer(&self, session: bson::oid::ObjectId) -> Option<bool> {
        let shares = self.followers.iter().any(|f| f.sink.session_id == session);
        let quiet_ms = now_ms().saturating_sub(self.last_fan_out_ms);
        let shown = (quiet_ms < OWNER_WATCH_EVERY.as_millis() as u64
            && !self.the_stage_opens_again())
            || matches!(self.notice, Some(OwnerNotice::Unavailable(_)));
        shares.then(|| shown && a_notice_keeps_the_followers(self.owner_peer_state()))
    }
}

fn is_dialog(why: crate::capture::WaitFor) -> bool {
    matches!(why, crate::capture::WaitFor::Dialog { .. })
}

/// Owner silence beyond this ⇒ the pipeline is a corpse a joiner may evict.
/// The owner beats every pump-loop iteration (including backpressure skips
/// and empty polls, ≤ ~35 ms apart in a healthy pump), so 10 s of silence
/// means a wedged task, or an open that waits on its host. One that waits for
/// the person at the screen is no corpse (#5345,
/// [`PipelineInner::waits_for_the_person`]).
const PIPELINE_STALE: Duration = Duration::from_secs(10);

/// #5337 — how long a follower that may be the owner's own page, loaded again
/// ([`PipelineInner::may_be_its_owner_again`]), is one before the device is
/// asked about its input. By then ICE has read a viewer that is gone as such
/// (5 s without an answer). If the owner's viewer is still there, these are two
/// windows of one person. If not, or if no picture goes out, this is read again
/// after as long.
const MAY_COME_BACK_FOR: Duration = Duration::from_secs(if cfg!(test) { 1 } else { AS_SHIPPED });
const AS_SHIPPED: u64 = 10;
const _: () = assert!(AS_SHIPPED > 5, "ICE has to read the old viewer gone first");

/// #5077 — an owner that fanned out nothing for this long, with no notice told,
/// is let go by its followers (one still full is spilled first, while another
/// has room, #5081): they re-dispatch, and the first registers a pipeline of
/// its own. A healthy owner fans out every ~60 ms even on a still screen (the
/// keepalive), so this is an owner gated by its own path (its viewer vanished
/// with no end: its send task parks in SCTP flow control on the dead path, its
/// queue fills, and its loop beats in the gate and never reaches the send) or
/// wedged. It is under the viewer's stall (`RC_STALL_PROBE_TICKS` 6 s,
/// `RC_STALL_FAIL_TICKS` 10 s in `useRemoteControl.ts`) with room for the
/// follower's own pump to open: field 12-17, a follower's viewer re-dialed at
/// 10 s, the owner's end then came in the re-dial's gap, and `lock_on_end`
/// locked the console. #5081 — armed at the owner's first fan-out; before it
/// the owner is starting, and [`OWNER_STARTUP_RELEASE`] applies instead.
const OWNER_QUIET_RELEASE: Duration = Duration::from_secs(4);

/// #5081, #5087 r1 — the quiet a follower's watch allows an owner that has
/// not fanned out yet ([`PipelineInner::fanned_out`]): it is starting, not
/// quiet. A pipeline is there before its pump detects its transport, which
/// polls for up to 3 s (`detect_constrained_transport` in `peer.rs`), and
/// then has [`OWNER_QUIET_RELEASE`]'s 4 s, as an owner that has sent does, to
/// probe, open its capture and encoder, and send. Not [`PIPELINE_STALE`]'s
/// 10 s: that is the follower's viewer's own stall limit
/// (`RC_STALL_FAIL_TICKS`), so a release there comes as that viewer gives up
/// and re-dials, the gap the 4 s release was set below. At 7 s the follower's
/// own pump has 3 s to paint.
const OWNER_STARTUP_RELEASE: Duration = Duration::from_secs(7);

/// #5077 — how often a follower waiting in [`FollowerGuard::detached`] reads
/// its owner's [`PipelineInner::last_fan_out_ms`].
const OWNER_WATCH_EVERY: Duration = Duration::from_millis(500);

/// #5077 — a follower whose queue the owner's gate found full without a break
/// for this long is stuck: its viewer is gone or its path parked. It gates the
/// whole pipeline (the owner paces to the slowest follower), so it is spilled
/// to a pump of its own ([`DetachReason::Spilled`]), and the owner and the
/// other followers go on. The mirror of [`OWNER_QUIET_RELEASE`]. #5081 — so is
/// one still full after its owner sent nothing for this long, as a follower's
/// watch reads it while another follower has room ([`release_a_quiet_owner`]).
const FOLLOWER_STUCK_SPILL: Duration = Duration::from_secs(4);

/// Millis since a process-stable epoch (first use). Monotonic — safe for
/// staleness arithmetic across tasks. Biased by one minute so values near
/// process start can still be AGED backwards (`force_stale`'s subtraction
/// would otherwise saturate at 0 and read as fresh).
fn now_ms() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    60_000
        + EPOCH
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as u64
}

type Registry = Mutex<HashMap<PipelineKey, Arc<Mutex<PipelineInner>>>>;

/// ⚠️ Lock order: a pipeline's lock, then this one, never the other way round.
/// The spill gate holds both ([`Pipeline::step_viewer_windows`] reads
/// [`pipeline_count`] under its pipeline's lock), and a thread that locked a
/// pipeline while it held this one could deadlock with it. Everyone else holds
/// one at a time: take the `Arc` out, let go of the registry, then lock the
/// pipeline.
fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// How many shared pipelines are currently registered (spill budget input).
fn pipeline_count() -> usize {
    registry().lock().unwrap().len()
}

// ─── Owner side ─────────────────────────────────────────────────────────

/// Owner-held handle for one shared pipeline. Register at pump start, call
/// the merge helpers from the loop, `fan_out` at the send point. Drop (incl.
/// task abort) detaches every follower with [`DetachReason::PipelineClosed`]
/// and removes the registry entry.
pub struct Pipeline {
    key: PipelineKey,
    inner: Arc<Mutex<PipelineInner>>,
    /// False when another pump already owned the key (duplicate profile
    /// race) — this pipeline then runs standalone and never gets followers.
    registered: bool,
    owner_session: bson::oid::ObjectId,
}

impl Pipeline {
    /// Register the calling pump as the owner for `key`. If the key is
    /// already owned (two same-profile pumps raced), the returned pipeline
    /// is standalone — valid, merge helpers are no-ops, no followers.
    pub fn register(key: PipelineKey, owner_session: bson::oid::ObjectId) -> Self {
        let pipeline = Self::take(key, owner_session);
        if !pipeline.registered {
            tracing::debug!(?key, %owner_session, "media_share: key already owned — running standalone pump");
        }
        pipeline
    }

    /// #5081 — [`Self::register`] for a session that would rather join:
    /// `None` when another session has the key. Who gets it is decided under
    /// the registry's lock, so of two sessions that ask at once one owns.
    fn claim(key: PipelineKey, owner_session: bson::oid::ObjectId) -> Option<Self> {
        Some(Self::take(key, owner_session)).filter(|p| p.registered)
    }

    fn take(key: PipelineKey, owner_session: bson::oid::ObjectId) -> Self {
        // #5345 — its viewer is there now, and may be gone as the open returns.
        crate::session_given::counts_from_now(owner_session);
        let inner = Arc::new(Mutex::new(PipelineInner {
            owner: Some(owner_session),
            last_fan_out_ms: now_ms(),
            ..PipelineInner::default()
        }));
        inner.lock().unwrap().last_beat_ms.store(now_ms(), Relaxed);
        let mut reg = registry().lock().unwrap();
        let registered = match reg.entry(key) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(inner.clone());
                true
            }
        };
        drop(reg);
        Self {
            key,
            inner,
            registered,
            owner_session,
        }
    }

    /// #5081 — the owner's own peer connection, the one its own viewer is on:
    /// a follower's watch reads its state where the owner told a notice
    /// ([`a_notice_keeps_the_followers`]). Both DC pumps set it before they
    /// open anything.
    pub fn watch_owner_peer(&self, pc: &Arc<RTCPeerConnection>) {
        self.inner.lock().unwrap().owner_peer = Some(Arc::downgrade(pc));
    }

    /// Owner-liveness beat — call once per pump-loop iteration (any arm:
    /// real frame, empty poll, backpressure skip). A joiner finding this
    /// stale by [`PIPELINE_STALE`] evicts the registration (rc.443 — a
    /// driver-hung owner can never drop its `Pipeline` itself).
    pub fn beat(&self) {
        self.inner
            .lock()
            .unwrap()
            .last_beat_ms
            .store(now_ms(), Relaxed);
    }

    /// Test hook: age the beat past the staleness horizon.
    #[cfg(test)]
    fn force_stale(&self) {
        self.inner.lock().unwrap().last_beat_ms.store(
            now_ms().saturating_sub(PIPELINE_STALE.as_millis() as u64 + 1_000),
            Relaxed,
        );
    }

    /// Test hook (#5077): the owner fanned out nothing for longer than
    /// [`OWNER_QUIET_RELEASE`], and every follower joined before that.
    #[cfg(test)]
    fn force_quiet(&self) {
        self.age_quiet(OWNER_QUIET_RELEASE + Duration::from_secs(1));
    }

    /// Test hook (#5081): the owner fanned out nothing (or, before its first
    /// fan-out, registered) `by` ago, and every follower joined before that.
    #[cfg(test)]
    fn age_quiet(&self, by: Duration) {
        let aged = now_ms().saturating_sub(by.as_millis() as u64);
        let mut inner = self.inner.lock().unwrap();
        inner.last_fan_out_ms = aged;
        for f in inner.followers.iter_mut() {
            f.joined_ms = aged;
        }
    }

    /// Test hook (#5077): every follower whose queue is full has been full
    /// for longer than [`FOLLOWER_STUCK_SPILL`].
    #[cfg(test)]
    fn force_stuck(&self) {
        let aged = now_ms().saturating_sub(FOLLOWER_STUCK_SPILL.as_millis() as u64 + 1_000);
        for f in self.inner.lock().unwrap().followers.iter_mut() {
            if f.full_since_ms.is_some() {
                f.full_since_ms = Some(aged);
            }
        }
    }

    /// Viewers on this pipeline beyond the owner.
    pub fn follower_count(&self) -> usize {
        self.inner.lock().unwrap().followers.len()
    }

    /// FR-93 P6c — the sessions following this pipeline. An owner whose
    /// capture was stopped at the screen ends them before itself: had it gone
    /// first, they would detach, re-dispatch, and open the capture the person
    /// had just stopped.
    pub fn follower_sessions(&self) -> Vec<bson::oid::ObjectId> {
        self.inner
            .lock()
            .unwrap()
            .followers
            .iter()
            .map(|f| f.sink.session_id)
            .collect()
    }

    /// Any viewer (follower atomics + the join flag) wants an IDR. Consumes
    /// the requests, mirroring `keyframe_requested.swap(false)`.
    pub fn take_keyframe_requested(&self) -> bool {
        self.take_keyframe_requested_counted().0
    }

    /// FR-148 P4b-6 step 6e — [`Self::take_keyframe_requested`], and the
    /// followers counted under the same lock. [`try_join`] pushes a joiner and
    /// raises its IDR request under that lock, so a pass that takes a joiner's
    /// request counts the joiner too.
    pub fn take_keyframe_requested_counted(&self) -> (bool, usize) {
        let mut inner = self.inner.lock().unwrap();
        let mut wanted = std::mem::take(&mut inner.kf_needed);
        for f in &inner.followers {
            if f.sink
                .keyframe_requested
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                wanted = true;
            }
        }
        (wanted, inner.followers.len())
    }

    /// Floor-merge of the resolution dial: the smallest requested area wins
    /// (`Native` requests no constraint). Composes BEFORE the relay/auto
    /// caps exactly like the owner's own dial.
    pub fn merged_target(&self, own: TargetResolution) -> TargetResolution {
        let inner = self.inner.lock().unwrap();
        let mut best = own;
        for f in &inner.followers {
            let t = *f.sink.target_resolution.lock().unwrap();
            best = smaller_target(best, t);
        }
        best
    }

    /// FR-119 P2b-2 — floor-merge of the frame-rate ask: the smallest across
    /// the viewers, and a viewer that asked nothing asks for today's rate
    /// (`None` wins). A viewer on a 60 Hz screen never receives a heavier
    /// stream than it asked for.
    pub fn merged_fps_ask(&self, own: Option<u32>) -> Option<u32> {
        let inner = self.inner.lock().unwrap();
        inner.followers.iter().fold(own, |merged, f| {
            match (merged, f.sink.viewer_report.fps_ask()) {
                (Some(a), Some(b)) => Some(a.min(b)),
                _ => None,
            }
        })
    }

    /// FR-135 R2 — the slowest screen among the viewers that have said. One
    /// stream serves them all, and a viewer yet to measure has not asked for a
    /// faster one, so it does not lift the floor (unlike [`Self::merged_fps_ask`]).
    pub fn merged_viewer_hz(&self, own: Option<u32>) -> Option<u32> {
        let inner = self.inner.lock().unwrap();
        inner
            .followers
            .iter()
            .filter_map(|f| f.sink.viewer_report.viewer_hz())
            .chain(own)
            .min()
    }

    /// Floor-merge of the Priority dial's relay resolution cap: the smallest
    /// cap across viewers (None = uncapped for that viewer).
    pub fn merged_priority_cap(&self, own_cap: Option<u32>, constrained: bool) -> Option<u32> {
        self.merged_priority_cap_by(own_cap, |p| {
            crate::encode::priority_relay_cap(p, constrained)
        })
    }

    /// [`Self::merged_priority_cap`] with the per-dial cap supplied — the
    /// FR-70 M3a plan producer's form, which resolves the dial caps once per
    /// pump (`encode::priority_relay_cap_for`) instead of reading env for
    /// every follower on every frame. The reader above is this applied.
    pub fn merged_priority_cap_by(
        &self,
        own_cap: Option<u32>,
        cap_of: impl Fn(u8) -> Option<u32>,
    ) -> Option<u32> {
        let inner = self.inner.lock().unwrap();
        let mut cap = own_cap;
        for f in &inner.followers {
            let p = f.sink.priority.load(Relaxed);
            let fc = cap_of(p);
            cap = match (cap, fc) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (None, Some(b)) => Some(b),
                (a, None) => a,
            };
        }
        cap
    }

    /// P7b (merge-aware idle refine) — is the pipeline's merged cap LIFTABLE
    /// at rest? True iff every viewer whose Priority dial contributes a cap
    /// (`priority_relay_cap(..) == Some`) also passes `idle_refine_applies`.
    /// Viewers contributing NO cap (Sharper; Balanced on direct) never block
    /// — they asked for native anyway. Vacuously true when nothing caps (the
    /// caller's merged-cap-clamps check already gates that case). Field
    /// 2026-08-20 (winhost-b): owner=Sharper + follower=Smoother parked the
    /// shared stream at 1024 with refine dead — the floor-merge took the
    /// follower's cap while eligibility read only the owner's dial, giving
    /// the worst combination (capped AND never crisp at rest). With a single
    /// viewer this reduces exactly to `idle_refine_applies(own_prio, _)`.
    pub fn merged_refine_eligible(&self, own_prio: u8, constrained: bool) -> bool {
        let blocks = |p: u8| {
            crate::encode::priority_relay_cap(p, constrained).is_some()
                && !crate::encode::idle_refine_applies(p, constrained)
        };
        if blocks(own_prio) {
            return false;
        }
        let inner = self.inner.lock().unwrap();
        !inner
            .followers
            .iter()
            .any(|f| blocks(f.sink.priority.load(Relaxed)))
    }

    /// P8 Phase 4 (mixed-dial telemetry) — does any follower's dial pair
    /// (Priority, resolution pick) differ from the owner's? This is the
    /// share-shape a per-viewer pipeline (SVC / tiered transcode) would
    /// serve better than the floor-merge; the pumps count it into the
    /// session stats per heartbeat window so the SVC decision is made on
    /// field data. False with zero followers (nothing shared).
    pub fn dials_mixed(&self, own_prio: u8, own_target: TargetResolution) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.followers.iter().any(|f| {
            f.sink.priority.load(Relaxed) != own_prio
                || *f.sink.target_resolution.lock().unwrap() != own_target
        })
    }

    /// Floor-merge of the quality dial (lowest value = most conservative;
    /// the VP9 pump's semantics). The FFmpeg pump ignores quality.
    pub fn min_quality(&self, own: u8) -> u8 {
        let inner = self.inner.lock().unwrap();
        inner
            .followers
            .iter()
            .map(|f| f.sink.quality_state.load(Relaxed))
            .fold(own, u8::min)
    }

    /// True when any follower's send queue is full — folded into the
    /// owner's rc.111 production gate so the whole pipeline paces to the
    /// slowest link (the pre-encode floor; never per-viewer delta drops).
    ///
    /// #5077 — a follower found full at every read for [`FOLLOWER_STUCK_SPILL`]
    /// is not slow but stuck (its viewer vanished with no end, and its DC send
    /// parked on the dead path). It would hold the owner's gate shut, and so
    /// starve the owner's own viewer and every other follower, until its
    /// session ends. It is spilled to a pump of its own instead, one a read,
    /// and no longer counts here. #5081 — the spill is stamped
    /// ([`PipelineInner::spilled_at_ms`]): the owner, gated on it alone until
    /// now, has [`OWNER_WATCH_EVERY`] to send again before a follower's watch
    /// may let it go.
    pub fn followers_congested(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let now = now_ms();
        let stuck_after = FOLLOWER_STUCK_SPILL.as_millis() as u64;
        let mut congested = false;
        let mut stuck: Option<usize> = None;
        for (i, f) in inner.followers.iter_mut().enumerate() {
            if f.send_tx.capacity() != 0 {
                f.full_since_ms = None;
                continue;
            }
            let since = *f.full_since_ms.get_or_insert(now);
            if stuck.is_none() && now.saturating_sub(since) >= stuck_after {
                stuck = Some(i);
            } else {
                congested = true;
            }
        }
        if let Some(i) = stuck {
            let f = inner.followers.remove(i);
            inner.spilled_at_ms = now;
            drop(inner);
            tracing::warn!(
                session = %f.sink.session_id,
                owner = %self.owner_session,
                full_ms = ?f.full_since_ms.map(|s| now.saturating_sub(s)),
                "media_share: a follower's queue stayed full - its viewer is gone or its path parked; \
                 spilling it to its own pump so the owner and the other viewers go on (#5077)"
            );
            f.detach(DetachReason::Spilled);
        }
        congested
    }

    /// FR-135 R8 (#5003 A10) — every follower waits for a key frame, and the
    /// owner is asked one: an access unit the encode stage could not hand to
    /// the fan-out ([`FanOutSink`]) broke every follower's reference chain.
    /// Additive: the old pump never calls it.
    pub fn desync_followers(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.followers.is_empty() {
            return;
        }
        for f in inner.followers.iter_mut() {
            f.synced = false;
        }
        inner.kf_needed = true;
    }

    /// Step every follower's viewer-rate controller for this ~1 s window and
    /// return the MAX divisor across followers (the owner takes the max with
    /// its own). Also runs the spill gate: a sustained large deviation
    /// between the pipeline's fastest and slowest viewer detaches the most
    /// deviant FOLLOWER (bounded by the pipeline budget).
    pub fn step_viewer_windows(&self, own_divisor: u32, capture_fps: u32) -> u32 {
        let mut inner = self.inner.lock().unwrap();
        let mut max_div = 1u32;
        for f in inner.followers.iter_mut() {
            let raw = f.sink.viewer_report.take_report();
            let (fps, struggling) = crate::encode::viewer_rate::unpack_report(raw);
            f.divisor = f.viewer_rate.observe(fps, struggling, capture_fps);
            // FR-167 D35a — on `viewer_pace` its own cap says how slow it is.
            if let Some(cap) = f.cap {
                f.divisor = capture_fps.div_ceil(cap.max(1)).max(1);
            }
            max_div = max_div.max(f.divisor);
        }
        // Spill gate — only meaningful with ≥2 viewers total and only when
        // spawning another pipeline stays inside the budget.
        if !inner.followers.is_empty() && pipeline_count() < MAX_PIPELINES {
            let divs: Vec<u32> = std::iter::once(own_divisor)
                .chain(inner.followers.iter().map(|f| f.divisor))
                .collect();
            let lo = *divs.iter().min().unwrap_or(&1);
            let hi = *divs.iter().max().unwrap_or(&1);
            let deviating = ratio_qualifies(lo, hi, SPILL_RATIO);
            let resets = !ratio_qualifies(lo, hi, SPILL_RESET_RATIO);
            let mut spill_idx: Option<usize> = None;
            for (i, f) in inner.followers.iter_mut().enumerate() {
                if resets {
                    f.spill_strikes = 0;
                    continue;
                }
                // Only the most deviant follower accumulates strikes: the
                // one whose divisor sits farthest from the OWNER's (the
                // owner cannot spill — it holds the capture/encoder).
                let is_most_deviant = deviating
                    && f.divisor.abs_diff(own_divisor)
                        >= divs
                            .iter()
                            .map(|d| d.abs_diff(own_divisor))
                            .max()
                            .unwrap_or(0)
                    && f.divisor != own_divisor;
                if is_most_deviant {
                    f.spill_strikes += 1;
                    if f.spill_strikes >= SPILL_AFTER_WINDOWS {
                        spill_idx = Some(i);
                    }
                } else {
                    f.spill_strikes = 0;
                }
            }
            if let Some(i) = spill_idx {
                let f = inner.followers.remove(i);
                tracing::info!(
                    session = %f.sink.session_id,
                    owner = %self.owner_session,
                    divisor = f.divisor,
                    own_divisor,
                    "media_share: sustained rate deviation — spilling viewer to its own encoder"
                );
                f.detach(DetachReason::Spilled);
            }
        }
        max_div
    }

    /// FR-167 D35a (`viewer_pace`) — the lowest cap of the followers, for the
    /// owner's capture to run at (`RateGovernor::follow_viewers`); `None` while
    /// each takes every frame. The owner's path decides for the stream. Each
    /// follower's cap is stepped by that viewer's own reports as they arrive
    /// (`ViewerFeedback::cap`), and [`Self::step_viewer_windows`] reads it for the
    /// spill gate.
    pub fn pace_viewers(&self, capture_fps: u32) -> Option<u32> {
        let mut inner = self.inner.lock().unwrap();
        let caps = inner.followers.iter_mut().filter_map(|f| {
            let floor = f.viewer_rate.floor()?;
            f.cap = Some(f.sink.viewer_report.cap(capture_fps, floor));
            f.cap.filter(|&cap| cap < capture_fps)
        });
        caps.min()
    }

    /// Forward one framed wire packet to every follower and mirror the dim
    /// atomics (the cursor pumps of follower sessions scale off them).
    /// Called on the owner's hot path — sync + try_send only.
    ///
    /// Sync gating: an unsynced follower skips deltas until the first
    /// keyframe. A synced follower whose queue is full at a delta is
    /// DESYNCED (its reference chain just broke) and a pipeline IDR is
    /// requested — the production-gate floor makes this rare (races only).
    pub fn fan_out(
        &self,
        wire: &bytes::Bytes,
        is_keyframe: bool,
        native_dims: u64,
        encoded_dims: u64,
    ) {
        let mut inner = self.inner.lock().unwrap();
        // #5077 — the owner sends: its followers do not let it go.
        inner.last_fan_out_ms = now_ms();
        // #5081 — and from now on its quiet is read at the 4 s release.
        if !std::mem::replace(&mut inner.fanned_out, true)
            && matches!(inner.notice, Some(OwnerNotice::Waiting { .. }))
        {
            // #5345 — the first picture. A pump on the encode stage never calls
            // [`Self::on_frame`] (#5002), and what its opening waited for is over.
            inner.notice = None;
            inner.nobody_asks();
        }
        if inner.followers.is_empty() {
            return;
        }
        let mut need_kf = false;
        for f in inner.followers.iter_mut() {
            f.sink.capture_native_dims.store(native_dims, Relaxed);
            f.sink.encoded_dims.store(encoded_dims, Relaxed);
            if !f.synced {
                if !is_keyframe {
                    continue;
                }
                f.synced = true;
            }
            match f.send_tx.try_send(wire.clone()) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    // Whatever was dropped (delta OR the IDR later deltas
                    // will reference), this viewer's chain is broken —
                    // desync and resync at the next keyframe. The
                    // production-gate floor makes this a race-only path.
                    f.synced = false;
                    need_kf = true;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    // Chunker died (guard drop races) — the follower's guard
                    // removal will prune it; skip meanwhile.
                }
            }
        }
        if need_kf {
            inner.kf_needed = true;
        }
        let due = inner.whom_to_ask_for();
        drop(inner);
        ask_for(&self.inner, due);
    }

    /// Publish the owner's `rc:video-info` payload: stored for joiner replay
    /// and pushed to every follower's control DC (spawned — control DCs are
    /// async).
    ///
    /// #3918 — the payload is read before the pipeline's lock is taken, and
    /// the payload and what it says of the capture are stored under one hold
    /// of it: no reader sees one payload with another payload's fact.
    pub fn publish_video_info(&self, payload: String) {
        let capture_not_x = names_a_capture_off_x(&payload);
        let mut inner = self.inner.lock().unwrap();
        inner.video_info = Some(payload.clone());
        inner.capture_not_x = capture_not_x;
        let targets: Vec<_> = inner
            .followers
            .iter()
            .map(|f| f.sink.control_dc.clone())
            .collect();
        drop(inner);
        for cdc in targets {
            let payload = payload.clone();
            tokio::spawn(async move {
                if let Some(dc) = cdc.lock().await.clone() {
                    let _ = dc.send_text(payload).await;
                }
            });
        }
    }

    /// FR-135 R4b — the count of the capture's opens, for an `rc:video-info`
    /// payload built on a capture stage ([`Self::publish_staged_video_info`]).
    #[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
    pub fn opens_epoch(&self) -> u64 {
        self.inner.lock().unwrap().opens_epoch
    }

    /// FR-135 R4b — [`Self::publish_video_info`], for a payload the FFmpeg
    /// pump built on a capture stage while the capture's opens stood at
    /// `opens_epoch` ([`Self::opens_epoch`], read before the payload's arm).
    ///
    /// The stage reopens the capture on its own thread, so an open can begin
    /// while the pump awaits its send: its clear ([`Self::capture_opens_again`])
    /// then comes before this publish, and the payload's arm may be the old
    /// capture's. Stored as "off X" only if no open began since, and as
    /// unknown otherwise (fail-closed, #3918): the pump sends the new capture's
    /// arm once the reopen lands (`capture::stage::Stage::take_reopens`).
    #[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
    pub fn publish_staged_video_info(&self, payload: String, opens_epoch: u64) {
        let capture_not_x = names_a_capture_off_x(&payload);
        let mut inner = self.inner.lock().unwrap();
        inner.video_info = Some(payload.clone());
        inner.capture_not_x = capture_not_x && inner.opens_epoch == opens_epoch;
        let targets: Vec<_> = inner
            .followers
            .iter()
            .map(|f| f.sink.control_dc.clone())
            .collect();
        drop(inner);
        for cdc in targets {
            let payload = payload.clone();
            tokio::spawn(async move {
                if let Some(dc) = cdc.lock().await.clone() {
                    let _ = dc.send_text(payload).await;
                }
            });
        }
    }

    /// #3918 — the owner's capture is about to be opened again
    /// (`peer::shared_media_waiting_hook`, built for each open of a
    /// registered pipeline's capture, as a test reads from `peer.rs`): what
    /// it reads is unknown until the owner publishes the new capture's arm,
    /// and until then a marked owner's pipeline takes no joiner
    /// ([`try_join`]). Each open is counted ([`Self::opens_epoch`]).
    pub fn capture_opens_again(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.capture_not_x = false;
        inner.opens_epoch = inner.opens_epoch.wrapping_add(1);
    }

    /// #3260 — the owner's capture cannot produce pixels, and `reason` says
    /// why (FR-80). The owner tells its own controller; this tells every
    /// follower's, and keeps the reason for the viewers that join later.
    /// Each notice retries until its viewer's control channel takes it, as
    /// the owner's does: a follower joins before its channels exist.
    pub fn tell_unavailable(&self, reason: &crate::capture::CaptureUnavailable) {
        let mut inner = self.inner.lock().unwrap();
        inner.notice = Some(OwnerNotice::Unavailable(reason.clone()));
        inner.capture_not_x = false;
        inner.nobody_asks();
        let targets: Vec<_> = inner
            .followers
            .iter()
            .map(|f| (f.sink.session_id, f.sink.control_dc.clone()))
            .collect();
        drop(inner);
        for (session, cdc) in targets {
            crate::peer::spawn_capture_unavailable_notice(session, cdc, reason.clone());
        }
    }

    /// #5337 — the pump's first open returned, with a capture of `arm` (or none
    /// that names one). Every session on the pipeline is told what is due of it
    /// ([`session_notices`]), and so is each that joins later. Each session that
    /// sees the picture has its own notice on the screen. And each is told how far
    /// its input reaches ([`PipelineInner::whom_to_ask_for`]): asked after the
    /// open, because a portal capture registers its input route as it opens.
    ///
    /// #5345 — whatever the open came to, it is over: a mark that the session
    /// brought along from the pump before it goes. Who joined during the dialog
    /// keeps theirs until the first picture, and who comes after the answer is
    /// not told to wait for one ([`PipelineInner::the_person_answered`]).
    pub fn opened(&self, arm: Option<crate::capture::CaptureArm>) {
        let mut inner = self.inner.lock().unwrap();
        inner.opened = Some(arm);
        // #5345 — the owner is back from an open that may have held it for
        // minutes. Its loop beats only once it runs.
        inner.last_beat_ms.store(now_ms(), Relaxed);
        if !inner.dialog_asks() {
            inner.nobody_asks();
        } else {
            inner.the_person_answered();
            if let Some(owner) = inner.owner {
                session_notices::asking(owner, false);
            }
        }
        let sessions = inner.sessions();
        drop(inner);
        for session in sessions {
            // #5345 — ahead of the first. Not for a viewer who left during the dialog.
            crate::session_given::note_if_there(session, "a picture");
            session_notices::sees_a_picture_of(session, arm);
        }
        let inner = self.inner.clone();
        tokio::spawn(async move {
            if let Some(reach) = how_far_input_reaches().await {
                tell_reach(&inner, reach);
            }
        });
    }

    /// #3423 — the owner's capture waits on its host (FR-93), and `wait` is
    /// what the owner just told its own controller. This tells every
    /// follower's, the same way [`Self::tell_unavailable`] does, and keeps the
    /// wait for the viewers that join later, until the owner's next frame
    /// ([`Self::on_frame`]) or the wait's own deadline. The owner's loop
    /// calls it; an open waits off the loop and tells through
    /// [`Self::wait_teller`].
    pub fn tell_waiting(&self, wait: crate::capture::OpenWait) {
        tell_waiting(&self.inner, wait, &tokio::runtime::Handle::current());
    }

    /// #3423 — what the owner's capture open keeps of this pipeline. The
    /// open's wait hook runs on the blocking pool and outlives any borrow, so
    /// it holds the pipeline itself and the runtime that sends the notices.
    pub fn wait_teller(&self) -> WaitTeller {
        WaitTeller {
            inner: self.inner.clone(),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    /// #3423 — the owner's capture produced a frame, so whatever it waited
    /// for is over: a viewer that joins from now on is not told about it. The
    /// viewers told already clear their notices at their own first frame.
    /// #3260's reason goes too. Only `NoopCapture` has one, and it captures
    /// nothing, so a frame means a reopen found a capture after all.
    /// #5081 — and the followers count the owner's quiet from here
    /// ([`release_a_quiet_owner`]). Until now the notice kept them, and the
    /// owner still has to open its encoder for this frame: counted from their
    /// join, the whole wait would read as quiet, and they would leave for a
    /// second capture just as the person at the screen said yes. Only where a
    /// notice was told: an owner that captures and sends nothing is let go.
    /// Called for every captured frame, so it only takes the lock that
    /// [`Self::beat`] takes on every pass.
    pub fn on_frame(&self) {
        let mut inner = self.inner.lock().unwrap();
        if inner.notice.take().is_some() {
            inner.last_fan_out_ms = now_ms();
            inner.nobody_asks();
        }
    }

    /// Test hook: the wait kept for the viewers that join later, and the time
    /// it has left.
    #[cfg(test)]
    pub(crate) fn kept_wait(&self) -> Option<(crate::capture::WaitFor, Duration)> {
        match self.inner.lock().unwrap().notice {
            Some(OwnerNotice::Waiting { why, until }) => Some((
                why,
                until.saturating_duration_since(std::time::Instant::now()),
            )),
            _ => None,
        }
    }
}

/// #3423 — [`Pipeline::wait_teller`]'s handle.
pub struct WaitTeller {
    inner: Arc<Mutex<PipelineInner>>,
    runtime: tokio::runtime::Handle,
}

impl WaitTeller {
    /// [`Pipeline::tell_waiting`], from an open's wait hook.
    pub fn tell(&self, wait: crate::capture::OpenWait) {
        tell_waiting(&self.inner, wait, &self.runtime);
    }

    /// #5345 — this teller, for as long as one open runs: what the open's wait
    /// hook holds, and drops as the open returns.
    pub fn until_the_open_returns(self) -> OpenWaits {
        OpenWaits(self)
    }
}

/// #5345 — [`WaitTeller::until_the_open_returns`]. Its drop is the end of the
/// open. Where the pipeline had a picture before, and its capture was opened
/// again, a dialog of that open is over with it, answered or not: every session
/// saw the desktop before it, so nobody is `asking` any more. Refused, no
/// picture would come to end the marks. The first open's end is
/// [`Pipeline::opened`]'s.
pub struct OpenWaits(WaitTeller);

impl OpenWaits {
    /// [`WaitTeller::tell`].
    pub fn tell(&self, wait: crate::capture::OpenWait) {
        self.0.tell(wait);
    }
}

impl Drop for OpenWaits {
    fn drop(&mut self) {
        // Used as it is when poisoned: an open that panics drops this too.
        let mut inner = self
            .0
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.opened.is_some() && inner.dialog_asks() {
            inner.the_person_answered();
            inner.nobody_asks();
        }
    }
}

/// #3918 — what an open of a registered pipeline's capture clears and tells
/// (`peer::shared_media_waiting_hook`): the pipeline itself, or what a capture
/// stage keeps of it to open the capture again from its own thread
/// ([`Pipeline::opens`]).
#[cfg_attr(
    not(any(feature = "vp9-444", feature = "ffmpeg-encoder")),
    allow(dead_code)
)]
pub trait CaptureOpens {
    /// [`Pipeline::capture_opens_again`].
    fn capture_opens_again(&self);
    /// [`Pipeline::wait_teller`].
    fn wait_teller(&self) -> WaitTeller;
}

// ─── FR-135 R8: the followers as the encode stage reaches them (I6) ──────

/// Access units waiting for the fan-out task: well over a second of frames,
/// so a runtime that is busy for a moment does not desync the followers.
const FAN_OUT_DEPTH: usize = 256;
/// While a follower is congested the fan-out task re-reads the followers'
/// queues this often: the old pump read them at its gate, and its gate passed
/// every 2 ms while shut.
const CONGESTED_RECHECK: Duration = Duration::from_millis(2);
/// The fan-out task's cadence otherwise: the owner's beat, and a follower
/// that joined, left or filled up between two batches.
const FAN_OUT_IDLE: Duration = Duration::from_millis(50);

struct FanItem {
    wire: bytes::Bytes,
    key: bool,
    native: u64,
    encoded: u64,
    /// The sink's overflow count when this unit was sent: a unit sent after a
    /// lost one desyncs the followers first.
    overflows: u64,
}

#[derive(Default)]
struct FanShared {
    congested: AtomicBool,
    beat: AtomicU64,
    overflows: AtomicU64,
}

/// FR-135 R8 (I6, #5003 A10) — the pipeline's followers as the encode stage
/// reaches them: atomics and a bounded `try_send`, so the frame path takes
/// neither the pipeline's mutex nor any other (FR-167 D28).
///
/// A task on the runtime ([`FanOutSink::start`]) runs [`Pipeline::fan_out`]
/// under the pipeline's lock, publishes [`Pipeline::followers_congested`] after
/// each batch and every 2 ms while it holds (the stage's capacity gate reads
/// the flag), and beats the pipeline while the stage's own beat moves: a
/// wedged stage stops beating, as a wedged pump did, so rc.443's eviction of a
/// corpse still sees it.
///
/// ⚠️ Fidelity: the flag can be one fan-out batch stale where the old pump
/// read the queues at its own gate. An access unit the channel could not take
/// desyncs every follower ([`Pipeline::desync_followers`]) before the next
/// unit reaches them, so each waits for a key frame: never a silent hole in a
/// follower's chain.
pub(crate) struct FanOutSink {
    tx: tokio::sync::mpsc::Sender<FanItem>,
    shared: Arc<FanShared>,
}

impl FanOutSink {
    /// The sink, and the task that serves it, to spawn on the runtime. The
    /// task ends once the sink is dropped and its queue is empty.
    pub(crate) fn start(
        pipeline: Arc<Pipeline>,
    ) -> (Self, impl std::future::Future<Output = ()> + Send + 'static) {
        Self::start_at(pipeline, FAN_OUT_DEPTH)
    }

    fn start_at(
        pipeline: Arc<Pipeline>,
        depth: usize,
    ) -> (Self, impl std::future::Future<Output = ()> + Send + 'static) {
        let (tx, rx) = tokio::sync::mpsc::channel(depth);
        let shared = Arc::new(FanShared::default());
        let task = Self::serve(pipeline, rx, shared.clone());
        (FanOutSink { tx, shared }, task)
    }

    async fn serve(
        pipeline: Arc<Pipeline>,
        mut rx: tokio::sync::mpsc::Receiver<FanItem>,
        shared: Arc<FanShared>,
    ) {
        use std::sync::atomic::Ordering::{Acquire, Release};
        let mut seen_overflows = 0u64;
        let mut last_beat = shared.beat.load(Acquire);
        let fan = |item: FanItem, seen: &mut u64| {
            if item.overflows > *seen {
                *seen = item.overflows;
                pipeline.desync_followers();
            }
            pipeline.fan_out(&item.wire, item.key, item.native, item.encoded);
        };
        loop {
            let wait = if shared.congested.load(Acquire) {
                CONGESTED_RECHECK
            } else {
                FAN_OUT_IDLE
            };
            tokio::select! {
                item = rx.recv() => match item {
                    Some(item) => {
                        fan(item, &mut seen_overflows);
                        while let Ok(item) = rx.try_recv() {
                            fan(item, &mut seen_overflows);
                        }
                    }
                    None => break,
                },
                () = tokio::time::sleep(wait) => {}
            }
            // A unit lost with nothing sent after it yet still desyncs.
            let overflows = shared.overflows.load(Acquire);
            if overflows > seen_overflows {
                seen_overflows = overflows;
                pipeline.desync_followers();
            }
            let beat = shared.beat.load(Acquire);
            if beat != last_beat {
                last_beat = beat;
                pipeline.beat();
            }
            shared
                .congested
                .store(pipeline.followers_congested(), Release);
        }
    }
}

impl crate::encode::stage::Followers for FanOutSink {
    fn congested(&self) -> bool {
        self.shared
            .congested
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn fan_out(&self, wire: &bytes::Bytes, key: bool, native: u64, encoded: u64) {
        use tokio::sync::mpsc::error::TrySendError;
        let item = FanItem {
            wire: wire.clone(),
            key,
            native,
            encoded,
            overflows: self.shared.overflows.load(Relaxed),
        };
        if let Err(TrySendError::Full(_)) = self.tx.try_send(item) {
            self.shared
                .overflows
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
    }

    fn beat(&self) {
        self.shared
            .beat
            .fetch_add(1, std::sync::atomic::Ordering::Release);
    }
}

impl CaptureOpens for Pipeline {
    fn capture_opens_again(&self) {
        Pipeline::capture_opens_again(self);
    }

    fn wait_teller(&self) -> WaitTeller {
        Pipeline::wait_teller(self)
    }
}

impl Pipeline {
    /// FR-135 R4b — what the FFmpeg pump's capture stage keeps of this
    /// pipeline: each reopen it runs clears the published capture and tells
    /// the followers what it waits for, as the pump's own opens do.
    #[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
    pub fn opens(&self) -> PipelineOpens {
        PipelineOpens(self.wait_teller())
    }

    /// #5337 — what `capture::stage::start` hands a pump back, unchanged. Where
    /// a stage runs, this pipeline knows from now on when that opens the capture
    /// again ([`PipelineInner::the_stage_opens_again`]). Every pump that puts its
    /// capture on a stage goes through here.
    #[cfg_attr(
        not(any(feature = "vp9-444", feature = "ffmpeg-encoder")),
        allow(dead_code)
    )]
    pub fn on_a_stage<C>(
        &self,
        started: (C, Option<crate::capture::stage::Stage>),
    ) -> (C, Option<crate::capture::stage::Stage>) {
        let reopens = started.1.as_ref().map(|stage| stage.reopening());
        self.inner.lock().unwrap().stage_reopens = reopens;
        started
    }
}

/// [`Pipeline::opens`]'s handle.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub struct PipelineOpens(WaitTeller);

impl CaptureOpens for PipelineOpens {
    fn capture_opens_again(&self) {
        let mut inner = self.0.inner.lock().unwrap();
        inner.capture_not_x = false;
        inner.opens_epoch = inner.opens_epoch.wrapping_add(1);
    }

    fn wait_teller(&self) -> WaitTeller {
        WaitTeller {
            inner: self.0.inner.clone(),
            runtime: self.0.runtime.clone(),
        }
    }
}

/// How far a session's input reaches at this moment. Off this task: it probes
/// the X server and reads `/proc`. `None` is the kill switch of FR-93 P1, which
/// tells nothing (P1a).
async fn how_far_input_reaches() -> Option<crate::input::reach::InputReach> {
    #[cfg(test)]
    if let Some(given) = notice_tests::given_answer() {
        return given;
    }
    tokio::task::spawn_blocking(crate::input::reach::told)
        .await
        .ok()
        .flatten()
}

/// #5337 — the answer the owner's pump asked for right after its open: it is told
/// to every session on the pipeline by now. One that may be the owner again is
/// left out, and each that joins later is asked for afresh ([`ask_for`]).
fn tell_reach(inner: &Arc<Mutex<PipelineInner>>, reach: crate::input::reach::InputReach) {
    let (told, due) = {
        let mut inner = inner.lock().unwrap();
        inner.reach_told = true;
        let mut told = inner.sessions();
        told.retain(|session| {
            Some(*session) == inner.owner || !inner.may_be_its_owner_again(*session)
        });
        for f in &mut inner.followers {
            f.reach_due &= !told.contains(&f.sink.session_id);
        }
        (told, inner.whom_to_ask_for())
    };
    for session in told {
        session_notices::input_reaches(session, &reach);
    }
    ask_for(inner, due);
}

/// #5337 — the device is asked how far the input of each of these followers
/// reaches ([`PipelineInner::whom_to_ask_for`]), and what it answers is told
/// where the follower still shares the picture. One that left meanwhile is told
/// by the next pump it is on.
fn ask_for(inner: &Arc<Mutex<PipelineInner>>, due: Vec<(bson::oid::ObjectId, bool)>) {
    for (session, may_be_the_owner) in due {
        let inner = inner.clone();
        let shares = move || inner.lock().unwrap().shares_with_a_viewer(session);
        tokio::spawn(async move {
            if may_be_the_owner {
                loop {
                    tokio::time::sleep(MAY_COME_BACK_FOR).await;
                    match shares() {
                        Some(true) => break,
                        Some(false) => {}
                        None => return,
                    }
                }
            }
            if let Some(reach) = how_far_input_reaches().await
                && shares().is_some()
            {
                session_notices::input_reaches(session, &reach);
            }
        });
    }
}

fn tell_waiting(
    inner: &Mutex<PipelineInner>,
    wait: crate::capture::OpenWait,
    runtime: &tokio::runtime::Handle,
) {
    let mut guard = inner.lock().unwrap();
    guard.notice = Some(OwnerNotice::Waiting {
        why: wait.why,
        until: std::time::Instant::now() + wait.gives_up_in,
    });
    // #5345 — nobody on this pipeline sees anything while the dialog asks. The
    // owner's own mark is its open's (`peer::media_waiting_hook`).
    if is_dialog(wait.why) {
        for f in &guard.followers {
            session_notices::asking(f.sink.session_id, true);
        }
    } else {
        guard.nobody_asks();
    }
    let targets: Vec<_> = guard
        .followers
        .iter()
        .map(|f| (f.sink.session_id, f.sink.control_dc.clone()))
        .collect();
    drop(guard);
    for (session, cdc) in targets {
        crate::peer::spawn_media_waiting_notice(runtime, session, cdc, wait);
    }
}

impl Drop for Pipeline {
    /// #5081 — the entry goes first, then the followers are told: each asks for
    /// the key again as it wakes, and finds it free or the next owner's.
    fn drop(&mut self) {
        if self.registered {
            // Identity-aware removal (rc.443): a stale-evicted owner's LATE
            // drop (the wedged driver call finally returning, or process
            // teardown) must not delete the entry a NEW owner registered
            // after the eviction — remove only if the entry is still ours.
            let mut reg = registry().lock().unwrap();
            if let Some(cur) = reg.get(&self.key)
                && Arc::ptr_eq(cur, &self.inner)
            {
                reg.remove(&self.key);
            }
        }
        let mut inner = self.inner.lock().unwrap();
        inner.closed = true;
        for f in inner.followers.drain(..) {
            f.detach(DetachReason::PipelineClosed);
        }
    }
}

// ─── Follower side ──────────────────────────────────────────────────────

/// Follower-held handle. Await [`FollowerGuard::detached`]; Drop (session
/// teardown aborts the media task) removes the follower from the pipeline.
pub struct FollowerGuard {
    inner: Arc<Mutex<PipelineInner>>,
    session_id: bson::oid::ObjectId,
    detach: Arc<DetachState>,
    /// #5081 — the channel this follower's chunker sends on, read after the
    /// release of a quiet owner ([`until_its_viewer_answers`]).
    video_bytes_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
}

impl FollowerGuard {
    /// Resolves when the pipeline closes or the spill gate evicts this
    /// viewer.
    ///
    /// #5077 — or when its owner has gone quiet: while it waits, the follower
    /// reads its owner every [`OWNER_WATCH_EVERY`] ([`release_a_quiet_owner`]).
    /// Before, only the owner's `Drop` let a follower go, or a new joiner that
    /// found the owner silent (never one that beats in its gate).
    pub async fn detached(&self) -> DetachReason {
        loop {
            // Armed before the reason is read, so a detach between the two
            // still wakes this wait.
            let notified = self.detach.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(r) = *self.detach.reason.lock().unwrap() {
                return r;
            }
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(OWNER_WATCH_EVERY) => {
                    release_a_quiet_owner(&self.inner, self.session_id);
                }
            }
        }
    }

    /// #5081 — [`Self::detached`], and then, before the session acts on it
    /// (re-joins, or runs a pump of its own), a wait while its own peer `pc`
    /// says its viewer cannot be served ([`a_pump_may_start`]). What both DC
    /// session dispatchers in `peer.rs` await: `Some` with the reason it left
    /// when it may act on it, `None` when its session ends here instead, with
    /// no join and no pump. Where a quiet owner was let go, the follower's own
    /// viewer may have died with the owner's, and that is waited for first
    /// ([`until_its_viewer_answers`]).
    pub async fn detached_for(&self, pc: &RTCPeerConnection) -> Option<DetachReason> {
        let left = self.detached().await;
        if self.detach.owner_was_quiet.load(Relaxed) {
            until_its_viewer_answers(pc, &self.video_bytes_dc, self.session_id).await;
        }
        until_a_pump_may_start(pc, self.session_id, left)
            .await
            .then_some(left)
    }
}

/// #5077 — `watcher`'s owner fanned out nothing for [`OWNER_QUIET_RELEASE`]
/// (counted from `watcher`'s join at the earliest): the pipeline is closed to
/// joins, its entry is taken out of the registry (only if it is still this
/// one), and every follower is let go with [`DetachReason::PipelineClosed`].
/// Each re-dispatches as after the owner's `Drop`, and the first registers a
/// pipeline of its own. The owner goes on alone: its gate no longer waits on
/// anyone, and its `Drop` leaves a newer owner's entry alone.
///
/// #5081 — an owner that has not fanned out yet ([`PipelineInner::fanned_out`])
/// is starting, not quiet: it registered before it detected its transport,
/// probed, and opened its capture and encoder, which a slow path (TURN over
/// 443 behind a corporate VPN) can hold past 4 s. Its followers let it go
/// only at [`OWNER_STARTUP_RELEASE`], 7 s (#5087 r1), with the room left for
/// a pump of their own before their viewers' 10 s stall.
///
/// Left alone:
/// - an owner that told its followers why it has no picture
///   (`rc:media-unavailable` or `rc:media-waiting`, kept until its next frame,
///   [`Pipeline::on_frame`], and its quiet is counted from that frame on): a
///   pump of their own would open the same capture, and on a portal host ask
///   its person a second time. A display that is off is told after 2 s of
///   quiet (`CaptureWait::QUIET_BEFORE_TELL` in `peer.rs`), inside this
///   release's 4 s. #5081 — only while the owner's own viewer may still see it
///   ([`a_notice_keeps_the_followers`]);
/// - a pipeline already closed (the owner's `Drop`, rc.443's eviction, or a
///   retire whose owner and followers go on).
///
/// #5081 — a read that finds a follower's queue full spills that follower
/// ([`DetachReason::Spilled`]) and lets nobody else go. Only
/// [`Pipeline::fan_out`] fills a follower's queue, so a queue still full after
/// the owner sent nothing for [`FOLLOWER_STUCK_SPILL`] took nothing in that
/// time: that follower is stuck, as [`Pipeline::followers_congested`] means
/// it. The owner's own gate cannot be left to tell: it reads no follower on a
/// pass its own full queue shuts (the send channel's term comes first in both
/// DC pumps, `peer.rs`), on the `dc_sink` path its loop waits on its own sink
/// before the gate, and a wedged owner reads nothing. Before, such a follower
/// held the release, so when the owner's viewer and a follower's viewer
/// vanished together, a healthy follower starved until the owner's session
/// ended.
///
/// After a spill, by a watch or by the owner's gate, the release waits
/// [`OWNER_WATCH_EVERY`] ([`PipelineInner::spilled_at_ms`]) at every
/// follower's watch: each reads on its own timer, so another follower's read
/// can land milliseconds after the spill. An owner that was gated on that
/// follower alone passes its gate and sends again within a pass or two, well
/// inside that wait, and keeps the rest. One that still sends nothing is let
/// go about 5 s after its last send at the latest.
///
/// The watch spills only while some follower still has room. With every
/// follower full (the owner's tab and its only follower's killed together, no
/// third viewer), a spill would serve nobody and start a pump for a viewer
/// that is gone: a capture and an encoder, and on a portal host without a
/// restore token a consent dialog that nobody answers. Such followers stay, as
/// before #5081, until the owner's gate spills them or their sessions end.
///
/// No lock is held across another: the pipeline's is let go before the
/// registry's is taken, and before a follower is told.
fn release_a_quiet_owner(inner: &Arc<Mutex<PipelineInner>>, watcher: bson::oid::ObjectId) {
    let mut guard = inner.lock().unwrap();
    if guard.closed {
        return;
    }
    // #5081 — where the owner told a notice, the state of its own peer.
    let mut told: Option<Option<RTCPeerConnectionState>> = None;
    if guard.notice.is_some() {
        let owner_peer = guard.owner_peer_state();
        if a_notice_keeps_the_followers(owner_peer) {
            return;
        }
        told = Some(owner_peer);
    }
    let Some(joined_ms) = guard
        .followers
        .iter()
        .find(|f| f.sink.session_id == watcher)
        .map(|f| f.joined_ms)
    else {
        return;
    };
    let now = now_ms();
    let quiet_ms = now.saturating_sub(guard.last_fan_out_ms.max(joined_ms));
    // #5081 — before its first fan-out the owner is starting (above).
    let quiet_limit = if guard.fanned_out {
        OWNER_QUIET_RELEASE
    } else {
        OWNER_STARTUP_RELEASE
    };
    if quiet_ms < quiet_limit.as_millis() as u64 {
        return;
    }
    if guard.followers.iter().any(|f| f.send_tx.capacity() == 0) {
        // Never true at today's constants: `quiet_ms` is at most `unsent_ms`,
        // and both limits are 4 s. It is kept so that a spill still waits the
        // stuck measure's own time if `OWNER_QUIET_RELEASE` is ever set below
        // `FOLLOWER_STUCK_SPILL`.
        let unsent_ms = now.saturating_sub(guard.last_fan_out_ms);
        if unsent_ms < FOLLOWER_STUCK_SPILL.as_millis() as u64 {
            return;
        }
        let (stuck, rest): (Vec<Follower>, Vec<Follower>) = std::mem::take(&mut guard.followers)
            .into_iter()
            .partition(|f| f.send_tx.capacity() == 0);
        if rest.is_empty() {
            // No follower has room: a spill would serve nobody (above).
            guard.followers = stuck;
            return;
        }
        guard.followers = rest;
        guard.spilled_at_ms = now;
        let owner = guard.owner;
        drop(guard);
        for f in stuck {
            tracing::warn!(
                session = %f.sink.session_id,
                ?owner,
                unsent_ms,
                "media_share: a follower's queue stayed full while its owner sent nothing - its viewer is \
                 gone or its path parked; spilling it to its own pump, and the owner's other viewers leave \
                 it at a later read if it still sends nothing (#5081)"
            );
            f.detach(DetachReason::Spilled);
        }
        return;
    }
    if now.saturating_sub(guard.spilled_at_ms) < OWNER_WATCH_EVERY.as_millis() as u64 {
        // A follower was just spilled: the owner has this long to send again
        // (above).
        return;
    }
    guard.closed = true;
    let released: Vec<Follower> = guard.followers.drain(..).collect();
    let owner = guard.owner;
    let silent_ms = now.saturating_sub(guard.last_beat_ms.load(Relaxed));
    let fanned_out = guard.fanned_out;
    drop(guard);
    registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|_, cur| !Arc::ptr_eq(cur, inner));
    tracing::warn!(
        ?owner,
        followers = released.len(),
        quiet_ms,
        silent_ms,
        fanned_out,
        told = told.is_some(),
        owner_peer = ?told.flatten(),
        "media_share: the owner pump sent nothing (gated on its own viewer's path, or wedged) - \
         its followers leave it and run a pipeline of their own (#5077)"
    );
    for f in released {
        f.detach_from_a_quiet_owner();
    }
}

/// #5081 — whether a notice the owner told (`rc:media-unavailable`,
/// `rc:media-waiting`) keeps its followers from leaving it while it sends
/// nothing ([`release_a_quiet_owner`]), given the state of the owner's own
/// peer connection (`None`: none watched; a watched peer that is gone reads
/// `Closed`, #5087 r1).
///
/// The notice keeps them because the owner's wait is theirs too: a pump of
/// their own would open the same capture, and on a portal host ask its person
/// a second time. That holds only while the owner's own viewer may still see
/// what it waits for. Once the owner's peer reads `Disconnected` (ICE's 5 s
/// without an answer), `Failed` or `Closed`, its viewer is gone, or out of
/// reach: gated on that viewer's dead path, the owner never captures the frame
/// that would clear its notice, and it held its followers until its session
/// ended (the session watchdog's 20 s of `Disconnected`, or `Failed`). Then
/// the notice no longer keeps them, and the quiet release applies as to any
/// owner that sends nothing. An owner whose peer is still arriving or
/// connected, or that watches none, keeps them as before.
///
/// The cost, where the owner's viewer only dropped out for 5 s or more while
/// the owner waits: its followers run a pipeline of their own, one more
/// capture and encoder, and on a portal host without a restore token a second
/// request to its person. #5077 took the same cost for an owner that sends
/// nothing with no notice told.
fn a_notice_keeps_the_followers(owner_peer: Option<RTCPeerConnectionState>) -> bool {
    !matches!(
        owner_peer,
        Some(
            RTCPeerConnectionState::Disconnected
                | RTCPeerConnectionState::Failed
                | RTCPeerConnectionState::Closed
        )
    )
}

/// #5081 — whether a session that has left a shared pipeline (spilled, or let
/// go when its pipeline closed) may re-dispatch now (join a pipeline, or run a
/// pump of its own), given the state of its own peer connection.
///
/// A follower spilled as stuck is one whose viewer is probably gone: its queue
/// stayed full for [`FOLLOWER_STUCK_SPILL`], and a viewer that is gone has its
/// peer read `Disconnected` by then, or within [`SPILL_PEER_GRACE`] of it
/// (ICE's 5 s after the viewer's last packet). A pump of its own is a capture
/// and an encoder until its session ends, and on a portal host without a
/// restore token a consent dialog that nobody answers; one that re-dispatches
/// after its pipeline closed can become a new owner the same way. So it waits
/// while its peer reads:
/// - `Disconnected`: it may come back, and then it re-dispatches. If not, the
///   session watchdog ends the session (`DISCONNECTED_GRACE` in `peer.rs`),
///   and its teardown aborts the wait with the media task;
/// - `Failed`: its session is ending, and the teardown aborts the wait;
/// - `Closed`: it never comes back, and the session ends there
///   ([`until_a_pump_may_start`], #5087 r1).
///
/// A peer still arriving (`New`, `Connecting`) or `Connected` goes on: at once
/// after its pipeline closed, and after [`SPILL_PEER_GRACE`] after a spill. A
/// follower whose path is slow but alive gets the pump of its own that a
/// spill is for. The peer connection's state, not the video channel's: a data
/// channel reads `Open` on a dead path until SCTP gives up.
pub fn a_pump_may_start(state: RTCPeerConnectionState) -> bool {
    match state {
        RTCPeerConnectionState::Disconnected
        | RTCPeerConnectionState::Failed
        | RTCPeerConnectionState::Closed => false,
        RTCPeerConnectionState::Unspecified
        | RTCPeerConnectionState::New
        | RTCPeerConnectionState::Connecting
        | RTCPeerConnectionState::Connected => true,
    }
}

/// #5081 — how often a session that left its pipeline while its peer
/// connection was down reads that connection again.
const PUMP_RECHECK: Duration = Duration::from_millis(250);

/// #5087 r1 — how long a spilled follower whose peer still reads `Connected`
/// reads it on before it runs a pump of its own. A spill comes
/// [`FOLLOWER_STUCK_SPILL`] at the earliest after the viewer's last packet:
/// the queue has to stay full at every read for 4 s, and a viewer that still
/// answers drains it. With moving content the chunker parks within a second
/// of the viewer's end, once SCTP's 128 KiB pending queue fills
/// (`crates/vendored/webrtc-sctp/src/queue/pending_queue.rs:26`), so the
/// spill comes 4 to 5 s after it. ICE reads `Disconnected` 5 s after the last
/// packet it received from the viewer (`DEFAULT_DISCONNECTED_TIMEOUT`,
/// `crates/vendored/webrtc-ice/src/agent/agent_internal.rs:796-799`), on a
/// check loop that ticks every 200 ms in every state, connected too
/// (`DEFAULT_CHECK_INTERVAL`, `:354`; the keepalive interval only lowers
/// it): at most 5.2 s after the viewer's end, so up to 1.2 s after a spill,
/// while the peer still reads `Connected`. 2 s covers that, with room for the
/// state's hand-off to the peer connection under load. The cost: a follower
/// whose path is slow but alive gets its pump 2 s later, inside its viewer's
/// 10 s stall.
const SPILL_PEER_GRACE: Duration = Duration::from_secs(2);

/// #5081 — wait until `session`, which has left its shared pipeline, may
/// re-dispatch ([`a_pump_may_start`]), reading its peer every
/// [`PUMP_RECHECK`]. The wait holds no lock and opens nothing. The session's
/// teardown aborts it with the media task, and closes the peer. `true`: the
/// session goes on.
///
/// #5087 r1 — a spilled follower reads its peer for [`SPILL_PEER_GRACE`]
/// while it still reads `Connected`, and a peer that falls in that time holds
/// it as any down peer does. A follower let go as its pipeline closed goes on
/// at once. A peer that reads `Closed` never comes back: `false`, and the
/// session ends there, with no pump and no join, and reads its peer no more.
async fn until_a_pump_may_start(
    pc: &RTCPeerConnection,
    session: bson::oid::ObjectId,
    left: DetachReason,
) -> bool {
    until_a_pump_may_start_reading(|| pc.connection_state(), session, left).await
}

/// [`until_a_pump_may_start`], reading the peer's state from `read`.
async fn until_a_pump_may_start_reading(
    read: impl Fn() -> RTCPeerConnectionState,
    session: bson::oid::ObjectId,
    left: DetachReason,
) -> bool {
    let left_at = tokio::time::Instant::now();
    let mut waited: Option<tokio::time::Instant> = None;
    loop {
        let state = read();
        if state == RTCPeerConnectionState::Closed {
            tracing::info!(
                %session,
                ?left,
                "media_share: the session left its shared pipeline and its peer connection is \
                 closed - it ends here, with no pump of its own (#5087)"
            );
            return false;
        }
        if a_pump_may_start(state) {
            if let Some(since) = waited {
                tracing::info!(
                    %session,
                    ?state,
                    ?left,
                    waited_ms = since.elapsed().as_millis() as u64,
                    "media_share: the peer connection is back; the session re-dispatches (#5081)"
                );
                return true;
            }
            if left != DetachReason::Spilled {
                return true;
            }
            if left_at.elapsed() >= SPILL_PEER_GRACE {
                tracing::info!(
                    %session,
                    ?state,
                    grace_ms = SPILL_PEER_GRACE.as_millis() as u64,
                    "media_share: a spilled follower's peer connection stayed up through the grace - \
                     its path is slow but alive, and it runs a pump of its own (#5087)"
                );
                return true;
            }
            tokio::time::sleep(PUMP_RECHECK).await;
            continue;
        }
        if waited.is_none() {
            tracing::info!(
                %session,
                ?state,
                ?left,
                "media_share: the session left its shared pipeline while its peer connection is \
                 down - no pump of its own (no capture, no encoder) until it is connected again (#5081)"
            );
            waited = Some(tokio::time::Instant::now());
        }
        tokio::time::sleep(PUMP_RECHECK).await;
    }
}

/// #5081 — a follower let go as its quiet owner was: wait while its own viewer
/// may have died with the owner's. The owner sent nothing for
/// [`OWNER_QUIET_RELEASE`], so a viewer that lives has acknowledged everything
/// it was sent, and one killed with the owner's leaves its last frames
/// unacknowledged. Its peer reads `Connected` on until ICE's 5 s are over, up
/// to 1.2 s after the release, so without this the session ran a pump of its
/// own for a viewer that is gone (field 2026-12-26).
///
/// It reads the peer and the bytes `video-bytes` still owes every
/// [`PUMP_RECHECK`], for a spill's [`SPILL_PEER_GRACE`] at the most, and ends:
/// - at a reading with no byte owed, or with fewer than the one before: only
///   the viewer's acknowledgement takes a byte off
///   (`crates/vendored/webrtc-sctp/src/stream/mod.rs`, `on_buffer_released`).
///   More than before is no answer: the chunker finishes the frame it was
///   sending at the detach;
/// - at a peer that is down, which [`until_a_pump_may_start`] then holds.
///
/// Only the release of a quiet owner waits here. An owner that ended, or was
/// evicted, may have sent a moment ago, and a healthy viewer then still owes
/// its last frame. Not caught: a viewer that died during the quiet itself
/// owes nothing, and its session runs a pump until ICE reads it down.
async fn until_its_viewer_answers(
    pc: &RTCPeerConnection,
    video_bytes_dc: &tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>,
    session: bson::oid::ObjectId,
) {
    let unanswered = || async {
        let dc = video_bytes_dc.lock().await.clone();
        match dc {
            // Readable while a send is parked on the channel (#3716).
            Some(dc) => dc.buffered_amount().await,
            None => 0,
        }
    };
    until_its_viewer_answers_reading(|| pc.connection_state(), unanswered, session).await;
}

/// [`until_its_viewer_answers`], reading the peer's state from `peer` and the
/// bytes its viewer has not acknowledged from `unanswered`.
async fn until_its_viewer_answers_reading<F: std::future::Future<Output = usize>>(
    peer: impl Fn() -> RTCPeerConnectionState,
    unanswered: impl Fn() -> F,
    session: bson::oid::ObjectId,
) {
    let from = tokio::time::Instant::now();
    let first = unanswered().await;
    let (mut before, mut now) = (first, first);
    while now > 0 && now >= before && a_pump_may_start(peer()) && from.elapsed() < SPILL_PEER_GRACE
    {
        tokio::time::sleep(PUMP_RECHECK).await;
        before = now;
        now = unanswered().await;
    }
    if first > 0 {
        tracing::info!(
            %session,
            unacknowledged = first,
            unacknowledged_now = now,
            state = ?peer(),
            waited_ms = from.elapsed().as_millis() as u64,
            "media_share: the session's quiet owner was let go while its own viewer had not \
             acknowledged everything - it waited for an answer before it goes on (#5081)"
        );
    }
}

impl Drop for FollowerGuard {
    fn drop(&mut self) {
        let mut inner = self.inner.lock().unwrap();
        inner
            .followers
            .retain(|f| f.sink.session_id != self.session_id);
    }
}

/// #3918 — the `rc:video-info` field that names the capture arm, spelled as
/// `peer::video_info_payload` writes it (a test reads that fn's source).
const CAPTURE_ARM: &str = "capture_arm";

/// #3918 — whether an `rc:video-info` payload names a capture arm that does
/// not read an X server ([`crate::capture::CaptureArm::reads_an_x_server`]).
/// Fails closed: `x11`, a spelling this build does not know, a payload
/// without the field and one that is not JSON all answer `false`.
fn names_a_capture_off_x(payload: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(payload)
        .ok()
        .and_then(|v| {
            v.get(CAPTURE_ARM)
                .and_then(serde_json::Value::as_str)
                .and_then(crate::capture::CaptureArm::from_wire)
        })
        .is_some_and(|arm| !arm.reads_an_x_server())
}

/// Join `key`'s pipeline as a follower. `None` when sharing is off, no
/// pipeline owns the key, or the pipeline is closing. On success the
/// follower's DC chunker task is running, a pipeline IDR is requested, and
/// the last `rc:video-info` (if any) is replayed to this viewer, as is the
/// owner's `rc:media-unavailable` (#3260) or `rc:media-waiting` (#3423).
pub fn try_join(
    key: PipelineKey,
    sink: FollowerSink,
    capture_fps_hint: u32,
) -> Option<FollowerGuard> {
    if !sharing_enabled() {
        return None;
    }
    let inner = registry().lock().unwrap().get(&key)?.clone();
    let mut guard = inner.lock().unwrap();
    if guard.closed {
        return None;
    }
    // rc.443 — stale-owner eviction. An owner whose pump task is wedged
    // (field: av1_qsv driver hang inside the inline-blocking encode) never
    // drops its `Pipeline`, so the entry outlives the session and every
    // joiner becomes a follower of a corpse. A silent beat for
    // `PIPELINE_STALE` can only mean that wedge (a healthy loop beats every
    // few ms); evict the entry and refuse the join — the caller then runs
    // its own pump, which registers freshly as the new owner.
    // #5081 — in the order of the owner's own end (`Drop for Pipeline`): the
    // entry goes, and only then are the followers told. One that woke before
    // could ask for the key `CLAIM_TRIES` times while this closed pipeline
    // still held it, and run a pump of its own beside the next owner's. The
    // two locks are taken one after the other, neither inside the other (their
    // order: `registry`).
    // #5345 — an owner that waits for the person at the screen is no corpse. Its
    // own page, loaded again, takes the wait over as before: the old session is
    // about to end, and an answer that went to it would be asked for again.
    let silent_ms = now_ms().saturating_sub(guard.last_beat_ms.load(Relaxed));
    let waits = guard.waits_for_the_person() && !guard.may_be_its_owner_again(sink.session_id);
    if silent_ms > PIPELINE_STALE.as_millis() as u64 && !waits {
        guard.closed = true;
        let left: Vec<Follower> = guard.followers.drain(..).collect();
        drop(guard);
        // Used as it is when poisoned: the followers are told after it.
        let mut reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cur) = reg.get(&key)
            && Arc::ptr_eq(cur, &inner)
        {
            reg.remove(&key);
        }
        drop(reg);
        tracing::warn!(
            ?key,
            silent_ms,
            "media_share: evicted stale pipeline (owner pump silent — wedged encode?); joiner will own a fresh one"
        );
        for f in left {
            f.detach(DetachReason::PipelineClosed);
        }
        return None;
    }
    // #3918 — an owner that is beating and is marked as having no picture
    // of this device's virtual desktop (open at an X server exit, or refused
    // while the desktop was down) shares nothing a new viewer should follow
    // while its capture may read the desktop's X server: the arm it
    // published is `x11`, or none is known (`capture_not_x`, which fails
    // closed). An owner silent past `PIPELINE_STALE` was evicted above,
    // marked or not, as on master: its followers re-dispatch. A capture
    // known to be off X (DRM, the portal, mutter) takes
    // joiners, marked owner or not, as on master. The pipeline is closed to
    // joins and its entry removed, as `retire_all` leaves one: the owner and
    // its followers go on, and the caller runs a pump of its own, which
    // registers under the key. The marks are kept only on Linux with
    // `enigo-input` (`input::mark_no_picture`): a build without it has no
    // input of the desktop to protect and keeps the supervisor's two
    // retires, and `full` and `full-hw` carry the feature. Off Linux nothing
    // changes. `ROOMLERD_INPUT_X11_FOLLOW=0` turns this reader off with the
    // arbiter's (`input::has_no_picture`): every pipeline takes joiners, as
    // before #3918. The registry is used as it is when poisoned, as
    // `retire_all` uses it.
    if guard.owner.is_some_and(crate::input::has_no_picture) && !guard.capture_not_x {
        guard.closed = true;
        drop(guard);
        let mut reg = registry()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cur) = reg.get(&key)
            && Arc::ptr_eq(cur, &inner)
        {
            reg.remove(&key);
        }
        drop(reg);
        tracing::info!(
            ?key,
            "media_share: the pipeline's owner is marked as having no picture of the virtual \
             desktop, and its capture may read the desktop's X server — a new viewer runs its own \
             pipeline (#3918)"
        );
        return None;
    }
    let session_id = sink.session_id;
    crate::session_given::counts_from_now(session_id); // #5345 — as for an owner.
    let (send_tx, send_rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(FOLLOWER_SEND_DEPTH);
    let detach = Arc::new(DetachState {
        notify: tokio::sync::Notify::new(),
        reason: Mutex::new(None),
        owner_was_quiet: AtomicBool::new(false),
    });
    let video_bytes_dc = sink.video_bytes_dc.clone();
    spawn_follower_chunker(
        session_id,
        sink.video_bytes_dc.clone(),
        send_rx,
        sink.chunk_framing,
        detach.clone(),
    );
    // Replay the badge so the joiner's stats chip is honest immediately.
    if let Some(info) = guard.video_info.clone() {
        let cdc = sink.control_dc.clone();
        tokio::spawn(async move {
            if let Some(dc) = cdc.lock().await.clone() {
                let _ = dc.send_text(info).await;
            }
        });
    }
    // #3260 — and, when the owner's capture has no picture, why. Read under
    // the same lock as the push below, so an owner telling its followers at
    // this moment tells this one either way, and only once. #3423 — a wait
    // is told with the time it has left; one past its deadline is not told.
    let notice = match guard.notice.clone() {
        Some(OwnerNotice::Waiting { why, until }) => until
            .checked_duration_since(std::time::Instant::now())
            .filter(|left| !left.is_zero())
            .map(|gives_up_in| JoinNotice::Waiting(crate::capture::OpenWait { gives_up_in, why })),
        Some(OwnerNotice::Unavailable(reason)) => Some(JoinNotice::Unavailable(reason)),
        None => None,
    }
    .map(|tells| (tells, sink.control_dc.clone()));
    // #5345 — under this lock: the picture that ends the dialog takes the mark
    // with it, whichever of the two comes first. Where the pump is still opening
    // and has told nothing, a mark this session brought along stands.
    let dialog = matches!(&notice, Some((JoinNotice::Waiting(wait), _)) if is_dialog(wait.why));
    if notice.is_some() || guard.opened.is_some() {
        session_notices::asking(session_id, dialog);
    }
    // #5337 — and what is due at the screen. Not known yet: told with the owner.
    let arm = guard.opened.flatten();
    // #5345 — a pump that runs shows this viewer the picture from the push on.
    if guard.opened.is_some() {
        crate::session_given::note(session_id, "a picture that runs");
    }
    guard.followers.push(Follower {
        sink,
        send_tx,
        joined_ms: now_ms(),
        full_since_ms: None,
        synced: false,
        reach_due: true,
        viewer_rate: ViewerRateController::new(capture_fps_hint.max(1)),
        divisor: 1,
        cap: None,
        spill_strikes: 0,
        detach: detach.clone(),
    });
    // The joiner needs an IDR before anything it receives decodes.
    guard.kf_needed = true;
    let owner = guard.owner;
    let due = guard.whom_to_ask_for();
    drop(guard);
    tracing::info!(%session_id, ?key, "media_share: joined shared encoder pipeline as follower");
    // #5009 review m3 — the joiner's plan names what its leader runs.
    if let Some(owner) = owner {
        crate::media_plan::follow_leader(session_id, owner);
    }
    session_notices::sees_a_picture_of(session_id, arm);
    ask_for(&inner, due);
    match notice {
        Some((JoinNotice::Unavailable(reason), cdc)) => {
            crate::peer::spawn_capture_unavailable_notice(session_id, cdc, reason);
        }
        Some((JoinNotice::Waiting(wait), cdc)) => {
            let runtime = tokio::runtime::Handle::current();
            crate::peer::spawn_media_waiting_notice(&runtime, session_id, cdc, wait);
        }
        None => {}
    }
    Some(FollowerGuard {
        inner,
        session_id,
        detach,
        video_bytes_dc,
    })
}

/// #5081 — what a session runs on ([`join_or_own`]).
pub enum Entered {
    /// Another session's pipeline. It opens no capture and no encoder.
    Follower(FollowerGuard),
    /// A pipeline of its own, for its own pump. It is there before the pump
    /// opens anything, so a session of the same profile that comes meanwhile
    /// joins it. The pump holds it for as long as it runs: however the pump
    /// ends (a return, its session's end during an open, a panic), its `Drop`
    /// lets who joined go at once.
    Owner(Pipeline),
}

/// #5081 — how often a session that found no pipeline to join, and lost the
/// key to another session right after, asks again. Once is enough where the
/// other one's pipeline takes joiners. The bound is for one that does not (it
/// is closed, and its entry goes a moment later): then the session runs a
/// standalone pump, as every such session did before.
const CLAIM_TRIES: usize = 3;

/// #5081 — how both DC session dispatchers in `peer.rs` enter `key`: `session`
/// joins the pipeline that is there ([`try_join`], with every check a join
/// makes), or owns a new one from here on. Before, a session whose join found
/// nothing started its pump, and the pump registered the pipeline: libvpx's
/// only once its capture was open and its transport detected, up to 3 s later.
/// Two followers let go together (3 of 3 in the field), or two viewers who
/// connected within that time, each found nothing and ran a capture and an
/// encoder of its own until its session ended.
///
/// With sharing off nobody joins, and each session runs its own pump.
pub fn join_or_own(
    key: PipelineKey,
    session: bson::oid::ObjectId,
    sink: impl Fn() -> FollowerSink,
    capture_fps_hint: u32,
) -> Entered {
    join_or_own_with(
        sharing_enabled(),
        key,
        session,
        sink,
        capture_fps_hint,
        || {},
    )
}

/// [`join_or_own`], with the switch given, and `refused` called between a
/// refused join and the claim.
fn join_or_own_with(
    sharing: bool,
    key: PipelineKey,
    session: bson::oid::ObjectId,
    sink: impl Fn() -> FollowerSink,
    capture_fps_hint: u32,
    mut refused: impl FnMut(),
) -> Entered {
    if sharing {
        for _ in 0..CLAIM_TRIES {
            if let Some(guard) = try_join(key, sink(), capture_fps_hint) {
                return Entered::Follower(guard);
            }
            refused();
            if let Some(pipeline) = Pipeline::claim(key, session) {
                return Entered::Owner(pipeline);
            }
            tracing::debug!(
                ?key,
                %session,
                "media_share: another session took the key first - asking to join it (#5081)"
            );
        }
    }
    Entered::Owner(Pipeline::register(key, session))
}

/// #3671 — the X server that every registered pipeline's capture was opened
/// on has gone. The virtual desktop's supervisor calls this where it tells
/// the open sessions, and again once a restarted desktop is up. Each pipeline
/// is closed to joins and its entry removed, so the next session of a profile
/// runs a pump of its own on the server that answers now. It no longer
/// follows a capture of the old server (that capture's last frame, then
/// keepalives of it) or an open refused while the desktop was down. The
/// owners and their followers stay as they are: the supervisor tells those
/// sessions to reconnect, and a detach would send a follower back into an
/// open that is refused while the desktop is down, which registers a
/// `NoopCapture` owner under the same key. A retired owner's `Drop` leaves a
/// newer owner's entry alone, because it is identity-aware. Retired
/// pipelines no longer count against the spill budget (`MAX_PIPELINES`);
/// they end with their sessions.
///
/// No lock is held across another. The spill gate takes the registry while
/// it holds a pipeline (`pipeline_count()` under `inner`, in the owner's
/// floor merge), so the entries are taken out under the registry's lock and
/// each pipeline is closed after that lock is released. A joiner that
/// fetched a pipeline before it was taken out reads `closed` under the
/// pipeline's lock, so it is refused once this returns. A poisoned lock is
/// used as it is: the caller is the supervisor's thread, which must not
/// panic. Returns how many pipelines were retired.
#[cfg(target_os = "linux")]
pub(crate) fn retire_all() -> usize {
    let retired: Vec<_> = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
        .map(|(_, inner)| inner)
        .collect();
    for inner in &retired {
        inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed = true;
    }
    if !retired.is_empty() {
        tracing::info!(
            pipelines = retired.len(),
            "media_share: retired the shared pipelines of the desktop's old X server; the next session of each profile runs its own"
        );
    }
    retired.len()
}

/// #5009 review m3 — the sessions that follow `owner`'s pipelines, so that a
/// refusal of the owner's `encode_stage` reaches their plans
/// (`media_plan::path_refused`). No lock is held across another: the
/// pipelines are taken out of the registry's lock first, as in
/// [`replay_video_info`].
pub(crate) fn followers_of(owner: bson::oid::ObjectId) -> Vec<bson::oid::ObjectId> {
    let pipelines: Vec<Arc<Mutex<PipelineInner>>> = registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    let mut followers = Vec::new();
    for inner in pipelines {
        let guard = inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.owner == Some(owner) {
            followers.extend(guard.followers.iter().map(|f| f.sink.session_id));
        }
    }
    followers
}

/// P6/P5 field fix (2026-08-05) — a follower's control DC just opened.
///
/// `try_join` replays the owner's last `rc:video-info` at JOIN time, but a
/// follower registers during `AgentPeer::new`, before any data channel
/// exists — the replay found an empty stash and was dropped, so a
/// follower's badge fell back to the selection-derived label and never
/// showed `shared ×N`. Re-send it now that the DC is live. No-op when the
/// session isn't a follower or the owner hasn't published yet.
pub fn replay_video_info(session: bson::oid::ObjectId) {
    let pipelines: Vec<Arc<Mutex<PipelineInner>>> =
        registry().lock().unwrap().values().cloned().collect();
    for inner in pipelines {
        let guard = inner.lock().unwrap();
        let Some(info) = guard.video_info.clone() else {
            continue;
        };
        let Some(f) = guard
            .followers
            .iter()
            .find(|f| f.sink.session_id == session)
        else {
            continue;
        };
        let cdc = f.sink.control_dc.clone();
        drop(guard);
        tokio::spawn(async move {
            if let Some(dc) = cdc.lock().await.clone() {
                let _ = dc.send_text(info).await;
            }
        });
        return;
    }
}

/// A follower's `video-bytes` DC just opened.
///
/// The join forces a pipeline IDR the instant the follower registers (during
/// `AgentPeer::new`, ~33 ms after `try_join`), but this video DC finishes
/// negotiating hundreds of ms later — and [`spawn_follower_chunker`] DROPS
/// anything that arrives while the DC is `None`/`!Open`. So that join-IDR is
/// lost, yet [`Pipeline::fan_out`] already flipped the follower to `synced`
/// when it queued it: the follower then receives only deltas it cannot
/// decode — a BLACK SCREEN until the next natural keyframe. Now that the DC
/// is live, reset the follower to unsynced and request a fresh IDR so it
/// re-syncs onto a keyframe the chunker will actually deliver. No-op when the
/// session is a leader (not in any pipeline's follower list) — mirrors
/// [`replay_video_info`], which handles the same race for the control DC.
pub fn resync_follower(session: bson::oid::ObjectId) {
    let pipelines: Vec<Arc<Mutex<PipelineInner>>> =
        registry().lock().unwrap().values().cloned().collect();
    for inner in pipelines {
        let mut guard = inner.lock().unwrap();
        let found = guard.followers.iter_mut().any(|f| {
            if f.sink.session_id == session {
                f.synced = false;
                true
            } else {
                false
            }
        });
        if found {
            guard.kf_needed = true;
            tracing::info!(
                %session,
                "media_share: follower video DC live — re-syncing onto a fresh IDR (join-IDR was dropped pre-open)"
            );
            return;
        }
    }
}

/// The follower's DC send task — the same 16 KiB chunk discipline as the
/// owner pumps' send tasks (single consumer per DC keeps chunk order for
/// the browser reassembler).
///
/// #5081 — it stops at the follower's detach (`detach`), between frames: its
/// session re-dispatches, and a pump of its own (or another pipeline's
/// chunker) sends on the same channel. Before, it drained up to
/// [`FOLLOWER_SEND_DEPTH`] queued frames of the pipeline it left beside them,
/// two streams on one channel. A frame it is already sending is finished: cut
/// mid-frame, the viewer's reassembler would read the next stream's bytes as
/// the rest of it.
fn spawn_follower_chunker(
    session_id: bson::oid::ObjectId,
    video_bytes_dc: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    mut rx: tokio::sync::mpsc::Receiver<bytes::Bytes>,
    chunk_framing: bool,
    detach: Arc<DetachState>,
) {
    tokio::spawn(async move {
        const SCTP_CHUNK_SIZE: usize = 16 * 1024;
        // Per-follower frame sequence, exactly like the owner's send task:
        // the browser reassembler compares it for equality only, so a
        // follower's numbering being independent of the owner's is fine.
        let mut frame_seq: u32 = 0;
        while let Some(wire) = rx.recv().await {
            let Some(dc) = video_bytes_dc.lock().await.clone() else {
                continue;
            };
            if dc.ready_state()
                != webrtc::data_channel::data_channel_state::RTCDataChannelState::Open
            {
                continue;
            }
            // #5081 — read last, after any wait for the channel above.
            let detached = *detach.reason.lock().unwrap();
            if let Some(reason) = detached {
                tracing::debug!(
                    session = %session_id,
                    ?reason,
                    "media_share follower: detached - its chunker sends no more of the pipeline it left (#5081)"
                );
                break;
            }
            let total = wire.len();
            let chunk_count = total.div_ceil(SCTP_CHUNK_SIZE).max(1) as u16;
            let mut chunk_idx: u16 = 0;
            frame_seq = frame_seq.wrapping_add(1);
            let mut off = 0usize;
            while off < total {
                let end = (off + SCTP_CHUNK_SIZE).min(total);
                // MUST match the owner's send task (`media_pump_ffmpeg_dc`):
                // apply the FR-17 8-byte chunk header when this follower
                // negotiated it, or send raw slices when it did not. Sending
                // raw slices to a chunk-framing browser hands it a chunk
                // header parsed from AV1 payload — undecodable, a black screen.
                let res = if chunk_framing {
                    let framed = crate::peer::chunk_framed(
                        frame_seq,
                        chunk_idx,
                        chunk_count,
                        &wire.slice(off..end),
                    );
                    dc.send(&bytes::Bytes::from(framed)).await
                } else {
                    dc.send(&wire.slice(off..end)).await
                };
                if let Err(e) = res {
                    tracing::debug!(session = %session_id, %e, "media_share follower: DC send failed");
                    break;
                }
                off = end;
                chunk_idx = chunk_idx.wrapping_add(1);
            }
        }
        tracing::debug!(session = %session_id, "media_share follower chunker exiting");
    });
}

// ─── Pure helpers ───────────────────────────────────────────────────────

/// The smaller (more conservative) of two resolution dials by target area;
/// `Native` imposes no constraint.
fn smaller_target(a: TargetResolution, b: TargetResolution) -> TargetResolution {
    match (a, b) {
        (TargetResolution::Native, other) => other,
        (me, TargetResolution::Native) => me,
        (
            TargetResolution::Fixed {
                width: aw,
                height: ah,
            },
            TargetResolution::Fixed {
                width: bw,
                height: bh,
            },
        ) => {
            if (bw as u64 * bh as u64) < (aw as u64 * ah as u64) {
                TargetResolution::Fixed {
                    width: bw,
                    height: bh,
                }
            } else {
                TargetResolution::Fixed {
                    width: aw,
                    height: ah,
                }
            }
        }
    }
}

/// Whether `hi` deviates from `lo` by at least `ratio`× (divisor space:
/// divisor 1 vs 4 = a 4× fps gap).
fn ratio_qualifies(lo: u32, hi: u32, ratio: u32) -> bool {
    hi >= lo.max(1).saturating_mul(ratio)
}

/// The registry (and its `pipeline_count()` spill-budget input) is
/// process-global, and cargo runs tests concurrently — a sibling test's live
/// pipeline would flip the budget gate mid-test. Every registry-touching test
/// holds this, in this module and elsewhere in the crate (FR-93 P6c's
/// `peer.rs` test builds a pipeline too). `unwrap_or_else(into_inner)`
/// un-poisons after a failed test so the rest still report their own results.
#[cfg(test)]
pub(crate) fn test_serial() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|p| p.into_inner())
}

/// #5081 — who owns `key`'s pipeline and who follows it, for a test of the
/// dispatchers in `peer.rs`; `None`: nobody has the key.
#[cfg(all(
    test,
    target_os = "linux",
    feature = "vp9-444",
    not(feature = "scrap-capture")
))]
pub(crate) fn who_shares(
    key: PipelineKey,
) -> Option<(Option<bson::oid::ObjectId>, Vec<bson::oid::ObjectId>)> {
    let inner = registry().lock().unwrap().get(&key).cloned()?;
    let guard = inner.lock().unwrap();
    let followers = guard.followers.iter().map(|f| f.sink.session_id).collect();
    Some((guard.owner, followers))
}

/// #5081 — the peers of these tests, for the ones in `peer/one_pump_tests.rs`.
#[cfg(all(
    test,
    target_os = "linux",
    feature = "vp9-444",
    not(feature = "scrap-capture")
))]
pub(crate) use tests::{lone_peer, viewer_channel};

/// #3671, #3918 — whether a new viewer joins `key`'s pipeline now, for a
/// test of the desktop's hooks outside this module: [`try_join`] itself, for
/// a viewer of its own that leaves at once, on a runtime of its own (a join
/// spawns the follower's sender). A refusal closes the pipeline to joins, as
/// it does for a real viewer.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn takes_joiners(key: PipelineKey) -> bool {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for one join");
    rt.block_on(async { try_join(key, tests::sink(bson::oid::ObjectId::new()), 60).is_some() })
}

#[cfg(test)]
// The SERIAL guard is deliberately held across awaits: it serializes whole
// tests against the process-global registry, and every await inside is a
// local Notify (no cross-test lock dependency → no deadlock).
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use bson::oid::ObjectId;

    use super::test_serial as serial;

    pub(super) fn sink(session: ObjectId) -> FollowerSink {
        FollowerSink {
            session_id: session,
            video_bytes_dc: Arc::new(tokio::sync::Mutex::new(None)),
            control_dc: Arc::new(tokio::sync::Mutex::new(None)),
            keyframe_requested: Arc::new(AtomicBool::new(false)),
            target_resolution: Arc::new(Mutex::new(TargetResolution::Native)),
            quality_state: Arc::new(AtomicU8::new(2)),
            viewer_report: Arc::new(crate::encode::viewer_rate::ViewerFeedback::new()),
            priority: Arc::new(AtomicU8::new(1)),
            capture_native_dims: Arc::new(AtomicU64::new(0)),
            encoded_dims: Arc::new(AtomicU64::new(0)),
            chunk_framing: false,
        }
    }

    /// #5009 review m3 — a follower's plan names what its leader runs: a
    /// follower whose keys put `encode_stage` in its `new` takes its leader's
    /// refusal, whether the leader was refused before the join or after it
    /// (FFmpeg's switch comes well after its pipeline's registration), and a
    /// leader whose plan never named the stage reads `leader_off`. A follower
    /// of a leader that names it keeps it. Before it, a follower of a refused
    /// leader named a stage it never got.
    #[tokio::test]
    async fn a_followers_plan_names_what_its_leader_runs() {
        use crate::media_paths::{MediaPath, parse, resolve};
        let _s = serial();
        let on = resolve(
            &parse(None),
            &parse(Some("capture_wait,capture_stage,dc_sink,encode_stage")),
        );
        let off = resolve(&parse(None), &parse(None));
        assert!(on.is_new(MediaPath::EncodeStage) && !off.is_new(MediaPath::EncodeStage));
        let end = tokio_util::sync::CancellationToken::new();
        let plan = |paths: &crate::media_paths::MediaPaths| {
            let id = ObjectId::new();
            crate::media_plan::start(
                id,
                Some("data-channel-h264"),
                "h264",
                Arc::new(tokio::sync::Mutex::new(None)),
                end.clone(),
                paths,
            );
            assert!(crate::media_plan::m6_probe::read(id).is_some(), "a plan");
            id
        };
        let names = |id| {
            let p = crate::media_plan::m6_probe::take(id).expect("a plan");
            (p.new.contains(&"encode_stage"), p.refused)
        };
        let refused = |why: &str| (false, vec![format!("encode_stage:{why}")]);

        // The leader refused, then the follower joins.
        let (leader, follower) = (plan(&on), plan(&on));
        let key = PipelineKey::FfmpegDc("TEST-M3-BEFORE");
        let owner = Pipeline::register(key, leader);
        crate::media_plan::path_refused(leader, MediaPath::EncodeStage, "no_capture_stage");
        let guard = try_join(key, sink(follower), 60).expect("the follower joins");
        assert_eq!(names(follower), refused("no_capture_stage"));
        drop((guard, owner));
        names(leader);

        // The follower joins, then the leader is refused.
        let (leader, follower) = (plan(&on), plan(&on));
        let key = PipelineKey::FfmpegDc("TEST-M3-AFTER");
        let owner = Pipeline::register(key, leader);
        let guard = try_join(key, sink(follower), 60).expect("the follower joins");
        assert!(names_now(follower).0, "the leader has not decided yet");
        crate::media_plan::path_refused(leader, MediaPath::EncodeStage, "requires:bg_rebuild");
        assert_eq!(names(follower), refused("requires:bg_rebuild"));
        drop((guard, owner));
        names(leader);

        // A leader whose plan never named the stage.
        let (leader, follower) = (plan(&off), plan(&on));
        let key = PipelineKey::FfmpegDc("TEST-M3-OFF");
        let owner = Pipeline::register(key, leader);
        let guard = try_join(key, sink(follower), 60).expect("the follower joins");
        assert_eq!(names(follower), refused("leader_off"));
        drop((guard, owner));
        names(leader);

        // A leader on the stage: the follower names it with it.
        let (leader, follower) = (plan(&on), plan(&on));
        let key = PipelineKey::FfmpegDc("TEST-M3-ON");
        let owner = Pipeline::register(key, leader);
        let guard = try_join(key, sink(follower), 60).expect("the follower joins");
        assert_eq!(names(follower), (true, Vec::<String>::new()));
        drop((guard, owner));
        names(leader);
        end.cancel();
    }

    /// A plan's `encode_stage` in `new`, and its `refused`, left registered.
    fn names_now(id: ObjectId) -> (bool, Vec<String>) {
        let p = crate::media_plan::m6_probe::read(id).expect("a plan");
        (p.new.contains(&"encode_stage"), p.refused)
    }

    /// Unique keys per test — the registry is process-global and cargo runs
    /// tests concurrently, so tests share it. Vp9Dc's two chroma variants +
    /// distinct FfmpegDc labels give each test an isolated slot.
    #[tokio::test]
    async fn join_requires_a_registered_owner_and_owner_drop_detaches() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-A");
        assert!(
            try_join(key, sink(ObjectId::new()), 60).is_none(),
            "no owner yet"
        );

        let owner = Pipeline::register(key, ObjectId::new());
        let guard = try_join(key, sink(ObjectId::new()), 60).expect("join");
        assert_eq!(owner.follower_count(), 1);
        // Joining requested a pipeline IDR.
        assert!(owner.take_keyframe_requested());
        assert!(!owner.take_keyframe_requested(), "consumed");

        drop(owner);
        assert_eq!(guard.detached().await, DetachReason::PipelineClosed);
        // Registry slot is free again.
        assert!(registry().lock().unwrap().get(&key).is_none());
    }

    /// FR-93 P6c — the owner names its followers' sessions, and a follower
    /// that left is no longer named.
    #[tokio::test]
    async fn the_owner_names_its_followers_sessions() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-P6C-NAMES");
        let owner = Pipeline::register(key, ObjectId::new());
        let (a, b) = (ObjectId::new(), ObjectId::new());
        let ga = try_join(key, sink(a), 60).expect("join a");
        let _gb = try_join(key, sink(b), 60).expect("join b");
        let mut named = owner.follower_sessions();
        named.sort();
        let mut want = vec![a, b];
        want.sort();
        assert_eq!(named, want);
        drop(ga);
        assert_eq!(owner.follower_sessions(), vec![b]);
    }

    /// #5115 — an owner whose encoder stopped answering is back before a joiner
    /// may take it for a corpse: the wait for its encoder thread and the open
    /// of the next encoder (2.9 s at the most measured) both fit the horizon.
    #[test]
    fn an_owner_leaves_a_stuck_encoder_before_it_reads_as_a_corpse() {
        let longest_open = Duration::from_millis(2_900);
        assert!(crate::encode::thread::ANSWER_WITHIN > longest_open);
        assert!(crate::encode::thread::ANSWER_WITHIN + longest_open < PIPELINE_STALE);
    }

    /// rc.443 — a joiner finding the owner's beat stale evicts the corpse
    /// and the key becomes ownable again (field: a driver-hung owner pump
    /// can never drop its `Pipeline`, so every viewer joined a dead
    /// pipeline until the daemon restarted).
    #[tokio::test]
    async fn stale_owner_is_evicted_and_key_becomes_ownable() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-STALE");
        let wedged = Pipeline::register(key, ObjectId::new());
        // A live follower on the corpse must be detached by the eviction.
        let orphan = try_join(key, sink(ObjectId::new()), 60).expect("join while fresh");

        wedged.force_stale();
        assert!(
            try_join(key, sink(ObjectId::new()), 60).is_none(),
            "stale owner must refuse the join (and evict)"
        );
        assert!(
            registry().lock().unwrap().get(&key).is_none(),
            "eviction must free the registry slot"
        );
        assert_eq!(orphan.detached().await, DetachReason::PipelineClosed);

        // The would-be joiner now registers as a fresh owner...
        let fresh = Pipeline::register(key, ObjectId::new());
        assert!(
            try_join(key, sink(ObjectId::new()), 60).is_some(),
            "fresh owner is joinable"
        );
        // ...and the wedged owner's LATE drop (driver call finally
        // returning) must NOT delete the fresh registration.
        drop(wedged);
        assert!(
            registry().lock().unwrap().get(&key).is_some(),
            "late drop of the evicted owner deleted the new registration"
        );
        drop(fresh);
        assert!(registry().lock().unwrap().get(&key).is_none());
    }

    /// rc.443 — a beating owner is never evicted: the staleness horizon
    /// only trips on genuine silence.
    #[tokio::test]
    async fn beating_owner_is_not_evicted() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-BEAT");
        let owner = Pipeline::register(key, ObjectId::new());
        owner.beat();
        assert!(
            try_join(key, sink(ObjectId::new()), 60).is_some(),
            "fresh beat must admit the join"
        );
        drop(owner);
    }

    /// #5077 — an owner whose own viewer vanished with no end gates its
    /// production on its own full send queue: its loop still beats every
    /// 2 ms (`peer.rs`, the backpressure gate), but it fans nothing out. Its
    /// follower, whose viewer is healthy, must be let go within seconds, well
    /// under the viewer's 10 s stall: field 12-17, the follower's viewer gave up
    /// at 10 s and re-dialed, and its owner's end in the re-dial's gap locked a
    /// Windows console (`lock_on_end`).
    #[tokio::test]
    async fn a_follower_of_a_beating_owner_that_sends_nothing_is_released() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5077-GATED");
        let owner = Arc::new(Pipeline::register(key, ObjectId::new()));
        // It sent before its viewer vanished (#5081: an owner that has not
        // sent yet is still starting), and before its follower joined (#5087
        // r1: a send with nobody to fan out to is its first all the same).
        owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
        let follower = try_join(key, sink(ObjectId::new()), 60).expect("join");
        // The gated arm: a beat every 2 ms, and no fan-out.
        let gated = {
            let owner = owner.clone();
            tokio::spawn(async move {
                loop {
                    owner.beat();
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
        };
        let released = tokio::time::timeout(Duration::from_secs(6), follower.detached()).await;
        gated.abort();
        assert_eq!(
            released.ok(),
            Some(DetachReason::PipelineClosed),
            "the follower of a gated owner was never let go: only a new joiner evicts, and only a silent owner"
        );
        assert!(
            registry().lock().unwrap().get(&key).is_none(),
            "the gated owner's key must be free for the follower's own pump"
        );
        // The follower's own pump registers fresh; the gated owner's late
        // drop leaves that registration alone.
        let fresh = Pipeline::register(key, ObjectId::new());
        assert!(fresh.registered);
        drop(owner);
        assert!(registry().lock().unwrap().get(&key).is_some());
        drop(fresh);
    }

    /// #5077 — every follower of a quiet owner goes at once, and the owner
    /// takes no joiner afterwards: it runs on alone.
    #[tokio::test]
    async fn a_quiet_owner_lets_every_follower_go_and_takes_no_joiner() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5077-QUIET");
        let owner = Pipeline::register(key, ObjectId::new());
        // It sent, then went quiet (#5081: an owner that has not sent yet is
        // still starting). Its first send came before anyone joined (#5087
        // r1: it counts all the same).
        owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
        let a = try_join(key, sink(ObjectId::new()), 60).expect("join a");
        let b = try_join(key, sink(ObjectId::new()), 60).expect("join b");
        owner.force_quiet();
        let wait = Duration::from_secs(2);
        assert_eq!(
            tokio::time::timeout(wait, a.detached()).await.ok(),
            Some(DetachReason::PipelineClosed)
        );
        assert_eq!(
            tokio::time::timeout(wait, b.detached()).await.ok(),
            Some(DetachReason::PipelineClosed)
        );
        assert_eq!(owner.follower_count(), 0);
        assert!(registry().lock().unwrap().get(&key).is_none());
        assert!(
            !owner.followers_congested(),
            "the owner's gate waits on nobody"
        );
        drop(owner);
    }

    /// #5077 — an owner that sends keeps its followers: a still screen is
    /// fanned out as keepalives, and a joiner's wait for its key frame is
    /// counted from its join.
    #[tokio::test]
    async fn an_owner_that_sends_or_a_fresh_join_is_not_let_go() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5077-SENDS");
        let owner = Pipeline::register(key, ObjectId::new());
        let early = try_join(key, sink(ObjectId::new()), 60).expect("join");
        owner.force_quiet();
        // A keepalive: the owner sends again.
        owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
        let wait = Duration::from_millis(1_200);
        assert!(tokio::time::timeout(wait, early.detached()).await.is_err());
        // An owner quiet since long before a joiner came: the joiner waits
        // its own `OWNER_QUIET_RELEASE`.
        owner.force_quiet();
        drop(early);
        let fresh = try_join(key, sink(ObjectId::new()), 60).expect("join");
        assert!(tokio::time::timeout(wait, fresh.detached()).await.is_err());
        assert_eq!(owner.follower_count(), 1);
        drop((fresh, owner));
    }

    /// #5077 — an owner that told its followers why it has no picture keeps
    /// them: a pump of their own would open the same capture.
    #[tokio::test]
    async fn an_owner_that_told_why_it_has_no_picture_is_not_let_go() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5077-TOLD");
        let owner = Pipeline::register(key, ObjectId::new());
        let follower = try_join(key, sink(ObjectId::new()), 60).expect("join");
        owner.tell_unavailable(&no_display());
        owner.force_quiet();
        let wait = Duration::from_millis(1_200);
        assert!(
            tokio::time::timeout(wait, follower.detached())
                .await
                .is_err()
        );
        assert_eq!(owner.follower_count(), 1);
        drop((follower, owner));
    }

    /// #5077, the mirror — a follower whose queue stays full (its viewer
    /// vanished, its DC send parked) holds the owner's gate shut, so the
    /// owner's viewer and every other follower starve. Once stuck, it is
    /// spilled to its own pump and the gate opens. While it is merely full, it
    /// gates the owner as before. #5081 — a follower's watch spills it too once
    /// the owner has sent nothing for as long (the cells after this one), and
    /// never sooner: a full follower of an owner that just sent is not spilled
    /// by its watch. A healthy follower beside it keeps that claim live, since
    /// the watch spills nobody while no follower has room. A watch that reads
    /// right after the gate's spill, before the owner sent again, lets nobody
    /// go either.
    #[tokio::test]
    async fn a_stuck_follower_is_spilled_and_stops_gating_the_owner() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5077-STUCK");
        let owner = Pipeline::register(key, ObjectId::new());
        let healthy_id = ObjectId::new();
        let healthy = try_join(key, sink(healthy_id), 60).expect("join");
        let s = sink(ObjectId::new());
        // The follower's chunker parks on its channel, as a DC send parks on a
        // dead path: its queue fills.
        let dc = s.video_bytes_dc.clone();
        let parked = dc.lock().await;
        let stuck = try_join(key, s, 60).expect("join");
        for _ in 0..FOLLOWER_SEND_DEPTH + 4 {
            owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
            tokio::task::yield_now().await;
        }
        assert!(
            owner.followers_congested(),
            "a full follower gates the owner"
        );
        assert!(
            owner.followers_congested(),
            "and goes on gating it while it is not stuck"
        );
        let wait = Duration::from_millis(1_200);
        assert!(
            tokio::time::timeout(wait, stuck.detached()).await.is_err(),
            "a full follower of an owner that just sent is not spilled by its watch"
        );
        owner.force_stuck();
        assert!(
            !owner.followers_congested(),
            "the stuck follower no longer gates"
        );
        assert_eq!(owner.follower_sessions(), vec![healthy_id]);
        assert_eq!(
            tokio::time::timeout(wait, stuck.detached()).await.ok(),
            Some(DetachReason::Spilled)
        );
        assert!(
            registry().lock().unwrap().get(&key).is_some(),
            "the owner keeps its pipeline"
        );
        // The owner sent nothing while it was gated, so its quiet is already
        // as long as the stuck spill's 4 s when the gate spills.
        owner.force_quiet();
        release_a_quiet_owner(&owner.inner, healthy_id);
        assert_eq!(
            owner.follower_sessions(),
            vec![healthy_id],
            "a watch that reads right after the gate's spill, before the owner sent again, releases nobody"
        );
        assert!(registry().lock().unwrap().get(&key).is_some());
        drop(parked);
        drop((stuck, healthy, owner));
    }

    /// #5081 — a follower whose chunker parks on its channel, as a DC send
    /// parks on a dead path, and the owner's fan-out that fills its queue.
    async fn a_dead_follower(
        key: PipelineKey,
        owner: &Pipeline,
    ) -> (
        FollowerGuard,
        tokio::sync::OwnedMutexGuard<Option<Arc<RTCDataChannel>>>,
    ) {
        let s = sink(ObjectId::new());
        let parked = s.video_bytes_dc.clone().lock_owned().await;
        let dead = try_join(key, s, 60).expect("join");
        for _ in 0..FOLLOWER_SEND_DEPTH + 4 {
            owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
            tokio::task::yield_now().await;
        }
        (dead, parked)
    }

    /// #5081 — the owner's viewer and a follower's viewer vanish together (two
    /// tabs of one killed browser), and a third viewer is healthy. The owner's
    /// gate shuts on its own full send queue before it reads a follower
    /// (`peer.rs`: the send channel's term comes first), and on the `dc_sink`
    /// path its loop waits on its own sink before the gate: no read of the
    /// owner's marks the dead follower stuck. Here the owner reads nothing and
    /// sends nothing, as there. Before, the dead follower's full queue held the
    /// quiet owner's release, and the healthy follower starved until the
    /// owner's session ended.
    #[tokio::test]
    async fn an_owner_and_a_follower_dead_together_do_not_starve_a_healthy_follower() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-BOTH");
        let owner = Pipeline::register(key, ObjectId::new());
        let healthy = try_join(key, sink(ObjectId::new()), 60).expect("join");
        let (dead, parked) = a_dead_follower(key, &owner).await;
        // From here the owner's own queue is full: it sends nothing.
        owner.force_quiet();
        let released = tokio::time::timeout(Duration::from_secs(3), healthy.detached()).await;
        assert_eq!(
            released.ok(),
            Some(DetachReason::PipelineClosed),
            "the healthy follower was held behind the dead one: a full follower refused the quiet owner's release"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), dead.detached())
                .await
                .ok(),
            Some(DetachReason::Spilled),
            "the dead follower took nothing while the owner sent nothing: it is stuck"
        );
        assert!(
            registry().lock().unwrap().get(&key).is_none(),
            "the key is free for the healthy follower's own pump"
        );
        drop(parked);
        drop((dead, healthy, owner));
    }

    /// #5081 — a quiet owner is not let go at the read that finds a follower
    /// full: that follower, which took nothing while the owner sent nothing,
    /// is spilled, and the release waits [`OWNER_WATCH_EVERY`] from the spill.
    /// Each follower's watch reads on its own timer, so another follower's
    /// read can come milliseconds after the spill: it lets nobody go either.
    /// An owner that was gated on that follower alone sends again once it is
    /// gone, and keeps the rest (#5077's spill, from the follower's watch).
    #[tokio::test]
    async fn a_quiet_owner_spills_a_full_follower_first_and_keeps_the_rest_once_it_sends() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-SPILL-FIRST");
        let owner = Pipeline::register(key, ObjectId::new());
        let healthy_id = ObjectId::new();
        let healthy = try_join(key, sink(healthy_id), 60).expect("join");
        let other_id = ObjectId::new();
        let other = try_join(key, sink(other_id), 60).expect("join");
        let (dead, parked) = a_dead_follower(key, &owner).await;
        owner.force_quiet();
        // One read of the healthy follower's watch.
        release_a_quiet_owner(&owner.inner, healthy_id);
        assert_eq!(
            owner.follower_sessions(),
            vec![healthy_id, other_id],
            "the full follower is spilled, and the healthy ones stay"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), dead.detached())
                .await
                .ok(),
            Some(DetachReason::Spilled)
        );
        assert!(
            registry().lock().unwrap().get(&key).is_some(),
            "no release at the read that spilled"
        );
        // The other follower's watch, right after the spill: the owner has not
        // sent yet.
        release_a_quiet_owner(&owner.inner, other_id);
        assert_eq!(
            owner.follower_sessions(),
            vec![healthy_id, other_id],
            "a second watch's read right after the spill releases nobody: the owner has not had its chance to send"
        );
        assert!(registry().lock().unwrap().get(&key).is_some());
        // The owner was gated on that follower alone: its gate opens, and it
        // sends.
        owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
        release_a_quiet_owner(&owner.inner, healthy_id);
        release_a_quiet_owner(&owner.inner, other_id);
        assert_eq!(owner.follower_sessions(), vec![healthy_id, other_id]);
        assert!(registry().lock().unwrap().get(&key).is_some());
        drop(parked);
        drop((dead, healthy, other, owner));
    }

    /// #5081 review — a quiet owner whose followers are all full, none with
    /// room: the plain kill of the owner's tab and its one follower's, with no
    /// third viewer. A spill there serves nobody and starts a pump for a viewer
    /// that is gone (a capture and an encoder, and on a portal host without a
    /// restore token a consent dialog that nobody answers), so the watch spills
    /// and releases nobody, as before #5081. The owner's gate spills such a
    /// follower once the owner's own path has room again.
    #[tokio::test]
    async fn a_quiet_owner_whose_followers_are_all_full_spills_nobody() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-ALL-FULL");
        let owner = Pipeline::register(key, ObjectId::new());
        let (dead, parked) = a_dead_follower(key, &owner).await;
        let (dead_too, parked_too) = a_dead_follower(key, &owner).await;
        let ids = owner.follower_sessions();
        assert_eq!(ids.len(), 2);
        owner.force_quiet();
        for id in &ids {
            release_a_quiet_owner(&owner.inner, *id);
        }
        assert_eq!(
            owner.follower_sessions(),
            ids,
            "no follower has room: the watch spills nobody"
        );
        assert!(
            registry().lock().unwrap().get(&key).is_some(),
            "and releases nobody"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(1_200), dead.detached())
                .await
                .is_err(),
            "a dead follower's own watch starts no pump for a viewer that is gone"
        );
        drop((parked, parked_too));
        drop((dead, dead_too, owner));
    }

    /// #5081 finding 2 — the FFmpeg pump registers its pipeline before it
    /// detects its transport (up to 3 s of polling), probes, and opens its
    /// capture and encoder, so a follower can join an owner that has sent
    /// nothing yet. A slow path (TURN over 443 behind a corporate VPN) can hold
    /// that first fan-out past [`OWNER_QUIET_RELEASE`]. Such an owner is
    /// starting, not quiet. #5087 r1 — its follower is let go at 7 s: the
    /// transport's detection and then the quiet release's 4 s. Not at
    /// [`PIPELINE_STALE`]'s 10 s, the follower's viewer's own stall limit
    /// (`RC_STALL_FAIL_TICKS`): a release there comes as that viewer re-dials,
    /// the gap the 4 s release was set below. From the owner's first fan-out,
    /// the 4 s holds as before.
    #[tokio::test]
    async fn a_follower_of_an_owner_still_starting_is_let_go_at_the_startup_horizon() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-STARTING");
        let owner = Pipeline::register(key, ObjectId::new());
        let id = ObjectId::new();
        let follower = try_join(key, sink(id), 60).expect("join");
        // Registered, and nothing sent for longer than the quiet release.
        owner.force_quiet();
        release_a_quiet_owner(&owner.inner, id);
        assert_eq!(
            owner.follower_sessions(),
            vec![id],
            "an owner that has not sent its first frame is starting: its follower stays past the 4 s quiet release"
        );
        owner.age_quiet(Duration::from_millis(6_500));
        release_a_quiet_owner(&owner.inner, id);
        assert_eq!(
            owner.follower_sessions(),
            vec![id],
            "an owner that has sent nothing for 6.5 s may still be detecting its transport and opening"
        );
        assert!(registry().lock().unwrap().get(&key).is_some());
        owner.age_quiet(Duration::from_millis(7_500));
        release_a_quiet_owner(&owner.inner, id);
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), follower.detached())
                .await
                .ok(),
            Some(DetachReason::PipelineClosed),
            "an owner that sent nothing for 7.5 s after it registered never got going: its follower leaves it \
             with the room to paint from its own pump before its viewer's 10 s stall"
        );
        drop((follower, owner));

        // From its first fan-out, the quiet release's 4 s.
        let key = PipelineKey::FfmpegDc("TEST-5081-STARTED");
        let owner = Pipeline::register(key, ObjectId::new());
        let id = ObjectId::new();
        let follower = try_join(key, sink(id), 60).expect("join");
        owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
        owner.force_quiet();
        release_a_quiet_owner(&owner.inner, id);
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), follower.detached())
                .await
                .ok(),
            Some(DetachReason::PipelineClosed),
            "an owner that sent and then sent nothing for 4 s lets its follower go"
        );
        drop((follower, owner));
    }

    /// A peer connection of its own, never negotiated (`New`).
    pub(crate) async fn lone_peer() -> Arc<RTCPeerConnection> {
        use webrtc::peer_connection::configuration::RTCConfiguration;
        Arc::new(
            crate::test_net::api()
                .new_peer_connection(RTCConfiguration::default())
                .await
                .expect("a peer connection"),
        )
    }

    /// #5081 finding 3 — a session that has left its pipeline (a stuck follower
    /// spilled, or any follower let go when its pipeline closed) re-dispatches
    /// only while its own viewer may still be served. A spilled stuck follower
    /// is one whose viewer is probably gone: a pump of its own is a capture and
    /// an encoder until its session ends, and on a portal host without a
    /// restore token a consent dialog nobody answers. A peer that reads
    /// `Disconnected` holds it (it may come back), and so does one that
    /// `Failed` or is `Closed` (its session is ending, and the teardown aborts
    /// the wait). One still arriving (`New`, `Connecting`) or `Connected` goes
    /// on at once, as before.
    #[tokio::test]
    async fn a_session_whose_peer_is_down_runs_no_pump_of_its_own() {
        let _s = serial();
        use RTCPeerConnectionState as S;
        for (state, may) in [
            (S::Unspecified, true),
            (S::New, true),
            (S::Connecting, true),
            (S::Connected, true),
            (S::Disconnected, false),
            (S::Failed, false),
            (S::Closed, false),
        ] {
            assert_eq!(
                a_pump_may_start(state),
                may,
                "a session that left its pipeline while its peer is {state:?}"
            );
        }
        // On real peers, a follower let go as its pipeline closes, and one
        // spilled as stuck. One whose peer is still arriving re-dispatches: at
        // once when its pipeline closed, and after the spill's grace when it
        // was spilled. #5087 r1 — one whose peer is closed, whichever way it
        // left, ends there: no re-dispatch, and no wait that reads its peer on.
        for (spilled, closed, key) in [
            (false, false, "TEST-5081-PEER-NEW"),
            (false, true, "TEST-5081-PEER-CLOSED"),
            (true, true, "TEST-5087-SPILLED-PEER-CLOSED"),
            (true, false, "TEST-5087-SPILLED-PEER-NEW"),
        ] {
            let key = PipelineKey::FfmpegDc(key);
            let owner = Pipeline::register(key, ObjectId::new());
            let s = sink(ObjectId::new());
            // Its chunker parks on its channel, as a send parks on a dead path.
            let parked = s.video_bytes_dc.clone().lock_owned().await;
            let follower = try_join(key, s, 60).expect("join");
            let pc = lone_peer().await;
            if closed {
                let _ = pc.close().await;
            }
            let left_as = if spilled {
                for _ in 0..FOLLOWER_SEND_DEPTH + 4 {
                    owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
                    tokio::task::yield_now().await;
                }
                assert!(owner.followers_congested(), "{key:?}: its queue is full");
                owner.force_stuck();
                assert!(!owner.followers_congested(), "{key:?}: it is spilled");
                DetachReason::Spilled
            } else {
                DetachReason::PipelineClosed
            };
            drop(owner);
            let left = tokio::time::timeout(Duration::from_secs(4), follower.detached_for(&pc))
                .await
                .ok();
            if closed {
                assert_eq!(
                    left,
                    Some(None),
                    "{key:?}: a session that left its pipeline as {left_as:?} while its peer is closed \
                     ends at once, with no pump of its own"
                );
            } else {
                assert_eq!(left, Some(Some(left_as)), "{key:?}");
            }
            drop((parked, follower));
            let _ = pc.close().await;
        }
    }

    /// #5087 r1 — a spilled follower reads its peer through a grace before it
    /// runs a pump of its own. Its spill comes [`FOLLOWER_STUCK_SPILL`] at the
    /// earliest after its viewer's last packet: with moving content its
    /// chunker parks within a second of the viewer's end, once SCTP's 128 KiB
    /// pending queue fills, and its queue then has to stay full at every read
    /// for 4 s. ICE reads `Disconnected` 5 s after the last packet it received,
    /// on a check loop that ticks every 200 ms
    /// (`crates/vendored/webrtc-ice/src/agent/agent_internal.rs`): up to 1.2 s
    /// after the spill, while the peer still reads `Connected`. Here the peer
    /// falls 1.5 s after the spill: no pump. One that stays `Connected` gets
    /// its pump at the grace's end, and not before the 1.2 s. A follower let go
    /// as its pipeline closed goes on at once, as before.
    #[tokio::test(start_paused = true)]
    async fn a_spilled_follower_reads_its_peer_through_a_grace_before_a_pump_of_its_own() {
        use RTCPeerConnectionState as S;
        let session = ObjectId::new();
        let reads = |falls_after: Option<Duration>| {
            let from = tokio::time::Instant::now();
            move || match falls_after {
                Some(after) if from.elapsed() >= after => S::Disconnected,
                _ => S::Connected,
            }
        };
        let falls = reads(Some(Duration::from_millis(1_500)));
        assert!(
            tokio::time::timeout(
                Duration::from_secs(60),
                until_a_pump_may_start_reading(falls, session, DetachReason::Spilled)
            )
            .await
            .is_err(),
            "a spilled follower whose peer reads Disconnected 1.5 s after the spill ran a pump of its own"
        );
        let from = tokio::time::Instant::now();
        let went_on = tokio::time::timeout(
            Duration::from_secs(60),
            until_a_pump_may_start_reading(reads(None), session, DetachReason::Spilled),
        )
        .await;
        let after = from.elapsed();
        assert_eq!(
            went_on,
            Ok(true),
            "a spilled follower whose peer stays Connected"
        );
        assert!(
            after >= Duration::from_millis(1_500) && after <= Duration::from_secs(3),
            "a spilled follower whose peer stays Connected went on after {after:?}"
        );
        let from = tokio::time::Instant::now();
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(60),
                until_a_pump_may_start_reading(reads(None), session, DetachReason::PipelineClosed)
            )
            .await,
            Ok(true)
        );
        assert_eq!(
            from.elapsed(),
            Duration::ZERO,
            "a follower let go as its pipeline closed, its peer Connected, goes on at once"
        );
    }

    /// #5087 r1 — a session whose peer reads `Closed` after it left its
    /// pipeline ends its wait there: `Closed` never comes back, so it runs no
    /// pump and joins nothing, and reads its peer no more. Its media task ends
    /// with it (the dispatchers' `None` arm).
    #[tokio::test(start_paused = true)]
    async fn a_session_whose_peer_is_closed_ends_its_wait() {
        use RTCPeerConnectionState as S;
        let session = ObjectId::new();
        for left in [DetachReason::PipelineClosed, DetachReason::Spilled] {
            assert_eq!(
                tokio::time::timeout(
                    Duration::from_secs(60),
                    until_a_pump_may_start_reading(|| S::Closed, session, left)
                )
                .await,
                Ok(false),
                "a session that left its pipeline as {left:?}, its peer Closed"
            );
            // Down first, then closed by the session's teardown.
            let from = tokio::time::Instant::now();
            let closes = move || {
                if from.elapsed() < Duration::from_secs(5) {
                    S::Disconnected
                } else {
                    S::Closed
                }
            };
            assert_eq!(
                tokio::time::timeout(
                    Duration::from_secs(60),
                    until_a_pump_may_start_reading(closes, session, left)
                )
                .await,
                Ok(false),
                "a session that left its pipeline as {left:?}, its peer Disconnected and then Closed"
            );
        }
    }

    /// #5087 r1 — an owner whose watched peer is gone (the `Weak` no longer
    /// upgrades: its session dropped it) reads as `Closed`, not as an owner
    /// that watches none: its viewer is gone, and the notice it told no
    /// longer keeps its followers.
    #[tokio::test]
    async fn an_owner_whose_watched_peer_is_gone_reads_as_closed() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5087-OWNER-PEER-GONE");
        let owner = Pipeline::register(key, ObjectId::new());
        let pc = lone_peer().await;
        owner.watch_owner_peer(&pc);
        let id = ObjectId::new();
        let follower = try_join(key, sink(id), 60).expect("join");
        owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
        owner.tell_waiting(dialog(Duration::from_secs(120)));
        let _ = pc.close().await;
        drop(pc);
        owner.force_quiet();
        release_a_quiet_owner(&owner.inner, id);
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), follower.detached())
                .await
                .ok(),
            Some(DetachReason::PipelineClosed),
            "an owner whose watched peer is gone held its followers with its notice, as one that watches none"
        );
        drop((follower, owner));
    }

    /// #5087 r1 — both DC session dispatchers in `peer.rs` await the guard's
    /// wait on their own peer (`detached_for(&pc)`), never the bare
    /// `detached()`: where `join_or_own` hands them a guard, and before their
    /// pump. Each ends there, with no pump, where the wait says its session
    /// ends (`None`). Read from `peer.rs` as compiled, so this cell runs in
    /// every lane while the dispatchers build only with their features. The
    /// FFmpeg one's place is also pinned by
    /// `media_probe::switch::every_entry_point_reads_the_switch`.
    #[test]
    fn both_dc_dispatchers_wait_on_their_peer_before_a_pump() {
        let src = include_str!("peer.rs").replace("\r\n", "\n");
        for (name, pump) in [
            ("run_ffmpeg_dc_session", "returnmedia_pump_ffmpeg_dc("),
            ("run_vp9_444_dc_session", "returnmedia_pump_vp9_444_dc("),
        ] {
            let head = format!("async fn {name}(");
            assert_eq!(src.matches(&head).count(), 1, "one {head:?} in peer.rs");
            let rest = &src[src.find(&head).unwrap()..];
            let body: String = rest[..rest.find("\n}\n").expect("the fn's end")]
                .split_whitespace()
                .collect();
            let at = |text: &str| {
                body.find(text)
                    .unwrap_or_else(|| panic!("{name}: no {text}"))
            };
            let joined = at("crate::media_share::Entered::Follower(guard)=>{");
            let waits = at("matchguard.detached_for(&pc).await{");
            let ends = at("None=>return,");
            let pumps = at(pump);
            assert!(
                joined < waits && waits < ends && ends < pumps,
                "{name}: the wait on its peer sits where it follows, and the session ends there \
                 before its pump"
            );
            assert_eq!(body.matches(".detached_for(").count(), 1, "{name}");
            assert!(
                !body.contains(".detached()"),
                "{name} awaits the bare detached(), which never reads its peer"
            );
        }
    }

    /// #5081 finding 3 — a follower's chunker stops at its detach. Its session
    /// re-dispatches, and a pump of its own sends on the same video channel:
    /// the old chunker draining up to [`FOLLOWER_SEND_DEPTH`] queued frames of
    /// the pipeline it left beside it would put two streams on one channel.
    /// Here the chunker parks on its channel with a full queue, as a send parks
    /// on a dead path, the follower is spilled as stuck, and then the channel
    /// comes back.
    #[tokio::test]
    async fn a_detached_followers_chunker_sends_nothing_more() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-CHUNKER");
        let owner = Pipeline::register(key, ObjectId::new());
        let (pcs, device_dc, viewer_dc) = connected_channel("video-bytes").await;
        let (got_tx, mut got) = tokio::sync::mpsc::unbounded_channel::<usize>();
        viewer_dc.on_message(Box::new(move |msg| {
            let _ = got_tx.send(msg.data.len());
            Box::pin(async {})
        }));
        use webrtc::data_channel::data_channel_state::RTCDataChannelState as Dc;
        for _ in 0..300 {
            if device_dc.ready_state() == Dc::Open {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(device_dc.ready_state(), Dc::Open, "the video channel opens");
        let s = sink(ObjectId::new());
        let mut parked = s.video_bytes_dc.clone().lock_owned().await;
        let stuck = try_join(key, s, 60).expect("join");
        for _ in 0..FOLLOWER_SEND_DEPTH + 4 {
            owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
            tokio::task::yield_now().await;
        }
        assert!(owner.followers_congested(), "its queue is full");
        owner.force_stuck();
        assert!(!owner.followers_congested(), "and it is spilled as stuck");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), stuck.detached())
                .await
                .ok(),
            Some(DetachReason::Spilled)
        );
        // Its path comes back: the chunker has its channel again.
        *parked = Some(device_dc.clone());
        drop(parked);
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        let mut sent = 0;
        while got.try_recv().is_ok() {
            sent += 1;
        }
        assert_eq!(
            sent, 0,
            "a detached follower's chunker sent {sent} frames of the pipeline it left"
        );
        drop((stuck, owner));
        for pc in pcs {
            let _ = pc.close().await;
        }
    }

    /// #5081 finding 4 — an owner that told its followers a notice (its capture
    /// has no picture, or waits on its host) keeps them only while its own
    /// viewer may still see it. Gated on the dead path of a viewer that is gone,
    /// it never captures the frame that would clear the notice, and its
    /// followers stayed until its session ended. Its peer connection reads
    /// `Disconnected` about 5 s after its viewer goes, or `Failed` or
    /// `Closed`: then the notice no longer holds them, and the quiet release
    /// applies. An owner whose peer is still arriving or connected, or that
    /// watches none, keeps them as before.
    #[tokio::test]
    async fn an_owner_that_told_a_notice_lets_its_followers_go_once_its_own_viewer_is_gone() {
        let _s = serial();
        use RTCPeerConnectionState as S;
        for (owner_peer, keeps) in [
            (None, true),
            (Some(S::Unspecified), true),
            (Some(S::New), true),
            (Some(S::Connecting), true),
            (Some(S::Connected), true),
            (Some(S::Disconnected), false),
            (Some(S::Failed), false),
            (Some(S::Closed), false),
        ] {
            assert_eq!(
                a_notice_keeps_the_followers(owner_peer),
                keeps,
                "an owner that told a notice, whose own peer is {owner_peer:?}"
            );
        }
        let key = PipelineKey::FfmpegDc("TEST-5081-TOLD-GONE");
        let owner = Pipeline::register(key, ObjectId::new());
        let pc = lone_peer().await;
        owner.watch_owner_peer(&pc);
        let id = ObjectId::new();
        let follower = try_join(key, sink(id), 60).expect("join");
        owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
        owner.tell_waiting(dialog(Duration::from_secs(120)));
        owner.force_quiet();
        release_a_quiet_owner(&owner.inner, id);
        assert_eq!(
            owner.follower_sessions(),
            vec![id],
            "an owner whose viewer is still there keeps its followers through its wait"
        );
        let _ = pc.close().await;
        release_a_quiet_owner(&owner.inner, id);
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), follower.detached())
                .await
                .ok(),
            Some(DetachReason::PipelineClosed),
            "an owner whose own viewer is gone no longer holds its followers with its notice"
        );
        assert!(registry().lock().unwrap().get(&key).is_none());
        drop((follower, owner));
    }

    /// #5081 — a wait on the host ends at the owner's next frame, and from there its
    /// followers count its quiet anew. The owner sent nothing while it waited, and
    /// after that frame it still opens its encoder (2.9 s at the most measured), with
    /// no notice left to keep them. Counted from their join, the whole wait read as
    /// quiet: the person at the screen said yes after 30 s, and the next watch closed
    /// the pipeline and opened a second capture, which on a portal host without a
    /// restore token asked the person again. An owner that sends nothing after that
    /// frame is let go as any other: at 7 s where it never sent, at 4 s where it did.
    #[tokio::test]
    async fn a_followers_quiet_is_counted_from_the_end_of_its_owners_wait() {
        let _s = serial();
        let longest_open = Duration::from_millis(2_900);
        let asks: fn(&Pipeline) = |owner| owner.tell_waiting(dialog(Duration::from_secs(120)));
        let locked: fn(&Pipeline) = |owner| {
            owner.tell_waiting(crate::capture::OpenWait {
                gives_up_in: Duration::from_secs(120),
                why: crate::capture::WaitFor::Unlock,
            });
        };
        let refused: fn(&Pipeline) = |owner| owner.tell_unavailable(&no_display());
        for (what, label, sent, tells, limit) in [
            (
                "the portal's question at its first open",
                "TEST-5081-WAIT-DIALOG",
                false,
                asks,
                OWNER_STARTUP_RELEASE,
            ),
            (
                "a locked screen in a running session",
                "TEST-5081-WAIT-UNLOCK",
                true,
                locked,
                OWNER_QUIET_RELEASE,
            ),
            (
                "a capture that had no picture and then has one",
                "TEST-5081-WAIT-REFUSED",
                false,
                refused,
                OWNER_STARTUP_RELEASE,
            ),
        ] {
            let key = PipelineKey::FfmpegDc(label);
            let owner = Pipeline::register(key, ObjectId::new());
            let id = ObjectId::new();
            let follower = try_join(key, sink(id), 60).expect("join");
            if sent {
                owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
            }
            tells(&owner);
            owner.age_quiet(Duration::from_secs(30));
            release_a_quiet_owner(&owner.inner, id);
            assert_eq!(
                owner.follower_sessions(),
                vec![id],
                "{what}: the notice keeps the follower through 30 s of it"
            );
            owner.on_frame();
            release_a_quiet_owner(&owner.inner, id);
            assert_eq!(
                owner.follower_sessions(),
                vec![id],
                "{what}: it ended at this frame, and the owner's encoder is about to open"
            );
            owner.age_quiet(longest_open);
            release_a_quiet_owner(&owner.inner, id);
            assert_eq!(
                owner.follower_sessions(),
                vec![id],
                "{what}: the owner's encoder may still be opening"
            );
            owner.age_quiet(limit + Duration::from_millis(500));
            release_a_quiet_owner(&owner.inner, id);
            assert_eq!(
                tokio::time::timeout(Duration::from_millis(100), follower.detached())
                    .await
                    .ok(),
                Some(DetachReason::PipelineClosed),
                "{what}: an owner that sends nothing after it is let go"
            );
            drop((follower, owner));
        }
    }

    /// #5081 — a frame that ends no wait leaves the owner's quiet as it was: an
    /// owner that captures and sends nothing is let go at 4 s, however many frames
    /// it captures meanwhile.
    #[tokio::test]
    async fn an_owner_that_captures_and_sends_nothing_is_still_let_go() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-CAPTURES");
        let owner = Pipeline::register(key, ObjectId::new());
        let id = ObjectId::new();
        let follower = try_join(key, sink(id), 60).expect("join");
        owner.fan_out(&bytes::Bytes::from_static(b"k"), true, 0, 0);
        owner.force_quiet();
        for _ in 0..3 {
            owner.on_frame();
        }
        release_a_quiet_owner(&owner.inner, id);
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(100), follower.detached())
                .await
                .ok(),
            Some(DetachReason::PipelineClosed),
            "an owner that told nothing and sent nothing for 5 s"
        );
        drop((follower, owner));
    }

    /// #5081 — what a session is after it entered a key, in words.
    fn entered(e: &Entered) -> &'static str {
        match e {
            Entered::Follower(_) => "follows",
            Entered::Owner(p) if p.registered => "owns",
            Entered::Owner(_) => "runs alone",
        }
    }

    /// #5081, field 2026-12-26 (3 of 3) — two followers let go together both
    /// find no pipeline. The one that loses the key to the other joins it. It
    /// ran a pump of its own beside it, a second capture and encoder, until its
    /// session ended.
    #[tokio::test]
    async fn a_session_that_loses_the_key_joins_the_one_that_took_it() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-RACE");
        let (first, second) = (ObjectId::new(), ObjectId::new());
        let mut other = None;
        // The first one takes the key after the second one's join was refused.
        let got = join_or_own_with(
            true,
            key,
            second,
            || sink(second),
            60,
            || other = Some(join_or_own(key, first, || sink(first), 60)),
        );
        let other = other.expect("the second one's join was refused");
        assert_eq!(entered(&other), "owns");
        assert_eq!(entered(&got), "follows", "the session that came second");
        let Entered::Owner(owner) = &other else {
            unreachable!()
        };
        assert_eq!(owner.follower_sessions(), vec![second]);
        drop((got, other));
        assert!(registry().lock().unwrap().get(&key).is_none());
    }

    /// #5081 — the same with nothing arranged: two sessions of one profile
    /// enter at the same moment, on two threads, many times over. One owns and
    /// one follows, every time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_sessions_that_enter_together_share_one_pipeline() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-TOGETHER");
        let runtime = tokio::runtime::Handle::current();
        for round in 0..500 {
            let gate = std::sync::Barrier::new(2);
            let mut both = std::thread::scope(|s| {
                let enter = || {
                    let _on = runtime.enter();
                    let id = ObjectId::new();
                    gate.wait();
                    join_or_own(key, id, || sink(id), 60)
                };
                let (a, b) = (s.spawn(enter), s.spawn(enter));
                [a.join().unwrap(), b.join().unwrap()]
            });
            both.sort_by_key(entered);
            assert_eq!(
                both.each_ref().map(entered),
                ["follows", "owns"],
                "round {round}"
            );
        }
    }

    /// #5081 — a key that stays taken by a pipeline nobody can join (closed,
    /// its entry still there) is asked for three times, and then the session
    /// runs alone, as every session that lost the key did before.
    #[tokio::test]
    async fn a_key_nobody_can_join_is_asked_for_three_times() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-CLOSED");
        let closing = Pipeline::register(key, ObjectId::new());
        closing.inner.lock().unwrap().closed = true;
        let id = ObjectId::new();
        let mut refused = 0;
        let got = join_or_own_with(true, key, id, || sink(id), 60, || refused += 1);
        assert_eq!((entered(&got), refused), ("runs alone", 3));
        drop((got, closing));
    }

    /// What the registry holds for `key` at the moment a follower is woken: a
    /// waker runs where the follower is let go, before anything after it.
    struct AtTheWake {
        key: PipelineKey,
        saw: Mutex<Vec<&'static str>>,
    }

    impl std::task::Wake for AtTheWake {
        fn wake(self: Arc<Self>) {
            // `try_lock`: a wake from under the registry's lock would wait here
            // for itself.
            let saw = match registry().try_lock() {
                Ok(reg) if reg.contains_key(&self.key) => "the entry is there",
                Ok(_) => "the entry is gone",
                Err(_) => "the registry's lock is held",
            };
            self.saw.lock().unwrap().push(saw);
        }
    }

    /// #5081 — whichever way a pipeline ends, its entry leaves the registry before
    /// a follower is woken. One that wakes earlier asks for a key that a closed
    /// pipeline still holds: it can use up its [`CLAIM_TRIES`] in that moment, and
    /// then runs a capture and an encoder of its own beside the next owner's, until
    /// its session ends.
    #[tokio::test]
    async fn a_pipelines_entry_is_gone_before_its_followers_are_let_go() {
        let _s = serial();
        for (way, label) in [
            ("its owner's pump ends", "TEST-5081-ENTRY-ENDS"),
            (
                "a joiner evicts its silent owner",
                "TEST-5081-ENTRY-EVICTED",
            ),
            ("its quiet owner is let go", "TEST-5081-ENTRY-QUIET"),
        ] {
            let key = PipelineKey::FfmpegDc(label);
            let owner = Pipeline::register(key, ObjectId::new());
            let id = ObjectId::new();
            let follower = try_join(key, sink(id), 60).expect("join");
            let at = Arc::new(AtTheWake {
                key,
                saw: Mutex::new(Vec::new()),
            });
            let waker = std::task::Waker::from(at.clone());
            let mut cx = std::task::Context::from_waker(&waker);
            let mut waits = Box::pin(follower.detached());
            assert!(waits.as_mut().poll(&mut cx).is_pending(), "{way}");
            // Nothing is awaited from here on, so only the detach wakes it.
            let still_there = match way {
                "its owner's pump ends" => {
                    drop(owner);
                    None
                }
                "a joiner evicts its silent owner" => {
                    owner.force_stale();
                    assert!(try_join(key, sink(ObjectId::new()), 60).is_none());
                    Some(owner)
                }
                _ => {
                    owner.age_quiet(OWNER_STARTUP_RELEASE + Duration::from_secs(1));
                    release_a_quiet_owner(&owner.inner, id);
                    Some(owner)
                }
            };
            assert_eq!(
                *at.saw.lock().unwrap(),
                ["the entry is gone"],
                "{way}: what a follower finds as it is woken"
            );
            assert_eq!(
                waits.as_mut().poll(&mut cx),
                std::task::Poll::Ready(DetachReason::PipelineClosed),
                "{way}"
            );
            drop((waits, still_there));
        }
    }

    /// #5081 — with sharing switched off (`shared_encoder`) no session asks to
    /// join, and each one runs its own pump: the second one of a profile
    /// alone, as before.
    #[tokio::test]
    async fn with_sharing_off_every_session_runs_its_own_pump() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-OFF");
        let enter = || {
            let asked = || -> FollowerSink { panic!("asked to join with sharing off") };
            join_or_own_with(false, key, ObjectId::new(), asked, 60, || {})
        };
        let (first, second) = (enter(), enter());
        assert_eq!((entered(&first), entered(&second)), ("owns", "runs alone"));
        drop((first, second));
        assert!(registry().lock().unwrap().get(&key).is_none());
    }

    /// #5081 — a pipeline is there before its pump opened anything, so a pump
    /// can end with viewers waiting that never saw a frame. However it ends,
    /// they go on at once, not at the 7 s their own watch allows a starting
    /// owner, and one of them owns the key.
    #[tokio::test]
    async fn a_pump_that_ends_before_its_first_frame_lets_who_joined_go_at_once() {
        let _s = serial();
        for (way, label) in [
            ("its pump returns", "TEST-5081-RETURNS"),
            ("its session ends during an open", "TEST-5081-ENDS"),
            ("its pump panics", "TEST-5081-PANICS"),
        ] {
            let key = PipelineKey::FfmpegDc(label);
            let first = ObjectId::new();
            let Entered::Owner(pipeline) = join_or_own(key, first, || sink(first), 60) else {
                panic!("the first session owns the key");
            };
            let go = Arc::new(tokio::sync::Notify::new());
            let opened = go.clone();
            let pump = tokio::spawn(async move {
                let _pipeline = pipeline;
                opened.notified().await;
                assert_ne!(way, "its pump panics", "the panic this case is about");
            });
            let id = ObjectId::new();
            let Entered::Follower(follower) = join_or_own(key, id, || sink(id), 60) else {
                panic!("{way}: a session that comes during the open joins");
            };
            // The follower waits, as its session does, before the end comes.
            let waits = tokio::spawn(async move { follower.detached().await });
            tokio::task::yield_now().await;
            match way {
                "its session ends during an open" => pump.abort(),
                _ => go.notify_one(),
            }
            // Under the follower's own watch (500 ms): its owner told it.
            let left = tokio::time::timeout(Duration::from_millis(300), waits).await;
            assert_eq!(
                left.ok().map(|l| l.expect("the follower's wait")),
                Some(DetachReason::PipelineClosed),
                "{way}"
            );
            let _ = pump.await;
            let next = join_or_own(key, id, || sink(id), 60);
            assert_eq!(entered(&next), "owns", "{way}");
        }
    }

    /// #5081 — a session that goes on under another profile (its viewer came
    /// back with another codec) leaves the old key to who followed it, and
    /// owns the new one: neither holds the other's.
    #[tokio::test]
    async fn a_session_that_changes_its_profile_leaves_the_old_key_to_its_followers() {
        let _s = serial();
        let hevc = PipelineKey::FfmpegDc("TEST-5081-HEVC-444");
        let vp9 = PipelineKey::FfmpegDc("TEST-5081-VP9");
        let (first, second) = (ObjectId::new(), ObjectId::new());
        let owner = join_or_own(hevc, first, || sink(first), 60);
        let Entered::Follower(follower) = join_or_own(hevc, second, || sink(second), 60) else {
            panic!("the second session follows");
        };
        drop(owner);
        let moved = join_or_own(vp9, first, || sink(first), 60);
        assert_eq!(follower.detached().await, DetachReason::PipelineClosed);
        drop(follower);
        let stayed = join_or_own(hevc, second, || sink(second), 60);
        assert_eq!((entered(&moved), entered(&stayed)), ("owns", "owns"));
        let owner_of = |key| {
            let inner = registry().lock().unwrap().get(&key).cloned();
            inner.and_then(|i| i.lock().unwrap().owner)
        };
        assert_eq!((owner_of(hevc), owner_of(vp9)), (Some(second), Some(first)));
        drop((moved, stayed));
    }

    /// #5081 — an owner whose capture was refused stays, and who joined stays
    /// with it: each has heard why (#3260). When that owner leaves, exactly one
    /// of them opens the capture again, and the others join it: on a portal host
    /// the person who said no is asked once more, not once for every viewer. One
    /// who joins after the refusal is let go with them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn when_a_refused_owner_leaves_one_of_its_joiners_opens_again() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-REFUSED");
        for round in 0..50 {
            let first = ObjectId::new();
            let Entered::Owner(owner) = join_or_own(key, first, || sink(first), 60) else {
                panic!("the first session owns the key");
            };
            let joins = || {
                let id = ObjectId::new();
                let Entered::Follower(follower) = join_or_own(key, id, || sink(id), 60) else {
                    panic!("a session that comes while the owner is there joins");
                };
                tokio::spawn(async move {
                    let left = follower.detached().await;
                    drop(follower);
                    (left, join_or_own(key, id, || sink(id), 60))
                })
            };
            let mut waits = vec![joins(), joins()];
            owner.tell_unavailable(&no_display());
            waits.push(joins());
            tokio::task::yield_now().await;
            drop(owner);
            let mut now = Vec::new();
            for w in waits {
                let (left, next) = w.await.expect("a joiner's session");
                assert_eq!(left, DetachReason::PipelineClosed);
                now.push(next);
            }
            now.sort_by_key(entered);
            let now: Vec<_> = now.iter().map(entered).collect();
            assert_eq!(now, ["follows", "follows", "owns"], "round {round}");
        }
    }

    /// #5081 — a pipeline's key never changes under who joined it. A session
    /// falls back to another codec, or to libvpx, before it enters: in
    /// `media_pump`'s arms, or in `dc_on`'s pre-open. Inside the FFmpeg pump
    /// the codec is the one it was handed, never assigned again, and every
    /// encoder it opens is that codec's. (4:4:4 that falls back to 4:2:0 keeps
    /// the key, which is the profile that was asked for.) A fall-back inside
    /// the pump would send its joiners a codec their decoders were not built
    /// for: it has to leave the pipeline and enter the other key instead.
    #[test]
    fn a_pump_never_changes_the_codec_its_joiners_joined() {
        let squeezed = |head: &str| -> String { peer_fn(head).split_whitespace().collect() };
        let pump = squeezed("async fn media_pump_ffmpeg_dc(");
        assert!(pump.starts_with("asyncfnmedia_pump_ffmpeg_dc(codec:FfmpegDcCodec,"));
        for other in [
            "letcodec=",
            "letcodec:",
            "mutcodec:",
            "mutcodec=",
            ";codec=",
            "{codec=",
            "}codec=",
        ] {
            assert!(
                !pump.contains(other),
                "the pump takes another codec: {other}"
            );
        }
        assert!(
            pump.contains("codec.open("),
            "the pump's encoder is its codec's"
        );
        // The fall-backs that change it come before the session enters.
        let before = squeezed("async fn media_pump(");
        let probe = before
            .find("FfmpegEncoder::new_vp9(480,270)")
            .expect("the vp9_qsv probe");
        let hardware = before[probe..]
            .find("returnrun_ffmpeg_dc_session(")
            .expect("its session");
        assert!(before[probe + hardware..].contains("returnrun_vp9_444_dc_session("));
        let on = include_str!("peer/dc_on.rs").replace("\r\n", "\n");
        let on: String = on.split_whitespace().collect();
        let pre = on
            .find("spawn_blocking(move||pre_open(first))")
            .expect("the pre-open");
        let enters = on
            .find("returnsuper::run_ffmpeg_dc_session(")
            .expect("the dispatch");
        assert!(pre < enters);
    }

    /// #5081 — a portal host asks the person at the screen once. The first
    /// viewer's open waits for the answer. A second viewer of the same profile
    /// joins, opens nothing, and is told that it waits. The first one leaves
    /// while the dialog stands: the second one's own open takes over that
    /// request, and the person's answer goes to it. No second dialog, and no
    /// answer to a session that is gone.
    #[cfg(all(target_os = "linux", feature = "portal-capture"))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_viewer_who_waits_for_anothers_dialog_gets_its_answer_when_the_other_leaves() {
        use crate::capture::portal::pending::Broker;
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-DIALOG");
        let broker: Arc<Broker<&'static str>> = Arc::new(Broker::new());
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (answer, answers) = std::sync::mpsc::channel::<&'static str>();
        let answers = Arc::new(Mutex::new(answers));
        // A pump's open: it waits for the person, and tells the pipeline so. (Its
        // own viewer is told by the pump's hook, which is not under test here.)
        let waits = Arc::new(tokio::sync::Notify::new());
        let open = |tell: WaitTeller| {
            let (broker, asked, answers) = (broker.clone(), asked.clone(), answers.clone());
            let waits = waits.clone();
            tokio::task::spawn_blocking(move || {
                broker.open(
                    Duration::from_secs(20),
                    Duration::from_millis(50),
                    move || {
                        asked.fetch_add(1, Relaxed);
                        let got = answers.lock().unwrap().recv();
                        got.map_err(|e| e.to_string())
                    },
                    move |_| {
                        tell.tell(dialog(Duration::from_secs(120)));
                        waits.notify_one();
                    },
                )
            })
        };
        let first = ObjectId::new();
        let Entered::Owner(pipeline) = join_or_own(key, first, || sink(first), 60) else {
            panic!("the first session owns the key");
        };
        let opens = open(pipeline.wait_teller());
        let pump = tokio::spawn(async move {
            let _pipeline = pipeline;
            let _ = opens.await;
        });
        let (pcs, dc, mut heard) = viewer_channel().await;
        let second = ObjectId::new();
        let s = sink(second);
        *s.control_dc.lock().await = Some(dc);
        let handles = || FollowerSink {
            control_dc: s.control_dc.clone(),
            ..sink(second)
        };
        let Entered::Follower(follower) = join_or_own(key, second, handles, 60) else {
            panic!("the second viewer joins while the first one's dialog stands");
        };
        told_to_wait(&mut heard).await;
        waits.notified().await;
        assert_eq!(asked.load(Relaxed), 1, "one dialog");

        pump.abort();
        let left = tokio::time::timeout(Duration::from_millis(300), follower.detached()).await;
        assert_eq!(left.ok(), Some(DetachReason::PipelineClosed));
        drop(follower);
        let Entered::Owner(pipeline) = join_or_own(key, second, handles, 60) else {
            panic!("the second viewer owns the key once the first is gone");
        };
        let opens = open(pipeline.wait_teller());
        let waiting = tokio::time::timeout(Duration::from_secs(10), waits.notified()).await;
        waiting.expect("the second open never waited for the person");
        answer
            .send("the person's screen")
            .expect("the dialog stands");
        assert_eq!(opens.await.expect("the open"), Ok("the person's screen"));
        assert_eq!(asked.load(Relaxed), 1, "the same dialog, not a second one");
        drop(pipeline);
        for pc in pcs {
            let _ = pc.close().await;
        }
    }

    /// #5081 — both DC session dispatchers in `peer.rs` enter through
    /// [`join_or_own`] and hand the pipeline they get to their pump, with
    /// nothing awaited in between, and no pump registers one. A spilled
    /// follower asks for no join: it registers, and runs beside the pipeline
    /// that evicted it. Read from `peer.rs` as compiled, so this cell runs in
    /// every lane while the dispatchers build only with their features.
    #[test]
    fn both_dc_dispatchers_own_their_pipeline_before_their_pump() {
        for (name, pump) in [
            ("run_ffmpeg_dc_session", "media_pump_ffmpeg_dc"),
            ("run_vp9_444_dc_session", "media_pump_vp9_444_dc"),
        ] {
            let squeezed =
                |head: &str| -> String { peer_fn(head).split_whitespace().collect::<String>() };
            let body = squeezed(&format!("async fn {name}("));
            let at = |text: &str| {
                assert_eq!(body.matches(text).count(), 1, "{name}: one {text}");
                body.find(text).unwrap()
            };
            // #5337 — what it was told outlives each pipeline it is on.
            let notices = at(
                "let_notices=crate::session_notices::SessionNotices::start(session_id,&control_dc,&rc_sessions);",
            );
            assert!(notices < at("loop{"), "{name}: its notices, once");
            let enters =
                at("letpipeline=matchcrate::media_share::join_or_own(key,session_id,sink,");
            let spilled = at("crate::media_share::Pipeline::register(key,session_id)}");
            let owns = at("crate::media_share::Entered::Owner(pipeline)=>pipeline,};");
            let runs = at(&format!("return{pump}("));
            assert!(enters < spilled && spilled < owns && owns < runs, "{name}");
            assert!(
                !body[owns..runs].contains(".await"),
                "{name}: a wait before its pump"
            );
            assert!(
                body[runs..].contains(",pipeline,).await;"),
                "{name}: the pump holds it"
            );
            assert!(!body.contains("try_join("), "{name} joins past join_or_own");
            let closed = &body[body
                .find("DetachReason::PipelineClosed)=>{")
                .expect("closed")..];
            assert!(
                closed[..closed.find('}').unwrap()].ends_with("continue;"),
                "{name}"
            );
            let pump = squeezed(&format!("async fn {pump}("));
            assert!(
                pump.contains("pipeline:crate::media_share::Pipeline,){"),
                "{name}"
            );
            assert!(
                !pump.contains("Pipeline::register("),
                "{name}: its pump registers"
            );
            // #5337 — the pipeline tells every session on it, and the pump
            // tells its own nothing beside that.
            let opened = pump.matches("pipeline.opened(capturer.arm());").count();
            assert_eq!(opened, 1, "{name}: after the pump's first open");
            for own in ["tell_the_screen(", "spawn_input_reach_notice("] {
                assert!(!pump.contains(own), "{name}: its pump calls {own}");
            }
        }
    }

    /// #5345 — what is given beside a shared pump is noted AHEAD of it: the RTP
    /// track pump's picture as its open returns, the first sound, and what a
    /// viewer changes over the control channel.
    #[test]
    fn what_no_pipeline_gives_is_noted_ahead_of_it() {
        let note = "crate::session_given::note(session_id, ";
        for (name, between) in [
            (
                "pub(crate) fn tell_the_screen(",
                [
                    "rc_sessions: &crate::rc_sessions::RcSessionRegistry,",
                    "crate::indicator::notify::viewing(",
                ],
            ),
            (
                "async fn audio_pump(",
                [
                    "for packet in packets {",
                    "audio_track.write_sample(&sample)",
                ],
            ),
            (
                "fn attach_control_handler(",
                [
                    "if crate::session_given::reaches_the_computer(t) {",
                    "match t {",
                ],
            ),
        ] {
            let body = peer_fn(name);
            let at = |text: &str| {
                assert_eq!(body.matches(text).count(), 1, "{name} one {text}");
                body.find(text).unwrap()
            };
            let (from, noted, to) = (at(between[0]), at(note), at(between[1]));
            assert!(from < noted && noted < to, "{name}");
        }
        // The RTP track pump calls the first of them as its open returns.
        let pump = peer_fn("async fn media_pump(");
        let order = [
            "let mut capturer = capture::open_async(",
            "tell_the_screen(session_id, capturer.arm(), &rc_sessions);",
            "let mut encoder: Option<Box<dyn encode::VideoEncoder>> = None;",
        ]
        .map(|text| pump.find(text).unwrap_or_else(|| panic!("no {text}")));
        assert!(order.is_sorted(), "{order:?}");
    }

    /// #5081 — the VP9-444 pump's opening on a pipeline that has joiners
    /// already: its own peer is watched before the open, and why there is no
    /// picture is told to them where the pump's own viewer is told, right after
    /// the open. At its old place, after the transport's detection, they heard
    /// it up to 3 s later. For a viewer alone the order is the one it was: the
    /// open, the reason, the screen, the input's reach, then the detection.
    #[test]
    fn the_vp9_pump_tells_its_joiners_where_it_tells_its_own_viewer() {
        let pump: String = peer_fn("async fn media_pump_vp9_444_dc(")
            .split_whitespace()
            .collect();
        let mut from = 0;
        for next in [
            "pipeline.watch_owner_peer(&pc);",
            "letmutcapturer=capture::open_async(",
            "ifletSome(reason)=capturer.unavailable(){",
            "spawn_capture_unavailable_notice(session_id,control_dc.clone(),reason.clone());",
            "pipeline.tell_unavailable(reason);}",
            "pipeline.opened(capturer.arm());",
            "detect_constrained_transport(&pc,session_id,&viewer_report).await;",
        ] {
            let at = pump[from..]
                .find(next)
                .unwrap_or_else(|| panic!("not in its place: {next}"));
            from += at + next.len();
        }
    }

    #[tokio::test]
    async fn duplicate_owner_registration_runs_standalone() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-B");
        let first = Pipeline::register(key, ObjectId::new());
        let second = Pipeline::register(key, ObjectId::new());
        assert!(first.registered);
        assert!(!second.registered);
        // Standalone pipeline never sees followers; dropping it must NOT
        // free the first owner's registry slot.
        drop(second);
        assert!(registry().lock().unwrap().get(&key).is_some());
        drop(first);
        assert!(registry().lock().unwrap().get(&key).is_none());
    }

    #[tokio::test]
    async fn follower_guard_drop_leaves_the_pipeline() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-C");
        let owner = Pipeline::register(key, ObjectId::new());
        let guard = try_join(key, sink(ObjectId::new()), 60).expect("join");
        assert_eq!(owner.follower_count(), 1);
        drop(guard); // session teardown aborts the media task → guard drops
        assert_eq!(owner.follower_count(), 0);
    }

    /// A control channel between two in-process peers: the device's end, and
    /// every text message the viewer's end receives.
    pub(crate) async fn viewer_channel() -> (
        [Arc<RTCPeerConnection>; 2],
        Arc<RTCDataChannel>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let (pcs, dc, viewer_dc) = connected_channel("control").await;
        let (heard_tx, heard) = tokio::sync::mpsc::unbounded_channel();
        viewer_dc.on_message(Box::new(move |msg| {
            let heard_tx = heard_tx.clone();
            Box::pin(async move {
                if msg.is_string
                    && let Ok(s) = std::str::from_utf8(&msg.data)
                {
                    let _ = heard_tx.send(s.to_string());
                }
            })
        }));
        (pcs, dc, heard)
    }

    /// A data channel named `label` between two in-process peers: the peers
    /// (the viewer's, then the device's), the device's end and the viewer's
    /// end. The viewer opens it, as a browser does, and every candidate
    /// travels in the SDP (no trickle), as `tests/privacy_dc.rs` does.
    async fn connected_channel(
        label: &str,
    ) -> (
        [Arc<RTCPeerConnection>; 2],
        Arc<RTCDataChannel>,
        Arc<RTCDataChannel>,
    ) {
        // #4500 — the viewer and the device gather on loopback only
        // (crate::test_net).
        let (viewer, device) = (lone_peer().await, lone_peer().await);
        let viewer_dc = viewer
            .create_data_channel(label, None)
            .await
            .expect("a data channel");
        let (dc_tx, dc_rx) = tokio::sync::oneshot::channel();
        let dc_tx = Mutex::new(Some(dc_tx));
        device.on_data_channel(Box::new(move |dc| {
            if let Some(tx) = dc_tx.lock().unwrap().take() {
                let _ = tx.send(dc);
            }
            Box::pin(async {})
        }));
        let offer = viewer.create_offer(None).await.expect("an offer");
        let mut gathered = viewer.gathering_complete_promise().await;
        viewer
            .set_local_description(offer)
            .await
            .expect("the offer");
        let _ = gathered.recv().await;
        let offer = viewer.local_description().await.expect("a local offer");
        device
            .set_remote_description(offer)
            .await
            .expect("the offer");
        let answer = device.create_answer(None).await.expect("an answer");
        let mut gathered = device.gathering_complete_promise().await;
        device
            .set_local_description(answer)
            .await
            .expect("the answer");
        let _ = gathered.recv().await;
        let answer = device.local_description().await.expect("a local answer");
        viewer
            .set_remote_description(answer)
            .await
            .expect("the answer");
        let dc = tokio::time::timeout(Duration::from_secs(30), dc_rx)
            .await
            .expect("the channel never reached the device")
            .expect("the channel's sender");
        ([viewer, device], dc, viewer_dc)
    }

    /// #5081 — a viewer on a thread and a runtime of its own, connected to
    /// this device over its `video-bytes`. [`Self::dies`] stops that runtime
    /// for good: its sockets stay open and nobody answers on them, as on the
    /// path of a browser that was killed. The device's peer reads `Connected`
    /// on until ICE's 5 s without a packet are over.
    struct KillableViewer {
        device: Arc<RTCPeerConnection>,
        dc: Arc<RTCDataChannel>,
        heard: tokio::sync::mpsc::UnboundedReceiver<usize>,
        stop: tokio::sync::oneshot::Sender<()>,
        stopped: tokio::sync::oneshot::Receiver<()>,
        /// Dropped, it ends the viewer's thread.
        _end: std::sync::mpsc::Sender<()>,
    }

    /// What is left of a [`KillableViewer`] that died: the device's side.
    struct DeadViewer {
        device: Arc<RTCPeerConnection>,
        dc: Arc<RTCDataChannel>,
        _end: std::sync::mpsc::Sender<()>,
    }

    impl KillableViewer {
        async fn connect() -> Self {
            use webrtc::data_channel::data_channel_state::RTCDataChannelState;
            let device = lone_peer().await;
            let (dc_tx, dc_rx) = tokio::sync::oneshot::channel();
            let dc_tx = Mutex::new(Some(dc_tx));
            device.on_data_channel(Box::new(move |dc| {
                if let Some(tx) = dc_tx.lock().unwrap().take() {
                    let _ = tx.send(dc);
                }
                Box::pin(async {})
            }));
            let (offer_tx, offer) = tokio::sync::oneshot::channel();
            let (answer_tx, answer) = tokio::sync::oneshot::channel();
            let (heard_tx, heard) = tokio::sync::mpsc::unbounded_channel();
            let (stop, stops) = tokio::sync::oneshot::channel::<()>();
            let (stopped_tx, stopped) = tokio::sync::oneshot::channel();
            let (end, ends) = std::sync::mpsc::channel::<()>();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("the viewer's runtime");
                let viewer = rt.block_on(async move {
                    let viewer = lone_peer().await;
                    let dc = viewer
                        .create_data_channel("video-bytes", None)
                        .await
                        .expect("a data channel");
                    dc.on_message(Box::new(move |msg| {
                        let _ = heard_tx.send(msg.data.len());
                        Box::pin(async {})
                    }));
                    let local = viewer.create_offer(None).await.expect("an offer");
                    let mut gathered = viewer.gathering_complete_promise().await;
                    viewer
                        .set_local_description(local)
                        .await
                        .expect("the offer");
                    let _ = gathered.recv().await;
                    let local = viewer.local_description().await.expect("a local offer");
                    let _ = offer_tx.send(local);
                    viewer
                        .set_remote_description(answer.await.expect("the device's answer"))
                        .await
                        .expect("the answer");
                    let _ = stops.await;
                    viewer
                });
                // From here nobody drives the viewer's tasks.
                let _ = stopped_tx.send(());
                let _ = ends.recv();
                rt.block_on(async move {
                    let _ = tokio::time::timeout(Duration::from_secs(5), viewer.close()).await;
                });
            });
            device
                .set_remote_description(offer.await.expect("the viewer's offer"))
                .await
                .expect("the offer");
            let local = device.create_answer(None).await.expect("an answer");
            let mut gathered = device.gathering_complete_promise().await;
            device
                .set_local_description(local)
                .await
                .expect("the answer");
            let _ = gathered.recv().await;
            let _ = answer_tx.send(device.local_description().await.expect("a local answer"));
            let dc = tokio::time::timeout(Duration::from_secs(30), dc_rx)
                .await
                .expect("the channel never reached the device")
                .expect("the channel's sender");
            comes_true("the channel is open", async || {
                dc.ready_state() == RTCDataChannelState::Open
            })
            .await;
            Self {
                device,
                dc,
                heard,
                stop,
                stopped,
                _end: end,
            }
        }

        /// This viewer's follower on `key`'s pipeline.
        async fn follows(&self, key: PipelineKey) -> FollowerGuard {
            let s = sink(ObjectId::new());
            *s.video_bytes_dc.lock().await = Some(self.dc.clone());
            try_join(key, s, 60).expect("join")
        }

        /// The viewer has `len` bytes of a frame, and the device knows it.
        async fn answers(&mut self, len: usize) {
            let heard = tokio::time::timeout(Duration::from_secs(10), self.heard.recv()).await;
            assert_eq!(heard, Ok(Some(len)), "the viewer hears the frame");
            let dc = self.dc.clone();
            comes_true(
                "a viewer that lives acknowledges what it was sent",
                async || dc.buffered_amount().await == 0,
            )
            .await;
        }

        /// The viewer is killed: nothing of it runs on, and nothing is closed.
        async fn dies(self) -> DeadViewer {
            let _ = self.stop.send(());
            self.stopped.await.expect("the viewer's runtime stopped");
            DeadViewer {
                device: self.device,
                dc: self.dc,
                _end: self._end,
            }
        }
    }

    /// Reads `is` every 10 ms until it holds, for 10 s.
    async fn comes_true(what: &str, is: impl AsyncFn() -> bool) {
        for _ in 0..1_000 {
            if is().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never came true: {what}");
    }

    /// #5081, field 2026-12-26 — the owner's viewer and a follower's are killed
    /// together, and a third viewer is healthy. The owner sends one frame more
    /// and is quiet, as one gated on a dead path is. After 4 s its followers
    /// let it go. The dead one's peer still reads `Connected` then, up to 1.2 s
    /// before ICE misses the viewer, and it ran a pump of its own for a viewer
    /// that is gone, until its session ended: a capture and an encoder, and on
    /// a portal host without a restore token a dialog nobody answers. It runs
    /// none. The healthy one goes on at the release, as before.
    /// In real time, on real peers: the count of the bytes the viewer has not
    /// acknowledged is SCTP's own, and the 5 s are ICE's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dead_viewers_follower_runs_no_pump_when_its_quiet_owner_is_let_go() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-5081-QUIET-REAL");
        let owner = Pipeline::register(key, ObjectId::new());
        let (mut gone, mut healthy) = (
            KillableViewer::connect().await,
            KillableViewer::connect().await,
        );
        let (gones, healthys) = (gone.follows(key).await, healthy.follows(key).await);
        owner.fan_out(&bytes::Bytes::from_static(b"key"), true, 0, 0);
        gone.answers(3).await;
        healthy.answers(3).await;

        let gone = gone.dies().await;
        let quiet_from = tokio::time::Instant::now();
        owner.fan_out(&bytes::Bytes::from_static(b"delta"), false, 0, 0);
        healthy.answers(5).await;
        assert_eq!(
            gone.dc.buffered_amount().await,
            5,
            "what a dead viewer was sent stays unacknowledged"
        );

        let left = |guard: FollowerGuard, pc: Arc<RTCPeerConnection>| async move {
            tokio::time::timeout_at(quiet_from + Duration::from_secs(9), guard.detached_for(&pc))
                .await
                .ok()
                .map(|left| (left, quiet_from.elapsed()))
        };
        let (dead, live) = tokio::join!(
            left(gones, gone.device.clone()),
            left(healthys, healthy.device.clone())
        );
        let (reason, after) = live.expect("the healthy viewer's follower goes on");
        assert_eq!(reason, Some(DetachReason::PipelineClosed));
        assert!(
            after >= OWNER_QUIET_RELEASE && after < Duration::from_millis(5_500),
            "the healthy viewer's follower goes on at the release, not after {after:?}"
        );
        assert_eq!(
            dead, None,
            "a follower whose viewer is gone was let go with its quiet owner, and may run a pump"
        );
        let _ = gone.device.close().await;
        let _ = healthy.device.close().await;
    }

    /// #5081 — only the release of a quiet owner makes a follower wait for its
    /// viewer's answer. An owner that ends (its session closed) and one that a
    /// joiner evicts let their followers go at any moment, and a healthy
    /// viewer then still holds the last frame unacknowledged for a round trip:
    /// a wait there would hold every healthy viewer back. So a follower with
    /// unacknowledged bytes goes on at once after those, and after a quiet
    /// owner it does not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_quiet_owners_follower_waits_for_its_viewers_answer() {
        let _s = serial();
        let mut gone = KillableViewer::connect().await;
        let key = PipelineKey::FfmpegDc("TEST-5081-QUIET-OR-NOT");
        {
            let owner = Pipeline::register(key, ObjectId::new());
            let _first = gone.follows(key).await;
            owner.fan_out(&bytes::Bytes::from_static(b"key"), true, 0, 0);
            gone.answers(3).await;
        }
        let gone = gone.dies().await;
        for (way, waits) in [
            ("its owner ended", false),
            ("its owner was evicted", false),
            ("its owner was quiet", true),
        ] {
            let owner = Pipeline::register(key, ObjectId::new());
            let s = sink(ObjectId::new());
            *s.video_bytes_dc.lock().await = Some(gone.dc.clone());
            let follower = try_join(key, s, 60).expect("join");
            let before = gone.dc.buffered_amount().await;
            owner.fan_out(&bytes::Bytes::from(vec![7; 1_000]), true, 0, 0);
            comes_true("the frame is written", async || {
                gone.dc.buffered_amount().await > before
            })
            .await;
            let owner = match way {
                "its owner ended" => {
                    drop(owner);
                    None
                }
                "its owner was evicted" => {
                    owner.force_stale();
                    assert!(try_join(key, sink(ObjectId::new()), 60).is_none(), "{way}");
                    Some(owner)
                }
                _ => {
                    owner.force_quiet();
                    Some(owner)
                }
            };
            // The watch lets a quiet owner go within 500 ms.
            let left = tokio::time::timeout(
                Duration::from_millis(1_500),
                follower.detached_for(&gone.device),
            )
            .await
            .ok();
            let at_once = Some(Some(DetachReason::PipelineClosed));
            assert_eq!(left, if waits { None } else { at_once }, "{way}");
            drop(owner);
        }
        let _ = gone.device.close().await;
    }

    /// #5081, #3716 — what the wait reads stays readable while the follower's
    /// chunker is parked in a send on the dead path: SCTP takes no more of the
    /// frame, and that send ends with the channel only. A count that waited
    /// for the send would hold the follower for as long.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_bytes_a_dead_viewer_owes_are_readable_while_a_send_is_parked() {
        const FRAME: usize = 512 * 1024;
        let gone = KillableViewer::connect().await.dies().await;
        let dc = gone.dc.clone();
        let mut parked = tokio::spawn(async move {
            for _ in 0..FRAME / 16_384 {
                let _ = dc.send(&bytes::Bytes::from(vec![7; 16_384])).await;
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_secs(1), &mut parked)
                .await
                .is_err(),
            "a dead path took the whole frame"
        );
        let owed = tokio::time::timeout(Duration::from_secs(1), gone.dc.buffered_amount())
            .await
            .expect("the count waited for the parked send");
        assert!(owed > 0 && owed < FRAME, "{owed} bytes");
        parked.abort();
        let _ = gone.device.close().await;
    }

    /// #5081 — the wait itself, on a paused clock: `peer` and `bytes` say what
    /// it reads after so many ms, and the answer is when it went on.
    async fn waits_for_its_viewer(
        peer: impl Fn(u64) -> RTCPeerConnectionState,
        bytes: impl Fn(u64) -> usize,
    ) -> u64 {
        let from = tokio::time::Instant::now();
        let ms = || from.elapsed().as_millis() as u64;
        tokio::time::timeout(
            Duration::from_secs(60),
            until_its_viewer_answers_reading(
                || peer(ms()),
                || std::future::ready(bytes(ms())),
                ObjectId::new(),
            ),
        )
        .await
        .expect("the wait ends");
        ms()
    }

    /// #5081 — a viewer that lives has acknowledged everything by the release,
    /// and its follower goes on at once. One that answers late goes on at the
    /// reading that finds fewer bytes, not at the grace's end.
    #[tokio::test(start_paused = true)]
    async fn a_viewer_that_answers_is_not_waited_for() {
        use RTCPeerConnectionState as S;
        let up = |_| S::Connected;
        assert_eq!(waits_for_its_viewer(up, |_| 0).await, 0, "nothing is owed");
        assert_eq!(
            waits_for_its_viewer(up, |ms| if ms < 200 { 9_000 } else { 0 }).await,
            250,
            "it acknowledged everything before the second reading"
        );
        assert_eq!(
            waits_for_its_viewer(up, |ms| if ms < 200 { 9_000 } else { 8_999 }).await,
            250,
            "it acknowledged some of it: only a viewer that lives does"
        );
    }

    /// #5081 — more bytes at a reading are the follower's own last frame, still
    /// on its way out at the detach, and no answer. The next reading is held
    /// against them: fewer than those is an answer.
    #[tokio::test(start_paused = true)]
    async fn a_frame_still_being_written_is_no_answer() {
        use RTCPeerConnectionState as S;
        let up = |_| S::Connected;
        let writes = |ms: u64| if ms < 200 { 9_000 } else { 25_000 };
        assert_eq!(
            waits_for_its_viewer(up, writes).await,
            SPILL_PEER_GRACE.as_millis() as u64,
            "more bytes, then the same: nobody answered"
        );
        assert_eq!(
            waits_for_its_viewer(up, |ms| if ms < 450 { writes(ms) } else { 12_000 }).await,
            500,
            "fewer than at the reading before, though more than at the first"
        );
    }

    /// #5081 — a viewer that never answers holds its follower for a spill's
    /// grace and no longer: one whose peer stays `Connected` is on a path slow
    /// but alive. A peer that falls ends this wait at the reading that finds
    /// it, for the one that every session down waits in
    /// ([`until_a_pump_may_start`]).
    #[tokio::test(start_paused = true)]
    async fn a_viewer_that_never_answers_is_waited_for_as_after_a_spill() {
        use RTCPeerConnectionState as S;
        assert_eq!(
            waits_for_its_viewer(|_| S::Connected, |_| 5).await,
            SPILL_PEER_GRACE.as_millis() as u64
        );
        for down in [S::Disconnected, S::Failed, S::Closed] {
            assert_eq!(
                waits_for_its_viewer(|ms| if ms < 400 { S::Connected } else { down }, |_| 5).await,
                500,
                "{down:?}"
            );
        }
    }

    fn no_display() -> crate::capture::CaptureUnavailable {
        crate::capture::CaptureUnavailable::new(
            crate::capture::CaptureUnavailableCode::NoDisplay,
            "no desktop session",
        )
    }

    /// The viewer heard the owner's FR-80 reason once: the first message
    /// within `WAIT`, and nothing more for two of the notice's retry periods.
    async fn told_once(heard: &mut tokio::sync::mpsc::UnboundedReceiver<String>) {
        const WAIT: Duration = Duration::from_secs(10);
        let first = tokio::time::timeout(WAIT, heard.recv())
            .await
            .expect("the follower's viewer was never told why there is no picture")
            .expect("the viewer's end closed");
        assert!(
            first.starts_with(r#"{"t":"rc:media-unavailable","code":"no_display","#),
            "the owner's reason, word for word: {first}"
        );
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert!(heard.try_recv().is_err(), "told once, not on every retry");
    }

    /// #3260 — an owner whose capture has no picture tells the followers it
    /// already has why. Before it, a follower opened no capture, heard
    /// nothing, and its viewer read the black canvas as a network fault.
    /// Red without `tell_unavailable`'s delivery.
    #[tokio::test]
    async fn a_follower_is_told_why_its_owner_has_no_picture() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3260-FOLLOWER");
        let owner = Pipeline::register(key, ObjectId::new());
        let (pcs, dc, mut heard) = viewer_channel().await;
        let follower = sink(ObjectId::new());
        *follower.control_dc.lock().await = Some(dc);
        let _guard = try_join(key, follower, 60).expect("join");
        owner.tell_unavailable(&no_display());
        told_once(&mut heard).await;
        for pc in pcs {
            let _ = pc.close().await;
        }
    }

    /// #3260 — and a viewer that joins after the owner said so is told as it
    /// joins. It joins before its control channel exists, as every follower
    /// does (it registers while its peer is built), so the notice waits for
    /// the channel. Red without `try_join`'s replay.
    #[tokio::test]
    async fn a_viewer_joining_later_is_told_too() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3260-JOINER");
        let owner = Pipeline::register(key, ObjectId::new());
        owner.tell_unavailable(&no_display());
        let joiner = sink(ObjectId::new());
        let control = joiner.control_dc.clone();
        let _guard = try_join(key, joiner, 60).expect("join");
        let (pcs, dc, mut heard) = viewer_channel().await;
        *control.lock().await = Some(dc);
        told_once(&mut heard).await;
        for pc in pcs {
            let _ = pc.close().await;
        }
    }

    /// The person at the screen is asked to share it, and the request gives up
    /// in `gives_up_in` (FR-93 P2d-2's portal dialog).
    fn dialog(gives_up_in: Duration) -> crate::capture::OpenWait {
        crate::capture::OpenWait {
            gives_up_in,
            why: crate::capture::WaitFor::Dialog { control: false },
        }
    }

    /// The viewer heard the owner's wait once, within `WAIT`, and nothing more
    /// for two of the notice's retry periods. Its `waits_ms`.
    async fn told_to_wait(heard: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> u64 {
        const WAIT: Duration = Duration::from_secs(10);
        let first = tokio::time::timeout(WAIT, heard.recv())
            .await
            .expect("the follower's viewer was never told that the capture waits on the host")
            .expect("the viewer's end closed");
        let told: serde_json::Value = serde_json::from_str(&first).expect("a JSON notice");
        assert_eq!(told["t"], "rc:media-waiting", "{first}");
        assert_eq!(
            told["for"], "person_at_screen",
            "what the owner waits for: {first}"
        );
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        assert!(heard.try_recv().is_err(), "told once, not on every retry");
        told["waits_ms"].as_u64().expect("waits_ms")
    }

    /// #3423 — an owner whose capture waits on its host tells the followers it
    /// already has, with its own deadline. Before it, a follower's viewer saw no
    /// frame and no reason, and its watchdog re-created the session every 10 s
    /// for as long as the wait lasted. Red without `tell_waiting`'s delivery.
    #[tokio::test]
    async fn a_follower_is_told_its_owner_waits() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3423-FOLLOWER");
        let owner = Pipeline::register(key, ObjectId::new());
        let (pcs, dc, mut heard) = viewer_channel().await;
        let follower = sink(ObjectId::new());
        *follower.control_dc.lock().await = Some(dc);
        let _guard = try_join(key, follower, 60).expect("join");
        owner.tell_waiting(dialog(Duration::from_secs(120)));
        assert_eq!(
            told_to_wait(&mut heard).await,
            120_000,
            "the owner's own deadline"
        );
        for pc in pcs {
            let _ = pc.close().await;
        }
    }

    /// #3423 — a viewer that joins while the owner waits is told the time the
    /// wait has left, not the owner's whole wait: its viewer holds its
    /// watchdog until then. Red without `try_join`'s replay of the wait.
    #[tokio::test]
    async fn a_viewer_joining_during_a_wait_is_told_the_time_left() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3423-JOINER");
        let owner = Pipeline::register(key, ObjectId::new());
        owner.tell_waiting(dialog(Duration::from_secs(120)));
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        let joiner = sink(ObjectId::new());
        let control = joiner.control_dc.clone();
        let _guard = try_join(key, joiner, 60).expect("join");
        let (pcs, dc, mut heard) = viewer_channel().await;
        *control.lock().await = Some(dc);
        let left = told_to_wait(&mut heard).await;
        assert!(
            (60_000..=118_500).contains(&left),
            "the time the wait has left, 1.5 s in: {left} ms"
        );
        for pc in pcs {
            let _ = pc.close().await;
        }
    }

    /// #3423 — a wait is over at the owner's next frame, and one past its own
    /// deadline is over too: a viewer that joins after either is told nothing,
    /// so no notice outlives what it describes.
    #[tokio::test]
    async fn a_viewer_joining_after_a_wait_ends_is_told_nothing() {
        let _s = serial();
        for (key, by_frame, ends) in [
            ("TEST-3423-FRAME", true, "the owner's next frame"),
            ("TEST-3423-DEADLINE", false, "the wait's own deadline"),
        ] {
            let key = PipelineKey::FfmpegDc(key);
            let owner = Pipeline::register(key, ObjectId::new());
            if by_frame {
                owner.tell_waiting(dialog(Duration::from_secs(120)));
                owner.on_frame();
            } else {
                owner.tell_waiting(dialog(Duration::from_millis(200)));
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
            let (pcs, dc, mut heard) = viewer_channel().await;
            let joiner = sink(ObjectId::new());
            *joiner.control_dc.lock().await = Some(dc);
            let _guard = try_join(key, joiner, 60).expect("join");
            tokio::time::sleep(Duration::from_millis(1_500)).await;
            assert!(
                heard.try_recv().is_err(),
                "a joiner after {ends} was told of a wait that is over"
            );
            for pc in pcs {
                let _ = pc.close().await;
            }
        }
    }

    /// #3423 — a wait that ends with no capture (the dialog was refused, or
    /// gave up) is replaced by the reason: a viewer that joins then is told
    /// why there is no picture, and nothing about a wait.
    #[tokio::test]
    async fn a_wait_that_ends_with_no_capture_is_told_as_its_reason() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3423-REPLACED");
        let owner = Pipeline::register(key, ObjectId::new());
        owner.tell_waiting(dialog(Duration::from_secs(120)));
        owner.tell_unavailable(&no_display());
        let (pcs, dc, mut heard) = viewer_channel().await;
        let joiner = sink(ObjectId::new());
        *joiner.control_dc.lock().await = Some(dc);
        let _guard = try_join(key, joiner, 60).expect("join");
        told_once(&mut heard).await;
        for pc in pcs {
            let _ = pc.close().await;
        }
    }

    /// #3260, #3423 — a capture that had no picture and then has one (a reopen
    /// found a capture: the FFmpeg pump's transport flip reopens whatever it
    /// holds) drops the kept reason at its first frame, so a viewer that joins
    /// after that is not told there is no picture. Red if a frame clears only
    /// a wait.
    #[tokio::test]
    async fn a_viewer_joining_after_the_capture_recovers_is_told_nothing() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3423-RECOVERED");
        let owner = Pipeline::register(key, ObjectId::new());
        owner.tell_unavailable(&no_display());
        owner.on_frame();
        let (pcs, dc, mut heard) = viewer_channel().await;
        let joiner = sink(ObjectId::new());
        *joiner.control_dc.lock().await = Some(dc);
        let _guard = try_join(key, joiner, 60).expect("join");
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(
            heard.try_recv().is_err(),
            "a joiner after the capture recovered was told it has no picture"
        );
        for pc in pcs {
            let _ = pc.close().await;
        }
    }

    // ── FR-135 R8 (I6): the followers through `FanOutSink` ──

    /// Wait (bounded) until `done` holds on the pipeline's inner state.
    async fn until(owner: &Pipeline, done: impl Fn(&PipelineInner) -> bool) -> bool {
        for _ in 0..500 {
            if done(&owner.inner.lock().unwrap()) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        false
    }

    #[tokio::test]
    async fn the_fan_out_sink_reaches_the_followers_through_its_task() {
        use crate::encode::stage::Followers;
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-R8-FAN-A");
        let owner = Arc::new(Pipeline::register(key, ObjectId::new()));
        let follower = sink(ObjectId::new());
        let native = follower.capture_native_dims.clone();
        let _guard = try_join(key, follower, 60).expect("join");
        let (fan, task) = FanOutSink::start(owner.clone());
        let task = tokio::spawn(task);
        fan.fan_out(&bytes::Bytes::from_static(b"key"), true, 7, 9);
        fan.fan_out(&bytes::Bytes::from_static(b"delta"), false, 7, 9);
        assert!(
            until(&owner, |i| i.followers[0].synced).await,
            "the key frame reached the follower through the task"
        );
        assert!(until(&owner, |_| native.load(Relaxed) == 7).await);
        assert!(!fan.congested(), "a follower with room is not congested");
        drop(fan);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .expect("the task ends with its sink")
            .expect("no panic");
    }

    #[tokio::test]
    async fn a_unit_the_fan_out_could_not_take_desyncs_every_follower() {
        use crate::encode::stage::Followers;
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-R8-FAN-B");
        let owner = Arc::new(Pipeline::register(key, ObjectId::new()));
        let _guard = try_join(key, sink(ObjectId::new()), 60).expect("join");
        let _ = owner.take_keyframe_requested();
        // A channel of one, and its task not yet running: the key frame waits
        // in it, and the delta after it is lost.
        let (fan, task) = FanOutSink::start_at(owner.clone(), 1);
        fan.fan_out(&bytes::Bytes::from_static(b"key"), true, 0, 0);
        fan.fan_out(&bytes::Bytes::from_static(b"delta"), false, 0, 0);
        let task = tokio::spawn(task);
        assert!(
            until(&owner, |i| i.kf_needed && !i.followers[0].synced).await,
            "the follower waits for a key frame, and the owner is asked one"
        );
        // A delta after the loss never reaches the desynced follower.
        fan.fan_out(&bytes::Bytes::from_static(b"delta"), false, 0, 0);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!owner.inner.lock().unwrap().followers[0].synced);
        drop(fan);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn the_fan_out_task_beats_for_the_stage_only_while_the_stage_beats() {
        use crate::encode::stage::Followers;
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-R8-FAN-C");
        let owner = Arc::new(Pipeline::register(key, ObjectId::new()));
        let (fan, task) = FanOutSink::start(owner.clone());
        let task = tokio::spawn(task);
        owner.force_stale();
        let stale = owner.inner.lock().unwrap().last_beat_ms.load(Relaxed);
        // No beat from the stage: the task never beats on its own.
        tokio::time::sleep(FAN_OUT_IDLE * 3).await;
        assert_eq!(
            owner.inner.lock().unwrap().last_beat_ms.load(Relaxed),
            stale
        );
        fan.beat();
        assert!(
            until(&owner, |i| i.last_beat_ms.load(Relaxed) > stale).await,
            "the stage's beat reaches the pipeline"
        );
        drop(fan);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn fan_out_gates_joiner_on_keyframe_then_streams() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-D");
        let owner = Pipeline::register(key, ObjectId::new());
        let _guard = try_join(key, sink(ObjectId::new()), 60).expect("join");

        let delta = bytes::Bytes::from_static(b"delta");
        let kf = bytes::Bytes::from_static(b"key");
        // Deltas before the first keyframe are skipped for the joiner.
        owner.fan_out(&delta, false, 0, 0);
        {
            let inner = owner.inner.lock().unwrap();
            assert!(!inner.followers[0].synced);
            assert_eq!(
                inner.followers[0].send_tx.capacity(),
                FOLLOWER_SEND_DEPTH,
                "no delta queued pre-sync"
            );
        }
        // The keyframe syncs and is forwarded; deltas flow after.
        owner.fan_out(&kf, true, 0, 0);
        owner.fan_out(&delta, false, 0, 0);
        let inner = owner.inner.lock().unwrap();
        assert!(inner.followers[0].synced);
        assert_eq!(
            inner.followers[0].send_tx.capacity(),
            FOLLOWER_SEND_DEPTH - 2,
            "kf + delta queued"
        );
    }

    #[tokio::test]
    async fn fan_out_full_queue_desyncs_and_requests_idr() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-E");
        let owner = Pipeline::register(key, ObjectId::new());
        let _guard = try_join(key, sink(ObjectId::new()), 60).expect("join");

        let kf = bytes::Bytes::from_static(b"key");
        let delta = bytes::Bytes::from_static(b"delta");
        owner.fan_out(&kf, true, 0, 0);
        // Fill the queue (chunker can't drain: DC handle is None → it parks
        // on recv, then discards; but we saturate faster than it drains by
        // never yielding to it inside this sync loop).
        for _ in 0..(FOLLOWER_SEND_DEPTH + 4) {
            owner.fan_out(&delta, false, 0, 0);
        }
        let inner = owner.inner.lock().unwrap();
        assert!(!inner.followers[0].synced, "overflow desyncs the follower");
        assert!(inner.kf_needed, "resync IDR requested");
    }

    #[tokio::test]
    async fn merges_take_the_floor() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-F");
        let owner = Pipeline::register(key, ObjectId::new());
        let s = sink(ObjectId::new());
        *s.target_resolution.lock().unwrap() = TargetResolution::Fixed {
            width: 1280,
            height: 720,
        };
        s.quality_state.store(0, Relaxed);
        let _g = try_join(key, s, 60).expect("join");

        // Resolution: the smaller area wins.
        let merged = owner.merged_target(TargetResolution::Fixed {
            width: 2560,
            height: 1440,
        });
        assert_eq!(
            merged,
            TargetResolution::Fixed {
                width: 1280,
                height: 720
            }
        );
        // Native owner + Fixed follower → the Fixed constraint.
        let merged = owner.merged_target(TargetResolution::Native);
        assert_eq!(
            merged,
            TargetResolution::Fixed {
                width: 1280,
                height: 720
            }
        );
        // Quality: min.
        assert_eq!(owner.min_quality(2), 0);
    }

    /// FR-119 P2b-2 — the frame-rate ask merges to the smallest, and a viewer
    /// that asked nothing holds the stream at today's rate.
    #[tokio::test]
    async fn the_frame_rate_ask_takes_the_floor() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-FPS");
        let owner = Pipeline::register(key, ObjectId::new());
        assert_eq!(owner.merged_fps_ask(Some(144)), Some(144), "alone");
        let s = sink(ObjectId::new());
        let follower_report = s.viewer_report.clone();
        let _g = try_join(key, s, 60).expect("join");
        assert_eq!(owner.merged_fps_ask(Some(144)), None, "it asked nothing");
        follower_report.store_fps_ask(120);
        assert_eq!(owner.merged_fps_ask(Some(144)), Some(120));
        assert_eq!(owner.merged_fps_ask(None), None);
    }

    /// FR-135 R2 — the slowest screen that has said holds the stream, and a
    /// viewer yet to measure is no floor, or a late joiner would lift a cap the
    /// owner's own screen set.
    #[tokio::test]
    async fn the_viewers_refresh_takes_the_slowest_that_said() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-VIEWER-HZ");
        let owner = Pipeline::register(key, ObjectId::new());
        assert_eq!(owner.merged_viewer_hz(None), None, "nobody said");
        assert_eq!(owner.merged_viewer_hz(Some(144)), Some(144), "alone");
        let s = sink(ObjectId::new());
        let follower_report = s.viewer_report.clone();
        let _g = try_join(key, s, 60).expect("join");
        assert_eq!(
            owner.merged_viewer_hz(Some(144)),
            Some(144),
            "a follower yet to measure"
        );
        follower_report.store_viewer_hz(60);
        assert_eq!(owner.merged_viewer_hz(Some(144)), Some(60));
        assert_eq!(owner.merged_viewer_hz(None), Some(60), "the owner yet to");
    }

    // P8 Phase 4 — the mixed-dial predicate: false with no followers,
    // false when everyone matches the owner, true on either a Priority
    // or a resolution-pick divergence.
    #[tokio::test]
    async fn dials_mixed_detects_any_divergence() {
        let _s = serial();
        use crate::encode::priority::{BALANCED, SMOOTHER};
        let key = PipelineKey::FfmpegDc("TEST-MIXED");
        let owner = Pipeline::register(key, ObjectId::new());
        assert!(
            !owner.dials_mixed(BALANCED, TargetResolution::Native),
            "no followers = nothing shared, nothing mixed"
        );

        let s = sink(ObjectId::new());
        s.priority.store(BALANCED, Relaxed);
        let _g = try_join(key, s, 60).expect("join");
        assert!(
            !owner.dials_mixed(BALANCED, TargetResolution::Native),
            "identical dials are not mixed"
        );
        assert!(
            owner.dials_mixed(SMOOTHER, TargetResolution::Native),
            "priority divergence is mixed"
        );
        assert!(
            owner.dials_mixed(
                BALANCED,
                TargetResolution::Fixed {
                    width: 1280,
                    height: 720
                }
            ),
            "resolution-pick divergence is mixed"
        );
    }

    #[tokio::test]
    async fn step_viewer_windows_returns_max_follower_divisor() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-G");
        let owner = Pipeline::register(key, ObjectId::new());
        let s = sink(ObjectId::new());
        let report = s.viewer_report.clone();
        let _g = try_join(key, s, 60).expect("join");

        // The follower reports a struggling 20 fps decode → its controller
        // caps below 20 → divisor > 1. Owner's divisor 1 → max wins.
        report.store_report(crate::encode::viewer_rate::pack_report(20, true));
        let div = owner.step_viewer_windows(1, 60);
        assert!(
            div > 1,
            "struggling follower must raise the shared divisor, got {div}"
        );
    }

    /// FR-167 D35a (#5551) — two viewers of one stream: under `viewer_pace` the
    /// capture runs at the slowest viewer's cap, as the divisor was the largest.
    /// A follower with no cap asks for none.
    #[tokio::test]
    async fn the_slowest_follower_s_cap_paces_the_capture() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-D35A");
        let owner = Pipeline::register(key, ObjectId::new());
        assert_eq!(owner.pace_viewers(60), None, "alone");
        let (a, b) = (sink(ObjectId::new()), sink(ObjectId::new()));
        let (says_a, says_b) = (a.viewer_report.clone(), b.viewer_report.clone());
        let _a = try_join(key, a, 60).expect("join");
        let _b = try_join(key, b, 60).expect("join");
        owner.step_viewer_windows(1, 60);
        assert_eq!(owner.pace_viewers(60), None, "nobody struggles");
        // One that halves, and one for which half is too much.
        says_a.store_report(crate::encode::viewer_rate::pack_report(50, true));
        for decoded in [40, 30, 20] {
            says_b.store_report(crate::encode::viewer_rate::pack_report(decoded, true));
        }
        assert_eq!(owner.pace_viewers(60), Some(19), "of 30 and 19");
        // The spill gate reads the same cap, as the divisor that would send it.
        assert_eq!(owner.step_viewer_windows(1, 60), 4);
    }

    /// FR-167 D35a — `ROOMLERD_VIEWER_RATE=0` switches the cap off on the path too: the
    /// session's own viewer's and a follower's. In a copy of this binary, since the key
    /// is the whole process's. The control is the same with the key at 1.
    #[test]
    fn with_the_viewer_rate_off_viewer_pace_caps_nobody() {
        let name = "media_share::tests::two_viewers_behind_on_viewer_pace";
        for (key, caps) in [("0", "None None"), ("1", "Some(30) Some(30)")] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([name, "--exact", "--ignored", "--nocapture"])
                .env("ROOMLERD_VIEWER_RATE", key)
                .output()
                .expect("a copy of this test binary");
            let said = String::from_utf8_lossy(&out.stdout).into_owned();
            let caps = format!("D35A caps: {caps}");
            assert!(said.contains(&caps), "{key}: {said}");
        }
    }

    /// What the cell above reads: the owner's cap, and a follower's.
    #[tokio::test]
    #[ignore = "the copy that `with_the_viewer_rate_off_viewer_pace_caps_nobody` starts"]
    async fn two_viewers_behind_on_viewer_pace() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-D35A-RATE");
        let owner = Pipeline::register(key, ObjectId::new());
        let behind = crate::encode::viewer_rate::pack_report(33, true);
        let paths = crate::encode::viewer_pace_cells::paths("viewer_pace");
        let now = std::time::Instant::now();
        let mut gov =
            crate::encode::governor::RateGovernor::new(60, 6, Default::default(), 0, None, now)
                .with_viewer_pace(&paths, ObjectId::new());
        let mut rate = |own: &crate::encode::viewer_rate::ViewerFeedback| {
            gov.follow_viewers(own, |fps| owner.pace_viewers(fps), 60, None);
            let rate = crate::encode::viewer_pace_cells::rate_now(&gov, 60);
            (rate < 60).then_some(rate)
        };
        // The session's own viewer falls behind, and then, with a fresh one, a follower.
        let own = crate::encode::viewer_rate::ViewerFeedback::new();
        rate(&own);
        own.store_report(behind);
        let owner_s = rate(&own);
        let (fresh, s) = (
            crate::encode::viewer_rate::ViewerFeedback::new(),
            sink(ObjectId::new()),
        );
        let says = s.viewer_report.clone();
        let _follower = try_join(key, s, 60).expect("join");
        owner.step_viewer_windows(1, 60);
        rate(&fresh);
        says.store_report(behind);
        println!("D35A caps: {owner_s:?} {:?}", rate(&fresh));
    }

    /// FR-167 D35a — a follower's cap moves on that viewer's own reports. The owner's
    /// windows close once a second whether one came or not, and a window without one
    /// says nothing of the viewer.
    #[tokio::test]
    async fn a_follower_s_cap_moves_on_its_own_reports_alone() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-D35A-OWN");
        let owner = Pipeline::register(key, ObjectId::new());
        let s = sink(ObjectId::new());
        let says = s.viewer_report.clone();
        let _follower = try_join(key, s, 60).expect("join");
        owner.step_viewer_windows(1, 60);
        assert_eq!(owner.pace_viewers(60), None, "nobody struggles");
        says.store_report(crate::encode::viewer_rate::pack_report(33, true));
        owner.step_viewer_windows(1, 60);
        let cut = owner.pace_viewers(60);
        assert!(cut.is_some(), "the viewer struggles");
        for window in 0..10 {
            owner.step_viewer_windows(1, 60);
            assert_eq!(owner.pace_viewers(60), cut, "window {window} with no word");
        }
    }

    #[tokio::test]
    async fn spill_evicts_the_deviant_follower_after_sustained_windows() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-H");
        let owner = Pipeline::register(key, ObjectId::new());
        let s = sink(ObjectId::new());
        let report = s.viewer_report.clone();
        let guard = try_join(key, s, 60).expect("join");

        // Drive the follower to the floor divisor (cap 12 → divisor 5 at 60)
        // while the owner stays at divisor 1 → ratio 5 ≥ SPILL_RATIO.
        for _ in 0..SPILL_AFTER_WINDOWS + 6 {
            report.store_report(crate::encode::viewer_rate::pack_report(5, true));
            owner.step_viewer_windows(1, 60);
        }
        assert_eq!(owner.follower_count(), 0, "deviant follower spilled");
        assert_eq!(guard.detached().await, DetachReason::Spilled);
    }

    #[tokio::test]
    async fn spill_respects_the_pipeline_budget() {
        let _s = serial();
        // Two pipelines registered = budget exhausted → no spilling even
        // under sustained deviation.
        let key = PipelineKey::FfmpegDc("TEST-I");
        let other = Pipeline::register(PipelineKey::FfmpegDc("TEST-I2"), ObjectId::new());
        let owner = Pipeline::register(key, ObjectId::new());
        let s = sink(ObjectId::new());
        let report = s.viewer_report.clone();
        let _g = try_join(key, s, 60).expect("join");

        for _ in 0..SPILL_AFTER_WINDOWS * 2 {
            report.store_report(crate::encode::viewer_rate::pack_report(5, true));
            owner.step_viewer_windows(1, 60);
        }
        assert_eq!(
            owner.follower_count(),
            1,
            "budget-capped pipeline keeps the slow viewer (floor holds)"
        );
        drop(other);
    }

    /// P7b — the merge-aware refine-eligibility decision table. Every
    /// cap-contributing dial must be refine-applicable; no-cap dials
    /// (Sharper anywhere; Balanced on direct) never block.
    ///
    /// Env hygiene: `idle_refine_applies` consults
    /// ROOMLERD_IDLE_REFINE_BALANCED for the Balanced rows — cleared
    /// up front so the table asserts the DEFAULT (ON since P7c) semantics,
    /// then set to "0" for the blocked-Balanced rows and removed again
    /// before the serial guard drops. (The env flip itself is locked by
    /// `encode::tests::idle_refine_applies_matrix`; that test restores the
    /// var after itself, so the cross-module interleaving window is µs.)
    #[tokio::test]
    async fn merged_refine_eligible_decision_table() {
        let _s = serial();
        // rc.445 — the dial caps (and with them this whole merge) exist
        // only behind the restore switch now; hold the shared env lock
        // since `encode::tests` also toggles this var.
        let _env = crate::encode::RELAY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // SAFETY: same contract as the sibling env-clearing tests.
        unsafe {
            tunnel_core::env::test_env::clear("IDLE_REFINE_BALANCED");
            tunnel_core::env::test_env::set_as("ROOMLERD_", "PRIORITY_RES_CAP", "1");
        }
        use crate::encode::priority::{BALANCED, SHARPER, SMOOTHER};
        let key = PipelineKey::FfmpegDc("TEST-REFINE");
        let owner = Pipeline::register(key, ObjectId::new());

        // Single viewer reduces to idle_refine_applies(own): Smoother
        // refines, Sharper is vacuously eligible (no cap — the caller's
        // merged-cap-clamps gate is what makes it a no-op), and since P7c
        // Balanced's B1 relay cap is liftable by default too.
        assert!(owner.merged_refine_eligible(SMOOTHER, true));
        assert!(owner.merged_refine_eligible(SMOOTHER, false));
        assert!(owner.merged_refine_eligible(SHARPER, true));
        assert!(owner.merged_refine_eligible(BALANCED, true));
        assert!(owner.merged_refine_eligible(BALANCED, false));

        // THE field case (winhost-b 2026-08-20): owner=Sharper +
        // follower=Smoother — the follower's liftable cap clamps, Sharper
        // contributes none ⇒ eligible.
        let s = sink(ObjectId::new());
        let follower_prio = s.priority.clone();
        follower_prio.store(SMOOTHER, std::sync::atomic::Ordering::Relaxed);
        let guard = try_join(key, s, 60).expect("join");
        assert!(owner.merged_refine_eligible(SHARPER, true));
        assert!(owner.merged_refine_eligible(SHARPER, false));

        // With the Balanced kill switch thrown, a Balanced dial's relay cap
        // is NOT liftable: single-viewer Balanced blocks, and a Smoother
        // owner + Balanced follower blocks on relay; on direct Balanced
        // contributes no cap ⇒ eligible either way.
        unsafe { tunnel_core::env::test_env::set_as("ROOMLERD_", "IDLE_REFINE_BALANCED", "0") };
        follower_prio.store(BALANCED, std::sync::atomic::Ordering::Relaxed);
        assert!(!owner.merged_refine_eligible(SMOOTHER, true));
        assert!(owner.merged_refine_eligible(SMOOTHER, false));
        assert!(!owner.merged_refine_eligible(BALANCED, true));
        unsafe { tunnel_core::env::test_env::clear("IDLE_REFINE_BALANCED") };

        // Default-on: the same mixed pair is eligible on relay too.
        assert!(owner.merged_refine_eligible(SMOOTHER, true));

        // Back to an all-liftable pair.
        follower_prio.store(SMOOTHER, std::sync::atomic::Ordering::Relaxed);
        assert!(owner.merged_refine_eligible(SMOOTHER, true));

        // Follower leaves → single-viewer semantics return.
        drop(guard);
        assert_eq!(owner.follower_count(), 0);
        assert!(owner.merged_refine_eligible(SHARPER, true));
        drop(owner);
        // rc.445 default (caps off): nothing can block — eligibility is
        // vacuous, matching the caller's capped_below_native=false gate.
        unsafe { tunnel_core::env::test_env::clear("PRIORITY_RES_CAP") };
        let owner = Pipeline::register(key, ObjectId::new());
        assert!(owner.merged_refine_eligible(SMOOTHER, true));
        assert!(owner.merged_refine_eligible(BALANCED, true));
        drop(owner);
    }

    #[test]
    fn ratio_and_target_helpers() {
        assert!(ratio_qualifies(1, 4, 4));
        assert!(!ratio_qualifies(1, 3, 4));
        assert!(ratio_qualifies(2, 8, 4));
        assert!(!ratio_qualifies(0, 0, 2));

        let a = TargetResolution::Fixed {
            width: 1920,
            height: 1080,
        };
        let b = TargetResolution::Fixed {
            width: 1280,
            height: 720,
        };
        assert_eq!(smaller_target(a, b), b);
        assert_eq!(smaller_target(b, a), b);
        assert_eq!(smaller_target(TargetResolution::Native, a), a);
        assert_eq!(
            smaller_target(TargetResolution::Native, TargetResolution::Native),
            TargetResolution::Native
        );
    }

    /// #3671 — once the desktop's X server is gone, a pipeline whose capture
    /// was opened on it takes no joiner: not one that finds it in the
    /// registry, and not one that fetched it before it was retired (it reads
    /// `closed` under the pipeline's lock). The next session of that profile
    /// owns the key afresh, with a pump and a capture of its own.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_retired_pipeline_takes_no_joiner_and_its_key_is_free_for_a_new_owner() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3671-RETIRED");
        let old = Pipeline::register(key, ObjectId::new());
        retire_all();
        assert!(
            try_join(key, sink(ObjectId::new()), 60).is_none(),
            "a joiner followed a capture of the old X server"
        );
        assert!(
            old.inner.lock().unwrap().closed,
            "a joiner that fetched the pipeline before the retire would join it"
        );
        let new = Pipeline::register(key, ObjectId::new());
        let joined = try_join(key, sink(ObjectId::new()), 60).expect("the new owner takes joiners");
        assert_eq!((new.follower_count(), old.follower_count()), (1, 0));
        drop(joined);
    }

    /// #3671 — a retired owner keeps the followers it had, since the desktop's
    /// supervisor tells those sessions to reconnect and a detach would send
    /// each into an open refused while the desktop is down. They leave when
    /// the owner ends, as before. Its end leaves the entry of the owner that
    /// registered the key after the retire.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_retired_owner_keeps_its_followers_and_its_end_leaves_the_new_owners_entry() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3671-KEPT");
        let old = Pipeline::register(key, ObjectId::new());
        let told = try_join(key, sink(ObjectId::new()), 60).expect("joined before the exit");
        retire_all();
        let new = Pipeline::register(key, ObjectId::new());
        assert!(new.registered, "the key was not free after the retire");
        assert_eq!(old.follower_count(), 1, "the retire detached a follower");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), told.detached())
                .await
                .is_err(),
            "the retire detached a follower"
        );
        drop(old);
        assert_eq!(told.detached().await, DetachReason::PipelineClosed);
        assert!(
            registry()
                .lock()
                .unwrap()
                .get(&key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &new.inner)),
            "the retired owner's end took the new owner's entry"
        );
    }

    /// #3918 — a pipeline whose owner was told that it has no picture of this
    /// device's virtual desktop takes no joiner while nothing known to be off
    /// X has been published for it (here nothing is published), whichever
    /// told it: the tell (its capture was on an X server that is gone) or its
    /// own refused open.
    /// It is closed and its entry removed, as a retire leaves one: its owner
    /// and the follower it had go on, told, and the next session of the
    /// profile owns the key afresh, with a capture of its own.
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    #[tokio::test]
    async fn a_pipeline_whose_owner_has_no_picture_takes_no_joiner() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3918-NO-PICTURE");
        let owner = ObjectId::new();
        let old = Pipeline::register(key, owner);
        let told =
            try_join(key, sink(ObjectId::new()), 60).expect("joined before the owner was told");
        crate::input::mark_no_picture(owner);
        let refused = try_join(key, sink(ObjectId::new()), 60).is_none();
        let followers_after_the_refusal = old.follower_count();
        let new = Pipeline::register(key, ObjectId::new());
        let joined = try_join(key, sink(ObjectId::new()), 60);
        crate::input::x_follow::no_picture::forget(owner);
        assert!(
            refused,
            "a new viewer followed the pipeline of an owner with no picture"
        );
        assert!(old.inner.lock().unwrap().closed);
        // The refused joiner is not attached to the old pipeline, and the
        // told follower is not detached from it: exactly the one it had.
        assert_eq!(
            followers_after_the_refusal, 1,
            "the refused joiner was attached to the old pipeline, or its follower was detached"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), told.detached())
                .await
                .is_err(),
            "the refusal detached the told owner's follower"
        );
        assert!(new.registered, "the key was not free for a new owner");
        assert!(joined.is_some(), "the new owner takes joiners");
        // The old pipeline's end leaves the new owner's entry under the key.
        drop(old);
        assert_eq!(told.detached().await, DetachReason::PipelineClosed);
        assert!(
            registry()
                .lock()
                .unwrap()
                .get(&key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &new.inner)),
            "the told owner's end took the new owner's entry"
        );
        drop((joined, new));
    }

    /// #3918 — an owner silent past [`PIPELINE_STALE`] is
    /// evicted as on master (rc.443), marked or not: the join is refused, its
    /// followers are detached with `PipelineClosed`, so that they re-dispatch,
    /// and the key is ownable again. The mark's refusal is for an owner that
    /// is beating. Here the owner is marked, its capture is not known to be
    /// off X, and it has one follower.
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    #[tokio::test]
    async fn a_marked_owner_silent_past_the_stale_horizon_is_evicted_with_its_followers() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3918-MARKED-STALE");
        let owner = ObjectId::new();
        let wedged = Pipeline::register(key, owner);
        let follower =
            try_join(key, sink(ObjectId::new()), 60).expect("joined before the owner was told");
        crate::input::mark_no_picture(owner);
        wedged.force_stale();
        let refused = try_join(key, sink(ObjectId::new()), 60).is_none();
        let entry_left = registry().lock().unwrap().get(&key).is_some();
        let detached = tokio::time::timeout(Duration::from_millis(50), follower.detached())
            .await
            .ok();
        let followers_left = wedged.follower_count();
        let fresh = Pipeline::register(key, ObjectId::new());
        let joined = try_join(key, sink(ObjectId::new()), 60);
        crate::input::x_follow::no_picture::forget(owner);
        assert!(refused, "a new viewer followed a marked owner's corpse");
        assert!(wedged.inner.lock().unwrap().closed);
        assert!(!entry_left, "the eviction left the marked corpse's entry");
        assert_eq!(
            (detached, followers_left),
            (Some(DetachReason::PipelineClosed), 0),
            "a marked owner silent past the stale horizon kept its follower"
        );
        assert!(fresh.registered, "the key was not ownable again");
        assert!(joined.is_some(), "the fresh owner takes joiners");
        // The evicted owner's late drop leaves the fresh owner's entry.
        drop(wedged);
        assert!(
            registry()
                .lock()
                .unwrap()
                .get(&key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &fresh.inner)),
            "the evicted owner's late drop took the fresh owner's entry"
        );
        drop((joined, fresh));
    }

    /// #3918 — every capture arm, in the one list the join tests walk. A new
    /// arm does not compile until [`reads_x`], right below, decides it; it
    /// reaches this list only by hand, so an arm decided there and left out
    /// here is not walked by the join tests. `CaptureArm::from_wire` keeps its
    /// own list: an arm this list names that is missing there fails closed,
    /// and `every_capture_arm_is_decided_on_or_off_x_and_what_is_unknown_fails_closed`
    /// turns red.
    const EVERY_ARM: [crate::capture::CaptureArm; 4] = [
        crate::capture::CaptureArm::Drm,
        crate::capture::CaptureArm::Mutter,
        crate::capture::CaptureArm::Portal,
        crate::capture::CaptureArm::X11,
    ];

    /// Whether `arm` reads an X server, decided here by hand. No wildcard: a
    /// new arm does not compile until it is decided, beside [`EVERY_ARM`].
    fn reads_x(arm: crate::capture::CaptureArm) -> bool {
        use crate::capture::CaptureArm;
        match arm {
            CaptureArm::X11 => true,
            CaptureArm::Drm | CaptureArm::Mutter | CaptureArm::Portal => false,
        }
    }

    /// An `rc:video-info` payload naming `arm` as [`CAPTURE_ARM`], in the
    /// producer's shape (`peer::video_info_payload`).
    fn info_naming(arm: &str) -> String {
        format!(r#"{{"t":"rc:video-info","{CAPTURE_ARM}":"{arm}","attended":false}}"#)
    }

    /// The text of `peer.rs` as compiled, for the tests that pin what it does
    /// with this module's pipelines and payloads.
    const PEER_RS: &str = include_str!("peer.rs");

    /// The fn of `peer.rs` whose head is `head`, to its closing brace at the
    /// start of a line. Fails unless there is exactly one, so a rename cannot
    /// make a test pass by reading nothing.
    fn peer_fn(head: &str) -> String {
        // A Windows checkout has CRLF line ends.
        let src = PEER_RS.replace("\r\n", "\n");
        assert_eq!(src.matches(head).count(), 1, "one `{head}` in peer.rs");
        let rest = &src[src.find(head).expect(head)..];
        rest[..rest.find("\n}\n").expect("the fn's end")].to_string()
    }

    /// `peer.rs` as compiled outside its tests: each `#[cfg(test)]` item at
    /// the top level (all of them are modules) is cut out, to its closing
    /// brace at the start of a line.
    fn peer_outside_tests() -> String {
        let mut src = PEER_RS.replace("\r\n", "\n");
        while let Some(at) = src.find("\n#[cfg(test)]\n") {
            let len = src[at + 1..].find("\n}\n").expect("a test item's end") + 3;
            src.replace_range(at + 1..at + 1 + len, "");
        }
        src
    }

    /// Every capture open in `body`, each to its closing paren, with where it
    /// starts: a call of `capture::open…(`, whichever open function it names
    /// (`open_default_async`, `open_async`, a later one). A mention that is
    /// not a call is left out, and so are the two `open_*` predicates, which
    /// open nothing.
    fn capture_opens(body: &str) -> Vec<(usize, &str)> {
        const OPEN: &str = "capture::open";
        const OPENS_NOTHING: [&str; 2] = ["capture::open_has_session(", "capture::open_abandoned("];
        body.match_indices(OPEN)
            .filter_map(|(at, _)| {
                let call = &body[at..];
                let paren =
                    call.find(|c: char| c != '_' && c != ':' && !c.is_ascii_alphanumeric())?;
                if !call[paren..].starts_with('(')
                    || OPENS_NOTHING.iter().any(|p| call.starts_with(p))
                {
                    return None;
                }
                let mut depth = 0usize;
                let end = call[paren..]
                    .char_indices()
                    .find_map(|(i, c)| match c {
                        '(' => {
                            depth += 1;
                            None
                        }
                        ')' => {
                            depth -= 1;
                            (depth == 0).then_some(paren + i)
                        }
                        _ => None,
                    })
                    .expect("the open's closing paren");
                Some((at, &call[..=end]))
            })
            .collect()
    }

    /// #3918 — every open of a registered pipeline's capturer
    /// is built with the clearing builder, `peer::shared_media_waiting_hook`:
    /// a reopen's start clears the capture the pipeline published
    /// ([`Pipeline::capture_opens_again`]). An open built with the plain
    /// `media_waiting_hook` would let a marked owner's pipeline take a joiner
    /// on the arm of the capturer it replaced. Read from the source as
    /// compiled, in both DC pumps by name, through whichever capture open
    /// function a call names; a pump or an open this cannot find
    /// fails, and so does a `Pipeline::register(` outside the two dispatchers,
    /// which a third pump would escape the reads with. #5081 — without an
    /// exception: both pumps own their pipeline before their first open, and
    /// viewers can join it from then on.
    #[test]
    fn every_open_of_a_registered_pipelines_capturer_clears_its_published_capture() {
        const REGISTER: &str = "Pipeline::register(";
        const ENTER: &str = "media_share::join_or_own(";
        const CLEARING: &str = "shared_media_waiting_hook(";
        for (pump, least) in [("media_pump_ffmpeg_dc", 3), ("media_pump_vp9_444_dc", 2)] {
            let body = peer_fn(&format!("async fn {pump}("));
            let opens = capture_opens(&body);
            assert!(opens.len() >= least, "{pump} opens {} times", opens.len());
            for (_, open) in &opens {
                assert!(
                    open.contains(CLEARING),
                    "{pump}: an open that clears nothing: {open}"
                );
            }
        }
        // Pipelines are made for these two pumps only, in their dispatchers.
        for text in [REGISTER, ENTER] {
            let dispatchers: usize = ["run_ffmpeg_dc_session", "run_vp9_444_dc_session"]
                .iter()
                .map(|name| {
                    let here = peer_fn(&format!("async fn {name}(")).matches(text).count();
                    assert_eq!(here, 1, "one `{text}` in {name}");
                    here
                })
                .sum();
            assert_eq!(
                peer_outside_tests().matches(text).count(),
                dispatchers,
                "a `{text}` in peer.rs outside the two dispatchers: name its pump in this test"
            );
        }
    }

    /// #3918 — the field [`names_a_capture_off_x`] reads is
    /// the one `peer::video_info_payload` writes, read from that fn's source
    /// as compiled: a rename on either side fails here. The join tests build
    /// their payloads with the same [`CAPTURE_ARM`] ([`info_naming`]).
    #[test]
    fn the_capture_arm_field_is_read_as_its_producer_spells_it() {
        let producer = peer_fn("fn video_info_payload(");
        let field = format!(r#","{CAPTURE_ARM}":""#);
        assert_eq!(
            producer.matches(&field).count(),
            1,
            "`{field}` in video_info_payload: {producer}"
        );
    }

    /// #3918 — every capture arm, its wire spelling and the
    /// join fact, pinned. A new arm does not compile until it is decided
    /// ([`reads_x`]), a renamed X spelling shows, and whatever this build
    /// cannot read fails closed: a marked owner's pipeline then takes no
    /// joiner.
    #[test]
    fn every_capture_arm_is_decided_on_or_off_x_and_what_is_unknown_fails_closed() {
        use crate::capture::CaptureArm;
        for arm in EVERY_ARM {
            assert_eq!(CaptureArm::from_wire(arm.wire()), Some(arm));
            assert_eq!(arm.reads_an_x_server(), reads_x(arm), "{arm:?}");
            assert_eq!(
                names_a_capture_off_x(&info_naming(arm.wire())),
                !reads_x(arm),
                "{arm:?}"
            );
        }
        assert_eq!(CaptureArm::X11.wire(), "x11");
        for payload in [
            info_naming("wayland-next"),
            format!(r#"{{"t":"rc:video-info","{CAPTURE_ARM}":7}}"#),
            r#"{"t":"rc:video-info","codec":"vp9"}"#.to_string(),
            "not json".to_string(),
            String::new(),
        ] {
            assert!(!names_a_capture_off_x(&payload), "{payload}");
        }
    }

    /// #4782's second review, B-1 — an `rc:video-info` the FFmpeg pump built
    /// on a capture stage before the capture began to reopen, and published
    /// after, names an arm the reopen may have left: its publish stores no
    /// capture off X, and a marked owner's pipeline takes no joiner until the
    /// pump sends the new capture's arm. A payload built after the reopen
    /// began publishes as it reads. The pump's own clock publishes as before.
    #[tokio::test]
    async fn a_staged_payload_read_before_a_reopen_publishes_no_capture_off_x() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-4782-OPENS-EPOCH");
        let owner = ObjectId::new();
        let p = Pipeline::register(key, owner);
        let off_x = |p: &Pipeline| p.inner.lock().unwrap().capture_not_x;
        let drm = info_naming("drm");
        let epoch = p.opens_epoch();
        p.capture_opens_again();
        p.publish_staged_video_info(drm.clone(), epoch);
        assert!(
            !off_x(&p),
            "a payload read before the reopen began names no capture off X"
        );
        p.publish_staged_video_info(drm.clone(), p.opens_epoch());
        assert!(off_x(&p), "one read after it publishes as it reads");
        // The stage's own hook ([`Pipeline::opens`]) moves the count too.
        let epoch = p.opens_epoch();
        p.opens().capture_opens_again();
        p.publish_staged_video_info(drm.clone(), epoch);
        assert!(!off_x(&p), "through the stage's hook");
        p.publish_video_info(drm.clone());
        assert!(off_x(&p), "the pump's own clock publishes as before");
        // Through the join itself: a marked owner's pipeline refuses.
        #[cfg(all(target_os = "linux", feature = "enigo-input"))]
        {
            crate::input::mark_no_picture(owner);
            let epoch = p.opens_epoch();
            p.capture_opens_again();
            p.publish_staged_video_info(drm.clone(), epoch);
            let joined = try_join(key, sink(ObjectId::new()), 60);
            let refused = joined.is_none();
            drop(joined);
            crate::input::x_follow::no_picture::forget(owner);
            assert!(refused, "a marked owner's pipeline took a joiner");
        }
        drop(p);
    }

    /// #3918 — through `try_join` itself: a marked owner's
    /// pipeline takes a joiner only while the capture its owner published is
    /// known not to read an X server. Every arm ([`EVERY_ARM`]) joins as
    /// [`reads_x`] decides it. Nothing published, a spelling this build does
    /// not know, a republish as `x11`, a capture with no pixels and the start
    /// of a reopen (the shared hook's builder, with the notices on or off)
    /// all refuse; a republished arm off X joins again. An owner with no mark
    /// takes joiners whatever its arm.
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    #[tokio::test]
    async fn a_marked_owners_pipeline_takes_joiners_only_with_a_capture_known_off_x() {
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3918-EVERY-ARM");
        let info = info_naming;
        let down = crate::capture::CaptureUnavailable::virtual_desktop_down(
            "this device's virtual desktop is down: its X server (Xvfb) exited",
        );
        let reopen = |p: &Pipeline, notices: bool| {
            let no_dc = Arc::new(tokio::sync::Mutex::new(None));
            drop(crate::peer::shared_media_waiting_hook_as(
                ObjectId::new(),
                no_dc,
                p,
                notices,
            ));
        };
        // One case: a fresh pipeline of `owner`, `then` run on it, one joiner.
        let joins = |owner: ObjectId, then: &dyn Fn(&Pipeline)| {
            let p = Pipeline::register(key, owner);
            then(&p);
            let joined = try_join(key, sink(ObjectId::new()), 60);
            let admitted = joined.is_some();
            drop((joined, p));
            admitted
        };
        let marked = ObjectId::new();
        crate::input::mark_no_picture(marked);
        // Every arm, as its capturer publishes it.
        let by_arm: Vec<(&str, bool)> = EVERY_ARM
            .iter()
            .map(|arm| {
                let wire = arm.wire();
                (wire, joins(marked, &|p| p.publish_video_info(info(wire))))
            })
            .collect();
        let cases = [
            ("nothing published", joins(marked, &|_| {})),
            (
                "an unknown spelling",
                joins(marked, &|p| p.publish_video_info(info("wayland-next"))),
            ),
            (
                "portal, then x11",
                joins(marked, &|p| {
                    p.publish_video_info(info("portal"));
                    p.publish_video_info(info("x11"));
                }),
            ),
            (
                "portal, then no pixels",
                joins(marked, &|p| {
                    p.publish_video_info(info("portal"));
                    p.tell_unavailable(&down);
                }),
            ),
            (
                "portal, then a reopen starts",
                joins(marked, &|p| {
                    p.publish_video_info(info("portal"));
                    reopen(p, true);
                }),
            ),
            (
                "portal, then a reopen starts with the notices off",
                joins(marked, &|p| {
                    p.publish_video_info(info("portal"));
                    reopen(p, false);
                }),
            ),
            (
                "portal, a reopen, portal again",
                joins(marked, &|p| {
                    p.publish_video_info(info("portal"));
                    reopen(p, true);
                    p.publish_video_info(info("portal"));
                }),
            ),
            (
                "x11 under an owner with no mark",
                joins(ObjectId::new(), &|p| p.publish_video_info(info("x11"))),
            ),
        ];
        crate::input::x_follow::no_picture::forget(marked);
        let decided: Vec<(&str, bool)> = EVERY_ARM
            .iter()
            .map(|&arm| (arm.wire(), !reads_x(arm)))
            .collect();
        assert_eq!(by_arm, decided, "a marked owner's pipeline, by its arm");
        assert_eq!(
            cases,
            [
                ("nothing published", false),
                ("an unknown spelling", false),
                ("portal, then x11", false),
                ("portal, then no pixels", false),
                ("portal, then a reopen starts", false),
                ("portal, then a reopen starts with the notices off", false),
                ("portal, a reopen, portal again", true),
                ("x11 under an owner with no mark", true),
            ]
        );
    }

    /// #3918 — `ROOMLERD_INPUT_X11_FOLLOW=0`, the
    /// operator's way back, through the join itself: a marked owner's
    /// pipeline with nothing published of its capture takes a joiner as on
    /// master; with the switch on it takes none. The switch is set on this
    /// thread only (`x_follow::test_seam::follow`), and `try_join` reads it
    /// as production does, through `input::has_no_picture`.
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    #[tokio::test]
    async fn with_the_switch_off_a_marked_owners_pipeline_takes_a_joiner() {
        use crate::input::x_follow::{no_picture, test_seam};
        let _s = serial();
        let key = PipelineKey::FfmpegDc("TEST-3918-SWITCH");
        let marked = ObjectId::new();
        crate::input::mark_no_picture(marked);
        let joins = |on: bool| {
            let _switch = test_seam::follow(on);
            let p = Pipeline::register(key, marked);
            let joined = try_join(key, sink(ObjectId::new()), 60);
            let admitted = joined.is_some();
            drop((joined, p));
            admitted
        };
        let off = joins(false);
        let on = joins(true);
        no_picture::forget(marked);
        assert!(
            off,
            "with the switch off a marked owner's pipeline took no joiner"
        );
        assert!(
            !on,
            "with the switch on a marked owner's pipeline with nothing published took a joiner"
        );
    }

    /// #3671 — a retire touches only what was registered when it ran: it
    /// takes the pipeline registered before it (closed to joins, its entry
    /// removed), a pipeline registered after it takes joiners, and a second
    /// retire with nothing registered in between retires nothing. The first
    /// count is "at least one", because another test's pipeline can still be
    /// registered as this one starts and is retired with it; `before`'s own
    /// state is what shows that the retire took it.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_retire_leaves_what_registers_after_it_and_a_second_one_retires_nothing() {
        let _s = serial();
        let before_key = PipelineKey::FfmpegDc("TEST-3671-BEFORE");
        let before = Pipeline::register(before_key, ObjectId::new());
        assert!(retire_all() >= 1, "the first retire found no pipeline");
        assert!(
            before.inner.lock().unwrap().closed,
            "the first retire left the pipeline registered before it open to joins"
        );
        assert!(
            !registry().lock().unwrap().contains_key(&before_key),
            "the first retire left the entry of the pipeline registered before it"
        );
        assert_eq!(retire_all(), 0, "a second retire found a pipeline");
        let key = PipelineKey::FfmpegDc("TEST-3671-AFTER");
        let after = Pipeline::register(key, ObjectId::new());
        let joined = try_join(key, sink(ObjectId::new()), 60)
            .expect("a pipeline registered after the retire takes joiners");
        assert!(!after.inner.lock().unwrap().closed);
        assert_eq!(after.follower_count(), 1);
        drop((joined, after, before));
    }
}

#[cfg(test)]
mod notice_tests;

/// FR-167 R8 part 1 (#5008, M6) — the kept FR-80 notice, for the encode
/// stage's shell tests.
#[cfg(all(test, any(feature = "vp9-444", feature = "ffmpeg-encoder")))]
pub(crate) mod m6_probe;
