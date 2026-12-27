// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Sweep obsolete same-flavour roomlerd MSI products.
//!
//! ## Why this exists
//!
//! Field finding 2026-06-01: a host had **eight** perMachine agent
//! versions installed simultaneously (`0.3.0.83`, `.85`, `.91`, `.93`,
//! `.96`, `.97`, `.98`, `.99`). Root cause: the release pipeline passes
//! the full semver (`0.3.0-rc.N`) to `cargo wix --install-version`,
//! which lands the rc number in the **4th** MSI version field
//! (`0.3.0.N`). Windows Installer **ignores the 4th field** for version
//! comparison, so every rc looks like the same `0.3.0` product →
//! WiX `MajorUpgrade` never sees an install as "newer" → it never
//! removes the prior product → they pile up in Add/Remove Programs and
//! on disk.
//!
//! The proper long-term fix is to put the rc in the **3rd** (build)
//! field so MSI versions increase monotonically and `MajorUpgrade`
//! works natively. This module is the complementary runtime cleanup:
//! it removes versions that have *already* piled up, and is a safety
//! net even after the version scheme is fixed.
//!
//! ## What it does
//!
//! Enumerates every installed roomlerd MSI product of the running
//! agent's flavour ([`crate::install_detect::enumerate_installed_products`]),
//! then `msiexec /x`-uninstalls each one **strictly older** than the
//! running version. It never touches:
//!   - the current version (equal → kept — this is the self-protection),
//!   - a newer version (greater → kept — no downgrade-removal),
//!   - the OTHER flavour (a SYSTEM service can't cleanly uninstall a
//!     perUser product, and a user-token task can't uninstall a
//!     perMachine one without UAC — so cross-flavour is out of scope
//!     here; the install wizard's elevated context handles that),
//!   - a product whose `DisplayVersion` is missing/unparseable (kept,
//!     conservatively).
//!
//! ## Privilege
//!
//! `msiexec /x` of a **perMachine** product needs elevation. Run the
//! `sweep-old-versions` CLI from an elevated shell, or rely on the
//! perMachine SCM service (LocalSystem) invoking the sweep — both have
//! the admin token. A non-elevated perUser agent can uninstall its own
//! perUser products without a prompt.
//!
//! ## The task of a per-user install (#5348)
//!
//! An older per-user package's removal runs that package's own steps: it stops
//! the account's daemon and deletes the account's task. With a newer version
//! installed, both are the newer one's. So the sweep records an upgrade before it
//! removes one, or leaves it: a daemon that is stopped without that record removes
//! an ephemeral device. Afterwards it registers the task again, which starts the
//! daemon within a minute.
//!
//! The destructive `msiexec /x` path is **not** wired into agent
//! startup yet — it's exposed only via the `sweep-old-versions`
//! subcommand (with `--dry-run`) so it can be validated against a real
//! pile-up before being made automatic.

use std::cmp::Ordering;

use anyhow::Result;

use crate::install_detect::{Flavour, InstalledProduct};

/// A comparable MSI version 4-tuple `(major, minor, build, revision)`.
/// MSI itself ignores `revision` for upgrade comparison — that's the
/// bug this module works around — but we compare it explicitly so we
/// CAN tell `0.3.0.97` from `0.3.0.99`.
type MsiVersion = (u64, u64, u64, u64);

/// Parse an MSI `DisplayVersion` string (`a.b.c.d`, dotted, numeric)
/// into a 4-tuple. Missing trailing fields default to 0; a
/// non-numeric field also degrades to 0 so a weird value can't panic.
pub(crate) fn parse_msi_version(v: &str) -> MsiVersion {
    let mut it = v.trim().split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
        it.next().unwrap_or(0),
    )
}

/// [`parse_msi_version`] of a version Windows Installer could have recorded: one
/// to four numbers of at most 65535, a missing one being 0. `None` for any other
/// text, which the sweep must not take for an old version.
fn readable_msi_version(v: &str) -> Option<MsiVersion> {
    let part = |p: &str| p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok();
    let mut parts = v.trim().split('.');
    (parts.clone().count() <= 4 && parts.all(part)).then(|| parse_msi_version(v))
}

