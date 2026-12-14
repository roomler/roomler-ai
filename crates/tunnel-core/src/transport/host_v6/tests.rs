// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #4947 — Chrome's IPv6 host selection, rule by rule (RULES ids: W Windows,
//! L Linux, M macOS, R the renderer, B libwebrtc; `docs/remote-control.md`
//! §4.4). Made-up lists through the pure halves run on every OS; the readers'
//! cells run where the runner has the OS. A failed cell names every check that
//! did not hold, never an address of the runner's own: a CI log is public.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv6Addr};

use super::rules::*;
use super::*;

/// Every check that does not hold, by name: one run shows them all.
struct Checks(Vec<String>);

impl Checks {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn check(&mut self, held: bool, what: impl Into<String>) {
        if !held {
            self.0.push(what.into());
        }
    }

    fn done(self) {
        assert!(self.0.is_empty(), "{:#?}", self.0);
    }
}

fn v6(s: &str) -> Ipv6Addr {
    s.parse().expect("an address")
}

fn set(ips: &[&str]) -> BTreeSet<Ipv6Addr> {
    ips.iter().map(|a| v6(a)).collect()
}

fn at(name: &str, ip: &str, prefix_len: u8, kind: AdapterType) -> Listed {
    Listed {
        name: name.into(),
        ip: v6(ip),
        prefix_len,
        temporary: false,
        deprecated: false,
        kind,
    }
}

fn eth0(ip: &str) -> Listed {
    at("eth0", ip, 64, AdapterType::Ethernet)
}

fn temporary(mut l: Listed) -> Listed {
    l.temporary = true;
    l
}

fn deprecated(mut l: Listed) -> Listed {
    l.deprecated = true;
    l
}

fn why(selection: &Selection, ip: &str) -> Option<Why> {
    selection
        .left_out
        .iter()
        .find(|(a, _)| *a == v6(ip))
        .map(|(_, w)| *w)
}

// ---- B1: one address per network -------------------------------------------

#[test]
fn b1_a_temporary_address_beside_a_stable_one_is_the_one_offered() {
    let mut c = Checks::new();
    for list in [
        vec![eth0("2001:db8:1::5"), temporary(eth0("2001:db8:1::a1"))],
        vec![temporary(eth0("2001:db8:1::a1")), eth0("2001:db8:1::5")],
    ] {
        let s = select(&list);
        c.check(
            s.offered == set(&["2001:db8:1::a1"]),
            format!(
                "the temporary address only, in either order: {:?}",
                s.offered
            ),
        );
        c.check(
            why(&s, "2001:db8:1::5")
                == Some(Why::NotBest {
                    temporary_chosen: true,
                }),
            "the stable one is left out: temporary preferred",
        );
    }
    // The first temporary wins: a second one after it is not taken.
    let s = select(&[
        temporary(eth0("2001:db8:1::a1")),
        temporary(eth0("2001:db8:1::a2")),
    ]);
    c.check(
        s.offered == set(&["2001:db8:1::a1"]),
        "of two temporary addresses, the first",
    );
    c.done();
}

#[test]
fn b1_a_deprecated_temporary_beside_a_stable_one_leaves_the_stable_one() {
    let mut c = Checks::new();
    let s = select(&[
        eth0("2001:db8:1::5"),
        deprecated(temporary(eth0("2001:db8:1::a2"))),
    ]);
    c.check(
        s.offered == set(&["2001:db8:1::5"]),
        format!("the stable address: {:?}", s.offered),
    );
    c.check(
        why(&s, "2001:db8:1::a2") == Some(Why::Deprecated),
        "the deprecated one is left out as deprecated (R1)",
    );
    c.done();
}

#[test]
fn b1_of_two_stable_addresses_the_last_is_offered() {
    let mut c = Checks::new();
    let s = select(&[eth0("2001:db8:1::5"), eth0("2001:db8:1::6")]);
    c.check(
        s.offered == set(&["2001:db8:1::6"]),
        format!("the last: {:?}", s.offered),
    );
    c.check(
        why(&s, "2001:db8:1::5")
            == Some(Why::NotBest {
                temporary_chosen: false,
            }),
        "the first is left out: one per network",
    );
    c.done();
}

// ---- R1: what the renderer drops -------------------------------------------

#[test]
fn r1_an_eui64_address_alone_in_its_prefix_gets_no_candidate() {
    let mut c = Checks::new();
    let s = select(&[
        eth0("2001:db8:2::211:22ff:fe33:4455"),
        at(
            "eth0",
            "2001:db8:3::11:22ff:fe33:4455",
            64,
            AdapterType::Ethernet,
        ),
        eth0("2001:db8:1::5"),
    ]);
    c.check(
        !s.offered.contains(&v6("2001:db8:2::211:22ff:fe33:4455")),
        "the EUI-64 address (U/L bit set, ff:fe) is not offered",
    );
    c.check(
        why(&s, "2001:db8:2::211:22ff:fe33:4455") == Some(Why::MacBased),
        "it is left out as EUI-64",
    );
    c.check(
        s.offered.contains(&v6("2001:db8:3::11:22ff:fe33:4455")),
        "ff:fe with the U/L bit clear is not EUI-64: offered",
    );
    c.check(
        s.offered.contains(&v6("2001:db8:1::5")),
        "another prefix's address is offered",
    );
    c.done();
}

#[test]
fn r1_link_local_and_loopback_addresses_get_none() {
    let mut c = Checks::new();
    let s = select(&[
        eth0("fe80::1"),
        at("lo", "::1", 128, AdapterType::Ethernet),
        eth0("::ffff:127.0.0.1"),
        eth0("::ffff:169.254.1.1"),
    ]);
    c.check(
        s.offered.is_empty(),
        format!("none offered: {:?}", s.offered),
    );
    c.check(
        why(&s, "fe80::1") == Some(Why::LinkLocal),
        "fe80::1 is link-local",
    );
    c.check(why(&s, "::1") == Some(Why::Loopback), "::1 is loopback");
    c.check(
        why(&s, "::ffff:127.0.0.1") == Some(Why::Loopback),
        "an embedded 127/8 is loopback",
    );
    c.check(
        why(&s, "::ffff:169.254.1.1") == Some(Why::LinkLocal),
        "an embedded 169.254/16 is link-local",
    );
    c.done();
}

// ---- R2: networks ----------------------------------------------------------

#[test]
fn r2_a_ula_prefix_beside_a_global_prefix_on_one_interface_offers_both() {
    let mut c = Checks::new();
    let s = select(&[eth0("fd00:1::5"), eth0("2001:db8:1::5")]);
    c.check(
        s.offered == set(&["fd00:1::5", "2001:db8:1::5"]),
        format!("each prefix is its own network: {:?}", s.offered),
    );
    c.check(
        network_key("eth0", &v6("2001:db8:1::5"), 64) == "eth0%2001:db8:1::/64",
        "the key is name%prefix/len",
    );
    c.done();
}

