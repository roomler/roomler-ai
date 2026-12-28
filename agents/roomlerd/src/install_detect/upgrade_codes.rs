// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Roomler-agent MSI UpgradeCode constants.
//!
//! Mirror the values in the WiX sources at
//! `agents/roomlerd/wix/main.wxs` (per-user) and
//! `agents/roomlerd/wix-perMachine/main.wxs` (per-machine). The
//! parity tests below `include_str!` both `.wxs` files and assert the
//! Rust constants match — if anyone ever edits an UpgradeCode without
//! updating the constant here (or vice versa), `cargo test --lib`
//! fails loudly.

/// UpgradeCode for the per-user MSI flavour.
pub const PERUSER_UPGRADE_CODE: &str = "1F2D7B1C-8B2F-4D2E-B1A3-6B1E2C7E4D91";

/// UpgradeCode for the per-machine MSI flavour.
pub const PERMACHINE_UPGRADE_CODE: &str = "2A8E9C2D-3F1A-5E3F-C2B4-7C2F3D8F5E02";

/// #5330 — the per-user MSI's component `AgentExe` of every release. `roomlerd.exe`
/// is in one of its own since #5348 (`AgentExeFile`), which no older package has.
/// Windows Installer has a record of this one for each account that has the package.
pub const PERUSER_DAEMON_COMPONENT: &str = "3A8C9F21-4E7D-4A8E-9F3B-8D1C2E7F5A62";

