// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! What the service control handler sends the supervisor, heard at any place of a pass.
//!
//! The loop takes it at the top of each pass. What a pass does before it starts a worker can
//! take seconds on a busy computer, and a stop that came meanwhile was seen one pass later
//! (#5196): the worker was started all the same, and the stop then waited up to
//! [`WORKER_GRACEFUL_STOP_BUDGET`] for it. So [`Orders::start`] looks once more.

use super::*;

/// The control channel, and what came through it that the loop has not acted on yet.
pub(super) struct Orders {
    rx: mpsc::Receiver<SupervisorEvent>,
    stop: bool,
    session_changed: bool,
}

impl Orders {
    pub(super) fn new(rx: mpsc::Receiver<SupervisorEvent>) -> Self {
        Self {
            rx,
            stop: false,
            session_changed: false,
        }
    }

    /// Everything that waits in the channel, without blocking: a flurry of session changes
    /// is one of them.
    fn hear(&mut self) {
        while !self.stop {
            match self.rx.try_recv() {
                Ok(SupervisorEvent::Shutdown) => self.stop = true,
                Ok(SupervisorEvent::SessionChanged) => {
                    tracing::info!("supervisor: SessionChange received; will resolve");
                    self.session_changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    tracing::warn!("supervisor: control channel closed; treating as shutdown");
                    self.stop = true;
                }
            }
        }
    }

    /// Whether this host was told to stop. Once it was, it stays so.
    pub(super) fn stop(&mut self) -> bool {
        self.hear();
        self.stop
    }

    /// Whether the session changed since the last time this was asked.
    pub(super) fn session_changed(&mut self) -> bool {
        self.hear();
        std::mem::take(&mut self.session_changed)
    }

    /// A worker's start, the last thing of a pass: `ready` is what opening its files came to,
    /// which can take a while, and `start` starts it. `None`, and nothing was started, where
    /// the stop has come by then: the next pass ends this host.
    ///
    /// ⚠️ A stop that comes while `start` runs is seen by the next pass, which asks the new
    /// worker to leave, as it asks any other.
    pub(super) fn start<P>(
        &mut self,
        ready: Result<()>,
        start: impl FnOnce() -> Result<P>,
    ) -> Result<Option<P>> {
        ready?;
        if self.stop() {
            tracing::info!("supervisor: told to stop; no worker is started any more");
            return Ok(None);
        }
        start().map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn orders() -> (mpsc::Sender<SupervisorEvent>, Orders) {
        let (tx, rx) = mpsc::channel();
        (tx, Orders::new(rx))
    }

    /// The case of #5196: the pass has looked for a stop, and it comes before the start.
    #[test]
    fn a_stop_that_comes_while_a_start_is_prepared_starts_nothing() {
        let (tx, mut orders) = orders();
        assert!(!orders.stop(), "the top of the pass");
        let ready = || tx.send(SupervisorEvent::Shutdown).context("heard");
        let started = orders.start(ready(), || -> Result<()> {
            panic!("a worker was started after the stop")
        });
        assert!(matches!(started, Ok(None)), "{started:?}");
        assert!(orders.stop(), "and the next pass ends this host");
    }

    /// Without a stop the worker starts, a session change does not hold it back, and the
    /// next pass still hears of that change, once.
    #[test]
    fn a_session_change_holds_no_start_back_and_is_not_lost() {
        let (tx, mut orders) = orders();
        assert!(!orders.session_changed());
        for _ in 0..3 {
            tx.send(SupervisorEvent::SessionChanged).expect("heard");
        }
        let started = orders.start(Ok(()), || Ok(7));
        assert!(matches!(started, Ok(Some(7))), "{started:?}");
        assert!(orders.session_changed());
        assert!(!orders.session_changed());
        assert!(!orders.stop());
    }

    /// Files that another program has open are the answer to a start, and nothing is started.
    #[test]
    fn a_start_that_is_not_ready_is_not_made() {
        let (_tx, mut orders) = orders();
        let started = orders.start(Err(anyhow!("in use")), || -> Result<()> {
            panic!("started without its files")
        });
        assert!(started.is_err_and(|e| e.to_string() == "in use"));
    }

    /// A handler that is gone can send no stop any more, so that is one.
    #[test]
    fn a_closed_channel_is_a_stop() {
        let (tx, mut orders) = orders();
        drop(tx);
        assert!(orders.stop() && orders.stop());
    }
}