#[test]
fn r2_b1_a_ula_and_a_global_in_one_network_offer_the_global() {
    let mut c = Checks::new();
    // /0, a macOS address without a netmask (M6): one network, the global wins.
    let s = select(&[
        at("en0", "fd00:1::5", 0, AdapterType::Ethernet),
        at("en0", "2001:db8:1::5", 0, AdapterType::Ethernet),
    ]);
    c.check(
        s.offered == set(&["2001:db8:1::5"]),
        format!("/0: one network, the global wins: {:?}", s.offered),
    );
    // From one bit on they are two networks: 2000::/3 and fc00::/7 differ in
    // the first bit.
    for len in [1u8, 6, 7] {
        let s = select(&[
            at("en0", "fd00:1::5", len, AdapterType::Ethernet),
            at("en0", "2001:db8:1::5", len, AdapterType::Ethernet),
        ]);
        c.check(s.offered.len() == 2, format!("/{len}: two networks, both"));
    }
    let s = select(&[
        at("en1", "fd00:2::5", 0, AdapterType::Wifi),
        at("en1", "fd00:2::6", 0, AdapterType::Wifi),
    ]);
    c.check(
        s.offered == set(&["fd00:2::6"]),
        "a network of ULAs only: the last ULA",
    );
    c.done();
}

#[test]
fn teredo_and_6to4_hosts_are_offered() {
    let teredo = "2001:0:4136:e378:8000:63bf:3fff:fdd2";
    let s = select(&[
        at("{teredo}", teredo, 64, AdapterType::Unknown),
        at("{6to4}", "2002:c000:20a::1", 16, AdapterType::Unknown),
    ]);
    assert_eq!(
        s.offered,
        set(&[teredo, "2002:c000:20a::1"]),
        "as Chrome offers them"
    );
}

// ---- B4, B5, B2, B3 ----------------------------------------------------------

#[test]
fn b4_a_loopback_typed_network_gets_none() {
    let mut c = Checks::new();
    let kind = renderer_type(AdapterType::Unknown, "lo0", None);
    c.check(kind == AdapterType::Loopback, "R3: lo0 is loopback");
    let s = select(&[at("lo0", "2001:db8:9::1", 64, kind), eth0("2001:db8:1::5")]);
    c.check(
        s.offered == set(&["2001:db8:1::5"]),
        format!(
            "the loopback network's address is not offered: {:?}",
            s.offered
        ),
    );
    c.check(
        why(&s, "2001:db8:9::1") == Some(Why::LoopbackNetwork),
        "it is left out as a loopback network",
    );
    c.done();
}

/// Seven networks: B2 orders them by type (unknown, Ethernet, Wi-Fi, VPN),
/// then precedence (a ULA's 50 before a native 40, a native before Teredo's
/// 10), then key; B5 takes one per type in its turns (Ethernet, loopback,
/// Wi-Fi, cellular, VPN, unknown, any) until five.
#[test]
fn b5_seven_networks_of_mixed_types_offer_the_caps_pick_in_its_order() {
    let teredo = "2001:0:4136:e378:8000:63bf:3fff:fdd2";
    let list = [
        at("u1", "2001:db8:c1::1", 64, AdapterType::Unknown),
        at("e1", "2001:db8:e1::1", 64, AdapterType::Ethernet),
        at("w2", "2001:db8:a2::1", 64, AdapterType::Wifi),
        at("v1", "2001:db8:b1::1", 64, AdapterType::Vpn),
        at("u2", teredo, 64, AdapterType::Unknown),
        at("w1", "2001:db8:a1::1", 64, AdapterType::Wifi),
        at("e2", "fd00:e2::1", 64, AdapterType::Ethernet),
    ];
    let s = select(&list);
    let mut c = Checks::new();
    c.check(
        s.order
            == [
                "fd00:e2::1",
                "2001:db8:a1::1",
                "2001:db8:b1::1",
                "2001:db8:c1::1",
                "2001:db8:e1::1",
            ]
            .map(v6),
        format!("the pick, in its order: {:?}", s.order),
    );
    c.check(
        why(&s, "2001:db8:a2::1") == Some(Why::Cap) && why(&s, teredo) == Some(Why::Cap),
        "the second Wi-Fi and the Teredo network are past the cap",
    );
    let five = select(&list[..5]);
    c.check(
        five.order.len() == 5 && five.left_out.is_empty(),
        "five networks: all, no cap",
    );
    c.check(
        five.order
            == [
                "2001:db8:c1::1",
                teredo,
                "2001:db8:e1::1",
                "2001:db8:a2::1",
                "2001:db8:b1::1",
            ]
            .map(v6),
        format!("five: B2's order (type, then precedence): {:?}", five.order),
    );
    c.done();
}

#[test]
fn b3_precedence_is_libwebrtcs() {
    let mut c = Checks::new();
    for (ip, p) in [
        ("::1", 60),
        ("fd00::1", 50),
        ("2001:db8::1", 40),
        ("::ffff:1.2.3.4", 30),
        ("2002:c000:20a::1", 20),
        ("2001:0:4136:e378:8000:63bf:3fff:fdd2", 10),
        ("::1.2.3.4", 1),
        ("fec0::1", 1),
        ("3ffe::1", 1),
    ] {
        c.check(precedence(&v6(ip)) == p, format!("{ip}: {p}"));
    }
    c.done();
}

#[test]
fn r3_r4_the_adapter_type_from_the_name_and_the_mac() {
    use AdapterType::*;
    let mut c = Checks::new();
    for (name, kind) in [
        ("lo", Loopback),
        ("lo0", Loopback),
        ("eth", Ethernet),
        ("eth0", Ethernet),
        ("wlan0", Wifi),
        ("v4-wlan1", Wifi),
        ("ipsec0", Vpn),
        ("tun0", Vpn),
        ("utun3", Vpn),
        ("tap1", Vpn),
        ("tailscale0", Vpn),
        ("Tailscale1", Vpn),
        ("ethernet0", Unknown),
        ("tunnel0", Unknown),
        ("en0", Unknown),
        ("{4F1C2D3E-0000-1111-2222-333344445555}", Unknown),
    ] {
        c.check(
            renderer_type(Unknown, name, None) == kind,
            format!("R3: {name} is {kind:?}"),
        );
    }
    c.check(
        renderer_type(Ethernet, "tun0", None) == Ethernet,
        "R3: the OS's type wins over the name",
    );
    for mac in [
        [0x00, 0x05, 0x9a, 0x3c, 0x7a, 0x00],
        [0x00, 0x05, 0x9a, 0x3c, 0x78, 0x00],
        [0x02, 0x50, 0x41, 0x00, 0x00, 0x01],
    ] {
        c.check(
            renderer_type(Ethernet, "eth0", Some(mac)) == Vpn,
            format!("R4: {mac:02x?} is a VPN's"),
        );
    }
    c.check(
        renderer_type(Wifi, "wlan0", Some([0x00, 0x11, 0x22, 0x33, 0x44, 0x55])) == Wifi,
        "R4: another MAC changes nothing",
    );
    c.done();
}

// ---- W: Windows' rules -------------------------------------------------------

fn adapter() -> WinAdapter {
    WinAdapter {
        name: "{4F1C2D3E-0000-1111-2222-333344445555}".into(),
        if_type: IF_TYPE_ETHERNET_CSMACD,
        oper_up: true,
        mac: Some([0x00, 0x11, 0x22, 0x33, 0x44, 0x55]),
    }
}

