// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
// RETIRED-NAME-ANCHOR(4): names the PRE-RENAME appdirs segment a host installed before
// P4b still has; appdirs::app_segment resolves it, so it is an input.
//! Detect existing `roomlerd` installs on a Windows host.
//!
//! Used by the rc.28 installation wizard (and any future CLI tooling)
//! to decide whether the operator is doing a clean install, a
//! same-flavour upgrade (preserves enrollment), or a cross-flavour
//! switch (wipes `%APPDATA%\roomler\roomler\config.toml`, or the
//! pre-rename `\roomler-agent\` tree on a host that still has one —
//! operator needs a fresh enrollment token).
//!
//! Probes the Windows registry directly via the packed-UpgradeCode
//! subkey under `HKLM\SOFTWARE\Classes\Installer\UpgradeCodes\` (per-
//! machine) and the HKCU variant (per-user). Does NOT use
//! [`crate::updater::current_install_flavour`]: that classifies the
//! *running* EXE, which from inside a wizard binary running from
//! `%TEMP%` is always `PerUser` regardless of host install state.
//!
//! Linux / macOS callers get `ExistingInstall::Clean` unconditionally
//! — the installer wizard is Windows-only for v1.

use std::path::PathBuf;

pub mod msi_guid;
pub mod upgrade_codes;

pub use msi_guid::{MsiGuidError, pack_msi_guid, unpack_msi_guid};
pub use upgrade_codes::{PERMACHINE_UPGRADE_CODE, PERUSER_UPGRADE_CODE};

/// Best-effort metadata about a detected install. Fields are
/// `Option` because the registry probe may find the UpgradeCode key
/// (proving an install exists) without resolving every value of the
/// product's record (corrupted install, key ACL'd, etc.).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallInfo {
    /// `DisplayVersion` from Windows Installer's record of the product.
    pub version: Option<String>,
    /// `InstallLocation` from the same record.
    pub install_location: Option<PathBuf>,
}

/// What the wizard found when probing the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExistingInstall {
    /// No prior install detected (neither HKCU perUser nor HKLM
    /// perMachine UpgradeCode keys present).
    Clean,
    /// perUser MSI installed; HKLM has no roomlerd UpgradeCode.
    PerUser(InstallInfo),
    /// perMachine MSI installed; HKCU has no roomlerd UpgradeCode.
    PerMachine(InstallInfo),
    /// BOTH flavours appear installed simultaneously. Should never
    /// happen post-rc.18 (cross-flavour cleanup custom actions scrub
    /// the OTHER flavour before InstallFiles), but if a pre-rc.18
    /// install slipped through, surface the ambiguity so the operator
    /// can decide which to keep.
    Ambiguous {
        peruser: InstallInfo,
        permachine: InstallInfo,
    },
}

/// Internal probe result: what each hive yielded independently.
/// Public-in-crate so the pure [`decide_from_probe`] is unit-testable
/// on any platform by constructing this directly. Marked
/// `allow(dead_code)` on non-Windows because the IO path is gated to
/// Windows; tests still exercise it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) struct InstallProbe {
    pub peruser: Option<InstallInfo>,
    pub permachine: Option<InstallInfo>,
}

/// Combine the two hive-probe results into the public-facing enum.
/// Pure function, no IO, runs on any platform.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn decide_from_probe(probe: InstallProbe) -> ExistingInstall {
    match (probe.peruser, probe.permachine) {
        (None, None) => ExistingInstall::Clean,
        (Some(u), None) => ExistingInstall::PerUser(u),
        (None, Some(m)) => ExistingInstall::PerMachine(m),
        (Some(u), Some(m)) => ExistingInstall::Ambiguous {
            peruser: u,
            permachine: m,
        },
    }
}

