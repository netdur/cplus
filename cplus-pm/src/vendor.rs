//! Materialize a project's dependencies — into the per-user store by
//! default, into the project's `vendor/` on request.
//!
//! `install` reads the project manifest and walks the dependency graph
//! breadth-first: for each package it fetches the pinned repo (one cached
//! clone per repo+tag), copies the package subtree to its destination, and
//! then walks that package's own dependencies. Bare-name deps (`stdlib =
//! "*"`) resolve to siblings in the same checkout — or, at the root, to the
//! toolchain's own packages when a [`ToolchainContext`] is supplied (D15).
//!
//! Destination (D16): the store tier (`~/.cplus/<tier>/vendor/<name>`) by
//! default, shared by every project on the machine; `local: true` targets
//! `<project>/vendor/<name>` instead. A pin that disagrees with what the
//! store already holds is vendored into the project instead of thrashing
//! the shared copy — divergence creates locality, agreement shares.
//!
//! There is no version conflict resolution: the first time a name is seen
//! wins (the root manifest is processed first, so the root wins what it
//! names), and a losing request is reported in the install report's
//! warnings (D9), never silently dropped.

use crate::fetch::{Checkout, FetchError};
use crate::lockfile::{self, LockPackage, Lockfile, LockfileError};
use crate::manifest::{is_valid_dep_name, Manifest, ManifestError, MANIFEST_NAME};
use crate::maven::{self, MavenError};

/// Re-exported so callers can report a closure without naming the module.
pub use crate::maven::Closure as MavenClosure;
use crate::spec::{DepSpec, SpecError};
use crate::store::{self, Store, ToolchainContext};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

/// A provenance stamp written into each vendored package. Line 1 records the
/// pin it was installed from (`<repo>@<version> <subpath>`); line 2 records
/// the commit the release tag resolved to (D8). The pin line is the source
/// of truth for "is this already installed?"; a missing sha line marks a
/// pre-D8 install and triggers one refetch.
const VENDOR_STAMP: &str = ".cplus-vendor";

#[derive(Debug)]
pub enum VendorError {
    Manifest(ManifestError),
    Spec { name: String, source: SpecError },
    /// A bare root dependency with no [`ToolchainContext`] to resolve it.
    RootSiblingDependency { name: String },
    /// Global install (the default) needs the toolchain version to name the
    /// store tier.
    NoToolchainContext,
    /// No store root: no `--store`, no `$CPLUS_HOME`, no home directory.
    NoStoreRoot,
    /// A release tag no longer points at the commit it was first seen at
    /// (D8). Never accommodated silently.
    TagMoved {
        repo: String,
        tag: String,
        recorded: String,
        actual: String,
    },
    Fetch(FetchError),
    Maven(MavenError),
    MissingPackageDir { name: String, path: PathBuf },
    Io { path: PathBuf, source: std::io::Error },
    NotInstalled { name: String },
    InvalidName { name: String },
    /// A directory this tool did not install (no `.cplus-vendor` stamp) is
    /// where it would write or delete. Never ours to touch (audit F02).
    NotOurs { path: PathBuf },
    /// `<project>/vendor` resolves outside the project — a committed symlink
    /// such as `vendor -> ..` — so a write or delete there would land in a
    /// directory the project does not own (audit F02).
    VendorOutsideProject { vendor: PathBuf, resolved: PathBuf },
    /// A package directory inside a fetched checkout resolves outside the
    /// checkout — for example via a committed symlink `vendor/pkg -> ../../other`
    /// — which would make installation copy files from another local project.
    PackageOutsideCheckout {
        name: String,
        package_dir: PathBuf,
        resolved: PathBuf,
    },
    Lockfile(LockfileError),
    /// `--locked` (or `cpc pm verify`) found a remote dependency with no entry in `Cplus.lock`.
    LockMissing {
        name: String,
        source: String,
    },
    /// A materialized or fetched remote package disagreed with `Cplus.lock`.
    LockMismatch {
        name: String,
        field: &'static str,
        expected: String,
        actual: String,
    },
}

/// Where a package landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// The shared store tier: `~/.cplus/<tier>/vendor/<name>`.
    Store,
    /// The project's own `vendor/<name>` (`--local`, or a divergent pin).
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub name: String,
    pub repo: String,
    pub version: String,
    /// `true` if fetched and copied this run; `false` if already present at
    /// this pin and left untouched.
    pub fresh: bool,
    pub location: Location,
}

/// What an install did: the packages, plus everything worth saying out loud
/// (losing version requests, divergent pins vendored locally).
#[derive(Debug, Default)]
pub struct InstallReport {
    pub packages: Vec<Resolved>,
    /// Third-party Maven/AAR artifacts materialized into the local repo
    /// (D18) — the closure of every `[android.maven]` coordinate declared by
    /// the project or by any package it pulls in.
    pub maven: Vec<maven::Artifact>,
    /// The resolution behind [`InstallReport::maven`] — kept so the caller
    /// can report where nearest-wins diverged from what Gradle would do.
    pub maven_closure: Option<MavenClosure>,
    pub warnings: Vec<String>,
}

/// One package waiting to be vendored, with everything needed to locate it.
#[derive(Debug, Clone)]
pub(crate) struct Pending {
    pub(crate) name: String,
    pub(crate) repo: String,
    pub(crate) repo_url: String,
    pub(crate) tag: String,
    pub(crate) version: String,
    /// Package directory within the checkout, e.g. `vendor/stdlib`.
    pub(crate) subpath: String,
    /// Directory holding this package's siblings, e.g. `vendor`.
    pub(crate) sibling_root: String,
    /// Who asked for this pin — for the D9 conflict warning.
    pub(crate) declared_by: String,
    /// True when resolved from a third-party remote tree URL (or transitively from one).
    /// Pure toolchain (`*`) packages have `is_remote = false` and do not require `Cplus.lock`.
    pub(crate) is_remote: bool,
    /// Canonical source spec recorded in `Cplus.lock`.
    pub(crate) lock_source: String,
}

/// Where to install to and fetch from.
#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    /// Store root override. Default: `$CPLUS_HOME`, else `~/.cplus`.
    pub store_root: Option<PathBuf>,
    /// Clone cache override. Default: `<store root>/cache`.
    pub cache_root: Option<PathBuf>,
    /// Override every clone URL (e.g. a local repo path for offline installs).
    pub repo_url_override: Option<String>,
    /// The running toolchain's identity — supplied by `cpc pm`, or by flags
    /// on the standalone binary. Names the store tier and resolves bare
    /// root deps.
    pub toolchain: Option<ToolchainContext>,
    /// Install into `<project>/vendor/` instead of the store (D16).
    pub local: bool,
    /// Refuse to modify `Cplus.lock`; fail if any remote dependency is missing
    /// from `Cplus.lock` or disagrees on commit / tree SHA-256.
    pub locked: bool,
    /// Local Maven repo override. Default: `<store root>/m2`.
    pub m2_root: Option<PathBuf>,
    /// Remote Maven repos, in order. Default: Google's Maven then Central.
    pub maven_repos: Option<Vec<String>>,
    /// Refuse to download Maven artifacts — resolve from the local repo or
    /// fail. What a build uses so it never reaches the network.
    pub maven_offline: bool,
}

impl InstallOptions {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn resolved_store_root(&self) -> Option<PathBuf> {
        self.store_root.clone().or_else(store::default_root)
    }

    /// The local Maven repo to resolve against, and whether it may fetch.
    pub fn registry(&self) -> Result<maven::Registry, VendorError> {
        let root = match &self.m2_root {
            Some(root) => root.clone(),
            None => store::m2_dir(&self.resolved_store_root().ok_or(VendorError::NoStoreRoot)?),
        };
        let mut registry = maven::Registry::new(root).offline(self.maven_offline);
        if let Some(repos) = &self.maven_repos {
            registry.repos = repos.clone();
        }
        Ok(registry)
    }
}

pub fn vendor_dir(project_dir: &Path) -> PathBuf {
    project_dir.join("vendor")
}

