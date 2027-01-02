// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5379: the program step of `program.wxs`. It does what `does.rs` says, with no window,
//! as the steps of our own package. `build.ps1` builds it with plain `rustc`: it is no
//! part of the workspace.
#![windows_subsystem = "windows"]

mod does;

fn main() {
    does::ran("program");
    does::waits("program");
}