/// Probe the Windows registry for existing roomlerd installs.
///
/// On non-Windows platforms returns `ExistingInstall::Clean`
/// unconditionally — the installer wizard is Windows-only for v1.
pub fn detect_existing_install() -> ExistingInstall {
    #[cfg(target_os = "windows")]
    {
        decide_from_probe(probe_in(
            &windows::Live,
            crate::win_token::own_user_sid().as_deref(),
        ))
    }
    #[cfg(not(target_os = "windows"))]
    {
        ExistingInstall::Clean
    }
}

/// MSI install flavour of a discovered product. Mirrors
/// [`crate::updater::WindowsInstallFlavour`] but lives here so the
/// install-detection layer carries no dependency on the updater.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavour {
    PerUser,
    PerMachine,
}

impl Flavour {
    /// Parse a friendly flavour string (CLI `--flavour`). Mirrors
    /// [`crate::install_cleanup::TargetFlavour::parse`]'s accepted forms.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "peruser" | "per-user" | "user" => Some(Self::PerUser),
            "permachine" | "per-machine" | "machine" => Some(Self::PerMachine),
            _ => None,
        }
    }
}

/// One installed roomlerd MSI product, discovered by walking
/// **all** ProductCode values under an UpgradeCode key — unlike
/// [`detect_existing_install`], which reports only the first. The
/// obsolete-version sweep ([`crate::version_sweep`]) uses this to find
/// the pile-up that accumulates when WiX `MajorUpgrade` doesn't fire
/// (the rc number lands in the MSI 4th version field, which Windows
/// Installer ignores for upgrade comparison — so every rc looks like
/// the same `0.3.0` product and the old one is never removed).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub struct InstalledProduct {
    pub flavour: Flavour,
    /// Brace-wrapped, uppercase ProductCode GUID exactly as it appears
    /// in the Uninstall key and as accepted by `msiexec /x` (e.g.
    /// `{1317F249-CDA7-4372-92B6-883239BCB780}`).
    pub product_code: String,
    /// `DisplayVersion` (e.g. `0.3.0.99`); `None` when no record of the
    /// product has it.
    pub version: Option<String>,
}

/// Enumerate **all** installed roomlerd MSI products across both
/// flavours (perUser HKCU + perMachine HKLM). Returns every ProductCode
/// registered under either UpgradeCode key, each with its
/// `DisplayVersion`. Non-Windows hosts return an empty vec.
pub fn enumerate_installed_products() -> Vec<InstalledProduct> {
    #[cfg(target_os = "windows")]
    {
        enumerate_in(&windows::Live, crate::win_token::own_user_sid().as_deref())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Vec::new()
    }
}

/// The hive a flavour's UpgradeCode key is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) enum Hive {
    /// `HKEY_CURRENT_USER`: this account's own.
    User,
    /// `HKEY_LOCAL_MACHINE`.
    Machine,
}

/// What this module reads of the registry. A trait, so that the tests read the
/// layout of a real device, on any platform.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) trait Registry {
    /// The names of the values of `key`. `None` when it does not open.
    fn value_names(&self, hive: Hive, key: &str) -> Option<Vec<String>>;
    /// A string value of `key`. `None` when there is none.
    fn string(&self, hive: Hive, key: &str, value: &str) -> Option<String>;
}

/// Where Windows Installer keeps what it knows of each installed product, by the
/// SID of the account it is installed for. Every account may read it.
const INSTALLER_USER_DATA: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Installer\UserData";
/// The account a per-machine product is installed for.
const LOCAL_SYSTEM_SID: &str = "S-1-5-18";