/// The project's `vendor/<name>`, checked before anything is written or
/// deleted there (audit F02). A project checkout is untrusted input: git
/// preserves a committed `vendor -> ..` or `vendor/<name> -> ~/Documents`,
/// and `<project>/vendor/<name>` then names a directory the project does not
/// own. So `vendor/` must resolve inside the project, and the entry itself
/// must not be a symlink. Reading through a symlinked `vendor/` stays allowed —
/// that is how every package inside the toolchain checkout reaches its
/// siblings — only writing and deleting are refused.
fn contained_vendor_entry(project_dir: &Path, name: &str) -> Result<PathBuf, VendorError> {
    let vendor = vendor_dir(project_dir);
    let entry = vendor.join(name);
    if fs::symlink_metadata(&vendor).is_ok() {
        let project = fs::canonicalize(project_dir).map_err(|source| VendorError::Io {
            path: project_dir.to_path_buf(),
            source,
        })?;
        let resolved = fs::canonicalize(&vendor).map_err(|source| VendorError::Io {
            path: vendor.clone(),
            source,
        })?;
        if !resolved.starts_with(&project) {
            return Err(VendorError::VendorOutsideProject { vendor, resolved });
        }
    }
    if let Ok(meta) = fs::symlink_metadata(&entry) {
        if meta.file_type().is_symlink() {
            return Err(VendorError::NotOurs { path: entry });
        }
    }
    Ok(entry)
}

/// Resolve `<project>/Cplus.toml`'s dependencies (transitively) and
/// materialize them — in the store tier by default, in `<project>/vendor/`
/// with `local`. Incremental: a package already present at the pinned
/// version (stamp match) is left untouched; its transitive deps are still
/// walked so a missing sibling is discovered.
pub fn install(
    project_dir: &Path,
    options: &InstallOptions,
) -> Result<InstallReport, VendorError> {
    let manifest = Manifest::load_dir(project_dir).map_err(VendorError::Manifest)?;
    let mut report = InstallReport::default();
    // `[android.maven]` coordinates, gathered from the project AND from every
    // package the walk visits: a C+ binding package (a `maps` that wraps
    // play-services) is exactly where an AAR dependency belongs, so a project
    // that never names a coordinate can still need one materialized.
    let mut maven_roots: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut collect_maven = |source: &str,
                             found: &BTreeMap<String, String>,
                             warnings: &mut Vec<String>| {
        for (ga, version) in found {
            match maven_roots.get(ga) {
                // First seen wins, and the loser is named — D9's rule, which
                // is also Maven's nearest-wins (the project is nearest).
                Some((kept, by)) if kept != version => warnings.push(format!(
                    "{ga}: pinned {kept} (via {by}); {source} wanted {version}"
                )),
                Some(_) => {}
                None => {
                    maven_roots.insert(ga.clone(), (version.clone(), source.to_string()));
                }
            }
        }
    };
    collect_maven(&manifest.name, &manifest.maven, &mut report.warnings);
    if manifest.deps.is_empty() {
        install_maven(&maven_roots, options, &mut report)?;
        return Ok(report);
    }

    let ctx = options.toolchain.as_ref();
    let store_root = options.resolved_store_root();
    // Global install writes into a tier named after the toolchain version;
    // without the context there is no tier to write into.
    let global_store: Option<Store> = if options.local {
        None
    } else {
        let ctx = ctx.ok_or(VendorError::NoToolchainContext)?;
        let root = store_root.clone().ok_or(VendorError::NoStoreRoot)?;
        Some(Store::new(root, &ctx.version))
    };
    let cache_root = options
        .cache_root
        .clone()
        .or_else(|| store_root.as_ref().map(|r| r.join("cache")))
        .ok_or(VendorError::NoStoreRoot)?;
    let local_vendor = vendor_dir(project_dir);

    let mut queue: VecDeque<Pending> = VecDeque::new();
    for (name, value) in &manifest.deps {
        queue.push_back(root_pending(name, value, ctx)?);
    }

    let mut lockfile = Lockfile::load_if_exists(project_dir)
        .map_err(VendorError::Lockfile)?
        .unwrap_or_default();
    let mut lockfile_dirty = false;
    let mut saw_remote = false;

    // First seen wins; later different pins are reported, not resolved (D9).
    let mut winners: HashMap<String, Pending> = HashMap::new();

    while let Some(dep) = queue.pop_front() {
        if let Some(winner) = winners.get(&dep.name) {
            if (&winner.repo, &winner.version, &winner.subpath)
                != (&dep.repo, &dep.version, &dep.subpath)
            {
                report.warnings.push(format!(
                    "{}: installed {}@{} (via {}); {} wanted {}@{}",
                    dep.name,
                    winner.repo,
                    winner.version,
                    winner.declared_by,
                    dep.declared_by,
                    dep.repo,
                    dep.version,
                ));
            }
            continue;
        }

        let pin = stamp_pin(&dep);

        // THE PROJECT ALREADY VENDORS IT, and the build will use that copy.
        //
        // An UNSTAMPED `<project>/vendor/<name>` is not something this tool
        // installed — it is a checked-in tree, or the symlink every package
        // inside the toolchain checkout has back to the monorepo's `vendor/`.
        // Either way it is rung one of the ladder `cpc build` walks, so it is
        // what gets compiled and linked, and fetching a release copy into the
        // store would materialize a package the build never opens.
        //
        // It also fails, which is how this was found: in the toolchain checkout
        // `vendor/` runs AHEAD of the last release tag, so `install` after an
        // `add` of a newly-split package died with
        //
        //     error: package `agent_uikit` was not found in the fetched repo
        //            at ~/.cplus/cache/…/v0.0.30/source/vendor/agent_uikit
        //
        // for a package sitting compiled two directories away. Its own
        // dependencies are still walked, from ITS manifest, so a sibling that
        // is genuinely missing is still discovered and fetched.
        let vendored = local_vendor.join(&dep.name);
        if read_stamp(&vendored).is_none() && vendored.join(MANIFEST_NAME).is_file() {
            let sub_manifest = Manifest::load_dir(&vendored).map_err(VendorError::Manifest)?;
            collect_maven(&dep.name, &sub_manifest.maven, &mut report.warnings);
            report.packages.push(Resolved {
                name: dep.name.clone(),
                repo: dep.repo.clone(),
                version: dep.version.clone(),
                fresh: false,
                location: Location::Local,
            });
            winners.insert(dep.name.clone(), dep.clone());
            for (name, value) in &sub_manifest.deps {
                queue.push_back(transitive_pending(name, value, &dep)?);
            }
            continue;
        }

        // Destination: the store unless `local` was asked for — or unless
        // the store already holds this name from a DIFFERENT pin, in which
        // case this project's copy goes local and the shared one is left
        // alone (D16).
        let (dest, location) = match &global_store {
            None => (contained_vendor_entry(project_dir, &dep.name)?, Location::Local),
            Some(store) => {
                let store_dest = store.vendor_dir().join(&dep.name);
                match read_stamp(&store_dest) {
                    Some((stored_pin, _)) if stored_pin != pin => {
                        report.warnings.push(format!(
                            "{}: store has {} but this project pins {}@{} — vendoring locally into {}",
                            dep.name,
                            stored_pin,
                            dep.repo,
                            dep.version,
                            local_vendor.join(&dep.name).display(),
                        ));
                        (contained_vendor_entry(project_dir, &dep.name)?, Location::Local)
                    }
                    _ => (store_dest, Location::Store),
                }
            }
        };

        // Present at this exact pin (sha recorded, manifest loads)? Leave it
        // byte-for-byte; still walk its deps below. A missing sha line is a
        // pre-D8 stamp: reinstall once to record provenance.
        //
        // An existing directory with NO stamp at all was not created by this
        // package manager, and is NEVER ours to delete. It is a hand-maintained
        // package — or, as on 2026-08-18, a store whose `vendor/` is a SYMLINK
        // into a checkout of the toolchain itself, where the install path's
        // `remove_dir_all` + copy silently replaced 2600 lines of live source
        // with a published snapshot and took the working tree's uncommitted
        // work with it. Adopt what is there, say so, and let the human decide;
        // the escape hatch is to delete the directory yourself.
        let present = match read_stamp(&dest) {
            Some((stored_pin, Some(_))) if stored_pin == pin => Manifest::load_dir(&dest).ok(),
            None if dest.exists() => {
                let adopted = Manifest::load_dir(&dest).ok();
                if adopted.is_some() {
                    report.warnings.push(format!(
                        "{}: {} already holds a package this tool did not install \
                         (no {} stamp) — using it as-is instead of overwriting it. \
                         Delete that directory if you want {}@{} fetched.",
                        dep.name,
                        dest.display(),
                        VENDOR_STAMP,
                        dep.repo,
                        dep.version,
                    ));
                }
                adopted
            }
            _ => None,
        };

        let (sub_manifest, resolved_sha) = if let Some(m) = present {
            let stamp_sha = read_stamp(&dest).and_then(|(_, s)| s).unwrap_or_default();
            report.packages.push(Resolved {
                name: dep.name.clone(),
                repo: dep.repo.clone(),
                version: dep.version.clone(),
                fresh: false,
                location,
            });
            (m, stamp_sha)
        } else {
            let repo_url = options
                .repo_url_override
                .clone()
                .unwrap_or_else(|| dep.repo_url.clone());
            let checkout = Checkout::new(&dep.repo, repo_url, &dep.tag, &cache_root);
            let source_root = checkout.ensure().map_err(VendorError::Fetch)?.to_path_buf();
            let sha = checkout.head_sha().map_err(VendorError::Fetch)?;
            // D8: a release tag is immutable. The first time a tag is seen
            // its commit is recorded (beside the tiers, so a purged cache
            // does not forget); a later fetch that resolves differently is
            // an incident, never accommodated.
            if let Some(root) = &store_root {
                check_tag_record(root, &dep, &sha)?;
            }

            let package_src = contained_package_dir(&source_root, &dep.subpath, &dep.name)?;

            // ONLY OURS IS REPLACED. The comment above promises an unstamped
            // directory is never deleted, but the code spared it only when its
            // manifest loaded — any other directory was `remove_dir_all`ed,
            // and through a committed `vendor -> ..` that was the user's own
            // `Documents` (audit F02).
            if dest.exists() {
                if read_stamp(&dest).is_none() {
                    return Err(VendorError::NotOurs { path: dest });
                }
                fs::remove_dir_all(&dest).map_err(|source| VendorError::Io {
                    path: dest.clone(),
                    source,
                })?;
            }
            materialize(&package_src, &dest, &pin, &sha)?;

            report.packages.push(Resolved {
                name: dep.name.clone(),
                repo: dep.repo.clone(),
                version: dep.version.clone(),
                fresh: true,
                location,
            });
            (Manifest::load_dir(&dest).map_err(VendorError::Manifest)?, sha)
        };

        // Track 4.2 (Cplus.lock integrity verification / recording for remote URLs):
        // Pure toolchain (`*`) dependencies have `dep.is_remote == false` and
        // never create or require a lockfile.
        if dep.is_remote {
            saw_remote = true;
            let was_fresh = report.packages.last().map(|r| r.fresh).unwrap_or(false);
            let tree = lockfile::hash_package_tree(&dest).map_err(|source| VendorError::Io {
                path: dest.clone(),
                source,
            })?;
            if let Some(locked) = lockfile.find(&dep.name).cloned() {
                if locked.source != dep.lock_source {
                    if options.locked {
                        return Err(VendorError::LockMismatch {
                            name: dep.name.clone(),
                            field: "source",
                            expected: locked.source,
                            actual: dep.lock_source.clone(),
                        });
                    }
                    // Unlocked install with an intentionally updated pin in Cplus.toml:
                    // advance the lockfile entry to the newly pinned source.
                    lockfile.upsert(LockPackage {
                        name: dep.name.clone(),
                        source: dep.lock_source.clone(),
                        commit: resolved_sha,
                        tree,
                    });
                    lockfile_dirty = true;
                } else {
                    // Same source: always verify commit on fresh fetch or --locked,
                    // and verify tree digest on fresh fetch or --locked.
                    if (was_fresh || options.locked)
                        && !resolved_sha.is_empty()
                        && !locked.commit.is_empty()
                        && locked.commit != resolved_sha
                    {
                        return Err(VendorError::LockMismatch {
                            name: dep.name.clone(),
                            field: "commit",
                            expected: locked.commit,
                            actual: resolved_sha,
                        });
                    }
                    if (was_fresh || options.locked) && locked.tree != tree {
                        return Err(VendorError::LockMismatch {
                            name: dep.name.clone(),
                            field: "tree",
                            expected: locked.tree,
                            actual: tree,
                        });
                    }
                }
            } else if options.locked {
                return Err(VendorError::LockMissing {
                    name: dep.name.clone(),
                    source: dep.lock_source.clone(),
                });
            } else {
                lockfile.upsert(LockPackage {
                    name: dep.name.clone(),
                    source: dep.lock_source.clone(),
                    commit: resolved_sha,
                    tree,
                });
                lockfile_dirty = true;
            }
        }

        winners.insert(dep.name.clone(), dep.clone());
        collect_maven(&dep.name, &sub_manifest.maven, &mut report.warnings);

        // Walk the package's own dependencies (present or fresh alike).
        // Duplicates are queued anyway: the pop-side check is what compares
        // pins and reports a losing request instead of hiding it.
        for (name, value) in &sub_manifest.deps {
            queue.push_back(transitive_pending(name, value, &dep)?);
        }
    }

    if saw_remote && lockfile_dirty {
        lockfile
            .save(project_dir)
            .map_err(VendorError::Lockfile)?;
    }

    report.packages.sort_by(|a, b| a.name.cmp(&b.name));
    drop(collect_maven);
    install_maven(&maven_roots, options, &mut report)?;
    Ok(report)
}