fn unicast() -> WinUnicast {
    WinUnicast {
        ip: v6("2001:db8:1::5"),
        prefix_len: 64,
        dad_state: IP_DAD_STATE_PREFERRED,
        prefix_origin: IP_PREFIX_ORIGIN_ROUTER_ADVERTISEMENT,
        suffix_origin: IP_SUFFIX_ORIGIN_RANDOM,
        preferred_lifetime: 3600,
    }
}

#[test]
fn w1_to_w8_windows_rules() {
    let mut c = Checks::new();
    let rule = |a: WinAdapter, u: WinUnicast| windows_rules(&a, &u);
    c.check(
        rule(
            WinAdapter {
                if_type: IF_TYPE_SOFTWARE_LOOPBACK,
                ..adapter()
            },
            unicast(),
        ) == Err(Why::LoopbackInterface),
        "W1: the loopback adapter",
    );
    c.check(
        rule(
            WinAdapter {
                oper_up: false,
                ..adapter()
            },
            unicast(),
        ) == Err(Why::Down),
        "W2: an adapter not up",
    );
    c.check(
        rule(
            WinAdapter {
                name: "VMnet8".into(),
                ..adapter()
            },
            unicast(),
        ) == Err(Why::VirtualHostInterface),
        "W3: VMnet in the adapter's name",
    );
    for (state, want) in [
        (IP_DAD_STATE_TENTATIVE, Why::Tentative),
        (IP_DAD_STATE_DUPLICATE, Why::Duplicate),
        (IP_DAD_STATE_DEPRECATED, Why::Deprecated),
        (IP_DAD_STATE_INVALID, Why::Invalid),
    ] {
        c.check(
            rule(
                adapter(),
                WinUnicast {
                    dad_state: state,
                    ..unicast()
                },
            ) == Err(want),
            format!("W4: DAD state {state} is {want:?}"),
        );
    }
    match rule(adapter(), unicast()) {
        Err(why) => c.check(
            false,
            format!("W4: a preferred address is listed, not {why:?}"),
        ),
        Ok(l) => {
            c.check(l.temporary, "W5: RA prefix and random suffix: temporary");
            c.check(!l.deprecated, "W6: a preferred lifetime: not deprecated");
            c.check(
                l.name == adapter().name && l.prefix_len == 64,
                "W7: named by AdapterName, OnLinkPrefixLength",
            );
            c.check(l.kind == AdapterType::Ethernet, "W8: Ethernet");
        }
    }
    let listed = |a: WinAdapter, u: WinUnicast| rule(a, u).ok();
    c.check(
        listed(
            adapter(),
            WinUnicast {
                suffix_origin: 4,
                ..unicast()
            },
        )
        .is_some_and(|l| !l.temporary),
        "W5: a link-layer suffix is not temporary",
    );
    c.check(
        listed(
            adapter(),
            WinUnicast {
                prefix_origin: 3,
                ..unicast()
            },
        )
        .is_some_and(|l| !l.temporary),
        "W5: a DHCP prefix is not temporary",
    );
    c.check(
        listed(
            adapter(),
            WinUnicast {
                preferred_lifetime: 0,
                ..unicast()
            },
        )
        .is_some_and(|l| l.deprecated),
        "W6: preferred lifetime 0 is deprecated",
    );
    c.check(
        listed(
            adapter(),
            WinUnicast {
                prefix_len: 48,
                ..unicast()
            },
        )
        .is_some_and(|l| l.prefix_len == 48),
        "W7: the prefix length as listed",
    );
    for (if_type, kind) in [
        (IF_TYPE_IEEE80211, AdapterType::Wifi),
        (131, AdapterType::Unknown),
    ] {
        c.check(
            listed(
                WinAdapter {
                    if_type,
                    ..adapter()
                },
                unicast(),
            )
            .is_some_and(|l| l.kind == kind),
            format!("W8: IfType {if_type} is {kind:?}"),
        );
    }
    c.check(
        listed(
            WinAdapter {
                mac: Some([0x02, 0x50, 0x41, 0x00, 0x00, 0x01]),
                ..adapter()
            },
            unicast(),
        )
        .is_some_and(|l| l.kind == AdapterType::Vpn),
        "W8 with R4: GlobalProtect's MAC is a VPN",
    );
    c.done();
}

// ---- L: Linux's rules ----------------------------------------------------------

const ONLINE: u32 = LINUX_IFF_UP | LINUX_IFF_RUNNING | LINUX_IFF_LOWER_UP;

fn line(ip: &str, flags: u8, name: &str) -> IfInet6 {
    IfInet6 {
        ip: v6(ip),
        ifindex: 2,
        prefix_len: 64,
        scope: 0,
        flags,
        name: name.into(),
    }
}

/// A link of these flags whose type probe answers `kind`.
fn link(flags: u32, kind: AdapterType) -> (Option<u32>, AdapterType) {
    (Some(flags), kind)
}

