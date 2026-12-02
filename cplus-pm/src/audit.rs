//! Dependency policy & security advisory gate (`cpc pm audit` / `cpc pm check-policy`).
//!
//! Reads `[policy]` from `Cplus.toml` (or standalone `cplus-deny.toml`), walks
//! the resolved dependency graph on disk (offline), and checks:
//!   1. License allowlist (SPDX `OR` / `AND` expressions) & missing license gate.
//!   2. Remote dependency `Cplus.lock` coverage (`deny-unpinned-remote`).
//!   3. D9 version conflicts elevated to hard CI errors (`deny-version-conflicts`).
//!   4. Optional offline OSV-shaped JSON advisory database (`--advisory-db PATH`).

use crate::lockfile::Lockfile;
use crate::manifest::{Manifest, PolicyConfig, MANIFEST_NAME};
use crate::spec::DepSpec;
use crate::vendor::{self, InstallOptions};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditFinding {
    pub code: String,
    pub severity: String,
    pub package: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AuditReport {
    pub packages_checked: usize,
    pub findings: Vec<AuditFinding>,
}

impl AuditReport {
    pub fn has_errors(&self) -> bool {
        self.findings.iter().any(|f| f.severity == "error")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct OsvAdvisory {
    pub id: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub severity: String,
    #[serde(default)]
    pub affected: Vec<OsvAffected>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OsvAffected {
    pub package: OsvPackage,
    #[serde(default)]
    pub versions: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OsvPackage {
    pub name: String,
    #[serde(default)]
    pub repo: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StandalonePolicyFile {
    #[serde(default)]
    policy: PolicyConfig,
}

fn load_policy(project_dir: &Path, root_manifest: &Manifest) -> Result<PolicyConfig, String> {
    if let Some(p) = &root_manifest.policy {
        return Ok(p.clone());
    }
    let deny_path = project_dir.join("cplus-deny.toml");
    if deny_path.is_file() {
        let raw = fs::read_to_string(&deny_path)
            .map_err(|e| format!("failed reading {}: {e}", deny_path.display()))?;
        if let Ok(wrapped) = toml::from_str::<StandalonePolicyFile>(&raw) {
            return Ok(wrapped.policy);
        }
        return toml::from_str::<PolicyConfig>(&raw)
            .map_err(|e| format!("malformed {}: {e}", deny_path.display()));
    }
    Ok(PolicyConfig::default())
}

/// Evaluate whether an SPDX license expression satisfies `allow_licenses`.
/// Supports simple identifiers (`"MIT"`), `OR` alternatives (`"MIT OR Apache-2.0"`),
/// and `AND` conjunctions (`"MIT AND BSD-3-Clause"`).
pub fn spdx_allowed(expr: &str, allow_licenses: &[String]) -> bool {
    if allow_licenses.is_empty() {
        return true;
    }
    let cleaned = expr.replace(['(', ')'], " ");
    // Split on top-level ` OR `: any branch being satisfied is sufficient.
    for or_branch in cleaned.split(" OR ") {
        let all_and_ok = or_branch.split(" AND ").all(|atom| {
            let id = atom.trim();
            !id.is_empty()
                && allow_licenses
                    .iter()
                    .any(|allowed| allowed.eq_ignore_ascii_case(id))
        });
        if all_and_ok {
            return true;
        }
    }
    false
}

/// Run policy + advisory audit completely offline against materialized packages.
pub fn audit(
    project_dir: &Path,
    options: &InstallOptions,
    advisory_db_path: Option<&Path>,
) -> Result<AuditReport, String> {
    let root = Manifest::load_dir(project_dir).map_err(|e| e.to_string())?;
    let policy = load_policy(project_dir, &root)?;
    let lockfile = Lockfile::load_if_exists(project_dir)
        .map_err(|e| e.to_string())?
        .unwrap_or_default();

    let advisories: Vec<OsvAdvisory> = match advisory_db_path {
        Some(p) => {
            let raw = fs::read_to_string(p)
                .map_err(|e| format!("failed reading advisory DB {}: {e}", p.display()))?;
            serde_json::from_str(&raw)
                .map_err(|e| format!("malformed OSV advisory DB {}: {e}", p.display()))?
        }
        None => Vec::new(),
    };

    let mut report = AuditReport::default();

    // Check root package's own license if configured.
    check_license(&root.name, root.license.as_deref(), &policy, &mut report);

    // Walk materialized dependency graph offline (local vendor/, sibling, store).
    let mut visited: HashSet<String> = HashSet::new();
    let mut seen_specs: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut queue: VecDeque<(String, String, String)> = VecDeque::new();

    for (name, spec) in &root.deps {
        queue.push_back((name.clone(), spec.clone(), root.name.clone()));
    }

    while let Some((name, spec_str, declared_by)) = queue.pop_front() {
        // Check remote lockfile coverage if requested.
        let is_remote = matches!(DepSpec::parse(&spec_str), Ok(DepSpec::Pinned(_)));
        if policy.deny_unpinned_remote && is_remote && lockfile.find(&name).is_none() {
            report.findings.push(AuditFinding {
                code: "PM_UNPINNED_REMOTE".to_string(),
                severity: "error".to_string(),
                package: name.clone(),
                message: format!(
                    "remote dependency `{name}` ({spec_str}) has no entry in `Cplus.lock`"
                ),
            });
        }

        // Check D9 version conflicts across the dependency graph.
        if let Some((winner_spec, winner_by)) = seen_specs.get(&name) {
            if winner_spec != &spec_str && policy.deny_version_conflicts {
                report.findings.push(AuditFinding {
                    code: "PM_VERSION_CONFLICT".to_string(),
                    severity: "error".to_string(),
                    package: name.clone(),
                    message: format!(
                        "`{name}` pinned to `{winner_spec}` (via {winner_by}), but `{declared_by}` requested `{spec_str}`"
                    ),
                });
            }
            continue;
        }
        seen_specs.insert(name.clone(), (spec_str.clone(), declared_by.clone()));

        if !visited.insert(name.clone()) {
            continue;
        }

        let pkg_dir = vendor::locate_materialized(project_dir, &name, options);
        let Some(dir) = pkg_dir else {
            continue;
        };
        let Ok(sub) = Manifest::load(&dir.join(MANIFEST_NAME)) else {
            continue;
        };
        report.packages_checked += 1;

        check_license(&sub.name, sub.license.as_deref(), &policy, &mut report);

        // Match against offline OSV advisories.
        let repo_hint = match DepSpec::parse(&spec_str) {
            Ok(DepSpec::Pinned(p)) => Some(p.repo),
            _ => None,
        };
        for adv in &advisories {
            for aff in &adv.affected {
                if aff.package.name != sub.name {
                    continue;
                }
                if let Some(adv_repo) = &aff.package.repo {
                    if let Some(actual_repo) = &repo_hint {
                        if adv_repo != actual_repo {
                            continue;
                        }
                    }
                }
                if aff.versions.is_empty() || aff.versions.iter().any(|v| v == &sub.version) {
                    let sev = if adv.severity.is_empty() {
                        "error".to_string()
                    } else {
                        "error".to_string()
                    };
                    report.findings.push(AuditFinding {
                        code: adv.id.clone(),
                        severity: sev,
                        package: sub.name.clone(),
                        message: format!(
                            "{} affects {}@{}: {}",
                            adv.id, sub.name, sub.version, adv.summary
                        ),
                    });
                }
            }
        }

        for (child_name, child_spec) in &sub.deps {
            queue.push_back((child_name.clone(), child_spec.clone(), sub.name.clone()));
        }
    }

    report.packages_checked += 1; // include root
    Ok(report)
}

fn check_license(
    pkg_name: &str,
    license: Option<&str>,
    policy: &PolicyConfig,
    report: &mut AuditReport,
) {
    match license {
        None | Some("") => {
            if policy.deny_missing_license {
                report.findings.push(AuditFinding {
                    code: "PM_MISSING_LICENSE".to_string(),
                    severity: "error".to_string(),
                    package: pkg_name.to_string(),
                    message: format!("package `{pkg_name}` declares no `[package] license`"),
                });
            }
        }
        Some(expr) => {
            if !spdx_allowed(expr, &policy.allow_licenses) {
                report.findings.push(AuditFinding {
                    code: "PM_DENIED_LICENSE".to_string(),
                    severity: "error".to_string(),
                    package: pkg_name.to_string(),
                    message: format!(
                        "package `{pkg_name}` uses license `{expr}`, which is not permitted by `[policy] allow-licenses`"
                    ),
                });
            }
        }
    }
}

pub fn format_ndjson(report: &AuditReport) -> String {
    let mut out = String::new();
    for f in &report.findings {
        if let Ok(line) = serde_json::to_string(f) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    let summary = serde_json::json!({
        "type": "summary",
        "packages_checked": report.packages_checked,
        "findings": report.findings.len(),
        "ok": !report.has_errors(),
    });
    out.push_str(&summary.to_string());
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spdx_expression_evaluator_handles_single_or_and() {
        let allow = vec!["MIT".to_string(), "Apache-2.0".to_string()];
        assert!(spdx_allowed("MIT", &allow));
        assert!(spdx_allowed("MIT OR GPL-3.0", &allow));
        assert!(spdx_allowed("(MIT AND Apache-2.0)", &allow));
        assert!(!spdx_allowed("GPL-3.0", &allow));
        assert!(!spdx_allowed("MIT AND GPL-3.0", &allow));
    }
}
