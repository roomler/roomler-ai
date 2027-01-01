// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5385 — the one place the daemon builds an HTTP client of its own.
//!
//! The log uploader's and the enrollment's come from `roomler_node_core::http`, whose
//! resolver this shares: a name is asked on a thread that a stop of the daemon does not
//! wait for. `lookup_gate` in that crate holds both.

/// A client's builder. Its caller sets the bounds of its requests.
pub(crate) fn builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().dns_resolver(roomler_node_core::http::resolver())
}