#[test]
fn l1_to_l8_linux_rules() {
    let mut c = Checks::new();
    let eth = link(ONLINE, AdapterType::Ethernet);
    let rule =
        |l: IfInet6, (flags, kind): (Option<u32>, AdapterType)| linux_rules(&l, flags, |_| kind);
    c.check(
        rule(
            line("2001:db8:1::5", 0, "eth0"),
            (None, AdapterType::Ethernet),
        ) == Err(Why::Down),
        "L1: no link",
    );
    for (flags, what) in [
        (ONLINE & !LINUX_IFF_UP, "not up"),
        (ONLINE & !LINUX_IFF_RUNNING, "not running"),
        (ONLINE & !LINUX_IFF_LOWER_UP, "no carrier"),
    ] {
        c.check(
            rule(
                line("2001:db8:1::5", 0, "eth0"),
                link(flags, AdapterType::Ethernet),
            ) == Err(Why::Down),
            format!("L1: {what}"),
        );
    }
    c.check(
        rule(
            line("2001:db8:1::5", 0, "lo"),
            link(ONLINE | LINUX_IFF_LOOPBACK, AdapterType::Unknown),
        ) == Err(Why::LoopbackInterface),
        "L1: the loopback link",
    );
    // Review R6: the type is probed only for an address that can get a
    // candidate, past the OS's rules and R1, so a k8s node's veths, which
    // hold link-local addresses only, are never probed. A type matters only
    // to B2, B4 and B5, so the selection is the same.
    for (l, flags, what) in [
        (
            line("2001:db8:1::5", 0, "veth1"),
            ONLINE & !LINUX_IFF_UP,
            "a link that is down",
        ),
        (
            line("2001:db8:1::5", IFA_F_TENTATIVE, "eth0"),
            ONLINE,
            "a tentative address",
        ),
        (
            line("fe80::1", 0, "veth2"),
            ONLINE,
            "a link-local address (R1)",
        ),
        (
            line("2001:db8:1::5", IFA_F_DEPRECATED, "eth0"),
            ONLINE,
            "a deprecated address (R1)",
        ),
        (
            line("2001:db8:2::211:22ff:fe33:4455", 0, "eth0"),
            ONLINE,
            "an EUI-64 address (R1)",
        ),
    ] {
        let mut probed = 0;
        let _ = linux_rules(&l, Some(flags), |_| {
            probed += 1;
            AdapterType::Ethernet
        });
        c.check(probed == 0, format!("R6: {what} is not probed"));
    }
    let mut probed = Vec::new();
    let read = linux_list(
        "fe800000000000000000000000000001 03 40 20 80    veth1\n\
         20010db8000100000000000000000005 02 40 00 00     eth0\n\
         fe800000000000000000000000000002 02 40 20 80     eth0\n",
        |_| Some(ONLINE),
        |name| {
            probed.push(name.to_string());
            AdapterType::Ethernet
        },
    );
    c.check(
        probed == ["eth0"]
            && read
                .listed
                .iter()
                .all(|l| l.ip != v6("2001:db8:1::5") || l.kind == AdapterType::Ethernet),
        format!("R6: only eth0, which holds a global address, is probed: {probed:?}"),
    );
    for ip in ["::1", "::"] {
        c.check(
            rule(line(ip, 0, "eth0"), eth) == Err(Why::LoopbackOrUnspecified),
            format!("L2: {ip}"),
        );
    }
    for (flags, want) in [
        (IFA_F_TENTATIVE, Why::Tentative),
        (IFA_F_OPTIMISTIC | IFA_F_TENTATIVE, Why::Optimistic),
        (IFA_F_DADFAILED | IFA_F_TENTATIVE, Why::DadFailed),
    ] {
        c.check(
            rule(line("2001:db8:1::5", flags, "eth0"), eth) == Err(want),
            format!("L3: flags {flags:#04x} are {want:?}"),
        );
    }
    c.check(
        rule(line("2001:db8:1::5", IFA_F_TEMPORARY, "eth0"), eth)
            .is_ok_and(|l| l.temporary && !l.deprecated),
        "L4: IFA_F_TEMPORARY is temporary",
    );
    c.check(
        rule(line("2001:db8:1::5", IFA_F_DEPRECATED, "eth0"), eth)
            .is_ok_and(|l| l.deprecated && !l.temporary),
        "L5: IFA_F_DEPRECATED is deprecated",
    );
    for name in ["vmnet1", "vnic0"] {
        c.check(
            rule(line("2001:db8:1::5", 0, name), eth) == Err(Why::VirtualHostInterface),
            format!("L7: {name}"),
        );
    }
    for (name, os, kind) in [
        ("wlp2s0", AdapterType::Wifi, AdapterType::Wifi),
        ("eth1", AdapterType::Unknown, AdapterType::Ethernet),
        ("wg0", AdapterType::Unknown, AdapterType::Unknown),
    ] {
        c.check(
            rule(line("2001:db8:1::5", 0, name), link(ONLINE, os)).is_ok_and(|l| l.kind == kind),
            format!("L8: {name} is {kind:?}"),
        );
    }
    c.done();
}

#[test]
fn l9_proc_net_if_inet6_one_entry_per_address_ascending() {
    let mut c = Checks::new();
    let text = "\
20010db8000100000000000000000006 02 40 00 00     eth0
20010db8000100000000000000000005 02 40 00 00     eth0
00000000000000000000000000000001 01 80 10 80       lo
20010db8000100000000000000000005 02 40 00 01     eth0
fe800000000000000000000000000007 0a 40 20 80 enx0123456789ab
";
    c.check(
        parse_if_inet6("fe800000000000000000000000000007 0a 40 20 80 enx0123456789ab")
            == Some(IfInet6 {
                ip: v6("fe80::7"),
                ifindex: 10,
                prefix_len: 64,
                scope: 0x20,
                flags: 0x80,
                name: "enx0123456789ab".into(),
            }),
        "a line parses, a name past 8 characters whole",
    );
    let read = linux_list(
        text,
        |name| match name {
            "lo" => Some(ONLINE | LINUX_IFF_LOOPBACK),
            _ => Some(ONLINE),
        },
        |_| AdapterType::Ethernet,
    );
    let ips: Vec<Ipv6Addr> = read.listed.iter().map(|l| l.ip).collect();
    c.check(
        ips == ["2001:db8:1::5", "2001:db8:1::6", "fe80::7"].map(v6),
        format!("one entry per address, ascending: {ips:?}"),
    );
    c.check(
        read.listed.first().is_some_and(|l| l.temporary),
        "the last line for an address wins (its flags: temporary)",
    );
    c.check(
        read.dropped == vec![(v6("::1"), Why::LoopbackInterface)],
        format!("the loopback line is dropped: {:?}", read.dropped),
    );
    c.check(
        select(&read.listed).offered == set(&["2001:db8:1::5"]),
        "B1 over the list: the temporary ::5",
    );
    c.done();
}

/// Review R10 — one address on two links. Chrome keeps the last netlink
/// message for an address, and the dump it reads walks the links by ascending
/// ifindex (`inet6_dump_addr`, Linux v6.12: `for_each_netdev_dump`), so the
/// link with the higher ifindex wins. `/proc/net/if_inet6` lists the two in
/// the order of the address hash's bucket, newest first, which says nothing of
/// the ifindex: the reader keeps the higher ifindex, whichever line is last.
#[test]
fn l9_one_address_on_two_links_is_the_higher_ifindexs() {
    let mut c = Checks::new();
    let low = "20010db8000100000000000000000005 02 40 00 01     eth0";
    let high = "20010db8000100000000000000000005 07 40 00 00     eth1";
    for (text, order) in [
        (format!("{low}\n{high}\n"), "the lower first"),
        (format!("{high}\n{low}\n"), "the higher first"),
    ] {
        let read = linux_list(&text, |_| Some(ONLINE), |_| AdapterType::Ethernet);
        c.check(
            read.listed.len() == 1 && read.listed[0].name == "eth1" && !read.listed[0].temporary,
            format!("{order}: one entry, eth1's (ifindex 7): {:?}", read.listed),
        );
    }
    c.done();
}

// ---- M: macOS' rules -------------------------------------------------------------

fn entry() -> MacEntry {
    MacEntry {
        name: "en0".into(),
        ifa_flags: BSD_IFF_UP | BSD_IFF_RUNNING,
        ip: v6("2001:db8:1::5"),
        netmask: Some(v6("ffff:ffff:ffff:ffff::")),
        in6_flags: Some(0),
    }
}

