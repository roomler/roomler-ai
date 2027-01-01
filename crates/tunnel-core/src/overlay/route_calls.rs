// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3471 — Windows' calls about routes and interfaces, as `tun.rs` makes them: under
//! their own names, each timed for the route guard's pass it is part of, and none that
//! changes something made in a pass whose overlay has ended
//! ([`route_pass`](super::route_pass)). Anywhere else each is Windows' own.
#![allow(non_snake_case)]

use windows_sys::Win32::Foundation::{ERROR_CANCELLED, WIN32_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper as windows;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    MIB_IPFORWARD_ROW2, MIB_IPFORWARD_TABLE2, MIB_IPINTERFACE_ROW,
};
use windows_sys::Win32::NetworkManagement::Ndis::NET_LUID_LH;
use windows_sys::Win32::Networking::WinSock::{ADDRESS_FAMILY, SOCKADDR_INET};

use super::route_pass::{asks, may_write};

/// `call`, which changes something.
fn changes(name: &'static str, call: impl FnOnce() -> WIN32_ERROR) -> WIN32_ERROR {
    if !may_write() {
        return ERROR_CANCELLED;
    }
    asks(name, call)
}

/// # Safety
/// Windows' own.
pub(super) unsafe fn GetIpForwardTable2(
    family: ADDRESS_FAMILY,
    table: *mut *mut MIB_IPFORWARD_TABLE2,
) -> WIN32_ERROR {
    // SAFETY: the caller's.
    let call = || unsafe { windows::GetIpForwardTable2(family, table) };
    asks("GetIpForwardTable2", call)
}

/// # Safety
/// Windows' own.
pub(super) unsafe fn GetIpForwardEntry2(row: *mut MIB_IPFORWARD_ROW2) -> WIN32_ERROR {
    // SAFETY: the caller's.
    let call = || unsafe { windows::GetIpForwardEntry2(row) };
    asks("GetIpForwardEntry2", call)
}

/// # Safety
/// Windows' own.
pub(super) unsafe fn GetBestRoute2(
    luid: *const NET_LUID_LH,
    index: u32,
    source: *const SOCKADDR_INET,
    destination: *const SOCKADDR_INET,
    options: u32,
    route: *mut MIB_IPFORWARD_ROW2,
    best_source: *mut SOCKADDR_INET,
) -> WIN32_ERROR {
    // SAFETY: the caller's.
    let call = || unsafe {
        windows::GetBestRoute2(
            luid,
            index,
            source,
            destination,
            options,
            route,
            best_source,
        )
    };
    asks("GetBestRoute2", call)
}

/// # Safety
/// Windows' own.
pub(super) unsafe fn ConvertInterfaceLuidToAlias(
    luid: *const NET_LUID_LH,
    alias: *mut u16,
    length: usize,
) -> WIN32_ERROR {
    // SAFETY: the caller's.
    let call = || unsafe { windows::ConvertInterfaceLuidToAlias(luid, alias, length) };
    asks("ConvertInterfaceLuidToAlias", call)
}

/// # Safety
/// Windows' own.
pub(super) unsafe fn GetIpInterfaceEntry(row: *mut MIB_IPINTERFACE_ROW) -> WIN32_ERROR {
    // SAFETY: the caller's.
    let call = || unsafe { windows::GetIpInterfaceEntry(row) };
    asks("GetIpInterfaceEntry", call)
}

/// # Safety
/// Windows' own.
pub(super) unsafe fn CreateIpForwardEntry2(row: *const MIB_IPFORWARD_ROW2) -> WIN32_ERROR {
    // SAFETY: the caller's.
    let call = || unsafe { windows::CreateIpForwardEntry2(row) };
    changes("CreateIpForwardEntry2", call)
}

/// # Safety
/// Windows' own.
pub(super) unsafe fn SetIpForwardEntry2(row: *const MIB_IPFORWARD_ROW2) -> WIN32_ERROR {
    // SAFETY: the caller's.
    let call = || unsafe { windows::SetIpForwardEntry2(row) };
    changes("SetIpForwardEntry2", call)
}

/// # Safety
/// Windows' own.
pub(super) unsafe fn DeleteIpForwardEntry2(row: *const MIB_IPFORWARD_ROW2) -> WIN32_ERROR {
    // SAFETY: the caller's.
    let call = || unsafe { windows::DeleteIpForwardEntry2(row) };
    changes("DeleteIpForwardEntry2", call)
}

/// # Safety
/// Windows' own.
pub(super) unsafe fn SetIpInterfaceEntry(row: *mut MIB_IPINTERFACE_ROW) -> WIN32_ERROR {
    // SAFETY: the caller's.
    let call = || unsafe { windows::SetIpInterfaceEntry(row) };
    changes("SetIpInterfaceEntry", call)
}

#[cfg(test)]
mod tests {
    use super::super::route_pass::tests::in_an_ended_pass;
    use super::*;

    /// Windows refuses each of these for its empty row. In a pass whose overlay has
    /// ended it is not even asked.
    #[test]
    fn nothing_is_changed_in_a_pass_whose_overlay_has_ended() {
        // SAFETY: rows of plain numbers, all of them zero.
        let changes = || unsafe {
            let route: MIB_IPFORWARD_ROW2 = std::mem::zeroed();
            let mut interface: MIB_IPINTERFACE_ROW = std::mem::zeroed();
            [
                CreateIpForwardEntry2(&route),
                SetIpForwardEntry2(&route),
                DeleteIpForwardEntry2(&route),
                SetIpInterfaceEntry(&mut interface),
            ]
        };
        let asked = changes();
        assert!(
            asked.iter().all(|e| ![0, ERROR_CANCELLED].contains(e)),
            "{asked:?}"
        );
        assert_eq!(in_an_ended_pass(changes), [ERROR_CANCELLED; 4]);
    }
}
