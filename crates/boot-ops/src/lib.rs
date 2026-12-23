// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! What Windows does with files at its next boot, for the two that sort it out:
//! the per-Machine MSI's custom actions (`agents/roomler-msi-ca`), and the daemon's
//! service host (`agents/roomlerd/src/win_service/boot_ops.rs`).
//!
//! [`pending_ops`] is the plan, pure; `boot_values` reads the two registry values
//! and writes them, only over what was read.

pub mod pending_ops;

#[cfg(windows)]
pub mod boot_values;
