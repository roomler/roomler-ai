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

use std::path::{Path, PathBuf};

pub mod msi_guid;
pub mod upgrade_codes;

pub use msi_guid::{MsiGuidError, pack_msi_guid, unpack_msi_guid};
use upgrade_codes::{PERMACHINE_DAEMON_COMPONENT, PERUSER_DAEMON_COMPONENT};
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
    /// The names of the keys below `key`. `None` when they cannot be read.
    fn key_names(&self, hive: Hive, key: &str) -> Option<Vec<String>>;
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

/// #5330 — the first release whose per-user package has one folder, which
/// nobody chooses (#5306). An older one can be in any folder.
const ONE_FOLDER_SINCE: [u64; 3] = [0, 4, 262];

/// #5330 — who else on this device can run from a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) enum Other {
    /// The per-machine package is in it.
    Machine,
    /// Another account's per-user package can be in it.
    Account,
}

/// #5330 — who else on this device can run from the folder `folder`. `Ok(None)`:
/// nobody. `Err`: Windows Installer's records could not be read.
///
/// Windows Installer names the per-machine package's folder in its record. Of a
/// per-user package it has no folder at all, which is why this step exists, so
/// one of another account counts for any folder outside `own_profile`, unless it
/// is of a release that has one folder.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn others_in(
    registry: &impl Registry,
    own_sid: &str,
    own_profile: Option<&Path>,
    folder: &Path,
) -> Result<Option<Other>, &'static str> {
    const UNREAD: &str = "Windows Installer's records could not be read";
    let component = |sid: &str, component| {
        pack_msi_guid(component)
            .map(|packed| format!(r"{INSTALLER_USER_DATA}\{sid}\Components\{packed}"))
            .map_err(|_| UNREAD)
    };
    let key = component(LOCAL_SYSTEM_SID, PERMACHINE_DAEMON_COMPONENT)?;
    for product in registry
        .value_names(Hive::Machine, &key)
        .unwrap_or_default()
    {
        // A file whose uses Windows counts is written with `?` for its colon.
        let file = registry
            .string(Hive::Machine, &key, &product)
            .ok_or(UNREAD)?
            .replacen('?', ":", 1);
        if crate::appdirs::in_folder(Path::new(&file), folder) {
            return Ok(Some(Other::Machine));
        }
    }
    if own_profile.is_some_and(|profile| crate::appdirs::in_folder(folder, profile)) {
        return Ok(None);
    }
    for sid in registry
        .key_names(Hive::Machine, INSTALLER_USER_DATA)
        .ok_or(UNREAD)?
    {
        if sid == LOCAL_SYSTEM_SID || sid.eq_ignore_ascii_case(own_sid) {
            continue;
        }
        // A record that is closed to this account must not read as none.
        let account = format!(r"{INSTALLER_USER_DATA}\{sid}");
        registry.key_names(Hive::Machine, &account).ok_or(UNREAD)?;
        let key = component(&sid, PERUSER_DAEMON_COMPONENT)?;
        for product in registry
            .value_names(Hive::Machine, &key)
            .unwrap_or_default()
        {
            let record =
                format!(r"{INSTALLER_USER_DATA}\{sid}\Products\{product}\InstallProperties");
            let version = registry.string(Hive::Machine, &record, "DisplayVersion");
            if !version.as_deref().is_some_and(has_one_folder) {
                return Ok(Some(Other::Account));
            }
        }
    }
    Ok(None)
}

/// Is `version` (`0.4.262`, `0.4.262.1`) a release whose package has one folder?
fn has_one_folder(version: &str) -> bool {
    let mut parts = version.split('.').map(|part| part.parse::<u64>().ok());
    let mut next = || parts.next().flatten();
    match (next(), next(), next()) {
        (Some(major), Some(minor), Some(patch)) => [major, minor, patch] >= ONE_FOLDER_SINCE,
        _ => false,
    }
}