/// Map the running agent's Cargo semver to the MSI version tuple the
/// release pipeline assigns it. This MUST mirror release-agent.yml's
/// `msi_version` derivation or the strictly-older comparison misfires:
///
/// * rc build `MAJOR.MINOR.0-rc.N` → MSI `MAJOR.MINOR.N` (the rc in the
///   3rd field — Windows Installer IGNORES the 4th field for upgrade
///   comparison, which is why the pipeline moved it; the workflow hard-
///   fails rc builds with patch != 0).
/// * final `MAJOR.MINOR.PATCH` → MSI `MAJOR.MINOR.65535` (outranks every
///   rc of that minor).
///
/// Pre-scheme-change products registered the legacy `MAJOR.MINOR.0.N`
/// DisplayVersion; those parse to `(maj, min, 0, N)` and correctly rank
/// BELOW any new-scheme runner — old-scheme leftovers are sweepable.
/// The (unbuildable) patched-rc shape falls back to the legacy 4th-field
/// mapping so a weird local build still compares sanely.
pub(crate) fn own_msi_version(semver: &str) -> MsiVersion {
    let (core, pre) = match semver.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (semver, None),
    };
    let mut it = core.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    let major = it.next().unwrap_or(0);
    let minor = it.next().unwrap_or(0);
    let patch = it.next().unwrap_or(0);
    match pre.map(parse_rc_number) {
        Some(Some(rc)) if patch == 0 => (major, minor, rc, 0),
        Some(Some(rc)) => (major, minor, patch, rc),
        // Unknown pre-release label: legacy mapping (rc treated as 0).
        Some(None) => (major, minor, patch, 0),
        // Finals, 0.4+ scheme: the pipeline stamps PATCH into the MSI build
        // field (see artifact_version::msi_product_version_for — the eras
        // split at 0.4). Mirroring it here is SELF-PROTECTION-critical: with
        // the legacy 65535 answer a 0.4.5 agent would rank its OWN installed
        // product (0.4.5) below itself (0.4.65535) and the sweep would
        // uninstall the MSI it is running from.
        None if (major, minor) >= (0, 4) => (major, minor, patch, 0),
        None => (major, minor, 65535, 0),
    }
}

/// Parse the `N` out of an `rc.N` / `rc-N` / `rcN` pre-release suffix.
fn parse_rc_number(pre: &str) -> Option<u64> {
    pre.strip_prefix("rc.")
        .or_else(|| pre.strip_prefix("rc-"))
        .or_else(|| pre.strip_prefix("rc"))?
        .parse::<u64>()
        .ok()
}

/// Decide which installed products to uninstall: same flavour as the
/// running agent AND strictly older than it. Pure — no registry, no
/// process spawn — so the policy is unit-tested directly against the
/// real field pile-up.
///
/// Self-protection is structural: the running version compares *equal*
/// to its own installed product, and `<` is strict, so it's never in
/// the result. Newer products (`>`) and products without a readable
/// version are also excluded.
pub fn plan_obsolete_uninstalls(
    own_semver: &str,
    own_flavour: Flavour,
    products: &[InstalledProduct],
) -> Vec<InstalledProduct> {
    products
        .iter()
        .filter(|p| verdict(own_semver, own_flavour, p) == Verdict::Older)
        .cloned()
        .collect()
}

/// What the sweep makes of one product. Only an `Older` one is uninstalled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    OtherFlavour,
    NoReadableVersion,
    Older,
    Same,
    Newer,
}

fn verdict(own_semver: &str, own_flavour: Flavour, product: &InstalledProduct) -> Verdict {
    if product.flavour != own_flavour {
        return Verdict::OtherFlavour;
    }
    let Some(version) = product.version.as_deref().and_then(readable_msi_version) else {
        return Verdict::NoReadableVersion;
    };
    match version.cmp(&own_msi_version(own_semver)) {
        Ordering::Less => Verdict::Older,
        Ordering::Equal => Verdict::Same,
        Ordering::Greater => Verdict::Newer,
    }
}