#[test]
fn m1_to_m7_macos_rules() {
    let mut c = Checks::new();
    let rule = |e: MacEntry| macos_rules(&e, |_| AdapterType::Ethernet);
    // Review R6: no type is probed for an address the M rules or R1 drop.
    for (e, what) in [
        (
            MacEntry {
                ifa_flags: BSD_IFF_UP,
                ..entry()
            },
            "an interface not running",
        ),
        (
            MacEntry {
                in6_flags: Some(IN6_IFF_TENTATIVE),
                ..entry()
            },
            "a tentative address",
        ),
        (
            MacEntry {
                ip: v6("fe80::1"),
                ..entry()
            },
            "a link-local address (R1)",
        ),
        (
            MacEntry {
                in6_flags: Some(IN6_IFF_DEPRECATED),
                ..entry()
            },
            "a deprecated address (R1)",
        ),
    ] {
        let mut probed = 0;
        let _ = macos_rules(&e, |_| {
            probed += 1;
            AdapterType::Ethernet
        });
        c.check(probed == 0, format!("R6: {what} is not probed"));
    }
    for (flags, want, what) in [
        (BSD_IFF_RUNNING, Why::Down, "not up"),
        (BSD_IFF_UP, Why::Down, "not running"),
        (
            BSD_IFF_UP | BSD_IFF_RUNNING | BSD_IFF_LOOPBACK,
            Why::LoopbackInterface,
            "loopback",
        ),
    ] {
        c.check(
            rule(MacEntry {
                ifa_flags: flags,
                ..entry()
            }) == Err(want),
            format!("M1: {what}"),
        );
    }
    for ip in ["::1", "::"] {
        c.check(
            rule(MacEntry {
                ip: v6(ip),
                ..entry()
            }) == Err(Why::LoopbackOrUnspecified),
            format!("M2: {ip}"),
        );
    }
    for name in ["vmnet8", "vnic1"] {
        c.check(
            rule(MacEntry {
                name: name.into(),
                ..entry()
            }) == Err(Why::VirtualHostInterface),
            format!("M3: {name}"),
        );
    }
    for (flags, want) in [
        (IN6_IFF_ANYCAST, Why::Anycast),
        (IN6_IFF_DUPLICATED, Why::Duplicate),
        (IN6_IFF_TENTATIVE, Why::Tentative),
        (IN6_IFF_DETACHED, Why::Detached),
    ] {
        c.check(
            rule(MacEntry {
                in6_flags: Some(flags),
                ..entry()
            }) == Err(want),
            format!("M4: {want:?}"),
        );
    }
    c.check(
        rule(MacEntry {
            in6_flags: None,
            ..entry()
        })
        .is_ok_and(|l| !l.temporary && !l.deprecated),
        "M4: a failed ioctl keeps the address, with no flags",
    );
    c.check(
        rule(MacEntry {
            in6_flags: Some(IN6_IFF_TEMPORARY),
            ..entry()
        })
        .is_ok_and(|l| l.temporary && !l.deprecated),
        "M5: IN6_IFF_TEMPORARY is temporary",
    );
    c.check(
        rule(MacEntry {
            in6_flags: Some(IN6_IFF_DEPRECATED),
            ..entry()
        })
        .is_ok_and(|l| l.deprecated && !l.temporary),
        "M5: IN6_IFF_DEPRECATED is deprecated",
    );
    for (mask, len) in [
        (Some("ffff:ffff:ffff:ffff::"), 64),
        (Some("ffff:ffff:ffff:ff00::"), 56),
        (None, 0),
    ] {
        c.check(
            rule(MacEntry {
                netmask: mask.map(v6),
                ..entry()
            })
            .is_ok_and(|l| l.prefix_len == len),
            format!("M6: netmask {mask:?} is /{len}"),
        );
    }
    for (name, os, kind) in [
        ("en1", AdapterType::Wifi, AdapterType::Wifi),
        ("utun3", AdapterType::Unknown, AdapterType::Vpn),
    ] {
        c.check(
            macos_rules(
                &MacEntry {
                    name: name.into(),
                    ..entry()
                },
                |_| os,
            )
            .is_ok_and(|l| l.kind == kind),
            format!("M7: {name} is {kind:?}"),
        );
    }
    c.check(
        iowr(b'i', 73, 288) == 0xc120_6949,
        "SIOCGIFAFLAG_IN6 for a 288-byte in6_ifreq",
    );
    c.check(
        iowr(b'i', 56, 48) == 0xc030_6938,
        "SIOCGIFMEDIA for a 48-byte ifmediareq",
    );
    c.done();
}

/// Review F1's N4 — the reader asks `SIOCGIFAFLAG_IN6` about an address only
/// where M1-M3 keep its entry, as Chrome asks only then
/// (`network_interfaces_getifaddrs.cc:148-182`): never for a down, loopback or
/// VMware interface's address, or for `::1` or `::`. The flags then decide M4.
#[test]
fn m4_asks_the_flags_only_where_m1_to_m3_keep_the_entry() {
    let mut c = Checks::new();
    let up = BSD_IFF_UP | BSD_IFF_RUNNING;
    let asked_for = |e: MacEntry, flags: Option<u32>| {
        let mut asked = 0;
        let got = macos_entry(
            MacEntry {
                in6_flags: None,
                ..e
            },
            || {
                asked += 1;
                flags
            },
            |_| AdapterType::Ethernet,
        );
        (asked, got)
    };
    for (e, want, what) in [
        (
            MacEntry {
                ifa_flags: BSD_IFF_RUNNING,
                ..entry()
            },
            Why::Down,
            "M1: not up",
        ),
        (
            MacEntry {
                ifa_flags: BSD_IFF_UP,
                ..entry()
            },
            Why::Down,
            "M1: not running",
        ),
        (
            MacEntry {
                name: "lo0".into(),
                ifa_flags: up | BSD_IFF_LOOPBACK,
                ..entry()
            },
            Why::LoopbackInterface,
            "M1: loopback",
        ),
        (
            MacEntry {
                ip: v6("::1"),
                ..entry()
            },
            Why::LoopbackOrUnspecified,
            "M2: ::1",
        ),
        (
            MacEntry {
                ip: v6("::"),
                ..entry()
            },
            Why::LoopbackOrUnspecified,
            "M2: ::",
        ),
        (
            MacEntry {
                name: "vmnet8".into(),
                ..entry()
            },
            Why::VirtualHostInterface,
            "M3: vmnet8",
        ),
    ] {
        let (asked, got) = asked_for(e, Some(IN6_IFF_TENTATIVE));
        c.check(asked == 0, format!("{what}: the flags are not asked"));
        c.check(got == Err(want), format!("{what}: {want:?}, not {got:?}"));
    }
    let (asked, got) = asked_for(entry(), Some(IN6_IFF_TENTATIVE));
    c.check(
        asked == 1,
        format!("kept by M1-M3: asked once, not {asked}"),
    );
    c.check(
        got == Err(Why::Tentative),
        format!("kept by M1-M3, tentative: M4 drops it, not {got:?}"),
    );
    let (asked, got) = asked_for(entry(), Some(IN6_IFF_TEMPORARY));
    c.check(
        asked == 1 && got.as_ref().is_ok_and(|l| l.temporary),
        "kept by M1-M3, temporary: M5 reads the flags asked",
    );
    let (asked, got) = asked_for(entry(), None);
    c.check(
        asked == 1 && got.as_ref().is_ok_and(|l| !l.temporary && !l.deprecated),
        "kept by M1-M3, the ioctl failed: kept with no flags (M4)",
    );
    c.done();
}