/// The products of one flavour that Windows Installer has registered: for this
/// account (per-user) or for the machine. `None` when the flavour's UpgradeCode
/// key is absent. A key without a readable ProductCode is an empty list.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn products_of(
    registry: &impl Registry,
    own_sid: Option<&str>,
    flavour: Flavour,
) -> Option<Vec<(String, InstallInfo)>> {
    let (hive, upgrade_codes, upgrade_code, uninstall, installed_for) = match flavour {
        Flavour::PerUser => (
            Hive::User,
            r"Software\Microsoft\Installer\UpgradeCodes",
            PERUSER_UPGRADE_CODE,
            r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
            own_sid,
        ),
        Flavour::PerMachine => (
            Hive::Machine,
            r"SOFTWARE\Classes\Installer\UpgradeCodes",
            PERMACHINE_UPGRADE_CODE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
            Some(LOCAL_SYSTEM_SID),
        ),
    };
    // Our constants are validated by the WiX parity tests; an error here is
    // "not installed", never a panic.
    let upgrade_key = format!("{upgrade_codes}\\{}", pack_msi_guid(upgrade_code).ok()?);
    let packed = registry.value_names(hive, &upgrade_key)?;
    Some(
        packed
            .iter()
            .filter_map(|packed| Some((packed, unpack_msi_guid(packed).ok()?)))
            .map(|(packed, code)| {
                // Windows Installer's own record of the product comes first:
                // it is under the account the product is installed for. The
                // entry in Apps has the same values, but Windows 11 puts a
                // per-user one under HKLM (#3331).
                let record = installed_for.map(|sid| {
                    format!(r"{INSTALLER_USER_DATA}\{sid}\Products\{packed}\InstallProperties")
                });
                let entry = format!("{uninstall}\\{code}");
                let read = |value| {
                    record
                        .as_deref()
                        .and_then(|key| registry.string(Hive::Machine, key, value))
                        .or_else(|| registry.string(hive, &entry, value))
                };
                let info = InstallInfo {
                    version: read("DisplayVersion"),
                    install_location: read("InstallLocation").map(PathBuf::from),
                };
                (code, info)
            })
            .collect(),
    )
}