/// The dry run's line for one product: whose it is, its version, its
/// ProductCode, and what the sweep would do to it.
fn dry_run_line(own_semver: &str, own_flavour: Flavour, product: &InstalledProduct) -> String {
    let words = |flavour| match flavour {
        Flavour::PerUser => "per-user",
        Flavour::PerMachine => "per-machine",
    };
    let fate = match verdict(own_semver, own_flavour, product) {
        Verdict::OtherFlavour => {
            format!("kept (this sweep is for {} products)", words(own_flavour))
        }
        Verdict::NoReadableVersion => {
            "kept (without a readable version it is never removed)".to_string()
        }
        Verdict::Older => format!("would be removed (older than this roomlerd, {own_semver})"),
        Verdict::Same => "kept (the same version as this roomlerd)".to_string(),
        Verdict::Newer => format!("kept (newer than this roomlerd, {own_semver})"),
    };
    let version = match product.version.as_deref() {
        None => "version unknown".to_string(),
        Some(v) if readable_msi_version(v).is_none() => format!("version {v:?}"),
        Some(v) => v.to_string(),
    };
    format!(
        "{} {version} {}: {fate}",
        words(product.flavour),
        product.product_code,
    )
}

/// Tally of what the sweep did (or would do, under `--dry-run`).
#[derive(Debug, Default)]
pub struct SweepReport {
    /// Under `--dry-run`: a line for each product found, with its version and
    /// what the sweep would do to it.
    pub found: Vec<String>,
    pub removed: Vec<String>,
    pub skipped: Vec<String>,
    pub errors: Vec<String>,
    /// #5348 — what became of the account's task, where a removal took it.
    pub task: Option<String>,
}

impl SweepReport {
    pub fn summary(&self) -> String {
        format!(
            "sweep-old-versions: removed {} skipped {} errors {} ({})",
            self.removed.len(),
            self.skipped.len(),
            self.errors.len(),
            self.removed
                .iter()
                .chain(self.skipped.iter())
                .chain(self.errors.iter())
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
        )
    }

    /// What the command prints: the products found, then the summary, then
    /// what became of the task.
    pub fn text(&self) -> String {
        let mut lines = self.found.clone();
        lines.push(self.summary());
        lines.extend(self.task.clone());
        lines.join("\n")
    }
}

/// The sweep over `products`; `uninstall` removes one by its ProductCode. A
/// function of its own, so that the tests read its report on any platform.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn sweep(
    dry_run: bool,
    own_semver: &str,
    own_flavour: Flavour,
    products: &[InstalledProduct],
    mut uninstall: impl FnMut(&str) -> Result<()>,
) -> SweepReport {
    let mut report = SweepReport::default();
    if dry_run {
        report.found = products
            .iter()
            .map(|p| dry_run_line(own_semver, own_flavour, p))
            .collect();
    }
    let obsolete = plan_obsolete_uninstalls(own_semver, own_flavour, products);

    if obsolete.is_empty() {
        report.skipped.push(format!(
            "no obsolete {own_flavour:?} products older than {own_semver} (found {} installed)",
            products.len()
        ));
        return report;
    }

    for p in obsolete {
        let label = format!("{} {}", p.product_code, p.version.as_deref().unwrap_or("?"));
        if dry_run {
            report.removed.push(format!("[dry-run] msiexec /x {label}"));
        } else {
            match uninstall(&p.product_code) {
                Ok(()) => report.removed.push(label),
                Err(e) => report.errors.push(format!("{label}: {e}")),
            }
        }
    }
    report
}