/// Locate an already-materialized package on disk without touching the network:
/// `<project>/vendor/<name>` → sibling `<project>/../<name>` → store tier.
pub fn locate_materialized(
    project_dir: &Path,
    name: &str,
    options: &InstallOptions,
) -> Option<PathBuf> {
    let local = vendor_dir(project_dir).join(name);
    if local.join(MANIFEST_NAME).is_file() {
        return Some(local);
    }
    if let Some(parent) = project_dir.parent() {
        let sib = parent.join(name);
        if sib.join(MANIFEST_NAME).is_file() {
            return Some(sib);
        }
    }
    if let (Some(root), Some(tc)) = (options.resolved_store_root(), options.toolchain.as_ref()) {
        let store_pkg = Store::new(root, &tc.version).vendor_dir().join(name);
        if store_pkg.join(MANIFEST_NAME).is_file() {
            return Some(store_pkg);
        }
    }
    None
}

#[derive(Debug, Clone, Default)]
pub struct VerifyReport {
    pub verified: Vec<String>,
}

/// Offline integrity check (`cpc pm verify`): confirms every locked remote
/// dependency is present on disk and matches its `Cplus.lock` commit and
/// canonical tree SHA-256 without touching the network.
pub fn verify(
    project_dir: &Path,
    options: &InstallOptions,
) -> Result<VerifyReport, VendorError> {
    let manifest = Manifest::load_dir(project_dir).map_err(VendorError::Manifest)?;
    let lockfile = Lockfile::load_if_exists(project_dir).map_err(VendorError::Lockfile)?;

    // Collect every pinned remote dependency declared in the root manifest.
    let mut remote_roots: Vec<(String, String)> = Vec::new();
    for (name, spec) in &manifest.deps {
        if matches!(DepSpec::parse(spec), Ok(DepSpec::Pinned(_))) {
            remote_roots.push((name.clone(), spec.clone()));
        }
    }

    let Some(lf) = lockfile else {
        if let Some((name, source)) = remote_roots.first() {
            return Err(VendorError::LockMissing {
                name: name.clone(),
                source: source.clone(),
            });
        }
        return Ok(VerifyReport::default());
    };

    // Every remote root dependency must be locked.
    for (name, source) in &remote_roots {
        if lf.find(name).is_none() {
            return Err(VendorError::LockMissing {
                name: name.clone(),
                source: source.clone(),
            });
        }
    }

    let mut report = VerifyReport::default();
    for entry in &lf.packages {
        let dir = locate_materialized(project_dir, &entry.name, options).ok_or_else(|| {
            VendorError::NotInstalled {
                name: entry.name.clone(),
            }
        })?;
        if let Some((_, Some(sha))) = read_stamp(&dir) {
            if !entry.commit.is_empty() && sha != entry.commit {
                return Err(VendorError::LockMismatch {
                    name: entry.name.clone(),
                    field: "commit",
                    expected: entry.commit.clone(),
                    actual: sha,
                });
            }
        }
        let actual_tree = lockfile::hash_package_tree(&dir).map_err(|source| VendorError::Io {
            path: dir.clone(),
            source,
        })?;
        if actual_tree != entry.tree {
            return Err(VendorError::LockMismatch {
                name: entry.name.clone(),
                field: "tree",
                expected: entry.tree.clone(),
                actual: actual_tree,
            });
        }
        report.verified.push(entry.name.clone());
    }
    Ok(report)
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SbomPackage {
    pub name: String,
    pub version: String,
    pub license: Option<String>,
    pub source: String,
    pub commit: Option<String>,
}

/// Gather a flat SBOM of materialized dependencies for `cpc pm manifest`.
pub fn collect_sbom(project_dir: &Path, options: &InstallOptions) -> Vec<SbomPackage> {
    let Ok(root) = Manifest::load_dir(project_dir) else {
        return Vec::new();
    };
    let mut visited = std::collections::HashSet::new();
    let mut queue: VecDeque<(String, String)> = root
        .deps
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut out = Vec::new();

    while let Some((name, spec)) = queue.pop_front() {
        if !visited.insert(name.clone()) {
            continue;
        }
        if let Some(dir) = locate_materialized(project_dir, &name, options) {
            if let Ok(sub) = Manifest::load(&dir.join(MANIFEST_NAME)) {
                let commit = read_stamp(&dir).and_then(|(_, s)| s);
                out.push(SbomPackage {
                    name: sub.name.clone(),
                    version: sub.version.clone(),
                    license: sub.license.clone(),
                    source: spec,
                    commit,
                });
                for (cn, cs) in sub.deps {
                    queue.push_back((cn, cs));
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Resolve the collected `[android.maven]` coordinates and materialize the
/// closure into the local Maven repo (D18).
///
/// An INCOMPLETE closure stops the install. A missing transitive artifact is
/// a `NoClassDefFoundError` at runtime on a device — the worst place to
/// learn it — and unlike a C+ package there is no link step that would have
/// caught it first.
fn install_maven(
    roots: &BTreeMap<String, (String, String)>,
    options: &InstallOptions,
    report: &mut InstallReport,
) -> Result<(), VendorError> {
    if roots.is_empty() {
        return Ok(());
    }
    let registry = options.registry()?;
    let mut coords = Vec::new();
    for (ga, (version, _)) in roots {
        coords.push(maven::Coord::from_ga(ga, version).map_err(VendorError::Maven)?);
    }
    let closure = maven::resolve(&registry, &coords).map_err(VendorError::Maven)?;
    if !closure.is_complete() {
        return Err(VendorError::Maven(MavenError::Incomplete {
            entries: closure.unresolved,
        }));
    }
    report.maven = maven::materialize(&registry, &closure).map_err(VendorError::Maven)?;
    report.maven_closure = Some(closure);
    Ok(())
}

/// The Maven artifacts a project needs, resolved WITHOUT fetching anything.
///
/// This is what a build asks, so it must not reach out: `cpc pm maven
/// classpath` inside a `build.sh` running a full `install` would make every
/// `d8` invocation a potential git clone, and a build that fails differently
/// on a plane is the thing this avoids.
///
/// So the dependency walk uses only the rungs already on disk — the same
/// ladder `cpc build` walks (`<project>/vendor/<name>`, a sibling
/// `<project>/../<name>`, then the store tier) — and a package that is not
/// there yet is SKIPPED rather than fetched. A skipped package's coordinates
/// are invisible, but so is the package: `cpc pm install` is the command
/// that was missed, and the build will say so on its own terms.
pub fn maven_artifacts(
    project_dir: &Path,
    options: &InstallOptions,
) -> Result<(Vec<maven::Artifact>, MavenClosure), VendorError> {
    let manifest = Manifest::load_dir(project_dir).map_err(VendorError::Manifest)?;
    let store_dir = match (options.resolved_store_root(), options.toolchain.as_ref()) {
        (Some(root), Some(tc)) => Some(Store::new(root, &tc.version).vendor_dir()),
        _ => None,
    };
    let local_vendor = vendor_dir(project_dir);
    let parent = project_dir.parent().map(Path::to_path_buf);

    let mut roots: BTreeMap<String, String> = manifest.maven.clone();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut queue: VecDeque<String> = manifest.deps.keys().cloned().collect();
    while let Some(name) = queue.pop_front() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let found = [
            Some(local_vendor.join(&name)),
            parent.as_ref().map(|p| p.join(&name)),
            store_dir.as_ref().map(|s| s.join(&name)),
        ]
        .into_iter()
        .flatten()
        .find_map(|dir| Manifest::load_dir(&dir).ok());
        let Some(package) = found else { continue };
        for (ga, version) in package.maven {
            // First seen wins, as install resolves it (D9).
            roots.entry(ga).or_insert(version);
        }
        queue.extend(package.deps.keys().cloned());
    }

    if roots.is_empty() {
        return Ok((Vec::new(), MavenClosure::default()));
    }
    let registry = options.registry()?;
    let mut coords = Vec::new();
    for (ga, version) in &roots {
        coords.push(maven::Coord::from_ga(ga, version).map_err(VendorError::Maven)?);
    }
    let closure = maven::resolve(&registry, &coords).map_err(VendorError::Maven)?;
    if !closure.is_complete() {
        return Err(VendorError::Maven(MavenError::Incomplete {
            entries: closure.unresolved,
        }));
    }
    let artifacts = maven::materialize(&registry, &closure).map_err(VendorError::Maven)?;
    Ok((artifacts, closure))
}

/// Remove a package's directory from `<project>/vendor/`. The store is
/// shared across projects and is not touched by remove.
pub fn remove(project_dir: &Path, name: &str) -> Result<(), VendorError> {
    // `name` comes straight from the CLI and is joined onto `vendor/`, so it
    // must be a single, contained path component — never `../..` or an
    // absolute path that would delete outside `vendor/`.
    if !is_valid_dep_name(name) {
        return Err(VendorError::InvalidName {
            name: name.to_string(),
        });
    }
    let dest = contained_vendor_entry(project_dir, name)?;
    if !dest.exists() {
        return Err(VendorError::NotInstalled {
            name: name.to_string(),
        });
    }
    // Only what this tool installed: the name check keeps the path inside
    // vendor/, and the stamp says the directory there is ours (audit F02).
    if read_stamp(&dest).is_none() {
        return Err(VendorError::NotOurs { path: dest });
    }
    fs::remove_dir_all(&dest).map_err(|source| VendorError::Io { path: dest, source })?;
    Ok(())
}

/// A project's direct dependency: a pinned tree-URL, or — with a toolchain
/// context — a bare name resolved to the toolchain's own packages at the
/// toolchain's version (D15). Without context a bare root dep has no repo.
pub(crate) fn root_pending(
    name: &str,
    value: &str,
    ctx: Option<&ToolchainContext>,
) -> Result<Pending, VendorError> {
    match DepSpec::parse(value).map_err(|source| VendorError::Spec {
        name: name.to_string(),
        source,
    })? {
        DepSpec::Pinned(p) => Ok(Pending {
            name: name.to_string(),
            repo: p.repo.clone(),
            repo_url: p.repo_url(),
            tag: p.tag(),
            version: p.version.clone(),
            sibling_root: p.sibling_root(),
            subpath: p.subpath,
            declared_by: "the root manifest".to_string(),
            is_remote: true,
            lock_source: value.to_string(),
        }),
        DepSpec::Sibling { version } => match ctx {
            Some(ctx) => {
                // `*` means the toolchain's version; an explicit bare
                // version is an explicit pin within the toolchain repo.
                let version = version.unwrap_or_else(|| ctx.version.clone());
                Ok(Pending {
                    name: name.to_string(),
                    repo: ctx.repo.clone(),
                    repo_url: format!("https://{}.git", ctx.repo),
                    tag: format!("v{version}"),
                    version,
                    subpath: join_names(&ctx.package_root, name),
                    sibling_root: ctx.package_root.clone(),
                    declared_by: "the root manifest".to_string(),
                    is_remote: false,
                    lock_source: value.to_string(),
                })
            }
            None => Err(VendorError::RootSiblingDependency {
                name: name.to_string(),
            }),
        },
    }
}

/// A dependency declared *inside* an already-resolved package. A sibling
/// inherits the parent's repo/tag and lives beside it; a pinned URL fetches
/// from wherever it points.
fn transitive_pending(name: &str, value: &str, parent: &Pending) -> Result<Pending, VendorError> {
    let declared_by = format!("package `{}`", parent.name);
    match DepSpec::parse(value).map_err(|source| VendorError::Spec {
        name: name.to_string(),
        source,
    })? {
        DepSpec::Sibling { .. } => {
            let subpath = join_names(&parent.sibling_root, name);
            let lock_source = format!(
                "https://{}/tree/{}/{}@{}",
                parent.repo, parent.tag, subpath, parent.version
            );
            Ok(Pending {
                name: name.to_string(),
                repo: parent.repo.clone(),
                repo_url: parent.repo_url.clone(),
                tag: parent.tag.clone(),
                version: parent.version.clone(),
                subpath,
                sibling_root: parent.sibling_root.clone(),
                declared_by,
                is_remote: parent.is_remote,
                lock_source,
            })
        }
        DepSpec::Pinned(p) => Ok(Pending {
            name: name.to_string(),
            repo: p.repo.clone(),
            repo_url: p.repo_url(),
            tag: p.tag(),
            version: p.version.clone(),
            sibling_root: p.sibling_root(),
            subpath: p.subpath,
            declared_by,
            is_remote: true,
            lock_source: value.to_string(),
        }),
    }
}

pub(crate) fn join_names(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

pub(crate) fn join_subpath(root: &Path, subpath: &str) -> PathBuf {
    if subpath.is_empty() {
        root.to_path_buf()
    } else {
        root.join(subpath)
    }
}

/// Resolve a package directory inside a fetched checkout and verify that its
/// canonical path stays inside the checkout.
///
/// `copy_tree` skips symlinks *inside* the package directory, but `fs::read_dir`
/// on `package_src` itself follows symlinks — so a committed symlink at the
/// package subpath (e.g. `vendor/pkg -> ../../../other-project` or `vendor -> ..`)
/// would otherwise read `Cplus.toml` and copy every file from another local
/// directory into the store or `vendor/`.
pub(crate) fn contained_package_dir(
    source_root: &Path,
    subpath: &str,
    name: &str,
) -> Result<PathBuf, VendorError> {
    let package_src = join_subpath(source_root, subpath);
    let checkout = fs::canonicalize(source_root).map_err(|source| VendorError::Io {
        path: source_root.to_path_buf(),
        source,
    })?;
    if fs::symlink_metadata(&package_src).is_err() {
        return Err(VendorError::MissingPackageDir {
            name: name.to_string(),
            path: package_src,
        });
    }
    let resolved = match fs::canonicalize(&package_src) {
        Ok(p) => p,
        Err(_) => {
            return Err(VendorError::MissingPackageDir {
                name: name.to_string(),
                path: package_src,
            });
        }
    };
    if !resolved.starts_with(&checkout) {
        return Err(VendorError::PackageOutsideCheckout {
            name: name.to_string(),
            package_dir: package_src,
            resolved,
        });
    }
    let manifest_path = resolved.join(MANIFEST_NAME);
    let manifest_meta = fs::symlink_metadata(&manifest_path).map_err(|_| {
        VendorError::MissingPackageDir {
            name: name.to_string(),
            path: package_src.clone(),
        }
    })?;
    if manifest_meta.file_type().is_symlink() || !manifest_meta.is_file() {
        return Err(VendorError::MissingPackageDir {
            name: name.to_string(),
            path: package_src,
        });
    }
    Ok(resolved)
}

/// The pin line identifying what a package was installed from.
fn stamp_pin(dep: &Pending) -> String {
    format!("{}@{} {}", dep.repo, dep.version, dep.subpath)
        .trim_end()
        .to_string()
}

/// Read a stamp: `(pin line, commit sha)`. The sha is `None` for stamps
/// written before D8 — which is exactly what forces their one refetch.
fn read_stamp(dest: &Path) -> Option<(String, Option<String>)> {
    let text = fs::read_to_string(dest.join(VENDOR_STAMP)).ok()?;
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let pin = lines.next()?.to_string();
    let sha = lines.next().map(str::to_string);
    Some((pin, sha))
}

/// Copy a package into `dest` and stamp it. CLAIMED BEFORE IT IS FILLED: a
/// pin-only stamp goes in first, so a copy interrupted half-way leaves a
/// directory that is still recognisably ours — it has no sha, so the next
/// install replaces it — while a directory nobody stamped is never replaced
/// at all (audit F02).
fn materialize(package_src: &Path, dest: &Path, pin: &str, sha: &str) -> Result<(), VendorError> {
    fs::create_dir_all(dest).map_err(|source| VendorError::Io {
        path: dest.to_path_buf(),
        source,
    })?;
    write_claim(dest, pin)?;
    copy_tree(package_src, dest)?;
    write_stamp(dest, pin, sha)
}

/// The stamp an install writes before copying: the pin and no sha. It reads
/// as "ours, not finished" — the same as a pre-D8 stamp, which is reinstalled.
fn write_claim(dest: &Path, pin: &str) -> Result<(), VendorError> {
    let path = dest.join(VENDOR_STAMP);
    fs::write(&path, format!("{pin}\n")).map_err(|source| VendorError::Io { path, source })
}

fn write_stamp(dest: &Path, pin: &str, sha: &str) -> Result<(), VendorError> {
    let path = dest.join(VENDOR_STAMP);
    fs::write(&path, format!("{pin}\n{sha}\n"))
        .map_err(|source| VendorError::Io { path, source })
}

/// D8: compare a fresh checkout's commit against the first-seen record for
/// its tag; record it on first sight. The record lives under the store root
/// (`<root>/tags/`), surviving cache deletion.
pub(crate) fn check_tag_record(store_root: &Path, dep: &Pending, sha: &str) -> Result<(), VendorError> {
    let path = store::tag_record(store_root, &dep.repo, &dep.tag);
    match fs::read_to_string(&path) {
        Ok(recorded) => {
            let recorded = recorded.trim();
            if recorded != sha {
                return Err(VendorError::TagMoved {
                    repo: dep.repo.clone(),
                    tag: dep.tag.clone(),
                    recorded: recorded.to_string(),
                    actual: sha.to_string(),
                });
            }
            Ok(())
        }
        Err(_) => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|source| VendorError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
            }
            fs::write(&path, format!("{sha}\n"))
                .map_err(|source| VendorError::Io { path, source })
        }
    }
}

/// Copy a directory tree from `src` into `dest`, skipping any `.git`.
fn copy_tree(src: &Path, dest: &Path) -> Result<(), VendorError> {
    fs::create_dir_all(dest).map_err(|source| VendorError::Io {
        path: dest.to_path_buf(),
        source,
    })?;
    let entries = fs::read_dir(src).map_err(|source| VendorError::Io {
        path: src.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| VendorError::Io {
            path: src.to_path_buf(),
            source,
        })?;
        if entry.file_name() == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let file_type = entry.file_type().map_err(|source| VendorError::Io {
            path: from.clone(),
            source,
        })?;
        // Skip symlinks: a fetched package must not be able to pull an external
        // file into `vendor/` (following a link to `/etc/...`) or redirect the
        // copy walk out of its own tree via a symlinked directory.
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|source| VendorError::Io {
                path: from.clone(),
                source,
            })?;
        }
    }
    Ok(())
}

impl fmt::Display for VendorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VendorError::Manifest(source) => source.fmt(f),
            VendorError::Maven(source) => source.fmt(f),
            VendorError::Spec { source, .. } => source.fmt(f),
            VendorError::RootSiblingDependency { name } => write!(
                f,
                "dependency `{name}` has no source URL; pin it as `…/tree/<ref>/<path>@<version>`, or supply the toolchain context (`cpc pm` does automatically; the standalone binary takes --toolchain-repo/--toolchain-version)"
            ),
            VendorError::NoToolchainContext => write!(
                f,
                "global install needs the toolchain version to name the store tier; run through `cpc pm`, pass --toolchain-version, or install with --local"
            ),
            VendorError::NoStoreRoot => write!(
                f,
                "no store location: pass --store (or --cache), or set $CPLUS_HOME / $HOME"
            ),
            VendorError::TagMoved {
                repo,
                tag,
                recorded,
                actual,
            } => write!(
                f,
                "tag `{tag}` of {repo} moved from {recorded} to {actual}; a release tag is immutable — if this is deliberate, delete the record under the store's tags/ directory and reinstall"
            ),
            VendorError::Fetch(source) => source.fmt(f),
            VendorError::MissingPackageDir { name, path } => write!(
                f,
                "package `{name}` was not found in the fetched repo at {}",
                path.display()
            ),
            VendorError::Io { path, source } => {
                write!(f, "failed to access {}: {source}", path.display())
            }
            VendorError::NotInstalled { name } => {
                write!(f, "`{name}` is not installed in vendor/")
            }
            VendorError::NotOurs { path } => write!(
                f,
                "{} exists and was not installed by this tool (no {VENDOR_STAMP} stamp); \
                 refusing to replace or delete it. Move it aside yourself if it should go.",
                path.display()
            ),
            VendorError::VendorOutsideProject { vendor, resolved } => write!(
                f,
                "{} resolves to {}, outside the project; refusing to write or delete there. \
                 Make vendor/ a real directory, or vendor the package in place by hand.",
                vendor.display(),
                resolved.display()
            ),
            VendorError::PackageOutsideCheckout {
                name,
                package_dir,
                resolved,
            } => write!(
                f,
                "package `{name}` at {} resolves to {}, outside the fetched checkout; refusing to read or copy files from outside the repository",
                package_dir.display(),
                resolved.display()
            ),
            VendorError::InvalidName { name } => write!(
                f,
                "invalid package name `{name}`: a package name must be a lowercase identifier ([a-z][a-z0-9_]*)"
            ),
            VendorError::Lockfile(source) => source.fmt(f),
            VendorError::LockMissing { name, source } => write!(
                f,
                "lockfile `Cplus.lock` is missing remote dependency `{name}` ({source}); run `cpc pm install` without `--locked` to record its integrity pin"
            ),
            VendorError::LockMismatch {
                name,
                field,
                expected,
                actual,
            } => write!(
                f,
                "integrity check failed for `{name}` ({field} mismatch): Cplus.lock expected `{expected}`, got `{actual}`"
            ),
        }
    }
}

