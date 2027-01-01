// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Microsoft's C++ runtime linked INTO a Windows program of ours (#5311).
//!
//! The one place that says how. The build scripts of `roomlerd`, `roomlerdw`
//! and `roomler-cli-shim` all call [`link_in`].
//!
//! A program that leaves `vcruntime140.dll` and `msvcp140.dll` outside needs
//! them beside it on a Windows without Microsoft's runtime package. Our
//! folder is on the PATH, so they were found there by programs of others too,
//! and a program that has one of them loaded holds up an update of ours.
//!
//! # Why not `-C target-feature=+crt-static`
//!
//! That is a switch for a whole build, and it links the universal C runtime in
//! as well. The C libraries in `roomlerd` are built to take that one from
//! Windows, where it is a part of the system since Windows 10 (`ucrtbase.dll`).
//! So only the compiler's own part goes in: `vcruntime` and the C++ library.
//!
//! # What it asks of a library
//!
//! A C library links either way. A C++ one names the form it was built for,
//! and with the DLL form the link stops at `LNK2038`, "mismatch detected for
//! 'RuntimeLibrary'". Then that library has to be built anew with the runtime
//! inside (`/MT`), as `vendor-libvpl-windows.yml` does for Intel's dispatcher.
//! The finished programs are checked by `scripts/windows-import-audit.ps1`.

const THIS_FILE: &str = "../roomlerd/build/own_runtime.rs";

/// What the linker is told: none of the DLL forms, and the static ones but for
/// the universal C runtime.
const WORDS: [&str; 8] = [
    "/NODEFAULTLIB:msvcrt.lib",
    "/NODEFAULTLIB:msvcprt.lib",
    "/NODEFAULTLIB:vcruntime.lib",
    "/NODEFAULTLIB:libucrt.lib",
    "/DEFAULTLIB:libcmt.lib",
    "/DEFAULTLIB:libvcruntime.lib",
    "/DEFAULTLIB:libcpmt.lib",
    "/DEFAULTLIB:ucrt.lib",
];

/// Links the runtime into the binary `bin` of this package, and into no other:
/// `rustc-link-arg-bin` reaches neither a dependent nor a test.
///
/// It reads the TARGET, because a build script runs on the host. A build that
/// has `+crt-static` already has all of it inside.
pub fn link_in(bin: &str) {
    println!("cargo:rerun-if-changed={THIS_FILE}");
    let target = |key: &str| std::env::var(format!("CARGO_CFG_TARGET_{key}")).unwrap_or_default();
    if target("OS") != "windows"
        || target("ENV") != "msvc"
        || target("FEATURE").split(',').any(|f| f == "crt-static")
    {
        return;
    }
    for word in WORDS {
        println!("cargo:rustc-link-arg-bin={bin}={word}");
    }
}