/// Review F1's N2 — macOS' `socket` takes no `SOCK_CLOEXEC`, so the reader
/// marks its ioctl socket closed on exec with `fcntl`. Where that fails, the
/// descriptor is closed and the reader goes on with no socket (M4's fallback),
/// never with a socket a child could inherit.
#[test]
fn a_socket_that_cannot_be_marked_closed_on_exec_is_closed() {
    let mut c = Checks::new();
    let run = |fd: std::ffi::c_int, set_returns: std::ffi::c_int| {
        let (mut set, mut closed) = (Vec::new(), Vec::new());
        let got = closed_on_exec(
            fd,
            |fd| {
                set.push(fd);
                set_returns
            },
            |fd| closed.push(fd),
        );
        (got, set, closed)
    };
    let (got, set, closed) = run(7, -1);
    c.check(
        got == -1 && set == [7] && closed == [7],
        format!("fcntl fails: closed and -1, not {got} (closed {closed:?})"),
    );
    let (got, set, closed) = run(7, 0);
    c.check(
        got == 7 && set == [7] && closed.is_empty(),
        format!("fcntl holds: the socket, not {got} (closed {closed:?})"),
    );
    let (got, set, closed) = run(-1, 0);
    c.check(
        got == -1 && set.is_empty() && closed.is_empty(),
        format!("no socket: -1, nothing asked (set {set:?}, closed {closed:?})"),
    );
    c.done();
}

// ---- The switch, the read and the log ------------------------------------------

fn read_of(listed: Vec<Listed>) -> OsRead {
    OsRead {
        listed,
        dropped: vec![(v6("2001:db8:7::9"), Why::Tentative)],
    }
}

#[test]
fn the_read_decides_off_unread_or_as_chrome_and_what_each_keeps() {
    let mut c = Checks::new();
    let list = vec![eth0("2001:db8:1::5"), temporary(eth0("2001:db8:1::a1"))];
    let mut asked = false;
    let off = HostV6::from_read(false, || {
        asked = true;
        Some(read_of(list.clone()))
    });
    c.check(
        off == HostV6::Off && !asked,
        "switch off: off, the OS not asked",
    );
    let ip = |s: &str| -> IpAddr { s.parse().expect("an address") };
    // Review F1's N5: where the flags cannot be read, Windows offers no IPv6
    // host candidate, what every Windows agent offered before #4947; Linux,
    // macOS and any other OS offer every listed address, what they offered
    // before (`HostV6::Unread`).
    let none = HostV6::unread_on(true);
    c.check(
        none.filters()
            && !none.keeps(ip("2001:db8:1::5"))
            && !none.keeps(ip("fd00::1"))
            && none.keeps(ip("192.0.2.10")),
        format!("unread on Windows: no IPv6 host candidate, IPv4 kept: {none:?}"),
    );
    c.check(
        none.describe()
            == "no IPv6 host candidates (the flags could not be read; Windows then offers \
                none, as before #4947)",
        format!("unread on Windows: the line says none: {}", none.describe()),
    );
    c.check(
        HostV6::unread_on(false) == HostV6::Unread,
        "unread elsewhere: every listed address",
    );
    let failed = HostV6::from_read(true, || None);
    if cfg!(windows) {
        c.check(
            failed.filters()
                && !failed.keeps(ip("2001:db8:1::5"))
                && failed.keeps(ip("192.0.2.10")),
            format!("switch on, no flags, Windows: no IPv6 host candidate: {failed:?}"),
        );
    } else {
        c.check(failed == HostV6::Unread, "switch on, no flags: unread");
    }
    let chrome = HostV6::from_read(true, || Some(read_of(list.clone())));
    c.check(
        chrome == HostV6::AsChrome(select_read(&read_of(list.clone()))),
        "switch on, flags read: as Chrome",
    );
    for h in [&off, &HostV6::Unread, &chrome] {
        c.check(h.keeps(ip("192.0.2.10")), format!("{h:?}: IPv4 kept"));
    }
    c.check(!off.keeps(ip("2001:db8:1::a1")), "off: no IPv6");
    c.check(
        HostV6::Unread.keeps(ip("2001:db8:1::5")) && HostV6::Unread.keeps(ip("fd00::1")),
        "unread: every IPv6 address",
    );
    c.check(
        chrome.keeps(ip("2001:db8:1::a1")) && !chrome.keeps(ip("2001:db8:1::5")),
        "as Chrome: its set only",
    );
    c.check(
        !HostV6::Unread.filters() && off.filters() && chrome.filters(),
        "only unread filters nothing",
    );
    c.done();
}

#[test]
fn the_log_names_each_address_offered_and_each_left_out_with_its_rule() {
    let mut c = Checks::new();
    c.check(
        HostV6::Off.describe() == "no IPv6 host candidates (ice_host_ipv6 off)",
        "off: #4947's sentence",
    );
    c.check(
        HostV6::Unread.describe().contains("could not be read"),
        "unread: says the flags could not be read",
    );
    // Review N1: a session's own rules still leave out what they leave out
    // (the overlay's addresses with rc_overlay off, an overlay interface).
    c.check(
        HostV6::Unread.describe()
            == "IPv6 host candidates on every listed address, less what this session's own \
                rules leave out (the flags could not be read)",
        format!("unread: the line: {}", HostV6::Unread.describe()),
    );
    let chrome = HostV6::from_read(true, || {
        Some(read_of(vec![
            eth0("2001:db8:1::5"),
            temporary(eth0("2001:db8:1::a1")),
        ]))
    });
    let line = chrome.describe();
    for part in [
        "2001:db8:1::a1",
        "2001:db8:1::5 (temporary preferred)",
        "2001:db8:7::9 (tentative)",
    ] {
        c.check(
            line.contains(part),
            format!("as Chrome names {part:?}: {line}"),
        );
    }
    c.done();
}

/// Review R5 — the line names B1's, B4's and B5's decisions first, then the
/// OS's and R1's. A link-local, loopback or MAC-based (EUI-64) address is
/// counted and never printed: Chrome leaves an EUI-64 address out for
/// privacy, and a host's many link-local addresses would fill the line. At
/// most 12 are named, and the rest are counted.
#[test]
fn the_log_names_b1_b4_b5_first_and_counts_link_local_loopback_and_eui64() {
    let mut c = Checks::new();
    let mut list = vec![
        eth0("2001:db8:1::5"),
        temporary(eth0("2001:db8:1::a1")),
        at(
            "lo0",
            "2001:db8:9::9",
            64,
            renderer_type(AdapterType::Unknown, "lo0", None),
        ),
        eth0("2001:db8:2::211:22ff:fe33:4455"),
        eth0("::ffff:127.0.0.1"),
    ];
    list.extend((1..=20).map(|i| eth0(&format!("fe80::{i}"))));
    let mut read = read_of(list.clone());
    read.dropped.push((v6("::1"), Why::LoopbackInterface));
    let line = HostV6::from_read(true, || Some(read)).describe();
    let first = |a: &str, b: &str| line.find(a).zip(line.find(b)).is_some_and(|(a, b)| a < b);
    c.check(
        first(
            "2001:db8:1::5 (temporary preferred)",
            "2001:db8:7::9 (tentative)",
        ) && first(
            "2001:db8:9::9 (loopback network)",
            "2001:db8:7::9 (tentative)",
        ),
        format!("B1 and B4 before the reader's drop: {line}"),
    );
    for part in ["20 link-local", "2 loopback", "1 EUI-64"] {
        c.check(line.contains(part), format!("counts {part:?}: {line}"));
    }
    for never in ["fe80", "211:22ff:fe33:4455", " ::1 (", "127.0.0.1"] {
        c.check(
            !line.contains(never),
            format!("never prints {never:?}: {line}"),
        );
    }
    // The bound: 23 addresses with a rule to name, 12 named, 11 counted.
    list.extend((1..=20).map(|i| deprecated(eth0(&format!("2001:db8:100::{i}")))));
    let line = HostV6::from_read(true, || Some(read_of(list))).describe();
    c.check(
        line.contains("11 more") && line.matches("(deprecated)").count() == 9,
        format!("bounded: 12 named, the rest counted: {line}"),
    );
    c.done();
}

