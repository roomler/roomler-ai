// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! #5465 (FR-148) — whether the path carries the settle key frame in a time
//! nobody notices.
//!
//! When a motion burst ends, a data-channel pump asks its encoder for a key
//! frame (`encode::rate_profile::SettleKeyframeGate`), so that a settled
//! screen lands whole and sharp. It weighs 300 to 700 KB. On a path of a few
//! Mbit/s nothing else gets through until it has, and what a person types
//! after a scroll waits about a second. FR-10 withholds it on a relay; a
//! direct path can be as thin.

#[cfg(test)]
mod pump_tests;
