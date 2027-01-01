// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2092 (FR-100) — the browsers this device remembers: the list, taking one
//! off it, putting a refused one on it, and its reset, as the LocalAPI carries
//! them.
//!
//! The device checks which browser opens a session (`peer_auth`) and keeps
//! each browser's public key. Under `enforce` it lets in no other. A person at
//! the device has to be able to read that list, to let a refused browser in
//! and to start the list over: the reset is the way back into a device whose
//! list refuses everyone.
//!
//! **Who may.** The four verbs share one gate ([`serve`]), and it is not the
//! one `ConfigSet` of `peer_auth` has. That one takes only the person at the
//! screen on Windows, so a computer nobody sits at could not be brought back.
//! Here it is who may answer a consent prompt
//! ([`crate::peer_may_decide_for_the_screen`]): the person at the screen,
//! SYSTEM and an elevated administrator; on Unix the daemon's own account and
//! root. SYSTEM, root and an administrator can edit the device's files as it
//! is, so nobody new is let in. On the person-at-the-device socket the seat
//! is asked again, as before a consent answer. The list is behind the same
//! gate: it names people and when they last connected.

use serde::{Deserialize, Serialize};

use crate::{
    AtTheSeat, CANNOT_TELL_WHO_IS_AT_THE_SCREEN, Client, ClientPeer, LocalApiState, Request,
    Response, Scope, still_at_the_seat, unexpected_response,
};

/// What is asked of the list: [`Request::TrustedBrowsers`],
/// [`Request::TrustedBrowserRemove`], [`Request::TrustedBrowserAdd`] or
/// [`Request::TrustedBrowsersReset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowsersAsk<'a> {
    /// Read it.
    List,
    /// Take the browser with this whole key off it.
    Remove { key: &'a str },
    /// Put the refused browser with this whole key on it.
    Trust { key: &'a str },
    /// Empty it, and let every browser in again.
    Reset,
}

impl<'a> BrowsersAsk<'a> {
    /// The ask `req` is, if it is one of the four.
    pub fn of(req: &'a Request) -> Option<Self> {
        match req {
            Request::TrustedBrowsers => Some(Self::List),
            Request::TrustedBrowserRemove { key } => Some(Self::Remove { key }),
            Request::TrustedBrowserAdd { key } => Some(Self::Trust { key }),
            Request::TrustedBrowsersReset => Some(Self::Reset),
            _ => None,
        }
    }

    /// The request that asks it.
    pub fn request(self) -> Request {
        match self {
            Self::List => Request::TrustedBrowsers,
            Self::Remove { key } => Request::TrustedBrowserRemove { key: key.into() },
            Self::Trust { key } => Request::TrustedBrowserAdd { key: key.into() },
            Self::Reset => Request::TrustedBrowsersReset,
        }
    }
}

/// The browsers this device remembers, and what came of a change to them.
/// Every field has a default, so a newer daemon's answer still reads.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct TrustedBrowsersInfo {
    /// `peer_auth` as this device has it now: `off`, `audit` or `enforce`.
    #[serde(default)]
    pub policy: String,
    /// The browsers, after the change if there was one. Per organization, the
    /// one used last first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub browsers: Vec<TrustedBrowser>,
    /// How many entries a remove or a reset took off. Absent for a list, and
    /// when a newer build's file, which this one does not read, was started
    /// over. A change that missed a list counts what went elsewhere, so read
    /// `problems` before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<u32>,
    /// How many entries a trust put on. Absent for anything else.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<u32>,
    /// The browsers `enforce` refused since the daemon started, the last one
    /// first: what [`Request::TrustedBrowserAdd`] takes one of.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<RefusedBrowser>,
    /// Under `enforce`, what the person at the device should know of it, in
    /// words: too few browsers on the list, and the ways in it does not cover.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// What was not read or not changed, in words: an organization's file, or
    /// a Mac's other device service. Empty when all of it was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

/// One browser, for one person of one organization.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct TrustedBrowser {
    /// Its public key, whole: what [`Request::TrustedBrowserRemove`] takes.
    #[serde(default)]
    pub key: String,
    /// The key as a person reads it (`3f2a 9c01 77de 0b4e 51c8`).
    #[serde(default)]
    pub fingerprint: String,
    /// The organization's label on this device, when it is in more than one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// The person's id at the server.
    #[serde(default)]
    pub user_id: String,
    /// The person's name, as the server gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    /// What the browser says it is. Nothing proves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    /// RFC 3339.
    #[serde(default)]
    pub first_seen: String,
    /// RFC 3339, to the day. Absent for one that has not connected since the
    /// device began to note it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used: Option<String>,
}

