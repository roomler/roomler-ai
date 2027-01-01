// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5379: the library steps of the small installers beside this file. Each does what
//! `does.rs` says. `build.ps1` builds this with plain `rustc`: it is no part of the
//! workspace.
#![crate_type = "cdylib"]

mod does;
use does::{ran, waits};

#[no_mangle]
pub extern "system" fn OurWait(_install: u32) -> u32 {
    ran("ours");
    waits("ours");
    0
}

#[no_mangle]
pub extern "system" fn BeforeWait(_install: u32) -> u32 {
    ran("before");
    waits("before");
    0
}

#[no_mangle]
pub extern "system" fn AfterWait(_install: u32) -> u32 {
    ran("after");
    waits("after");
    0
}

#[no_mangle]
pub extern "system" fn ItsWait(_install: u32) -> u32 {
    ran("other");
    waits("other");
    0
}

#[no_mangle]
pub extern "system" fn ItsLook(_install: u32) -> u32 {
    0
}
