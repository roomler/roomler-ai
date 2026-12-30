// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (C) 2026 G ROX EOOD
//! C-1 — stable pod identity + process epoch.
//!
//! `pod_id` must be STABLE across process restarts (it names the pod's
//! per-pod bus channel and appears in every ownership record), and unique
//! per concurrently-running pod. Under hostNetwork there is at most one
//! API pod per node, so the node host IP — already injected as
//! `ROOMLER__POD_HOST_IP` (Downward API `status.hostIP`) and already the
//! key the LB upstream list and the mediasoup announced-ip map speak — is
//! the natural identity. `epoch` is a per-process fencing token: a
//! restarted pod re-subscribes to the same channel but must NOT be
//! mistaken for the process that owned the previous epoch's entities.

#[derive(Debug, Clone)]
pub struct PodIdentity {
    /// Stable across restarts: settings override (`ROOMLER__APP__POD_ID`,
    /// per-TestApp in tests) → node host IP (`ROOMLER__POD_HOST_IP`) →
    /// machine hostname → random dev id.
    pub pod_id: String,
    /// Random per-process token (uuid, first 8 hex chars).
    pub epoch: String,
}

impl PodIdentity {
    pub fn resolve(explicit: Option<String>) -> Self {
        let pod_id = explicit
            .filter(|s| !s.trim().is_empty())
            .or_else(|| non_empty_env("ROOMLER__POD_HOST_IP"))
            // Dev convenience only — in k8s HOSTNAME is the (per-restart)
            // pod name, but POD_HOST_IP always wins there.
            .or_else(|| non_empty_env("COMPUTERNAME"))
            .or_else(|| non_empty_env("HOSTNAME"))
            .unwrap_or_else(|| format!("dev-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        let epoch = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        Self { pod_id, epoch }
    }

    /// The bus origin string stamped on every published envelope —
    /// `<pod_id>/<epoch>`. The stable prefix makes per-pod channels
    /// survive restarts; the epoch keeps the self-echo guard correct
    /// across a same-pod restart racing its own stale messages.
    pub fn origin(&self) -> String {
        format!("{}/{}", self.pod_id, self.epoch)
    }

    /// #5056 — an id for a socket this process holds: a UUID whose first
    /// group is the process's epoch. A call session keeps the id of the
    /// socket it is for, and the page's `call/join` may reach another pod, so
    /// the id itself says which process has to be gone before the session is
    /// ([`epoch_of`]). The rest is as random as it was (90 bits).
    pub fn connection_id(&self) -> String {
        let random = uuid::Uuid::new_v4().to_string();
        format!("{}{}", self.epoch, &random[8..])
    }
}

/// The epoch of the process that minted `connection_id`
/// ([`PodIdentity::connection_id`]), or `None` for an id of another shape. An
/// id from before #5056 yields eight digits that name no process.
pub fn epoch_of(connection_id: &str) -> Option<&str> {
    let (epoch, rest) = connection_id.split_once('-')?;
    (epoch.len() == 8 && rest.len() == 27).then_some(epoch)
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_override_wins_and_origin_shape() {
        let id = PodIdentity::resolve(Some("pod-x".into()));
        assert_eq!(id.pod_id, "pod-x");
        assert_eq!(id.epoch.len(), 8);
        assert_eq!(id.origin(), format!("pod-x/{}", id.epoch));
    }

    #[test]
    fn a_connection_id_is_a_uuid_that_names_its_process() {
        let id = PodIdentity::resolve(Some("pod-x".into()));
        let (a, b) = (id.connection_id(), id.connection_id());
        assert_ne!(a, b);
        assert!(uuid::Uuid::parse_str(&a).is_ok(), "{a}");
        assert_eq!(epoch_of(&a), Some(id.epoch.as_str()));
        for other in ["", "dead-conn", "x", "no-such-connection", "12345678"] {
            assert_eq!(epoch_of(other), None, "{other}");
        }
    }

    #[test]
    fn two_processes_same_pod_differ_by_epoch() {
        let a = PodIdentity::resolve(Some("pod-x".into()));
        let b = PodIdentity::resolve(Some("pod-x".into()));
        assert_eq!(a.pod_id, b.pod_id);
        assert_ne!(a.epoch, b.epoch);
    }
}