/// Review R1 — a peer that leaves out more than the selection (a session's
/// overlay rule and interface-name filter) says so: each address it drops is
/// named with its own rule, and the line's offer is what the peer offers.
#[test]
fn describe_after_names_a_later_rules_drop_and_offers_the_rest() {
    let mut c = Checks::new();
    let chrome = HostV6::from_read(true, || {
        Some(read_of(vec![
            temporary(eth0("2001:db8:1::a1")),
            at("utun4", "fd72:6f6f:6d6c::6441:421", 96, AdapterType::Vpn),
            at(
                "roomler0",
                "fd72:6f6f:6d6c::6441:422",
                96,
                AdapterType::Unknown,
            ),
        ]))
    });
    let line = chrome.describe_after(|name, ip| match (name, ip.segments()[0]) {
        ("roomler0", _) => Some("overlay interface"),
        (_, 0xfd72) => Some("overlay, rc_overlay=off"),
        _ => None,
    });
    let offered = line
        .split("as Chrome's: ")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .unwrap_or_default();
    c.check(
        offered == "2001:db8:1::a1",
        format!("the peer's offer only: {line}"),
    );
    for part in [
        "fd72:6f6f:6d6c::6441:421 (overlay, rc_overlay=off)",
        "fd72:6f6f:6d6c::6441:422 (overlay interface)",
    ] {
        c.check(line.contains(part), format!("names {part:?}: {line}"));
    }
    c.check(
        chrome.describe_after(|_, _| None) == chrome.describe(),
        "with no later rule, the selection's own line",
    );
    c.done();
}

/// Review R8 — R1 judges an address that embeds an IPv4 address by that
/// address, as libwebrtc's `IPIsLoopback` and `IPIsLinkLocal` do
/// (`NormalizeWithCheckForEmbeddedIPv4Address`, `ip_address.cc:207-234`):
/// Teredo's client address is stored inverted, NAT64 (`64:ff9b::/96`) and
/// ISATAP (`…:0:5efe:` or `…:200:5efe:`) hold theirs in the last four bytes.
#[test]
fn r1_an_embedded_ipv4_address_is_judged_as_libwebrtc_judges_it() {
    let mut c = Checks::new();
    for (ip, want, what) in [
        (
            "2001:0:4136:e378:8000:63bf:80ff:fffe",
            Some(Why::Loopback),
            "Teredo, 127.0.0.1 inverted",
        ),
        (
            "2001:0:4136:e378:8000:63bf:5601:fefe",
            Some(Why::LinkLocal),
            "Teredo, 169.254.1.1 inverted",
        ),
        (
            "2001:0:4136:e378:8000:63bf:7f00:1",
            None,
            "Teredo, 128.255.255.254 (127.0.0.1 not inverted)",
        ),
        ("64:ff9b::7f00:1", Some(Why::Loopback), "NAT64, 127.0.0.1"),
        (
            "64:ff9b::a9fe:101",
            Some(Why::LinkLocal),
            "NAT64, 169.254.1.1",
        ),
        ("64:ff9b::c000:201", None, "NAT64, 192.0.2.1"),
        (
            "2001:db8::5efe:a9fe:101",
            Some(Why::LinkLocal),
            "ISATAP, 169.254.1.1",
        ),
        (
            "2001:db8::200:5efe:a9fe:101",
            Some(Why::LinkLocal),
            "ISATAP (u bit), 169.254.1.1",
        ),
        (
            "2001:db8::5efe:7f00:1",
            Some(Why::Loopback),
            "ISATAP, 127.0.0.1",
        ),
        ("2001:db8::5efe:c000:201", None, "ISATAP, 192.0.2.1"),
    ] {
        let s = select(&[eth0(ip)]);
        c.check(
            why(&s, ip) == want && s.offered.contains(&v6(ip)) == want.is_none(),
            format!("{what}: {ip} is {want:?}, got {:?}", why(&s, ip)),
        );
    }
    c.done();
}

/// Review R6 — the OS's list is read on tokio's blocking pool, never on the
/// async worker that builds the peer; and not at all while the switch is off.
#[tokio::test]
async fn the_os_read_runs_off_the_async_workers() {
    let mut c = Checks::new();
    let caller = std::thread::current().id();
    let ran_on = std::sync::Arc::new(std::sync::Mutex::new(None));
    let seen = ran_on.clone();
    let host = HostV6::read_off_the_workers(true, move || {
        *seen.lock().unwrap() = Some(std::thread::current().id());
        Some(read_of(vec![eth0("2001:db8:1::5")]))
    })
    .await;
    let ran_on = *ran_on.lock().unwrap();
    c.check(
        ran_on.is_some_and(|t| t != caller),
        format!("the read ran on another thread than the caller's: {ran_on:?}"),
    );
    c.check(
        matches!(host, HostV6::AsChrome(_)),
        "and its list was selected",
    );
    let off = HostV6::read_off_the_workers(false, || panic!("never read while off")).await;
    c.check(off == HostV6::Off, "off: the OS is not asked");
    let failed = HostV6::read_off_the_workers(true, || panic!("a read that fails")).await;
    // Review N5: as a read that gives no flags: none on Windows, every listed
    // address on Linux and macOS.
    let v6: IpAddr = "2001:db8:1::5".parse().expect("an address");
    c.check(
        if cfg!(windows) {
            failed.filters() && !failed.keeps(v6)
        } else {
            failed == HostV6::Unread
        },
        format!("a read whose task fails reads as a read with no flags: {failed:?}"),
    );
    c.done();
}

// ---- The readers, against an independent reader ----------------------------------