/// One browser the device did not let in, for one person of one organization.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct RefusedBrowser {
    /// Its public key, whole: what [`Request::TrustedBrowserAdd`] takes.
    #[serde(default)]
    pub key: String,
    /// The key as a person reads it. The refused browser's page shows the same.
    #[serde(default)]
    pub fingerprint: String,
    /// As in [`TrustedBrowser`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// The person's id at the server.
    #[serde(default)]
    pub user_id: String,
    /// The person's name, as the server gave it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person: Option<String>,
    /// What the browser says it is. Nothing proves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    /// When it was refused last, RFC 3339.
    #[serde(default)]
    pub at: String,
}

/// Is `peer`, on `scope`'s endpoint, someone who may read and change the
/// list? `None` when it may, else the refusal.
async fn refused(
    state: &dyn LocalApiState,
    peer: &ClientPeer,
    scope: Scope,
) -> Option<&'static str> {
    if scope.is_person() {
        // The listener follows the seat on a poll, so a connection can
        // outlive its person's turn there. Root is root everywhere.
        if peer.is_root() {
            return None;
        }
        return match still_at_the_seat(state, peer).await {
            AtTheSeat::Yes => None,
            AtTheSeat::No => Some(NOT_AT_THE_SEAT),
            AtTheSeat::NotKnownYet => Some(CANNOT_TELL_WHO_IS_AT_THE_SCREEN),
        };
    }
    if peer.may_decide_for_the_screen() {
        return None;
    }
    tracing::warn!(
        peer_session = ?peer.session_id,
        peer_uid = ?peer.uid,
        peer_elevated = ?peer.elevated,
        "localapi: the list of browsers refused, to a caller that is not the person at this \
         device's screen, SYSTEM or an elevated administrator"
    );
    Some(NOT_THE_SCREENS_PERSON)
}

const NOT_AT_THE_SEAT: &str = "Nothing was read or changed: only the person signed in at this \
                               device's own screen sees and changes the browsers it knows, and \
                               that is not this account right now.";

const NOT_THE_SCREENS_PERSON: &str = "Nothing was read or changed: only the person signed in at \
                                      this device's screen sees and changes the browsers it \
                                      knows, or SYSTEM, or an administrator from an elevated \
                                      prompt. This caller is none of those.";

/// One of the four verbs, past its gate or refused.
pub(crate) async fn serve(
    ask: BrowsersAsk<'_>,
    state: &dyn LocalApiState,
    peer: &ClientPeer,
    scope: Scope,
) -> Response {
    match refused(state, peer, scope).await {
        Some(message) => Response::Error {
            message: message.into(),
        },
        None => state.trusted_browsers(ask).await,
    }
}

