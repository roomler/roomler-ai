// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — what the hello asks the operating system.

use roomler_ai_remote_control::models::DisplayInfo;

use crate::config::AgentConfig;

/// The two looks a hello needs: the attached displays, and the local subnets
/// it suggests as routes. `None` is a look that failed.
pub struct HostLooks {
    displays: fn() -> Option<Vec<DisplayInfo>>,
    subnets: fn() -> Option<Vec<String>>,
}

/// This computer's.
pub static HERE: HostLooks = HostLooks::new(
    || Some(crate::displays::enumerate()),
    crate::subnet_detect::detect_local_subnets,
);

impl HostLooks {
    pub const fn new(
        displays: fn() -> Option<Vec<DisplayInfo>>,
        subnets: fn() -> Option<Vec<String>>,
    ) -> Self {
        Self { displays, subnets }
    }

    /// What the hello of `cfg` says of this computer.
    pub(crate) async fn for_hello(
        &'static self,
        cfg: &AgentConfig,
    ) -> (Vec<DisplayInfo>, Vec<String>) {
        let displays = (self.displays)().unwrap_or_default();
        let local = if cfg.advertise_local_subnets {
            (self.subnets)().unwrap_or_default()
        } else {
            Vec::new()
        };
        let routes = crate::subnet_detect::advertised_routes(&cfg.advertise_routes, local);
        (displays, routes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_setup_cells::{Conn, Device};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    /// The hello is out by then: the looks' 2 s, and room for a busy runner.
    const HELLO_BY: Duration = Duration::from_millis(4_500);
    /// A timer beside the hello is never later than this.
    const LATE_BY: Duration = Duration::from_millis(1_500);
    /// Longer than anything a cell waits for.
    const NEVER: Duration = Duration::from_secs(30);

    fn display(index: u8) -> DisplayInfo {
        DisplayInfo {
            index,
            name: format!("display-{index}"),
            width_px: 2560,
            height_px: 1440,
            scale: 1.0,
            primary: index == 0,
        }
    }

    /// The device's hello on `conn`.
    async fn hello_on(conn: &mut Conn) -> serde_json::Value {
        let line = conn
            .says(&["rc:agent.hello"], Duration::from_secs(20))
            .await
            .expect("the device says hello");
        serde_json::from_str(&line).unwrap()
    }

    /// How late a 20 ms timer woke at worst, on the runtime the loop runs on.
    /// The fixture's runtime has one thread, so a call that holds it holds the
    /// timer too.
    struct TimerBeside(Arc<AtomicU64>);

    impl TimerBeside {
        fn start() -> Self {
            let worst = Arc::new(AtomicU64::new(0));
            let writes = worst.clone();
            tokio::spawn(async move {
                let every = Duration::from_millis(20);
                loop {
                    let at = Instant::now();
                    tokio::time::sleep(every).await;
                    let late = at.elapsed().saturating_sub(every).as_millis() as u64;
                    writes.fetch_max(late, Ordering::Relaxed);
                }
            });
            Self(worst)
        }

        async fn worst(&self) -> Duration {
            // A timer that is due is counted before it is read.
            tokio::time::sleep(Duration::from_millis(50)).await;
            Duration::from_millis(self.0.load(Ordering::Relaxed))
        }
    }

    /// Looks that take 5 s, as on a computer whose services get no processor
    /// time: the hello goes out within its bound, a timer beside it fires on
    /// time, and it says no routes at all rather than the short list. The next
    /// hello carries both answers.
    #[test]
    fn looks_that_take_five_seconds_hold_neither_the_hello_nor_a_timer() {
        fn displays() -> Option<Vec<DisplayInfo>> {
            std::thread::sleep(Duration::from_secs(5));
            Some(vec![display(0), display(1)])
        }
        fn subnets() -> Option<Vec<String>> {
            std::thread::sleep(Duration::from_secs(5));
            Some(vec!["192.0.2.0/24".into()])
        }
        static SLOW: HostLooks = HostLooks::new(displays, subnets);

        let probe = crate::encode::caps::loop_fixture();
        probe.block_on(async {
            let timer = TimerBeside::start();
            let began = Instant::now();
            let (device, mut plane) = Device::start_asking(&SLOW, &["198.51.100.0/24"]).await;
            let mut first = plane.next().await;
            let hello = hello_on(&mut first).await;
            let took = began.elapsed();
            let late = timer.worst().await;
            assert!(
                took < HELLO_BY && late < LATE_BY,
                "the hello went out after {took:?}, and a timer beside it woke {late:?} late"
            );
            assert_eq!(
                hello["displays"].as_array().map(Vec::len),
                Some(1),
                "{hello}"
            );
            assert_eq!(hello.get("advertised_routes"), None, "{hello}");

            tokio::time::sleep(Duration::from_secs(6).saturating_sub(began.elapsed())).await;
            drop(first);
            let mut next = plane.next().await;
            let hello = hello_on(&mut next).await;
            assert_eq!(
                hello["displays"].as_array().map(Vec::len),
                Some(2),
                "the next hello has the late answer: {hello}"
            );
            assert_eq!(
                hello["advertised_routes"],
                serde_json::json!(["198.51.100.0/24", "192.0.2.0/24"]),
            );
            device.stop().await;
        });
    }

    /// Looks that never return: each hello goes out within its bound, a second
    /// connection starts no second look, and the runtime ends without them.
    #[test]
    fn looks_that_never_return_hold_neither_a_hello_nor_the_end() {
        static ASKED: AtomicU32 = AtomicU32::new(0);
        fn hangs<T>() -> Option<T> {
            ASKED.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(NEVER);
            None
        }
        static HUNG: HostLooks = HostLooks::new(hangs, hangs);

        let probe = crate::encode::caps::loop_fixture();
        let stopped = probe.block_on(async {
            let timer = TimerBeside::start();
            let (device, mut plane) = Device::start_asking(&HUNG, &[]).await;
            for connection in ["the first", "the second"] {
                let mut conn = plane.next().await;
                let dialled = Instant::now();
                hello_on(&mut conn).await;
                let took = dialled.elapsed();
                let late = timer.worst().await;
                assert!(
                    took < HELLO_BY && late < LATE_BY,
                    "{connection} hello went out after {took:?}, and a timer beside it woke \
                     {late:?} late"
                );
            }
            assert_eq!(ASKED.load(Ordering::SeqCst), 2, "one thread for each look");
            device.stop().await;
            Instant::now()
        });
        let took = stopped.elapsed();
        assert!(
            took < Duration::from_secs(1),
            "the runtime's end took {took:?}"
        );
    }
}