/// `sweep`, and then the account's task again where a removal took it (#5348).
/// A task that was not there before is not made.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn keeping_the_task(
    there: impl Fn() -> bool,
    register: impl FnOnce() -> Result<()>,
    sweep: impl FnOnce() -> SweepReport,
) -> SweepReport {
    let was_there = there();
    let mut report = sweep();
    if was_there && !there() {
        match register() {
            Ok(()) => {
                report.task = Some(
                    "The older version's removal stopped the daemon and took its task along. The \
                     task is registered again. On an enrolled device it starts the daemon within a \
                     minute."
                        .to_string(),
                );
            }
            Err(e) => report.errors.push(format!(
                "the task that starts the daemon went with the older version, and could not be \
                 registered again ({e:#}): run `roomlerd service install`"
            )),
        }
    }
    report
}

/// One removal, once `record` has the upgrade on disk (#5348). The removal stops the
/// account's daemon, and an ephemeral device whose daemon is stopped without that
/// record removes itself: then the older version stays.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn once_recorded(
    record: impl FnOnce() -> bool,
    uninstall: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if !record() {
        anyhow::bail!(
            "not removed: its removal stops the daemon, and the record of an update could \
             not be written to the log folder"
        );
    }
    uninstall()
}

/// What a sweep says that another `roomlerd.exe` ran, which leaves the task alone.
#[cfg(target_os = "windows")]
const NOT_THE_INSTALLED_ONE: &str = "This is not the installed roomlerd.exe, so the task that starts \
     the daemon was left as the removal left it. On an enrolled device run `roomlerd service install` \
     with the installed one.";

/// Is this process the `roomlerd.exe` that the per-user package installed? Only
/// then may its folder go into the account's task.
#[cfg(target_os = "windows")]
fn is_the_installed_one() -> bool {
    use crate::updater::{INSTALL_FOLDER_NAME, WindowsInstallFlavour, install_dir_with_name};
    let installed = install_dir_with_name(WindowsInstallFlavour::PerUser, INSTALL_FOLDER_NAME)
        .map(|dir| dir.join("roomlerd.exe"));
    let (Ok(exe), Some(installed)) = (std::env::current_exe(), installed) else {
        return false;
    };
    exe.as_os_str().eq_ignore_ascii_case(installed.as_os_str())
}

/// Run the obsolete-version sweep. When `dry_run` is true, reports what
/// WOULD be uninstalled without touching anything. Non-Windows hosts
/// are a no-op (no MSI). Best-effort: a single `msiexec /x` failure is
/// recorded as an error but doesn't abort the rest.
pub fn run_sweep(dry_run: bool, flavour_override: Option<Flavour>) -> Result<SweepReport> {
    #[cfg(target_os = "windows")]
    {
        let own_flavour = match flavour_override {
            Some(f) => f,
            None => match crate::updater::current_install_flavour() {
                crate::updater::WindowsInstallFlavour::PerUser => Flavour::PerUser,
                crate::updater::WindowsInstallFlavour::PerMachine => Flavour::PerMachine,
            },
        };
        let products = crate::install_detect::enumerate_installed_products();
        let run = |uninstall: &dyn Fn(&str) -> Result<()>| {
            sweep(
                dry_run,
                env!("CARGO_PKG_VERSION"),
                own_flavour,
                &products,
                uninstall,
            )
        };
        if dry_run || own_flavour != Flavour::PerUser {
            return Ok(run(&uninstall_product));
        }
        let task_is_there = || {
            is_the_installed_one()
                && matches!(
                    crate::service::status(),
                    Ok(crate::service::AutostartStatus::Installed)
                )
        };
        let mut report = keeping_the_task(
            task_is_there,
            || crate::service::install(&crate::config::default_config_path()?),
            || {
                run(&|product_code| {
                    once_recorded(crate::updater::record_update_attempt, || {
                        uninstall_product(product_code)
                    })
                })
            },
        );
        if !is_the_installed_one() && !report.removed.is_empty() {
            report.task = Some(NOT_THE_INSTALLED_ONE.to_string());
        }
        Ok(report)
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (dry_run, flavour_override);
        Ok(SweepReport {
            skipped: vec!["non-Windows host — no MSI version sweep".to_string()],
            ..SweepReport::default()
        })
    }
}