/// [`others_in`] on this device.
#[cfg(target_os = "windows")]
pub(crate) fn others_in_folder(
    own_sid: &str,
    own_profile: Option<&Path>,
    folder: &Path,
) -> Result<Option<Other>, &'static str> {
    others_in(&windows::Live, own_sid, own_profile, folder)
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
    use windows_sys::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_64KEY, REG_EXPAND_SZ,
        REG_SZ, RegCloseKey, RegEnumKeyExW, RegEnumValueW, RegOpenKeyExW, RegQueryValueExW,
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

    /// The names of the keys below an open key, or `None` when the reading ends
    /// before the last one.
    fn all_key_names(key: &OpenKey) -> Option<Vec<String>> {
        let mut names = Vec::new();
        loop {
            // The longest name a key can have, and its NUL.
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            // SAFETY: `len` is the capacity of `name` in characters; every
            // other out-parameter is null, as nothing else is asked for.
            let rc = unsafe {
                RegEnumKeyExW(
                    key.0,
                    names.len() as u32,
                    name.as_mut_ptr(),
                    &mut len,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null_mut(),
                )
            };
            match rc {
                ERROR_SUCCESS => names.push(String::from_utf16_lossy(&name[..len as usize])),
                ERROR_NO_MORE_ITEMS => return Some(names),
                _ => return None,
            }
        }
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

        fn key_names(&self, hive: Hive, key: &str) -> Option<Vec<String>> {
            Self::open(hive, key).and_then(|key| all_key_names(&key))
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

        fn key_names(&self, hive: Hive, key: &str) -> Option<Vec<String>> {
            let below = format!("{key}\\");
            let mut names: Vec<String> = self
                .0
                .keys()
                .filter(|(of, _)| *of == hive)
                .filter_map(|(_, path)| path.strip_prefix(&below))
                .map(|rest| rest.split('\\').next().unwrap_or(rest).to_string())
                .collect();
            names.sort();
            names.dedup();
            (!names.is_empty()).then_some(names)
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

    #[cfg(target_os = "windows")]
    /// The Installer's record of `roomlerd.exe` for the account `sid`.
    fn component(device: &mut Device, sid: &str, component: &str, code: &str, path: &str) {
        let key = format!(
            r"{INSTALLER_USER_DATA}\{sid}\Components\{}",
            pack_msi_guid(component).unwrap()
        );
        device.set(Hive::Machine, key, &pack_msi_guid(code).unwrap(), path);
    }

    #[cfg(target_os = "windows")]
    /// A per-user package names no folder: its record is a registry value.
    fn per_user_at(device: Device, sid: &str, code: &str, version: &str) -> Device {
        let mut device = device.per_user(sid, code, version);
        let value = r"21:\Software\Roomler\Agent\installed_exe";
        component(&mut device, sid, PERUSER_DAEMON_COMPONENT, code, value);
        device
    }

    #[cfg(target_os = "windows")]
    fn used_by(device: &Device, folder: &str) -> Result<Option<Other>, &'static str> {
        let profile = Path::new(r"C:\Users\me");
        others_in(device, THIS_ACCOUNT, Some(profile), Path::new(folder))
    }

    /// #5330 — this account's own package is nobody else's use of a folder.
    #[test]
    #[cfg(target_os = "windows")]
    fn a_folder_of_this_accounts_alone_is_used_by_nobody() {
        let device = per_user_at(Device::default(), THIS_ACCOUNT, OURS, "0.4.262");
        assert_eq!(used_by(&device, r"D:\Tools\Roomler"), Ok(None));
    }

    /// #5330 — another account's package can be in any folder outside this
    /// profile, as long as it is of a release that took one.
    #[test]
    #[cfg(target_os = "windows")]
    fn another_accounts_package_keeps_a_folder_outside_the_profile() {
        let theirs = |version| {
            let device = per_user_at(Device::default(), THIS_ACCOUNT, OURS, "0.4.262");
            per_user_at(device, ANOTHER, THEIRS, version)
        };
        for older in ["0.4.261", "0.4.100", "0.3.900", "", "next"] {
            let device = theirs(older);
            let found = used_by(&device, r"D:\Tools\Roomler");
            assert_eq!(found, Ok(Some(Other::Account)), "{older}");
            assert_eq!(
                used_by(&device, r"C:\Users\me\Roomler"),
                Ok(None),
                "{older}"
            );
        }
        for newer in ["0.4.262", "0.4.262.1", "0.4.300", "0.5.0", "1.0.0"] {
            assert_eq!(
                used_by(&theirs(newer), r"D:\Tools\Roomler"),
                Ok(None),
                "{newer}"
            );
        }
    }

    /// #5330 — the per-machine package's folder is in its record, in either
    /// spelling, and counts wherever it is.
    #[test]
    #[cfg(target_os = "windows")]
    fn the_per_machine_packages_folder_is_its_own() {
        for file in [
            r"D:\Tools\Roomler\roomlerd.exe",
            r"D?\Tools\Roomler\roomlerd.exe",
        ] {
            let mut device = per_user_at(Device::default(), THIS_ACCOUNT, OURS, "0.4.262")
                .per_machine(MACHINES, "0.4.261");
            component(
                &mut device,
                SYSTEM,
                PERMACHINE_DAEMON_COMPONENT,
                MACHINES,
                file,
            );
            let found = used_by(&device, r"D:\Tools\Roomler");
            assert_eq!(found, Ok(Some(Other::Machine)), "{file}");
            assert_eq!(used_by(&device, r"D:\Tools\Roomler2"), Ok(None), "{file}");
        }
    }

    /// #5330 — records that cannot be read are no "nobody".
    #[test]
    #[cfg(target_os = "windows")]
    fn records_that_cannot_be_read_are_said() {
        let unread = Err("Windows Installer's records could not be read");
        assert_eq!(used_by(&Device::default(), r"D:\Tools\Roomler"), unread);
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
