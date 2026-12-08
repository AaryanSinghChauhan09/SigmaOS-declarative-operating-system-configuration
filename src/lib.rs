#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! declarative-operating-system-configuration — desired-state engine.
//!
//! Real implementation inspired by configuration-management converge
//! loops (declarative spec → probe live state → minimal action plan):
//! - Manifest format: INI sections `[package.<name>]`,
//!   `[service.<name>]`, `[sysctl.<key>]` with `desired = ...`.
//! - Live probes per backend: dpkg-query (Debian), pacman -Q (Arch),
//!   systemctl is-enabled/is-active, /proc/sys reads.
//! - Diff → ActionPlan (Install/Remove/Enable/Disable/SetSysctl/Noop)
//!   with per-item reasons. `apply` is dry-run by default; `--yes`
//!   executes the plan through the detected package manager / systemctl.
//!
//! Env: SIGMAOS_PKG_MGR (auto), SIGMAOS_SYSTEMCTL (default systemctl).

use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

// ---------------------------------------------------------------------------
// Manifest model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceKind {
    Package,
    Service,
    Sysctl,
}

impl ResourceKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "package" => Some(Self::Package),
            "service" => Some(Self::Service),
            "sysctl" => Some(Self::Sysctl),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Package => "package",
            Self::Service => "service",
            Self::Sysctl => "sysctl",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Declaration {
    pub kind: ResourceKind,
    /// package name / unit name / sysctl key
    pub name: String,
    /// desired state string (semantics depend on kind)
    pub desired: String,
}

#[derive(Debug)]
pub enum ManifestError {
    Io(std::io::Error),
    Parse(String),
}
impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "io: {e}"),
            Self::Parse(s) => write!(f, "parse: {s}"),
        }
    }
}
impl std::error::Error for ManifestError {}
impl From<std::io::Error> for ManifestError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Parse manifest text: `[kind.name]` sections with `desired = value`.
/// Comments `#`/`;`, blank lines skipped. Section header syntax:
/// `[package.firefox]`, `[service.sshd]`, `[sysctl.vm.swappiness]`.
pub fn parse_manifest(text: &str) -> Result<Vec<Declaration>, ManifestError> {
    let mut out = Vec::new();
    let mut current: Option<(ResourceKind, String)> = None;
    for (ln, raw) in text.lines().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
            continue;
        }
        if t.starts_with('[') {
            let Some(end) = t.find(']') else {
                return Err(ManifestError::Parse(format!(
                    "line {}: unterminated section",
                    ln + 1
                )));
            };
            let inner = t[1..end].trim();
            let Some((kind_s, name)) = inner.split_once('.') else {
                return Err(ManifestError::Parse(format!(
                    "line {}: section must be [kind.name], got {inner:?}",
                    ln + 1
                )));
            };
            let Some(kind) = ResourceKind::parse(kind_s.trim()) else {
                return Err(ManifestError::Parse(format!(
                    "line {}: unknown kind {kind_s:?}",
                    ln + 1
                )));
            };
            if name.trim().is_empty() {
                return Err(ManifestError::Parse(format!("line {}: empty name", ln + 1)));
            }
            current = Some((kind, name.trim().to_string()));
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            if k.trim() != "desired" {
                return Err(ManifestError::Parse(format!(
                    "line {}: only `desired = ...` supported, got key {k:?}",
                    ln + 1
                )));
            }
            let Some((kind, name)) = current.clone() else {
                return Err(ManifestError::Parse(format!(
                    "line {}: `desired` outside any section",
                    ln + 1
                )));
            };
            out.push(Declaration {
                kind,
                name,
                desired: v.trim().to_string(),
            });
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Live probes
// ---------------------------------------------------------------------------

/// Detected package manager backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PkgBackend {
    Dpkg,
    Pacman,
    Rpm,
    Unknown,
}

pub fn detect_pkg_backend() -> PkgBackend {
    if std::env::var("SIGMAOS_PKG_MGR").is_ok() {
        return match std::env::var("SIGMAOS_PKG_MGR").as_deref() {
            Ok("dpkg") => PkgBackend::Dpkg,
            Ok("pacman") => PkgBackend::Pacman,
            Ok("rpm") => PkgBackend::Rpm,
            _ => PkgBackend::Unknown,
        };
    }
    for (bin, be) in [
        ("dpkg-query", PkgBackend::Dpkg),
        ("pacman", PkgBackend::Pacman),
        ("rpm", PkgBackend::Rpm),
    ] {
        if Command::new("which")
            .arg(bin)
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return be;
        }
    }
    PkgBackend::Unknown
}

/// Is a package installed? (backend-aware probe)
pub fn package_installed(name: &str) -> bool {
    match detect_pkg_backend() {
        PkgBackend::Dpkg => Command::new("dpkg-query")
            .args(["-W", "-f=${db:Status-Status}", name])
            .output()
            .is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "installed"
            }),
        PkgBackend::Pacman => Command::new("pacman")
            .args(["-Q", name])
            .output()
            .is_ok_and(|o| o.status.success()),
        PkgBackend::Rpm => Command::new("rpm")
            .args(["-q", name])
            .output()
            .is_ok_and(|o| o.status.success()),
        PkgBackend::Unknown => false,
    }
}