/// W9 and the Windows reader: every IPv6 address `GetAdaptersAddresses` lists
/// on an adapter that is up, past W1-W4, is the set if-addrs 0.15 reads
/// (`in6_addr` as bytes; Preferred DAD only), up and not loopback, with the
/// same prefix lengths; `::1` is not in it. if-addrs skips an address whose
/// first two bytes are `fe80` (its `link-local` feature is off), so those are
/// set apart, and R1 must leave each of them out.
#[cfg(all(windows, feature = "overlay"))]
#[test]
fn windows_the_reader_lists_what_if_addrs_reads() {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_INFO, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST,
    };
    let mut c = Checks::new();
    c.check(
        super::os_windows::GAA_FLAGS
            == GAA_FLAG_SKIP_ANYCAST
                | GAA_FLAG_SKIP_MULTICAST
                | GAA_FLAG_SKIP_DNS_SERVER
                | GAA_FLAG_SKIP_DNS_INFO,
        "W9: Chrome's flags, anycast skipped",
    );
    let fe80 = |ip: &Ipv6Addr| ip.octets()[..2] == [0xfe, 0x80];
    let listed = os_list();
    if let Some(list) = &listed {
        let offered = chrome_v6_hosts(list);
        c.check(
            !list.iter().any(|l| fe80(&l.ip) && offered.contains(&l.ip)),
            "R1: no fe80 address is offered",
        );
    }
    let ours: Option<BTreeSet<(Ipv6Addr, u8)>> = listed.map(|l| {
        l.iter()
            .filter(|l| !fe80(&l.ip))
            .map(|l| (l.ip, l.prefix_len))
            .collect()
    });
    let theirs: BTreeSet<(Ipv6Addr, u8)> = if_addrs::get_if_addrs()
        .expect("the host's addresses")
        .into_iter()
        .filter(|i| i.is_oper_up() && !i.is_loopback())
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V6(a) => Some((a.ip, a.prefixlen)),
            _ => None,
        })
        .collect();
    match ours {
        None => c.check(false, "the reader reads the list"),
        Some(ours) => {
            // Review R8: the counts compared, always, and whether there was
            // anything to compare: a runner with no IPv6 address but
            // link-local ones compares two empty sets.
            println!(
                "compared: {} listed, {} read by if-addrs{}",
                ours.len(),
                theirs.len(),
                if ours.is_empty() && theirs.is_empty() {
                    " (both empty: no IPv6 address here but link-local ones, so nothing was compared)"
                } else {
                    ""
                }
            );
            c.check(
                ours == theirs,
                format!(
                    "the same addresses and prefix lengths: {} listed, {} read, {} in common",
                    ours.len(),
                    theirs.len(),
                    ours.intersection(&theirs).count()
                ),
            );
            c.check(
                !ours.iter().any(|(ip, _)| ip.is_loopback()),
                "::1 is not listed (W1)",
            );
        }
    }
    c.done();
}

/// Review R6 — `iSockaddrLength` is an `INT`: a negative one is never long
/// enough, where `as usize` would read it as a huge length.
#[cfg(windows)]
#[test]
fn windows_a_negative_sockaddr_length_holds_nothing() {
    let mut c = Checks::new();
    for (len, holds) in [
        (-1, false),
        (i32::MIN, false),
        (0, false),
        (27, false),
        (28, true),
    ] {
        c.check(
            super::os_windows::holds_sockaddr_in6(len) == holds,
            format!("{len} bytes hold a SOCKADDR_IN6: {holds}"),
        );
    }
    c.done();
}

/// Review R6 — the daemon starts children (the capability probe, updates),
/// so the reader's ioctl socket is closed on exec.
#[cfg(target_os = "linux")]
#[test]
fn linux_the_ioctl_socket_is_closed_on_exec() {
    let socket = super::os_linux::IoctlSocket::open().expect("a datagram socket");
    // SAFETY: F_GETFD on a descriptor this test owns.
    let flags = unsafe { libc::fcntl(socket.0, libc::F_GETFD) };
    assert!(
        flags >= 0 && flags & libc::FD_CLOEXEC != 0,
        "FD_CLOEXEC: {flags}"
    );
}

/// Review R6 — as on Linux; macOS' `socket` takes no `SOCK_CLOEXEC`, so the
/// reader sets it with `fcntl`.
#[cfg(target_os = "macos")]
#[test]
fn macos_the_ioctl_socket_is_closed_on_exec() {
    let socket = super::os_macos::ioctl_socket();
    assert!(socket >= 0, "a datagram socket");
    // SAFETY: F_GETFD on, then close of, a descriptor this test owns.
    let flags = unsafe { libc::fcntl(socket, libc::F_GETFD) };
    unsafe { libc::close(socket) };
    assert!(
        flags >= 0 && flags & libc::FD_CLOEXEC != 0,
        "FD_CLOEXEC: {flags}"
    );
}

/// The Linux reader: every IPv6 address `getifaddrs` gives is one the reader
/// judged, and each listed one has `getifaddrs`' prefix length. A host
/// without the file (IPv6 off) passes, and says so.
#[cfg(target_os = "linux")]
#[test]
fn linux_the_reader_judges_what_getifaddrs_holds() {
    use std::collections::BTreeMap;
    if std::fs::read_to_string("/proc/net/if_inet6").map_or(true, |t| t.trim().is_empty()) {
        println!("no /proc/net/if_inet6 lines on this host (IPv6 off): nothing to compare");
        return;
    }
    let mut theirs: BTreeMap<Ipv6Addr, u8> = BTreeMap::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: freed below; each address read only when its family is AF_INET6.
    assert_eq!(unsafe { libc::getifaddrs(&mut head) }, 0, "getifaddrs");
    let mut e = head;
    while let Some(entry) = unsafe { e.as_ref() } {
        e = entry.ifa_next;
        let Some(addr) = (unsafe { entry.ifa_addr.as_ref() }) else {
            continue;
        };
        if i32::from(addr.sa_family) != libc::AF_INET6 {
            continue;
        }
        let sin6 = unsafe { &*entry.ifa_addr.cast::<libc::sockaddr_in6>() };
        let len = unsafe { entry.ifa_netmask.cast::<libc::sockaddr_in6>().as_ref() }
            .map_or(0, |m| {
                u128::from_be_bytes(m.sin6_addr.s6_addr).leading_ones() as u8
            });
        theirs.insert(Ipv6Addr::from(sin6.sin6_addr.s6_addr), len);
    }
    unsafe { libc::freeifaddrs(head) };
    let mut c = Checks::new();
    match os_read() {
        None => c.check(false, "the reader reads the file and the links"),
        Some(read) => {
            let judged: BTreeSet<Ipv6Addr> = read
                .listed
                .iter()
                .map(|l| l.ip)
                .chain(read.dropped.iter().map(|(ip, _)| *ip))
                .collect();
            let missing = theirs.keys().filter(|ip| !judged.contains(ip)).count();
            c.check(
                missing == 0,
                format!("{missing} getifaddrs addresses not judged"),
            );
            let wrong = read
                .listed
                .iter()
                .filter(|l| theirs.get(&l.ip).is_some_and(|len| *len != l.prefix_len))
                .count();
            c.check(wrong == 0, format!("{wrong} prefix lengths differ"));
        }
    }
    c.done();
}

/// The macOS reader: libc's `in6_ifreq` is XNU's 288 bytes, so the computed
/// `SIOCGIFAFLAG_IN6` is XNU's; and the ioctl answers for every IPv6 address
/// `getifaddrs` gives.
#[cfg(target_os = "macos")]
#[test]
fn macos_the_flags_ioctl_answers_for_every_address() {
    let mut c = Checks::new();
    c.check(
        size_of::<libc::in6_ifreq>() == 288,
        format!("in6_ifreq is {} bytes", size_of::<libc::in6_ifreq>()),
    );
    c.check(
        super::os_macos::SIOCGIFAFLAG_IN6 == 0xc120_6949,
        "SIOCGIFAFLAG_IN6 is XNU's",
    );
    match super::os_macos::flags_asked() {
        None => c.check(false, "a socket and getifaddrs"),
        Some((asked, failed)) => {
            println!("SIOCGIFAFLAG_IN6 asked for {asked} addresses");
            c.check(failed == 0, format!("{failed} of {asked} ioctls failed"));
        }
    }
    c.done();
}
