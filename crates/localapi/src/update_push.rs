// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-168 — `roomler update push`'s answer, as the LocalAPI carries it.
//!
//! A LEAF MIRROR of the server's `UpdatePushResult` (`rc:update.response`),
//! not the server's own type: this crate stays serde-only, as `devices.rs`
//! says. The daemon converts the wire row field by field
//! (`agents/roomlerd/src/localapi_state.rs`), and every field has a default,
//! so a newer daemon's row reaches an older CLI as a row it can print.

use serde::{Deserialize, Serialize};

/// One named target's answer to [`crate::Request::UpdatePush`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdatePushRow {
    /// The target as it was named.
    #[serde(default)]
    pub target: String,
    /// The device it resolved to (hex), absent for `not_found`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// That device's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// A live socket of the device's took the push.
    #[serde(default)]
    pub delivered: bool,
    /// Not delivered and not refused: `offline`, or `other_pod` (ask again
    /// after a minute: a roll's window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_delivered: Option<String>,
    /// The device waits for its live work before it installs.
    #[serde(default)]
    pub waits: bool,
    /// The push's id, which the device's `update_wait` word names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_id: Option<String>,
    /// The push's deadline, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u32>,
    /// Why nothing was sent, as a code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// The refusal's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Request, Response, person_may};

    /// The verb and its answer on the pipe, and a row from a newer daemon
    /// with a field this build does not know.
    #[test]
    fn update_push_on_the_wire() {
        let req = Request::UpdatePush {
            targets: vec!["winhost-a".into(), "6750a1b2c3d4e5f6a7b8c9d0".into()],
            pin: Some("0.4.251".into()),
        };
        let s = serde_json::to_string(&req).unwrap();
        assert!(s.contains(r#""t":"update_push""#), "{s}");
        assert_eq!(serde_json::from_str::<Request>(&s).unwrap(), req);
        assert!(!person_may(&req), "the person socket refuses it");

        let resp = Response::UpdatePush {
            request_id: "r1".into(),
            refused: None,
            reason: None,
            results: vec![UpdatePushRow {
                target: "winhost-a".into(),
                delivered: true,
                waits: true,
                push_id: Some("p".into()),
                deadline_secs: Some(25_200),
                ..Default::default()
            }],
        };
        let s = serde_json::to_string(&resp).unwrap();
        assert_eq!(serde_json::from_str::<Response>(&s).unwrap(), resp);

        let newer: UpdatePushRow =
            serde_json::from_str(r#"{"target":"x","refused":"would_cut","retry_after":60}"#)
                .unwrap();
        assert_eq!(newer.refused.as_deref(), Some("would_cut"));
    }
}