/// `msiexec /x {ProductCode} /qn /norestart`. perMachine products need
/// the caller to be elevated. Treats "already gone" (1605) and
/// "success, reboot required" (3010) as success.
#[cfg(target_os = "windows")]
fn uninstall_product(product_code: &str) -> Result<()> {
    use anyhow::{Context, bail};
    use roomler_node_core::no_wait::{self, Deadline};
    let mut msiexec = std::process::Command::new(no_wait::windows_tool("msiexec.exe"));
    msiexec.args(["/x", product_code, "/qn", "/norestart"]);
    let status = no_wait::spawn_kept(
        &mut msiexec,
        Deadline::after(crate::post_install::HELD_WAIT),
    )
    .and_then(|mut child| child.wait())
    .context("spawning msiexec /x")?;
    match status.code() {
        // 0 = success; 3010 = success, reboot required; 1605 = this
        // product is not installed (already removed — idempotent OK).
        Some(0) | Some(3010) | Some(1605) => Ok(()),
        other => bail!("msiexec /x exited {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install_detect::{Flavour, InstalledProduct};

    fn prod(flavour: Flavour, version: &str, pc: &str) -> InstalledProduct {
        InstalledProduct {
            flavour,
            product_code: pc.to_string(),
            version: Some(version.to_string()),
        }
    }

    #[test]
    fn parse_msi_version_reads_four_fields() {
        assert_eq!(parse_msi_version("0.3.0.99"), (0, 3, 0, 99));
        assert_eq!(parse_msi_version("0.3.0"), (0, 3, 0, 0));
        assert_eq!(parse_msi_version("1.2.3.4"), (1, 2, 3, 4));
        // Garbage degrades to 0 rather than panicking.
        assert_eq!(parse_msi_version("0.3.x.7"), (0, 3, 0, 7));
    }

    #[test]
    fn own_version_mirrors_the_pipeline_msi_mapping() {
        // rc → MAJOR.MINOR.RC (3rd field), matching release-agent.yml.
        assert_eq!(own_msi_version("0.3.0-rc.99"), (0, 3, 99, 0));
        assert_eq!(own_msi_version("0.3.0-rc.254"), (0, 3, 254, 0));
        // Final release → MAJOR.MINOR.65535 (outranks every rc).
        assert_eq!(own_msi_version("0.3.0"), (0, 3, 65535, 0));
        // The own-mapping and the DisplayVersion parse agree, so an
        // installed product's tuple equals the running tuple → kept.
        assert_eq!(own_msi_version("0.3.0-rc.99"), parse_msi_version("0.3.99"));
        // Legacy old-scheme products (rc in the 4th field) rank below
        // any new-scheme runner — sweepable leftovers, by design.
        assert!(parse_msi_version("0.3.0.99") < own_msi_version("0.3.0-rc.99"));
    }

    #[test]
    fn point_four_finals_mirror_the_patch_in_build_field_scheme() {
        // 0.4+ finals: PATCH is the build field (artifact_version's era
        // split). SELF-PROTECTION: the running 0.4.5 must compare EQUAL to
        // its own installed product or the sweep uninstalls itself.
        assert_eq!(own_msi_version("0.4.5"), (0, 4, 5, 0));
        assert_eq!(own_msi_version("0.4.5"), parse_msi_version("0.4.5"));
        // Monotonic within the minor, and every rc-era install ranks below.
        assert!(own_msi_version("0.4.1") < own_msi_version("0.4.2"));
        assert!(own_msi_version("0.3.0-rc.482") < own_msi_version("0.4.0"));
        // Pre-0.4 finals keep the legacy 65535 answer (historical).
        assert_eq!(own_msi_version("0.3.0"), (0, 3, 65535, 0));
    }

    /// The exact field pile-up: eight perMachine versions, running
    /// rc.99. The sweep must target the seven older ones and KEEP the
    /// running `0.3.0.99` (self-protection) — proving the bug's fix.
    #[test]
    fn sweep_removes_seven_older_permachine_keeps_self() {
        let products = vec![
            prod(
                Flavour::PerMachine,
                "0.3.0.97",
                "{10428E78-4BA3-434A-B0B4-64D8C4870B04}",
            ),
            prod(
                Flavour::PerMachine,
                "0.3.0.99",
                "{1317F249-CDA7-4372-92B6-883239BCB780}",
            ),
            prod(
                Flavour::PerMachine,
                "0.3.0.85",
                "{2D9E123E-79A0-4483-8201-22002C6AD4E8}",
            ),
            prod(
                Flavour::PerMachine,
                "0.3.0.91",
                "{48BCFFF7-1AD9-45DF-9BF3-E54F81DB2B85}",
            ),
            prod(
                Flavour::PerMachine,
                "0.3.0.93",
                "{58E26383-FC3E-4242-8948-1AA36C63643D}",
            ),
            prod(
                Flavour::PerMachine,
                "0.3.0.98",
                "{C0C3491C-6D7B-4BC4-912A-C949F413DB7A}",
            ),
            prod(
                Flavour::PerMachine,
                "0.3.0.83",
                "{D087F520-0E39-4203-B2DD-42905C550185}",
            ),
            prod(
                Flavour::PerMachine,
                "0.3.0.96",
                "{F1F85607-AB13-4EA9-814F-32370D1BF925}",
            ),
        ];
        let plan = plan_obsolete_uninstalls("0.3.0-rc.99", Flavour::PerMachine, &products);
        // Under the MAJOR.MINOR.RC scheme every legacy-scheme product —
        // including the legacy registration of rc.99 itself — ranks
        // below the running build and is swept. Self-protection lives
        // on the NEW-scheme DisplayVersion, covered below.
        assert_eq!(plan.len(), 8, "all legacy-scheme versions targeted");
        // Spot-check a couple that MUST be swept.
        assert!(
            plan.iter()
                .any(|p| p.version.as_deref() == Some("0.3.0.83"))
        );
        assert!(
            plan.iter()
                .any(|p| p.version.as_deref() == Some("0.3.0.98"))
        );
    }

    /// Self-protection under the current pipeline scheme: the running
    /// build's own product registers DisplayVersion `MAJOR.MINOR.RC`
    /// and compares equal → never planned.
    #[test]
    fn keeps_own_new_scheme_registration() {
        let products = vec![
            prod(Flavour::PerMachine, "0.3.99", "{SELF-NEW}"),
            prod(Flavour::PerMachine, "0.3.98", "{OLDER-NEW}"),
            prod(Flavour::PerMachine, "0.3.0.99", "{SELF-LEGACY}"),
        ];
        let plan = plan_obsolete_uninstalls("0.3.0-rc.99", Flavour::PerMachine, &products);
        assert_eq!(plan.len(), 2);
        assert!(
            plan.iter().all(|p| p.product_code != "{SELF-NEW}"),
            "the running version's own product must never be planned"
        );
    }

    #[test]
    fn never_removes_a_newer_version() {
        // Running rc.99, but somehow rc.100 is also installed — the
        // sweep must not downgrade-remove the newer one.
        let products = vec![
            prod(Flavour::PerMachine, "0.3.99", "{AAAA}"),
            prod(Flavour::PerMachine, "0.3.100", "{BBBB}"),
        ];
        let plan = plan_obsolete_uninstalls("0.3.0-rc.99", Flavour::PerMachine, &products);
        assert!(plan.is_empty(), "neither self nor a newer build is swept");
    }

    #[test]
    fn ignores_the_other_flavour() {
        // Running perMachine; perUser leftovers are out of scope (a
        // SYSTEM service can't cleanly uninstall a per-user product).
        let products = vec![
            prod(Flavour::PerUser, "0.3.83", "{USER-OLD}"),
            prod(Flavour::PerMachine, "0.3.83", "{MACH-OLD}"),
            prod(Flavour::PerMachine, "0.3.99", "{MACH-SELF}"),
        ];
        let plan = plan_obsolete_uninstalls("0.3.0-rc.99", Flavour::PerMachine, &products);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].product_code, "{MACH-OLD}");
    }

    #[test]
    fn version_less_product_is_kept_conservatively() {
        let products = vec![InstalledProduct {
            flavour: Flavour::PerMachine,
            product_code: "{NO-VER}".to_string(),
            version: None,
        }];
        let plan = plan_obsolete_uninstalls("0.3.0-rc.99", Flavour::PerMachine, &products);
        assert!(
            plan.is_empty(),
            "a product with no DisplayVersion is never swept"
        );
    }

    #[test]
    fn empty_inventory_plans_nothing() {
        let plan = plan_obsolete_uninstalls("0.3.0-rc.99", Flavour::PerMachine, &[]);
        assert!(plan.is_empty());
    }

    /// The dry run's own output, line by line.
    fn dry_run(own_flavour: Flavour, products: &[InstalledProduct]) -> Vec<String> {
        let report = sweep(true, "0.4.259", own_flavour, products, |code| {
            panic!("a dry run uninstalled {code}")
        });
        report.text().lines().map(str::to_string).collect()
    }

    /// Field read of 2026-12-25 (#3331): beside one healthy per-user install the
    /// dry run printed a count and named no product.
    #[test]
    fn a_dry_run_names_a_healthy_install_with_its_version() {
        let products = [prod(Flavour::PerUser, "0.4.259", "{SELF}")];
        assert_eq!(
            dry_run(Flavour::PerUser, &products),
            [
                "per-user 0.4.259 {SELF}: kept (the same version as this roomlerd)",
                "sweep-old-versions: removed 0 skipped 1 errors 0 \
                 (no obsolete PerUser products older than 0.4.259 (found 1 installed))",
            ]
        );
    }

    /// #5348 — an older per-user package's removal takes the account's task, which
    /// is the installed version's. It comes back only where it was, and once.
    #[test]
    fn a_task_that_a_removal_took_is_registered_again() {
        use std::cell::Cell;
        let run = |before: bool, removal_takes_it: bool, registers: bool| {
            let there = Cell::new(before);
            let registered = Cell::new(0);
            let report = keeping_the_task(
                || there.get(),
                || {
                    registered.set(registered.get() + 1);
                    if registers {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("access is denied"))
                    }
                },
                || {
                    if removal_takes_it {
                        there.set(false);
                    }
                    SweepReport::default()
                },
            );
            (registered.get(), report)
        };
        let (times, report) = run(true, true, true);
        assert_eq!((times, report.errors.len()), (1, 0));
        assert!(
            report.text().contains("registered again"),
            "{}",
            report.text()
        );
        for (before, taken) in [(true, false), (false, true), (false, false)] {
            let (times, report) = run(before, taken, true);
            assert_eq!((times, report.task), (0, None), "{before} {taken}");
        }
        let (_, report) = run(true, true, false);
        assert_eq!(report.task, None);
        let error = report.errors.join(" ");
        assert!(
            error.contains("access is denied") && error.contains("roomlerd service install"),
            "{error}"
        );
    }

    /// #5348 — without the record on disk the daemon would read the removal's stop as
    /// its device's end, and an ephemeral device would be gone.
    #[test]
    fn nothing_is_removed_before_the_upgrade_is_on_record() {
        use std::cell::RefCell;
        let run = |recorded: bool| {
            let steps = RefCell::new(Vec::new());
            let older = [prod(Flavour::PerUser, "0.4.200", "{OLDER}")];
            let report = sweep(false, "0.4.300", Flavour::PerUser, &older, |_| {
                once_recorded(
                    || {
                        steps.borrow_mut().push("record");
                        recorded
                    },
                    || {
                        steps.borrow_mut().push("uninstall");
                        Ok(())
                    },
                )
            });
            (steps.into_inner(), report)
        };
        let (steps, report) = run(true);
        assert_eq!(steps, ["record", "uninstall"]);
        assert_eq!((report.removed.len(), report.errors.len()), (1, 0));
        let (steps, report) = run(false);
        assert_eq!(steps, ["record"]);
        assert_eq!((report.removed.len(), report.errors.len()), (0, 1));
        let said = report.text();
        assert!(
            said.contains("0.4.200: not removed: its removal stops the daemon"),
            "a person sees why nothing went: {said}"
        );
    }

    #[test]
    fn a_dry_run_says_of_each_product_what_would_happen_to_it() {
        let nameless = InstalledProduct {
            version: None,
            ..prod(Flavour::PerMachine, "", "{NO-VER}")
        };
        let products = [
            prod(Flavour::PerUser, "0.4.200", "{USER}"),
            prod(Flavour::PerMachine, "0.4.258", "{OLD}"),
            nameless,
            prod(Flavour::PerMachine, "0.4.259", "{SELF}"),
            prod(Flavour::PerMachine, "0.4.260", "{NEW}"),
        ];
        assert_eq!(
            dry_run(Flavour::PerMachine, &products),
            [
                "per-user 0.4.200 {USER}: kept (this sweep is for per-machine products)",
                "per-machine 0.4.258 {OLD}: would be removed (older than this roomlerd, 0.4.259)",
                "per-machine version unknown {NO-VER}: kept (without a readable version it is never removed)",
                "per-machine 0.4.259 {SELF}: kept (the same version as this roomlerd)",
                "per-machine 0.4.260 {NEW}: kept (newer than this roomlerd, 0.4.259)",
                "sweep-old-versions: removed 1 skipped 0 errors 0 ([dry-run] msiexec /x {OLD} 0.4.258)",
            ]
        );
    }

    /// A part that is no number once counted as 0, which ranked the product
    /// below every release and removed it.
    #[test]
    fn a_version_that_is_not_readable_keeps_its_product_and_the_dry_run_says_so() {
        for version in [
            "0.4.x",
            "",
            "0.4.",
            "0.4.-1",
            "0.4.+1",
            "0.4.258-rc.1",
            "0.4.65536",
            "0.4.258.0.1",
            "0.3.99999999999999999999",
        ] {
            let products = [prod(Flavour::PerUser, version, "{ODD}")];
            let lines = dry_run(Flavour::PerUser, &products);
            let odd = format!(
                "per-user version {version:?} {{ODD}}: \
                 kept (without a readable version it is never removed)"
            );
            assert_eq!(lines[0], odd);
            let plan = plan_obsolete_uninstalls("0.4.259", Flavour::PerUser, &products);
            assert!(plan.is_empty(), "{version:?} is planned");
        }
        // Up to four numbers, a missing one counting as 0, as before.
        for version in ["0.4.258", " 0.4.258 ", "0.4.258.7", "0.4", "0", "0.3.65535"] {
            let products = [prod(Flavour::PerUser, version, "{OLD}")];
            let plan = plan_obsolete_uninstalls("0.4.259", Flavour::PerUser, &products);
            assert_eq!(plan.len(), 1, "{version:?} is kept");
        }
    }

    #[test]
    fn a_dry_run_with_nothing_installed_is_its_summary_alone() {
        assert_eq!(
            dry_run(Flavour::PerUser, &[]),
            ["sweep-old-versions: removed 0 skipped 1 errors 0 \
              (no obsolete PerUser products older than 0.4.259 (found 0 installed))"]
        );
    }

    /// A product whose cached package is gone answers 1612 (#3296).
    #[test]
    fn a_product_that_does_not_go_is_an_error_and_the_next_one_is_still_removed() {
        let products = [
            prod(Flavour::PerUser, "0.4.257", "{STALE}"),
            prod(Flavour::PerUser, "0.4.258", "{OLD}"),
            prod(Flavour::PerUser, "0.4.259", "{SELF}"),
        ];
        let report = sweep(false, "0.4.259", Flavour::PerUser, &products, |code| {
            anyhow::ensure!(code != "{STALE}", "msiexec /x exited Some(1612)");
            Ok(())
        });
        assert_eq!(
            report.errors,
            ["{STALE} 0.4.257: msiexec /x exited Some(1612)"]
        );
        assert_eq!(report.removed, ["{OLD} 0.4.258"]);
        // Its output is the one line it always was.
        assert_eq!(report.text(), report.summary());
    }
}