/// What each flavour yielded. A flavour whose UpgradeCode key is there is
/// installed, also when nothing more can be read of it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn probe_in(registry: &impl Registry, own_sid: Option<&str>) -> InstallProbe {
    let first = |flavour| {
        products_of(registry, own_sid, flavour).map(|products| {
            products
                .into_iter()
                .next()
                .map(|(_, info)| info)
                .unwrap_or_default()
        })
    };
    InstallProbe {
        peruser: first(Flavour::PerUser),
        permachine: first(Flavour::PerMachine),
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn enumerate_in(registry: &impl Registry, own_sid: Option<&str>) -> Vec<InstalledProduct> {
    [Flavour::PerUser, Flavour::PerMachine]
        .into_iter()
        .flat_map(|flavour| {
            products_of(registry, own_sid, flavour)
                .unwrap_or_default()
                .into_iter()
                .map(move |(product_code, info)| InstalledProduct {
                    flavour,
                    product_code,
                    version: info.version,
                })
        })
        .collect()
}

#[cfg(target_os = "windows")]
mod windows {
    use super::{Hive, Registry};
    use std::ptr;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_EXPAND_SZ,
        REG_SZ, RegCloseKey, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
    };

    /// Convert a Rust `&str` into a NUL-terminated UTF-16 buffer
    /// suitable for the wide-string Win32 APIs.
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// RAII wrapper so we never leak HKEY handles on early-return.
    struct OpenKey(HKEY);
    impl Drop for OpenKey {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: handle was returned by RegOpenKeyExW.
                unsafe { RegCloseKey(self.0) };
            }
        }
    }

    fn open_subkey_read(hkey: HKEY, path: &str) -> Option<OpenKey> {
        let wpath = wide(path);
        let mut out: HKEY = ptr::null_mut();
        // SAFETY: wpath is NUL-terminated and lives through the call.
        let rc = unsafe {
            RegOpenKeyExW(
                hkey,
                wpath.as_ptr(),
                0,
                KEY_READ | KEY_WOW64_64KEY,
                &mut out,
            )
        };
        if rc == ERROR_SUCCESS && !out.is_null() {
            Some(OpenKey(out))
        } else {
            None
        }
    }

    /// Read a `REG_SZ` or `REG_EXPAND_SZ` value from an open key.
    fn read_string_value(key: &OpenKey, name: &str) -> Option<String> {
        let wname = wide(name);
        let mut buf_len: u32 = 0;
        let mut value_type: u32 = 0;
        // First call sizes the buffer.
        // SAFETY: standard double-call pattern for RegQueryValueExW.
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                wname.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                ptr::null_mut(),
                &mut buf_len,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
            return None;
        }
        let mut buf = vec![0u8; buf_len as usize];
        // SAFETY: buf has buf_len bytes; we pass the exact size back.
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                wname.as_ptr(),
                ptr::null_mut(),
                &mut value_type,
                buf.as_mut_ptr(),
                &mut buf_len,
            )
        };
        if rc != ERROR_SUCCESS {
            return None;
        }
        // Registry returns UTF-16-LE wide chars; trim trailing NULs.
        let wide_chars: Vec<u16> = buf
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .take_while(|&w| w != 0)
            .collect();
        Some(String::from_utf16_lossy(&wide_chars))
    }

    /// Enumerate ALL value names under an open key. The
    /// `UpgradeCodes\<packed>` key holds one value per installed
    /// ProductCode (the value NAME is the packed ProductCode); when
    /// `MajorUpgrade` fails to remove prior versions, several pile up
    /// here. Iterates `RegEnumValueW` from index 0 until it stops
    /// returning `ERROR_SUCCESS` (i.e. `ERROR_NO_MORE_ITEMS`).
    fn all_value_names(key: &OpenKey) -> Vec<String> {
        let mut names = Vec::new();
        let mut idx: u32 = 0;
        loop {
            let mut name_buf = vec![0u16; 256];
            let mut name_len: u32 = name_buf.len() as u32;
            // SAFETY: name_len is the in-out buffer capacity per
            // RegEnumValueW docs; all other out-params are null because
            // we only need the value name, not its data/type.
            let rc = unsafe {
                RegEnumValueW(
                    key.0,
                    idx,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            if rc != ERROR_SUCCESS {
                break;
            }
            names.push(String::from_utf16_lossy(&name_buf[..name_len as usize]));
            idx += 1;
        }
        names
    }

    /// This device's registry.
    pub(super) struct Live;

    impl Live {
        fn open(hive: Hive, key: &str) -> Option<OpenKey> {
            let root = match hive {
                Hive::User => HKEY_CURRENT_USER,
                Hive::Machine => HKEY_LOCAL_MACHINE,
            };
            open_subkey_read(root, key)
        }
    }

    impl Registry for Live {
        fn value_names(&self, hive: Hive, key: &str) -> Option<Vec<String>> {
            Self::open(hive, key).map(|key| all_value_names(&key))
        }

        fn string(&self, hive: Hive, key: &str, value: &str) -> Option<String> {
            Self::open(hive, key).and_then(|key| read_string_value(&key, value))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCATION: &str = r"C:\Roomler";

    fn info(version: &str) -> InstallInfo {
        InstallInfo {
            version: Some(version.to_string()),
            install_location: Some(PathBuf::from(LOCATION)),
        }
    }

    #[test]
    fn clean_when_both_hives_empty() {
        let result = decide_from_probe(InstallProbe::default());
        assert_eq!(result, ExistingInstall::Clean);
    }

    #[test]
    fn peruser_when_only_hkcu_hit() {
        let result = decide_from_probe(InstallProbe {
            peruser: Some(info("0.3.0-rc.26")),
            permachine: None,
        });
        assert_eq!(result, ExistingInstall::PerUser(info("0.3.0-rc.26")));
    }

    #[test]
    fn permachine_when_only_hklm_hit() {
        let result = decide_from_probe(InstallProbe {
            peruser: None,
            permachine: Some(info("0.3.0-rc.26")),
        });
        assert_eq!(result, ExistingInstall::PerMachine(info("0.3.0-rc.26")));
    }

    #[test]
    fn ambiguous_when_both_hit() {
        let result = decide_from_probe(InstallProbe {
            peruser: Some(info("0.3.0-rc.18")),
            permachine: Some(info("0.3.0-rc.26")),
        });
        assert_eq!(
            result,
            ExistingInstall::Ambiguous {
                peruser: info("0.3.0-rc.18"),
                permachine: info("0.3.0-rc.26"),
            }
        );
    }

    #[test]
    fn install_info_with_missing_version_still_counts_as_installed() {
        let result = decide_from_probe(InstallProbe {
            peruser: Some(InstallInfo::default()),
            permachine: None,
        });
        // Default has version=None, install_location=None — still
        // counts as "installed" because the UpgradeCode key was found.
        assert_eq!(result, ExistingInstall::PerUser(InstallInfo::default()));
    }

    const THIS_ACCOUNT: &str = "S-1-5-21-1-2-3-1001";
    const ANOTHER: &str = "S-1-5-21-1-2-3-1002";
    const SYSTEM: &str = "S-1-5-18";
    const OURS: &str = "{F354197C-5AED-42A2-85C7-19F9166E71B1}";
    const THEIRS: &str = "{74ACDA13-44E3-4349-89CF-0486299EF751}";
    const MACHINES: &str = "{2748FC27-5CBA-4AD1-BB5A-C2FB70A52894}";

    /// A device's registry as Windows Installer leaves it.
    #[derive(Default)]
    struct Device(std::collections::HashMap<(Hive, String), Vec<(String, String)>>);

    impl Device {
        fn set(&mut self, hive: Hive, key: String, value: &str, data: &str) {
            let values = self.0.entry((hive, key)).or_default();
            values.push((value.to_string(), data.to_string()));
        }

        /// A per-user install by the account `sid`. What it writes to its own
        /// hive is seen by that account alone; the rest is the machine's, its
        /// entry in Apps too: read on Windows 11 and Server 2025 (#3331).
        fn per_user(mut self, sid: &str, code: &str, version: &str) -> Self {
            if sid == THIS_ACCOUNT {
                self.upgrade_code(
                    Hive::User,
                    r"Software\Microsoft\Installer\UpgradeCodes",
                    PERUSER_UPGRADE_CODE,
                    code,
                );
            }
            self.rest(sid, code, version);
            self
        }

        fn per_machine(mut self, code: &str, version: &str) -> Self {
            self.upgrade_code(
                Hive::Machine,
                r"SOFTWARE\Classes\Installer\UpgradeCodes",
                PERMACHINE_UPGRADE_CODE,
                code,
            );
            self.rest(SYSTEM, code, version);
            self
        }

        fn upgrade_code(&mut self, hive: Hive, root: &str, upgrade: &str, code: &str) {
            let key = format!("{root}\\{}", pack_msi_guid(upgrade).unwrap());
            self.set(hive, key, &pack_msi_guid(code).unwrap(), "");
        }

        /// The Installer's record of the product, and its entry in Apps.
        /// An empty version is one that is not there.
        fn rest(&mut self, sid: &str, code: &str, version: &str) {
            if version.is_empty() {
                return;
            }
            let packed = pack_msi_guid(code).unwrap();
            for key in [
                format!(
                    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Installer\UserData\{sid}\Products\{packed}\InstallProperties"
                ),
                format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\{code}"),
            ] {
                self.set(Hive::Machine, key.clone(), "InstallLocation", LOCATION);
                self.set(Hive::Machine, key, "DisplayVersion", version);
            }
        }
    }

    impl Registry for Device {
        fn value_names(&self, hive: Hive, key: &str) -> Option<Vec<String>> {
            let values = self.0.get(&(hive, key.to_string()))?;
            Some(values.iter().map(|(name, _)| name.clone()).collect())
        }

        fn string(&self, hive: Hive, key: &str, value: &str) -> Option<String> {
            let values = self.0.get(&(hive, key.to_string()))?;
            let (_, data) = values.iter().find(|(name, _)| name == value)?;
            Some(data.clone())
        }
    }

    fn detected(device: &Device) -> ExistingInstall {
        decide_from_probe(probe_in(device, Some(THIS_ACCOUNT)))
    }

    fn product(flavour: Flavour, code: &str, version: Option<&str>) -> InstalledProduct {
        InstalledProduct {
            flavour,
            product_code: code.to_string(),
            version: version.map(str::to_string),
        }
    }

    /// #3331 — the per-user MSI's entry in Apps is under the machine's Uninstall
    /// key, and this account's own holds nothing. The version was read from there
    /// alone, so a healthy per-user install had none.
    #[test]
    fn a_per_user_install_has_its_version() {
        let device = Device::default().per_user(THIS_ACCOUNT, OURS, "0.4.197");
        assert_eq!(detected(&device), ExistingInstall::PerUser(info("0.4.197")));
        assert_eq!(
            enumerate_in(&device, Some(THIS_ACCOUNT)),
            [product(Flavour::PerUser, OURS, Some("0.4.197"))]
        );
    }

    /// #3331 — another account's per-user install is not this account's, and not
    /// the machine's either, though its entry in Apps is under the machine's key.
    #[test]
    fn a_per_user_install_of_another_account_is_nobodys_here() {
        let device = Device::default().per_user(ANOTHER, THEIRS, "0.4.197");
        assert_eq!(detected(&device), ExistingInstall::Clean);
        assert_eq!(enumerate_in(&device, Some(THIS_ACCOUNT)), []);

        // Two accounts that took the same release share its ProductCode, and so
        // the entry in Apps. Each has a record of its own.
        let device = device.per_user(THIS_ACCOUNT, THEIRS, "0.4.200");
        assert_eq!(detected(&device), ExistingInstall::PerUser(info("0.4.200")));
    }

    #[test]
    fn both_flavours_are_read_each_with_its_own_version() {
        let device = Device::default()
            .per_user(THIS_ACCOUNT, OURS, "0.4.197")
            .per_user(ANOTHER, THEIRS, "0.4.190")
            .per_machine(MACHINES, "0.4.256");
        assert_eq!(
            enumerate_in(&device, Some(THIS_ACCOUNT)),
            [
                product(Flavour::PerUser, OURS, Some("0.4.197")),
                product(Flavour::PerMachine, MACHINES, Some("0.4.256")),
            ]
        );
        // The Installer's own record has both, with no entry in Apps.
        let mut records = device;
        records.0.retain(|(_, key), _| !key.contains("Uninstall"));
        let found = enumerate_in(&records, Some(THIS_ACCOUNT));
        let versions: Vec<_> = found.iter().map(|p| p.version.as_deref()).collect();
        assert_eq!(versions, [Some("0.4.197"), Some("0.4.256")]);

        // One whose record is gone is still installed.
        let device = Device::default()
            .per_user(THIS_ACCOUNT, OURS, "")
            .per_machine(MACHINES, "");
        assert_eq!(
            enumerate_in(&device, Some(THIS_ACCOUNT)),
            [
                product(Flavour::PerUser, OURS, None),
                product(Flavour::PerMachine, MACHINES, None),
            ]
        );
    }

    /// A build that cannot read its own SID reads the versions where it did.
    #[test]
    fn without_a_sid_the_entry_in_apps_is_read() {
        let device = Device::default()
            .per_user(THIS_ACCOUNT, OURS, "0.4.197")
            .per_machine(MACHINES, "0.4.256");
        let found = enumerate_in(&device, None);
        assert_eq!(found[1].version.as_deref(), Some("0.4.256"));
    }
}