impl Client {
    /// #2092 — one of the four verbs. A daemon older than them answers an
    /// unknown verb ([`crate::is_unknown_verb`]).
    pub async fn trusted_browsers(
        &mut self,
        ask: BrowsersAsk<'_>,
    ) -> std::io::Result<TrustedBrowsersInfo> {
        match self.request(&ask.request()).await? {
            Response::TrustedBrowsers(info) => Ok(info),
            other => Err(unexpected_response(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::{FlowInfo, NodeStatus, PeerInfo, SYSTEM_SID, person_may, serve_connection_scoped};

    const LINES: [&str; 4] = [
        r#"{"t":"trusted_browsers"}"#,
        r#"{"t":"trusted_browser_remove","d":{"key":"k"}}"#,
        r#"{"t":"trusted_browser_add","d":{"key":"k"}}"#,
        r#"{"t":"trusted_browsers_reset"}"#,
    ];

    /// A daemon that counts the asks that reach it, with a seat of its own.
    #[derive(Clone)]
    struct Knows {
        seat: AtTheSeat,
        reached: Arc<AtomicUsize>,
    }

    impl Knows {
        fn with_seat(seat: AtTheSeat) -> Self {
            Self {
                seat,
                reached: Arc::default(),
            }
        }
        fn reached(&self) -> usize {
            self.reached.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl LocalApiState for Knows {
        fn status(&self) -> NodeStatus {
            serde_json::from_str(
                r#"{"node_id":"n","name":"h","version":"v","mode":"service","connected":true}"#,
            )
            .unwrap()
        }
        fn peers(&self) -> Vec<PeerInfo> {
            Vec::new()
        }
        fn flows(&self) -> Vec<FlowInfo> {
            Vec::new()
        }
        async fn at_the_seat_now(&self, _uid: u32) -> AtTheSeat {
            self.seat
        }
        async fn trusted_browsers(&self, ask: BrowsersAsk<'_>) -> Response {
            self.reached.fetch_add(1, Ordering::SeqCst);
            Response::TrustedBrowsers(TrustedBrowsersInfo {
                policy: "audit".into(),
                removed: match ask {
                    BrowsersAsk::List => None,
                    BrowsersAsk::Remove { key } | BrowsersAsk::Trust { key } => {
                        assert_eq!(key, "k");
                        Some(1)
                    }
                    BrowsersAsk::Reset => Some(3),
                },
                ..Default::default()
            })
        }
    }

    async fn ask(state: Knows, scope: Scope, peer: ClientPeer, line: &str) -> Response {
        let (client, server) = tokio::io::duplex(4096);
        let served =
            tokio::spawn(async move { serve_connection_scoped(server, &state, peer, scope).await });
        let (read, mut write) = tokio::io::split(client);
        let mut lines = tokio::io::BufReader::new(read).lines();
        write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let answer = lines.next_line().await.unwrap().unwrap();
        drop(write);
        drop(lines);
        served.await.unwrap().unwrap();
        serde_json::from_str(&answer).unwrap()
    }

    fn unix(uid: u32) -> ClientPeer {
        ClientPeer {
            uid: Some(uid),
            gid: Some(uid),
            ..ClientPeer::UNKNOWN
        }
    }

    /// The four verbs and their answer on the wire, an ask made back into
    /// its request, and an answer from a newer daemon.
    #[test]
    fn the_verbs_on_the_wire() {
        for line in LINES {
            let req: Request = serde_json::from_str(line).unwrap();
            let ask = BrowsersAsk::of(&req).expect(line);
            assert_eq!(ask.request(), req);
            assert_eq!(serde_json::to_string(&req).unwrap(), line);
            assert!(person_may(&req), "the person at the device: {line}");
        }
        assert_eq!(BrowsersAsk::of(&Request::Status), None);

        let info = TrustedBrowsersInfo {
            policy: "audit".into(),
            browsers: vec![TrustedBrowser {
                key: "k".into(),
                fingerprint: "3f2a 9c01".into(),
                user_id: "66f0c0ffee00000000000a01".into(),
                first_seen: "2026-12-30T10:00:00Z".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&Response::TrustedBrowsers(info.clone())).unwrap();
        for absent in [
            "org",
            "person",
            "last_used",
            "removed",
            "problems",
            "added",
            "refused",
            "notes",
        ] {
            assert!(!json.contains(&format!("\"{absent}\"")), "{absent}: {json}");
        }
        assert_eq!(
            serde_json::from_str::<Response>(&json).unwrap(),
            Response::TrustedBrowsers(info)
        );
        let newer: TrustedBrowsersInfo =
            serde_json::from_str(r#"{"policy":"p","later":[],"browsers":[{"new":1}]}"#).unwrap();
        assert_eq!(newer.browsers.len(), 1);
    }

    /// On the daemon's own endpoint the list is read and changed by SYSTEM,
    /// by an elevated administrator from any session, and by root or the
    /// daemon's own account. Another signed-in account and a caller the
    /// endpoint could not identify are refused, and nothing reaches the
    /// daemon.
    #[tokio::test]
    async fn the_daemons_own_endpoint_takes_who_may_decide_for_the_screen() {
        // A session that is neither this process's nor the console's.
        let other = [crate::own_session_id(), crate::console_session_id()]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(0)
            + 1;
        let another_session = ClientPeer {
            session_id: Some(other),
            system_account: Some(false),
            sid: Some("S-1-5-21-1-2-3-1002".into()),
            elevated: Some(false),
            ..ClientPeer::UNKNOWN
        };
        let own = crate::own_uid();
        let stranger = if own == Some(4242) { 4243 } else { 4242 };
        for (who, peer) in [
            ("another session", another_session.clone()),
            ("another account", unix(stranger)),
            ("a caller nobody could identify", ClientPeer::UNKNOWN),
        ] {
            let state = Knows::with_seat(AtTheSeat::Yes);
            for line in LINES {
                let answer = ask(state.clone(), Scope::Full, peer.clone(), line).await;
                assert_eq!(
                    answer,
                    Response::Error {
                        message: NOT_THE_SCREENS_PERSON.into()
                    },
                    "{who}: {line}"
                );
            }
            assert_eq!(state.reached(), 0, "{who}");
        }

        let mut admitted = vec![
            (
                "SYSTEM, from session 0",
                ClientPeer {
                    session_id: Some(0),
                    system_account: Some(true),
                    sid: Some(SYSTEM_SID.into()),
                    elevated: Some(true),
                    ..ClientPeer::UNKNOWN
                },
            ),
            (
                "an elevated administrator in another session",
                ClientPeer {
                    sid: Some("S-1-5-21-1-2-3-500".into()),
                    elevated: Some(true),
                    ..another_session
                },
            ),
        ];
        if let Some(own) = own {
            admitted.push(("the daemon's own account", unix(own)));
            admitted.push(("root", unix(0)));
        }
        for (who, peer) in admitted {
            let state = Knows::with_seat(AtTheSeat::No);
            for line in LINES {
                let answer = ask(state.clone(), Scope::Full, peer.clone(), line).await;
                assert!(
                    matches!(answer, Response::TrustedBrowsers(_)),
                    "{who}: {line} → {answer:?}"
                );
            }
            assert_eq!(state.reached(), LINES.len(), "{who}");
        }
    }

    /// On the person-at-the-device socket it is whoever is at the seat now:
    /// not someone who left it, and with no answer in time the person is
    /// asked to try again. Root is not asked.
    #[tokio::test]
    async fn the_person_socket_asks_the_seat_again() {
        const SEAT: Scope = Scope::Person { owner_uid: 501 };
        for (seat, peer, refusal) in [
            (AtTheSeat::Yes, unix(501), None),
            (AtTheSeat::No, unix(501), Some(NOT_AT_THE_SEAT)),
            (
                AtTheSeat::NotKnownYet,
                unix(501),
                Some(CANNOT_TELL_WHO_IS_AT_THE_SCREEN),
            ),
            (AtTheSeat::Yes, ClientPeer::UNKNOWN, Some(NOT_AT_THE_SEAT)),
            (AtTheSeat::No, unix(0), None),
        ] {
            let state = Knows::with_seat(seat);
            for line in LINES {
                let answer = ask(state.clone(), SEAT, peer.clone(), line).await;
                match refusal {
                    None => assert!(
                        matches!(answer, Response::TrustedBrowsers(_)),
                        "{seat:?} {peer:?}: {line} → {answer:?}"
                    ),
                    Some(message) => assert_eq!(
                        answer,
                        Response::Error {
                            message: message.into()
                        },
                        "{seat:?} {peer:?}: {line}"
                    ),
                }
            }
            let expected = if refusal.is_none() { LINES.len() } else { 0 };
            assert_eq!(state.reached(), expected, "{seat:?} {peer:?}");
        }
    }

    /// A node that keeps no such list says so as an error, never as an empty
    /// list or a change that was made.
    #[tokio::test]
    async fn a_node_without_a_list_says_so() {
        struct Bare;
        #[async_trait]
        impl LocalApiState for Bare {
            fn status(&self) -> NodeStatus {
                Knows::with_seat(AtTheSeat::No).status()
            }
            fn peers(&self) -> Vec<PeerInfo> {
                Vec::new()
            }
            fn flows(&self) -> Vec<FlowInfo> {
                Vec::new()
            }
        }
        for ask in [
            BrowsersAsk::List,
            BrowsersAsk::Remove { key: "k" },
            BrowsersAsk::Reset,
        ] {
            let answer = Bare.trusted_browsers(ask).await;
            assert!(matches!(answer, Response::Error { .. }), "{ask:?}");
        }
    }
}
