// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — a runtime and this computer's own addresses. Its loop asks for them and goes
//! on: the answer is one of the things it waits for. On a Windows PC under full load it
//! takes seconds, and the loop's timers, its peers and its server had to wait too.
//!
//! - **A change while a question is out begins none beside it.** The question itself is
//!   asked again then ([`Look::settled`]), so the answer is one from after both.
//! - **What the answer decides is what it was before**: other LAN addresses than those
//!   the sockets are bound to are one rebuild, and the same ones are none.

use std::pin::Pin;

use super::*;
use crate::look::{Answer, Look};

pub(super) type Listed = Answer<Arc<Adapters>>;

/// The loop's question. One at a time.
pub(super) struct OwnAddresses {
    here: &'static Look<Arc<Adapters>>,
    out: Option<Pin<Box<dyn Future<Output = Option<Listed>> + Send>>>,
    /// A rebuild of sockets that this runtime binds itself waits for the answer.
    for_a_rebuild: bool,
    /// It is there: `None` in it, the computer could not list them.
    to_bind: Option<Option<Listed>>,
}

impl OwnAddresses {
    pub(super) fn new(here: &'static Look<Arc<Adapters>>) -> Self {
        Self {
            here,
            out: None,
            for_a_rebuild: false,
            to_bind: None,
        }
    }

    /// Asks, unless a question is out.
    pub(super) fn ask(&mut self) {
        if self.out.is_none() {
            self.out = Some(Box::pin(self.here.settled()));
        }
    }

    /// The answer to [`Self::ask`]. Never, without a question.
    pub(super) async fn answer(&mut self) -> Option<Listed> {
        let Some(out) = &mut self.out else {
            return std::future::pending().await;
        };
        let answer = out.await;
        self.out = None;
        answer
    }

    /// The list for a start, which waits for it, but not for good. After
    /// [`adapters::WAITS`] the question stays out, and the loop has the answer.
    async fn at_start(&mut self) -> Option<Listed> {
        self.ask();
        let answer = tokio::time::timeout(adapters::WAITS, self.answer()).await;
        answer.unwrap_or_else(|_| {
            info!(
                "overlay: this computer has not said its addresses — the overlay starts \
                 without a direct path, which follows the answer"
            );
            None
        })
    }
}

impl OverlayRuntime {
    /// Whether this runtime has direct sockets at all.
    fn wants_sockets(&self) -> bool {
        matches!(self.mode, CarrierMode::Relay) && direct::direct_enabled()
    }

    /// The direct sockets for the start of the overlay ([`Self::bind_direct`]).
    pub(super) async fn setup_direct(&self, own: &mut OwnAddresses) -> Option<DirectCtx> {
        if !self.wants_sockets() {
            return None;
        }
        // Multi-org v2 — plane mode: the process-wide socket set is bound
        // ONCE by the plane; this runtime consumes a view of it instead of
        // binding its own (the per-runtime band race this replaces). The
        // punch socket + NAT class are stamped by the plane-side gather.
        if let Some(plane) = &self.carrier_plane {
            return Some(DirectCtx::on_the_plane(plane.ensure_bound().await?));
        }
        let listed = own.at_start().await;
        self.bind_direct(listed.as_deref()).await
    }

    /// The direct sockets once more, for the loop, behind [`Self::can_rebuild`].
    pub(super) async fn setup_direct_anew(&self, own: &mut OwnAddresses) -> Option<DirectCtx> {
        let listed = own.to_bind.take();
        if !self.wants_sockets() {
            return None;
        }
        let bound = match (&self.carrier_plane, &listed) {
            (None, _) => {
                let listed = listed.as_ref().and_then(Option::as_deref);
                self.bind_direct(listed).await
            }
            (Some(plane), listed) => {
                let view = match (plane.view(), listed) {
                    (None, Some(listed)) => plane.ensure_bound_to(listed.as_deref()).await,
                    (view, _) => view,
                };
                view.map(DirectCtx::on_the_plane)
            }
        };
        if let Some(Some(listed)) = &listed
            && own.here.outdated(listed)
        {
            own.ask();
        }
        bound
    }

    /// Can the sockets be bound anew, with nothing to wait for? The shared plane has
    /// bound its own before it says so. Where this runtime binds them, or the plane found
    /// no address before, the list comes first: it is asked for, and the tick that its
    /// answer pulls goes on.
    pub(super) fn can_rebuild(&self, own: &mut OwnAddresses) -> bool {
        let bound = self.carrier_plane.as_ref().is_some_and(|p| p.is_bound());
        if !self.wants_sockets() || bound || own.to_bind.is_some() {
            return true;
        }
        own.for_a_rebuild = true;
        own.ask();
        false
    }

    /// The loop's question is answered. `true`: a rebuild waited for it, and can go on.
    pub(super) fn addresses_are_in(
        &self,
        own: &mut OwnAddresses,
        listed: Option<Listed>,
        direct_ctx: Option<&DirectCtx>,
        pending_rebuild: &mut Option<&'static str>,
    ) -> bool {
        if std::mem::take(&mut own.for_a_rebuild) {
            own.to_bind = Some(listed);
            return true;
        }
        let Some(listed) = listed else {
            return false; // not known, which is not "none"
        };
        if own.here.outdated(&listed) {
            own.ask();
        }
        let now_ips = listed.lan_ips();
        let shared = self.carrier_plane.as_ref();
        // #5346 — a loop that is behind on the plane's last rebuild goes by the plane's
        // list: the next change may be here before its tick.
        let plane_ips = match pending_rebuild {
            Some(_) => shared.and_then(|p| p.bound_to()),
            None => Some(direct_ctx.map_or_else(Vec::new, |c| c.my_ips.clone())),
        };
        if let Some(plane_ips) = plane_ips
            && !direct::same_lan(&now_ips, &plane_ips)
        {
            info!(
                ?now_ips,
                ?plane_ips,
                "overlay: LAN address set changed — scheduling a direct-plane rebuild"
            );
            if let Some(plane) = &self.carrier_plane {
                plane.rebuild_on("net-change", false, Some(listed));
            } else {
                *pending_rebuild = Some("net-change");
            }
        }
        false
    }
}