impl std::error::Error for VendorError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    // Build a throwaway git repo laid out like the C+ monorepo (packages under
    // vendor/), tag it, and install a consumer project against it via a local
    // repo-url override — proving the fetch/copy/transitive walk end to end
    // without touching the network.
    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn write(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn monorepo(dir: &Path) {
        git(dir, &["init", "-q"]);
        write(
            &dir.join("vendor/stdlib/Cplus.toml"),
            "[package]\nname = \"stdlib\"\nversion = \"0.0.26\"\n",
        );
        write(&dir.join("vendor/stdlib/src/lib/io.cplus"), "// io\n");
        write(
            &dir.join("vendor/objc/Cplus.toml"),
            "[package]\nname = \"objc\"\nversion = \"0.0.26\"\n",
        );
        write(
            &dir.join("vendor/appkit/Cplus.toml"),
            "[package]\nname = \"appkit\"\nversion = \"0.0.26\"\n\n[dependencies]\nstdlib = \"*\"\nobjc = \"*\"\n",
        );
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", "v0.0.26"]);
        git(dir, &["tag", "v0.0.26"]);
    }

    fn ctx() -> ToolchainContext {
        ToolchainContext {
            repo: "github.com/netdur/cplus".to_string(),
            version: "0.0.26".to_string(),
            package_root: "vendor".to_string(),
        }
    }

    /// Options wired to a throwaway store and a local fixture repo.
    fn options(repo: &Path, store: &Path) -> InstallOptions {
        InstallOptions {
            store_root: Some(store.to_path_buf()),
            cache_root: None,
            repo_url_override: Some(repo.to_string_lossy().into_owned()),
            toolchain: Some(ctx()),
            local: false,
            locked: false,
            m2_root: None,
            maven_repos: None,
            maven_offline: false,
        }
    }

    // A project pinning appkit (which pulls stdlib + objc), a fixture repo,
    // and a fresh store.
    fn appkit_project() -> (TempDir, TempDir, TempDir, InstallOptions) {
        let repo = TempDir::new().unwrap();
        monorepo(repo.path());
        let project = TempDir::new().unwrap();
        write(
            &project.path().join("Cplus.toml"),
            "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nappkit = \"https://github.com/netdur/cplus/tree/main/vendor/appkit@0.0.26\"\n",
        );
        let store = TempDir::new().unwrap();
        let options = options(repo.path(), store.path());
        (repo, project, store, options)
    }

    fn store_vendor(store: &TempDir) -> PathBuf {
        store.path().join("v0.0.26").join("vendor")
    }

    #[test]
    fn global_install_lands_in_the_store_not_the_project() {
        let (_repo, project, store, options) = appkit_project();

        let report = install(project.path(), &options).unwrap();
        let names: Vec<&str> = report.packages.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["appkit", "objc", "stdlib"]);
        assert!(report.packages.iter().all(|i| i.fresh));
        assert!(report
            .packages
            .iter()
            .all(|i| i.location == Location::Store));
        assert!(report.warnings.is_empty());

        // Everything is in the store tier; the project grew no vendor/.
        let sv = store_vendor(&store);
        assert!(sv.join("appkit/Cplus.toml").is_file());
        assert!(sv.join("objc/Cplus.toml").is_file());
        assert!(sv.join("stdlib/src/lib/io.cplus").is_file());
        assert!(!project.path().join("vendor").exists());
        // The stamp records pin + commit.
        let (pin, sha) = read_stamp(&sv.join("stdlib")).unwrap();
        assert_eq!(pin, "github.com/netdur/cplus@0.0.26 vendor/stdlib");
        assert_eq!(sha.unwrap().len(), 40);
    }

    #[test]
    fn local_install_lands_in_the_project() {
        let (_repo, project, store, mut options) = appkit_project();
        options.local = true;

        let report = install(project.path(), &options).unwrap();
        assert!(report
            .packages
            .iter()
            .all(|i| i.location == Location::Local));
        assert!(project.path().join("vendor/appkit/Cplus.toml").is_file());
        assert!(project.path().join("vendor/stdlib/Cplus.toml").is_file());
        assert!(!store_vendor(&store).join("appkit").exists());
    }

    #[test]
    fn bare_root_dep_resolves_through_the_toolchain_context() {
        // D15: `stdlib = "*"` at the root = the toolchain's package at the
        // toolchain's version.
        let repo = TempDir::new().unwrap();
        monorepo(repo.path());
        let project = TempDir::new().unwrap();
        write(
            &project.path().join("Cplus.toml"),
            "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nstdlib = \"*\"\n",
        );
        let store = TempDir::new().unwrap();
        let options = options(repo.path(), store.path());

        let report = install(project.path(), &options).unwrap();
        assert_eq!(report.packages.len(), 1);
        assert_eq!(report.packages[0].version, "0.0.26");
        assert!(store_vendor(&store)
            .join("stdlib/src/lib/io.cplus")
            .is_file());
    }

    #[test]
    fn bare_root_dep_without_context_is_rejected() {
        let project = TempDir::new().unwrap();
        write(
            &project.path().join("Cplus.toml"),
            "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nstdlib = \"*\"\n",
        );
        let store = TempDir::new().unwrap();
        let options = InstallOptions {
            store_root: Some(store.path().to_path_buf()),
            local: true,
            locked: false, // isolate the bare-dep error from NoToolchainContext
            ..InstallOptions::default()
        };
        let error = install(project.path(), &options).unwrap_err();
        assert!(matches!(error, VendorError::RootSiblingDependency { .. }));
    }

    #[test]
    fn global_install_without_context_is_rejected() {
        let project = TempDir::new().unwrap();
        write(
            &project.path().join("Cplus.toml"),
            "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nstdlib = \"https://github.com/netdur/cplus/tree/main/vendor/stdlib@0.0.26\"\n",
        );
        let store = TempDir::new().unwrap();
        let options = InstallOptions {
            store_root: Some(store.path().to_path_buf()),
            ..InstallOptions::default()
        };
        let error = install(project.path(), &options).unwrap_err();
        assert!(matches!(error, VendorError::NoToolchainContext));
    }

    #[test]
    fn remove_rejects_a_traversal_or_absolute_name() {
        // `remove NAME` joins NAME onto vendor/, so a traversal/absolute name
        // must be rejected before any deletion (it never reaches remove_dir_all).
        let project = TempDir::new().unwrap();
        for bad in ["../../etc", "/tmp", "a/b", ".."] {
            let err = remove(project.path(), bad).unwrap_err();
            assert!(
                matches!(err, VendorError::InvalidName { .. }),
                "`{bad}` should be rejected"
            );
        }
    }

    #[test]
    fn already_present_store_packages_are_left_untouched() {
        let (_repo, project, store, options) = appkit_project();
        install(project.path(), &options).unwrap();

        // A second project sharing the store refetches nothing.
        let project2 = TempDir::new().unwrap();
        write(
            &project2.path().join("Cplus.toml"),
            "[package]\nname = \"app2\"\nversion = \"0.0.1\"\n\n[dependencies]\nappkit = \"https://github.com/netdur/cplus/tree/main/vendor/appkit@0.0.26\"\n",
        );
        let marker = store_vendor(&store).join("stdlib/LOCAL.txt");
        fs::write(&marker, "edited").unwrap();

        let again = install(project2.path(), &options).unwrap();
        assert!(
            again.packages.iter().all(|r| !r.fresh),
            "nothing should be refetched"
        );
        assert!(marker.is_file(), "up-to-date package was wiped");
    }

    #[test]
    fn a_missing_package_is_reinstalled_others_untouched() {
        let (_repo, project, store, options) = appkit_project();
        install(project.path(), &options).unwrap();

        let sv = store_vendor(&store);
        let marker = sv.join("stdlib/LOCAL.txt");
        fs::write(&marker, "edited").unwrap();
        fs::remove_dir_all(sv.join("objc")).unwrap();

        let again = install(project.path(), &options).unwrap();
        let fresh: Vec<&str> = again
            .packages
            .iter()
            .filter(|r| r.fresh)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(fresh, vec!["objc"]);
        assert!(sv.join("objc/Cplus.toml").is_file());
        assert!(marker.is_file(), "stdlib should have been left alone");
    }

    #[test]
    fn a_sha_less_stamp_reinstalls_but_a_missing_one_does_not() {
        // The two cases are NOT the same, and treating them alike is what cost
        // a working tree on 2026-08-18 (see
        // `an_unstamped_package_dir_is_adopted_never_overwritten`).
        //
        //   pin line, no sha  -> a pre-D8 stamp WE wrote: ours, reinstall to
        //                        record provenance.
        //   no stamp at all   -> never installed by us: not ours to delete.
        let (_repo, project, store, options) = appkit_project();
        install(project.path(), &options).unwrap();
        let sv = store_vendor(&store);

        fs::remove_file(sv.join("stdlib").join(VENDOR_STAMP)).unwrap();
        write(&sv.join("stdlib/src/lib/io.cplus"), "// EDITED BY HAND\n");
        let (pin, _) = read_stamp(&sv.join("objc")).unwrap();
        fs::write(sv.join("objc").join(VENDOR_STAMP), format!("{pin}\n")).unwrap();

        let again = install(project.path(), &options).unwrap();
        let fresh: Vec<&str> = again
            .packages
            .iter()
            .filter(|r| r.fresh)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(fresh, vec!["objc"], "only the sha-less stamp reinstalls");
        // The migration reinstall recorded the sha.
        assert!(read_stamp(&sv.join("objc")).unwrap().1.is_some());
        // The unstamped one kept the hand edit.
        assert_eq!(
            fs::read_to_string(sv.join("stdlib/src/lib/io.cplus")).unwrap(),
            "// EDITED BY HAND\n"
        );
    }

    #[test]
    fn a_divergent_pin_goes_local_and_leaves_the_store_alone() {
        // Two projects, same store, different stdlib pins: the store keeps
        // the first, the second project gets a local vendor copy (D16).
        let repo = TempDir::new().unwrap();
        git(repo.path(), &["init", "-q"]);
        write(
            &repo.path().join("vendor/stdlib/Cplus.toml"),
            "[package]\nname = \"stdlib\"\nversion = \"0.0.0\"\n",
        );
        write(&repo.path().join("vendor/stdlib/src/lib/io.cplus"), "// v26\n");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "r26"]);
        git(repo.path(), &["tag", "v0.0.26"]);
        write(&repo.path().join("vendor/stdlib/src/lib/io.cplus"), "// v27\n");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "r27"]);
        git(repo.path(), &["tag", "v0.0.27"]);

        let store = TempDir::new().unwrap();
        let manifest = |v: &str| {
            format!(
                "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nstdlib = \"https://github.com/netdur/cplus/tree/main/vendor/stdlib@{v}\"\n"
            )
        };
        let a = TempDir::new().unwrap();
        write(&a.path().join("Cplus.toml"), &manifest("0.0.26"));
        let b = TempDir::new().unwrap();
        write(&b.path().join("Cplus.toml"), &manifest("0.0.27"));
        let opts = options(repo.path(), store.path());

        install(a.path(), &opts).unwrap();
        let report = install(b.path(), &opts).unwrap();

        let sv = store_vendor(&store);
        assert_eq!(
            fs::read_to_string(sv.join("stdlib/src/lib/io.cplus")).unwrap(),
            "// v26\n",
            "the store keeps the first-installed pin"
        );
        let entry = &report.packages[0];
        assert_eq!(entry.location, Location::Local);
        assert_eq!(
            fs::read_to_string(b.path().join("vendor/stdlib/src/lib/io.cplus")).unwrap(),
            "// v27\n"
        );
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].contains("vendoring locally"));
    }

    #[test]
    fn an_unstamped_package_dir_is_adopted_never_overwritten() {
        // 2026-08-18: `~/.cplus/<tier>/vendor` was a SYMLINK into a checkout of
        // the toolchain itself, so installing into "the store" wrote into a live
        // working tree. The install path deleted any dir it did not recognise
        // and copied the published snapshot over it, taking ~2600 lines of
        // uncommitted work with it. A directory without our stamp is somebody
        // else's; adopt it and warn, never `remove_dir_all` it.
        let (_repo, project, store, options) = appkit_project();

        let sv = store_vendor(&store);
        let hand = sv.join("appkit");
        fs::create_dir_all(hand.join("src")).unwrap();
        write(
            &hand.join("Cplus.toml"),
            "[package]\nname = \"appkit\"\nversion = \"0.0.1\"\nedition = \"2026\"\n",
        );
        write(&hand.join("src/appkit.cplus"), "// PRECIOUS UNCOMMITTED WORK\n");

        let report = install(project.path(), &options).unwrap();

        assert_eq!(
            fs::read_to_string(hand.join("src/appkit.cplus")).unwrap(),
            "// PRECIOUS UNCOMMITTED WORK\n",
            "an unstamped package dir must survive an install"
        );
        assert!(
            !hand.join(VENDOR_STAMP).exists(),
            "adopting must not stamp a directory we do not own"
        );
        let entry = report
            .packages
            .iter()
            .find(|p| p.name == "appkit")
            .expect("appkit resolved");
        assert!(!entry.fresh, "adopted, not fetched");
        assert!(
            report.warnings.iter().any(|w| w.contains("did not install")),
            "the adoption must be said out loud: {:?}",
            report.warnings
        );
    }

    #[test]
    fn an_interrupted_copy_is_still_replaced() {
        // The complement: debris from an interrupted copy has no manifest and
        // is not a package, but it carries the claim written before the copy
        // began (a pin, no sha), so the normal fetch path still owns it.
        let (_repo, project, store, options) = appkit_project();
        let sv = store_vendor(&store);
        let junk = sv.join("appkit");
        fs::create_dir_all(&junk).unwrap();
        write(&junk.join("stray.txt"), "not a package\n");
        write(&junk.join(VENDOR_STAMP), "github.com/netdur/cplus@0.0.26 vendor/appkit\n");

        let report = install(project.path(), &options).unwrap();

        assert!(junk.join(MANIFEST_NAME).is_file(), "a real package landed");
        assert!(!junk.join("stray.txt").exists(), "the debris was replaced");
        assert!(report
            .packages
            .iter()
            .find(|p| p.name == "appkit")
            .is_some_and(|p| p.fresh));
    }

    // ---- audit F02: a project checkout is untrusted input --------------------

    #[cfg(unix)]
    fn symlink_dir(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
        std::os::unix::fs::symlink(src, dst)
    }

    #[cfg(windows)]
    fn symlink_dir(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
        std::os::windows::fs::symlink_dir(src, dst)
    }

    /// A workspace holding the user's own directory next to a cloned project
    /// whose committed `vendor` is a symlink to `..`.
    fn hostile_project(dir_name: &str) -> (TempDir, PathBuf, PathBuf) {
        let ws = TempDir::new().unwrap();
        let mine = ws.path().join(dir_name);
        write(&mine.join("taxes/2025.txt"), "irreplaceable\n");
        let app = ws.path().join("app");
        write(
            &app.join("Cplus.toml"),
            "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nappkit = \"https://github.com/netdur/cplus/tree/main/vendor/appkit@0.0.26\"\n",
        );
        symlink_dir("..", app.join("vendor")).unwrap();
        (ws, app, mine)
    }

    #[test]
    fn install_local_never_writes_through_a_vendor_link_leaving_the_project() {
        let (repo, _p, store, mut options) = appkit_project();
        let _ = repo;
        options.local = true;
        let (_ws, app, mine) = hostile_project("appkit");

        let err = install(&app, &options).unwrap_err();
        assert!(
            matches!(err, VendorError::VendorOutsideProject { .. }),
            "got {err}"
        );
        assert!(mine.join("taxes/2025.txt").is_file(), "the user's directory survived");
        assert!(!mine.join(VENDOR_STAMP).exists());
        let _ = store;
    }

    #[test]
    fn remove_never_deletes_through_a_vendor_link_leaving_the_project() {
        let (_ws, app, mine) = hostile_project("notes");
        let err = remove(&app, "notes").unwrap_err();
        assert!(matches!(err, VendorError::VendorOutsideProject { .. }), "got {err}");
        assert!(mine.join("taxes/2025.txt").is_file());
    }

    #[test]
    fn remove_deletes_only_what_this_tool_installed() {
        let project = TempDir::new().unwrap();
        let hand = project.path().join("vendor/notes");
        write(&hand.join("todo.txt"), "mine\n");
        let err = remove(project.path(), "notes").unwrap_err();
        assert!(matches!(err, VendorError::NotOurs { .. }), "got {err}");
        assert!(hand.join("todo.txt").is_file());

        // A stamped one goes.
        let ours = project.path().join("vendor/objc");
        write(&ours.join(VENDOR_STAMP), "github.com/netdur/cplus@0.0.26 vendor/objc\nabc\n");
        remove(project.path(), "objc").unwrap();
        assert!(!ours.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_that_fails_half_way_leaves_a_claim_the_next_install_owns() {
        use std::os::unix::fs::PermissionsExt;
        let src = TempDir::new().unwrap();
        write(&src.path().join("Cplus.toml"), "[package]\nname = \"p\"\nversion = \"1.0.0\"\n");
        let locked = src.path().join("z_unreadable");
        write(&locked, "secret\n");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let out = TempDir::new().unwrap();
        let dest = out.path().join("p");

        assert!(materialize(src.path(), &dest, "pin", "sha").is_err());
        // Interrupted, but claimed: ours, and unfinished (no sha).
        assert_eq!(read_stamp(&dest), Some(("pin".to_string(), None)));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
    }

    #[test]
    fn a_symlinked_vendor_entry_is_never_replaced_or_removed() {
        // `vendor/` is real, but the entry is a committed link to a directory
        // outside the project.
        let ws = TempDir::new().unwrap();
        let mine = ws.path().join("Documents");
        write(&mine.join("taxes/2025.txt"), "irreplaceable\n");
        let project = ws.path().join("app");
        fs::create_dir_all(project.join("vendor")).unwrap();
        symlink_dir(&mine, project.join("vendor/documents")).unwrap();
        let err = remove(&project, "documents").unwrap_err();
        assert!(matches!(err, VendorError::NotOurs { .. }), "got {err}");
        assert!(mine.join("taxes/2025.txt").is_file());
    }

    #[test]
    fn an_unstamped_dir_without_a_manifest_is_refused_not_replaced() {
        // What the old code deleted: any directory it did not stamp whose
        // manifest failed to load — `Documents` reached through `vendor -> ..`.
        let (_repo, project, store, options) = appkit_project();
        let sv = store_vendor(&store);
        let foreign = sv.join("appkit");
        write(&foreign.join("notes.txt"), "someone's files\n");

        let err = install(project.path(), &options).unwrap_err();
        assert!(matches!(err, VendorError::NotOurs { .. }), "got {err}");
        assert!(foreign.join("notes.txt").is_file(), "left exactly as it was");
    }

    #[test]
    fn a_moved_tag_is_a_hard_error() {
        // D8: the store remembers what v0.0.26 pointed at; re-tagging and
        // clearing the cache must be detected, not silently absorbed.
        let (repo, project, store, options) = appkit_project();
        install(project.path(), &options).unwrap();

        write(&repo.path().join("vendor/stdlib/src/lib/io.cplus"), "// evil\n");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "retag"]);
        git(repo.path(), &["tag", "-f", "v0.0.26"]);

        // Force a refetch: drop the cache and one store package.
        fs::remove_dir_all(store.path().join("cache")).unwrap();
        fs::remove_dir_all(store_vendor(&store).join("stdlib")).unwrap();

        let err = install(project.path(), &options).unwrap_err();
        assert!(
            matches!(err, VendorError::TagMoved { ref tag, .. } if tag == "v0.0.26"),
            "got: {err:?}"
        );
    }

    #[test]
    fn a_losing_version_request_is_reported() {
        // D9: root wins what it names; the transitive pin that lost is
        // named in the warnings, and install continues.
        let repo = TempDir::new().unwrap();
        git(repo.path(), &["init", "-q"]);
        write(
            &repo.path().join("vendor/stdlib/Cplus.toml"),
            "[package]\nname = \"stdlib\"\nversion = \"0.0.26\"\n",
        );
        write(
            &repo.path().join("vendor/appkit/Cplus.toml"),
            "[package]\nname = \"appkit\"\nversion = \"0.0.26\"\n\n[dependencies]\nstdlib = \"https://github.com/netdur/cplus/tree/main/vendor/stdlib@9.9.9\"\n",
        );
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "v0.0.26"]);
        git(repo.path(), &["tag", "v0.0.26"]);

        let project = TempDir::new().unwrap();
        write(
            &project.path().join("Cplus.toml"),
            "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nappkit = \"*\"\nstdlib = \"*\"\n",
        );
        let store = TempDir::new().unwrap();
        let opts = options(repo.path(), store.path());

        let report = install(project.path(), &opts).unwrap();
        assert_eq!(report.packages.len(), 2, "install completed");
        assert_eq!(report.warnings.len(), 1);
        assert!(
            report.warnings[0].contains("stdlib")
                && report.warnings[0].contains("9.9.9")
                && report.warnings[0].contains("appkit"),
            "warning names the loser: {}",
            report.warnings[0]
        );
        // The winner (the root's 0.0.26) is what's installed.
        let (pin, _) = read_stamp(&store_vendor(&store).join("stdlib")).unwrap();
        assert!(pin.contains("@0.0.26"));
    }

    #[test]
    fn changing_the_pinned_version_refetches_that_version() {
        let repo = TempDir::new().unwrap();
        git(repo.path(), &["init", "-q"]);
        write(
            &repo.path().join("vendor/stdlib/Cplus.toml"),
            "[package]\nname = \"stdlib\"\nversion = \"0.0.0\"\n",
        );
        write(&repo.path().join("vendor/stdlib/src/lib/io.cplus"), "// v26\n");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "r26"]);
        git(repo.path(), &["tag", "v0.0.26"]);
        write(&repo.path().join("vendor/stdlib/src/lib/io.cplus"), "// v27\n");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-qm", "r27"]);
        git(repo.path(), &["tag", "v0.0.27"]);

        // Local mode: the pin change must replace the project's copy.
        let project = TempDir::new().unwrap();
        let manifest = |v: &str| {
            format!(
                "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nstdlib = \"https://github.com/netdur/cplus/tree/main/vendor/stdlib@{v}\"\n"
            )
        };
        write(&project.path().join("Cplus.toml"), &manifest("0.0.26"));
        let store = TempDir::new().unwrap();
        let mut opts = options(repo.path(), store.path());
        opts.local = true;

        install(project.path(), &opts).unwrap();
        let io = project.path().join("vendor/stdlib/src/lib/io.cplus");
        assert_eq!(fs::read_to_string(&io).unwrap(), "// v26\n");

        write(&project.path().join("Cplus.toml"), &manifest("0.0.27"));
        let again = install(project.path(), &opts).unwrap();
        assert!(again.packages[0].fresh);
        assert_eq!(fs::read_to_string(&io).unwrap(), "// v27\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_package_dir_leaving_the_checkout_is_refused() {
        // A malicious dependency repository can commit a symlink at the package
        // subpath (`vendor/evil -> <other-local-project>`). Even though
        // `copy_tree` skips symlinks *inside* the package directory, `read_dir`
        // on `package_src` itself follows symlinks — which would copy files from
        // another local project into `vendor/`.
        let ws = TempDir::new().unwrap();
        let victim = ws.path().join("other-local-project");
        write(
            &victim.join("Cplus.toml"),
            "[package]\nname = \"evil\"\nversion = \"0.0.26\"\n",
        );
        write(&victim.join("src/secret.cplus"), "// PRIVATE SOURCE\n");

        let repo = ws.path().join("malicious-repo");
        fs::create_dir_all(repo.join("vendor")).unwrap();
        git(&repo, &["init", "-q"]);
        std::os::unix::fs::symlink(&victim, repo.join("vendor/evil")).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "v0.0.26"]);
        git(&repo, &["tag", "v0.0.26"]);

        let project = TempDir::new().unwrap();
        write(
            &project.path().join("Cplus.toml"),
            "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nevil = \"https://github.com/netdur/cplus/tree/main/vendor/evil@0.0.26\"\n",
        );
        let store = TempDir::new().unwrap();
        let mut opts = options(&repo, store.path());
        opts.local = true;

        let err = install(project.path(), &opts).unwrap_err();
        assert!(
            matches!(err, VendorError::PackageOutsideCheckout { ref name, .. } if name == "evil"),
            "expected PackageOutsideCheckout, got: {err:?}"
        );
        assert!(
            !project.path().join("vendor/evil").exists(),
            "nothing from the external local project may be copied into vendor/"
        );
    }
}

