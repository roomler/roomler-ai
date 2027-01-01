// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3473 — how a runtime begins on a computer that has not finished with the daemon
//! before it: it waits until that one is gone, but not for ever, and it makes its adapter
//! where no other work of the daemon waits for it.

use super::*;

impl OverlayRuntime {
    /// Waits until the daemon before this one is gone ([`crate::leaving`]). Its adapter,
    /// its UDP port and its address are free then, and not before. `false`: this runtime
    /// is to end, for nobody has a use for it any more. With nobody to wait for it says
    /// nothing and returns at once.
    ///
    /// It waits for [`crate::leaving::AT_MOST`] at most. The adapter can be free by then
    /// beside a process that never goes, and then the mesh comes up. Where it is not, this
    /// runtime ends as on every refused adapter, and the control connection's keepalive
    /// starts the next one, which finds no wait any more. So the mesh is also back by
    /// itself when the old process goes late.
    ///
    /// The server still lists this device where the old daemon was, because a new control
    /// connection changes nothing about that. So it is told that the device left the mesh,
    /// and the peers do not go on calling an address where nobody answers. The device
    /// stays online, and keeps its mesh address for the join that comes after the wait.
    ///
    /// ⚠️ The leave and that join go over one connection, in this order. A new connection
    /// hears the leave again before anything else of the overlay, also one that comes as
    /// the wait ends: on the server the later of the two counts.
    pub(super) async fn after_the_last_daemon(
        &mut self,
        events: &mut mpsc::Receiver<OverlayEvent>,
    ) -> bool {
        if self.leaving.is_open() {
            return true;
        }
        self.say_away().await;
        let gate = self.leaving.clone();
        let gone = gate.opened();
        tokio::pin!(gone);
        loop {
            tokio::select! {
                biased;
                event = events.recv() => match event {
                    Some(OverlayEvent::Reattach { outbound }) => {
                        self.outbound.swap(outbound);
                        self.say_away().await;
                    }
                    // The addresses too: the sockets are bound after the wait, from a
                    // look of their own.
                    Some(_) => {}
                    None => return false,
                },
                () = &mut gone => return true,
            }
        }
    }

    async fn say_away(&self) {
        match self.outbound.send(ClientMsg::OverlayLeave {}).await {
            Ok(()) => info!("overlay: rc:overlay.leave sent; the join follows the wait"),
            Err(_) => warn!("overlay: control channel closed before the leave; awaiting reattach"),
        }
    }

    /// The adapter, made on a thread of its own. Windows takes a second or two for one,
    /// and up to 23 s to refuse one that is not free. A runtime's thread that waited for
    /// it held every timer and every socket of the daemon.
    ///
    /// ⚠️ Not a blocking task: the runtime's end would wait for it.
    pub(super) async fn make_tun(
        &self,
        ip: Ipv4Addr,
        netmask: Ipv4Addr,
    ) -> std::io::Result<Arc<dyn TunIo>> {
        let (make, mtu) = (self.tun_factory.clone(), self.mtu);
        // What it starts belongs to this runtime: the netstack's loop, an adapter's reader.
        let runtime = tokio::runtime::Handle::current();
        let (done, made) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("overlay-adapter".into())
            .spawn(move || {
                let _of_the_runtime = runtime.enter();
                let _ = done.send((*make)(ip, netmask, mtu));
            })?;
        // A test's paused clock goes on while a thread is waited for, but not while a
        // blocking task is.
        #[cfg(test)]
        let made = async {
            let waits = tokio::task::spawn_blocking(move || made.blocking_recv());
            waits.await.expect("the wait for the adapter")
        };
        made.await
            .unwrap_or_else(|_| Err(std::io::Error::other("its thread ended without one")))
    }
}