fn systemctl() -> String {
    std::env::var("SIGMAOS_SYSTEMCTL").unwrap_or_else(|_| "systemctl".into())
}

/// systemctl is-enabled / is-active probes. Returns raw state string
/// ("enabled", "disabled", "active", "inactive", "failed", ...).
pub fn unit_state(unit: &str, prop: &str) -> Option<String> {
    let out = Command::new(systemctl()).args([prop, unit]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Read a sysctl value via /proc/sys (dots → slashes).
pub fn sysctl_get(key: &str) -> Option<String> {
    let path = PathBuf::from("/proc/sys").join(key.replace('.', "/"));
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

// ---------------------------------------------------------------------------
// Action plan
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// already at desired state
    Noop {
        reason: String,
    },
    Install {
        name: String,
    },
    Remove {
        name: String,
    },
    Enable {
        name: String,
    },
    Disable {
        name: String,
    },
    Start {
        name: String,
    },
    Stop {
        name: String,
    },
    SetSysctl {
        key: String,
        value: String,
    },
    /// cannot evaluate (missing backend/probe failure)
    Unknown {
        name: String,
        reason: String,
    },
}

impl Action {
    pub fn describe(&self) -> String {
        match self {
            Self::Noop { reason } => format!("noop ({reason})"),
            Self::Install { name } => format!("install {name}"),
            Self::Remove { name } => format!("remove {name}"),
            Self::Enable { name } => format!("enable {name}"),
            Self::Disable { name } => format!("disable {name}"),
            Self::Start { name } => format!("start {name}"),
            Self::Stop { name } => format!("stop {name}"),
            Self::SetSysctl { key, value } => format!("sysctl -w {key}={value}"),
            Self::Unknown { name, reason } => format!("unknown {name} ({reason})"),
        }
    }

    /// Shell command that would perform this action (for dry-run).
    pub fn command(&self) -> Option<String> {
        match self {
            Self::Install { name } => Some(match detect_pkg_backend() {
                PkgBackend::Pacman => format!("pacman -S --needed {name}"),
                PkgBackend::Dpkg => format!("apt-get install -y {name}"),
                PkgBackend::Rpm => format!("dnf install -y {name}"),
                PkgBackend::Unknown => return None,
            }),
            Self::Remove { name } => Some(match detect_pkg_backend() {
                PkgBackend::Pacman => format!("pacman -Rs {name}"),
                PkgBackend::Dpkg => format!("apt-get remove -y {name}"),
                PkgBackend::Rpm => format!("dnf remove -y {name}"),
                PkgBackend::Unknown => return None,
            }),
            Self::Enable { name } => Some(format!("systemctl enable {name}")),
            Self::Disable { name } => Some(format!("systemctl disable {name}")),
            Self::Start { name } => Some(format!("systemctl start {name}")),
            Self::Stop { name } => Some(format!("systemctl stop {name}")),
            Self::SetSysctl { key, value } => Some(format!("sysctl -w {key}={value}")),
            _ => None,
        }
    }
}

#[derive(Debug, Default)]
pub struct Plan {
    pub actions: Vec<Action>,
}

impl Plan {
    pub fn is_converged(&self) -> bool {
        self.actions
            .iter()
            .all(|a| matches!(a, Action::Noop { .. }))
    }
    pub fn pending(&self) -> usize {
        self.actions
            .iter()
            .filter(|a| !matches!(a, Action::Noop { .. } | Action::Unknown { .. }))
            .count()
    }
}

/// Diff declarations against live state → action plan.
pub fn plan(decls: &[Declaration]) -> Plan {
    let mut p = Plan::default();
    for d in decls {
        let action = match d.kind {
            ResourceKind::Package => plan_package(d),
            ResourceKind::Service => plan_service(d),
            ResourceKind::Sysctl => plan_sysctl(d),
        };
        p.actions.push(action);
    }
    p
}

fn plan_package(d: &Declaration) -> Action {
    let installed = package_installed(&d.name);
    match d.desired.as_str() {
        "installed" | "present" => {
            if installed {
                Action::Noop {
                    reason: "already installed".into(),
                }
            } else {
                Action::Install {
                    name: d.name.clone(),
                }
            }
        }
        "absent" | "removed" => {
            if installed {
                Action::Remove {
                    name: d.name.clone(),
                }
            } else {
                Action::Noop {
                    reason: "already absent".into(),
                }
            }
        }
        other => Action::Unknown {
            name: d.name.clone(),
            reason: format!("unsupported desired={other:?} for package"),
        },
    }
}

fn plan_service(d: &Declaration) -> Action {
    // desired may be "enabled", "disabled", "active", "inactive",
    // or compound "enabled+active" — emit the first divergence found.
    for part in d.desired.split('+') {
        let desired = part.trim();
        let prop = match desired {
            "enabled" | "disabled" => "is-enabled",
            "active" | "inactive" => "is-active",
            "failed" => "is-failed",
            "static" | "indirect" | "generated" | "transient" | "alias" | "masked" => {
                // enablement states that can't be forced via enable/disable
                let cur = unit_state(&d.name, "is-enabled");
                return match cur.as_deref() {
                    Some(c) if c == desired => Action::Noop {
                        reason: format!("already {desired}"),
                    },
                    Some(c) => Action::Unknown {
                        name: d.name.clone(),
                        reason: format!("state {c:?} → {desired:?} not auto-applied"),
                    },
                    None => Action::Unknown {
                        name: d.name.clone(),
                        reason: "unit probe failed (is-enabled)".into(),
                    },
                };
            }
            _ => {
                return Action::Unknown {
                    name: d.name.clone(),
                    reason: format!("unsupported service desired={desired:?}"),
                };
            }
        };
        let Some(cur) = unit_state(&d.name, prop) else {
            return Action::Unknown {
                name: d.name.clone(),
                reason: format!("unit probe failed ({prop})"),
            };
        };
        if cur != desired {
            return match desired {
                "enabled" => Action::Enable {
                    name: d.name.clone(),
                },
                "disabled" => Action::Disable {
                    name: d.name.clone(),
                },
                "active" => Action::Start {
                    name: d.name.clone(),
                },
                "inactive" => Action::Stop {
                    name: d.name.clone(),
                },
                _ => Action::Unknown {
                    name: d.name.clone(),
                    reason: format!("cannot auto-fix state {cur:?} → {desired:?}"),
                },
            };
        }
    }
    Action::Noop {
        reason: format!("already {}", d.desired),
    }
}

fn plan_sysctl(d: &Declaration) -> Action {
    match sysctl_get(&d.name) {
        Some(v) if v == d.desired => Action::Noop {
            reason: format!("already {v}"),
        },
        Some(_) => Action::SetSysctl {
            key: d.name.clone(),
            value: d.desired.clone(),
        },
        None => Action::Unknown {
            name: d.name.clone(),
            reason: "no /proc/sys entry".into(),
        },
    }
}

/// Render plan as text.
pub fn render_plan(plan: &Plan, decls: &[Declaration]) -> String {
    let mut out = String::new();
    for (d, a) in decls.iter().zip(plan.actions.iter()) {
        let cmd = a.command().map(|c| format!("   # {c}")).unwrap_or_default();
        out.push_str(&format!(
            "{:<8} {:<7} {:<40} {}{}\n",
            a.describe().split(' ').next().unwrap_or("?"),
            d.kind.as_str(),
            d.name,
            match a {
                Action::Noop { reason } => reason.clone(),
                Action::Unknown { reason, .. } => format!("? {reason}"),
                _ => a.describe(),
            },
            cmd
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_parse() {
        let t = "# comment\n[package.firefox]\ndesired = installed\n[service.ssh]\ndesired = enabled+active\n[sysctl.vm.swappiness]\ndesired = 10\n";
        let d = parse_manifest(t).unwrap();
        assert_eq!(d.len(), 3);
        assert_eq!(d[0].kind, ResourceKind::Package);
        assert_eq!(d[0].name, "firefox");
        assert_eq!(d[1].desired, "enabled+active");
        assert_eq!(d[2].kind, ResourceKind::Sysctl);
    }

    #[test]
    fn manifest_errors() {
        assert!(parse_manifest("desired = x\n").is_err()); // outside section
        assert!(parse_manifest("[bogus.x]\ndesired = y\n").is_err()); // bad kind
        assert!(parse_manifest("[package.]\ndesired = y\n").is_err()); // empty name
        assert!(parse_manifest("[package.a]\nfoo = bar\n").is_err()); // bad key
    }

    #[test]
    fn sysctl_probe() {
        // /proc/sys/vm/overcommit_memory exists on Linux
        if std::path::Path::new("/proc/sys/vm/overcommit_memory").exists() {
            let v = sysctl_get("vm.overcommit_memory");
            assert!(v.is_some());
        }
        assert_eq!(sysctl_get("nonexistent.key.xyz"), None);
    }

    #[test]
    fn plan_sysctl_diff() {
        let decls = vec![Declaration {
            kind: ResourceKind::Sysctl,
            name: "vm.overcommit_memory".into(),
            desired: "1".into(), // likely differs from live 0
        }];
        if std::path::Path::new("/proc/sys/vm/overcommit_memory").exists() {
            let p = plan(&decls);
            match &p.actions[0] {
                Action::SetSysctl { key, value } => {
                    assert_eq!(key, "vm.overcommit_memory");
                    assert_eq!(value, "1");
                }
                Action::Noop { .. } => {} // coincidentally already 1
                a => panic!("unexpected {a:?}"),
            }
        }
    }

    #[test]
    fn pkg_probe_smoke() {
        // whichever backend is detected, probe must not panic
        let _ = detect_pkg_backend();
        let _ = package_installed("definitely-not-a-real-pkg-xyz");
    }
}