/// #5330 — the same of the per-machine MSI, whose record names the file.
pub const PERMACHINE_DAEMON_COMPONENT: &str = "6E4F5B23-7A3D-4F2C-8E5D-9F2C3E5F7A04";

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse the `UpgradeCode='<guid>'` attribute out of a WiX source.
    /// Returns the GUID without braces, in the case the WiX source
    /// uses (we don't normalise — the constants must match byte-for-byte).
    fn extract_upgrade_code(wix: &str) -> &str {
        let needle = "UpgradeCode='";
        let start = wix
            .find(needle)
            .expect("UpgradeCode attribute missing from WiX source");
        let after = &wix[start + needle.len()..];
        let end = after
            .find('\'')
            .expect("unterminated UpgradeCode attribute in WiX source");
        &after[..end]
    }

    #[test]
    fn peruser_constant_matches_wix() {
        let wix = include_str!("../../wix/main.wxs");
        assert_eq!(extract_upgrade_code(wix), PERUSER_UPGRADE_CODE);
    }

    #[test]
    fn permachine_constant_matches_wix() {
        let wix = include_str!("../../wix-perMachine/main.wxs");
        assert_eq!(extract_upgrade_code(wix), PERMACHINE_UPGRADE_CODE);
    }

    #[test]
    fn the_daemons_component_is_the_wix_sources() {
        for (wix, component) in [
            (include_str!("../../wix/main.wxs"), PERUSER_DAEMON_COMPONENT),
            (
                include_str!("../../wix-perMachine/main.wxs"),
                PERMACHINE_DAEMON_COMPONENT,
            ),
        ] {
            let line = format!("<Component Id='AgentExe' Guid='{component}'");
            assert!(wix.contains(&line), "{line}");
        }
    }

    /// #5348 — each thing the per-user package puts on the computer: the component of
    /// the releases up to 0.4.262 (the launcher's since 0.4.198), whose registry value is
    /// all it has now, and the component that has the files. Both Guids are identity: an
    /// update knows what an installed version has by them.
    const PERUSER_COMPONENTS: [(&str, &str, &str, &str); 8] = [
        (
            "AgentExe",
            "3A8C9F21-4E7D-4A8E-9F3B-8D1C2E7F5A62",
            "installed_exe",
            "261895BC-2AF6-4295-B081-8621A45F4467",
        ),
        (
            "TunnelExe",
            "17E45A00-7EB6-44E0-97DB-2A6DB2D79683",
            "installed_tunnel_cli",
            "29B130C4-2081-44F6-B083-3A70C3F26D0B",
        ),
        (
            "LauncherExe",
            "5EB7791A-B52B-4E33-ADE3-2026B3AAA188",
            "installed_launcher",
            "77D43D59-B744-42A0-B86C-4BFC290C85E6",
        ),
        (
            "LicenseTxt",
            "4B1D2E80-6F3C-4B2A-9E1D-7A2B3C4D5E6F",
            "installed_license",
            "64579B6D-A654-476F-8C0D-5F1D437C6ABE",
        ),
        (
            "ReadmeTxt",
            "5C2E3F91-7A4D-4C3B-AF2E-8B3C4D5E6F70",
            "installed_readme",
            "B4637A7D-50FC-4893-834C-C6677F8FFB95",
        ),
        (
            "WintunDll",
            "7E4A5B13-9C6F-4D5E-BF21-9D8E7F6A5B40",
            "installed_wintun",
            "2D732F7E-B2AF-472C-962F-5A0737140D2F",
        ),
        (
            "VcRedistCrt",
            "F120B201-E45A-422D-80FE-A5C0B77AF8EC",
            "installed_vcredist_crt",
            "8EACACE2-145E-40CB-923F-2EC52E434515",
        ),
        (
            "ApplicationShortcut",
            "6D3F4A02-8B5E-4D4C-B03F-9C4D5E6F7081",
            "installed",
            "668B0CAF-9664-4F5E-AF70-7E45012E3AC2",
        ),
    ];

    /// What is wrong with `wix`'s components, by [`PERUSER_COMPONENTS`].
    fn wrong_components(wix: &str) -> Vec<String> {
        // Without the comments, which name elements too.
        let bare: String = wix
            .split("<!--")
            .enumerate()
            .map(|(i, part)| match part.split_once("-->") {
                Some((_, after)) if i > 0 => after,
                _ => part,
            })
            .collect();
        let mut found: Vec<(String, String)> = bare
            .split("<Component ")
            .skip(1)
            .map(|part| {
                let (tag, body) = part.split_once('>').expect("the tag ends");
                let body = body
                    .split_once("</Component>")
                    .expect("the component ends")
                    .0;
                let elements = body.split_whitespace().collect::<Vec<_>>().join(" ");
                (tag.to_string(), elements)
            })
            .collect();
        let mut wrong = Vec::new();
        let mut take = |id: &str, guid: &str| {
            let tag = format!("Id='{id}' Guid='{guid}'");
            let at = found.iter().position(|(have, _)| *have == tag);
            at.map(|at| found.remove(at).1)
        };
        let key = |value: &str| {
            format!(
                "<RegistryValue Root='HKCU' Key='Software\\Roomler\\Agent' Name='{value}' \
                 Type='integer' Value='1' KeyPath='yes' />"
            )
        };
        for (id, guid, value, files) in PERUSER_COMPONENTS {
            match take(id, guid) {
                None => wrong.push(format!("{id} is gone, or has another Guid")),
                Some(has) if has != key(value) => {
                    wrong.push(format!("{id} has more or less than its value"));
                }
                Some(_) => {}
            }
            match take(&format!("{id}File"), files) {
                None => wrong.push(format!("{id}File is gone, or has another Guid")),
                Some(has) if !has.contains(&key(&format!("{value}_file"))) => {
                    wrong.push(format!("{id}File has no value of its own"));
                }
                Some(_) => {}
            }
            for component in [id.to_string(), format!("{id}File")] {
                if !bare.contains(&format!("<ComponentRef Id='{component}' />")) {
                    wrong.push(format!("{component} is in no feature"));
                }
            }
        }
        for (tag, _) in found {
            wrong.push(format!("a component this test does not know: {tag}"));
        }
        if !bare.contains(
            "<RemoveRegistryKey Root='HKCU' Key='Software\\Roomler\\Agent' Action='removeOnUninstall' />",
        ) {
            wrong.push("an uninstall leaves the older components' values".to_string());
        }
        wrong
    }

    /// #5348 — an older version of the same account that is still registered must
    /// neither keep this one's files at an uninstall nor take them along when it goes.
    #[test]
    fn the_files_are_in_components_that_no_older_package_has() {
        let wix = include_str!("../../wix/main.wxs").replace("\r\n", "\n");
        assert_eq!(wrong_components(&wix), Vec::<String>::new());
    }

    /// The test above notices each way back.
    #[test]
    fn a_wrong_set_of_components_is_found() {
        let wix = include_str!("../../wix/main.wxs").replace("\r\n", "\n");
        let seam = "</Component>\n                        <Component Id='LicenseTxtFile' Guid='64579B6D-A654-476F-8C0D-5F1D437C6ABE'>";
        for (what, from, to) in [
            (
                "an old Guid changed",
                "Guid='4B1D2E80-6F3C-4B2A-9E1D-7A2B3C4D5E6F'",
                "Guid='00000000-6F3C-4B2A-9E1D-7A2B3C4D5E6F'",
            ),
            (
                "a new Guid changed",
                "Guid='64579B6D-A654-476F-8C0D-5F1D437C6ABE'",
                "Guid='00000000-A654-476F-8C0D-5F1D437C6ABE'",
            ),
            (
                "one component again, with the file in the old one",
                seam,
                "",
            ),
            (
                "an old one in no feature",
                "<ComponentRef Id='LicenseTxt' />",
                "",
            ),
            (
                "a file outside the sixteen",
                "<Component Id='LicenseTxt' ",
                "<Component Id='Another' Guid='1'></Component><Component Id='LicenseTxt' ",
            ),
            (
                "the values stay",
                "Action='removeOnUninstall'",
                "Action='removeOnInstall'",
            ),
        ] {
            assert!(wix.contains(from), "{what}: nothing to change");
            let wrong = wrong_components(&wix.replacen(from, to, 1));
            assert!(!wrong.is_empty(), "{what}: not noticed");
        }
    }
}
