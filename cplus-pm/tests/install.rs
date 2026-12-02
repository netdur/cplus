//! End-to-end: `cpc pm install` against a git monorepo, through the same
//! `cli::run` dispatcher the `cpc pm` subcommand uses.
//!
//! Builds a throwaway repo laid out like the C+ monorepo (packages under
//! `vendor/`, one repo-wide tag), points a consumer project's `Cplus.toml` at
//! it, and installs — verifying the pinned dep and its transitive siblings
//! land in the store tier (the default) or the project's `vendor/`
//! (`--local`). A local `--repo-url` keeps it offline; `--store` keeps it
//! out of the real `~/.cplus`.

use std::fs;
use std::path::Path;
use std::process::Command;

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

/// A monorepo where json depends on stdlib; both live under vendor/.
fn monorepo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q"]);
    write(
        &repo.join("vendor/stdlib/Cplus.toml"),
        "[package]\nname = \"stdlib\"\nversion = \"0.0.26\"\n",
    );
    write(&repo.join("vendor/stdlib/src/lib/io.cplus"), "// io\n");
    write(
        &repo.join("vendor/json/Cplus.toml"),
        "[package]\nname = \"json\"\nversion = \"0.0.26\"\n\n[dependencies]\nstdlib = \"*\"\n",
    );
    write(&repo.join("vendor/json/src/lib/json.cplus"), "// json\n");
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", "release"]);
    git(repo, &["tag", "v0.0.26"]);
}

fn run_install(project: &Path, repo: &Path, store: &Path, extra: &[&str]) -> Result<(), String> {
    let mut args: Vec<String> = vec![
        "install".into(),
        project.to_string_lossy().into_owned(),
        "--repo-url".into(),
        repo.to_string_lossy().into_owned(),
        "--store".into(),
        store.to_string_lossy().into_owned(),
        "--toolchain-repo".into(),
        "github.com/netdur/cplus".into(),
        "--toolchain-version".into(),
        "0.0.26".into(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    cplus_pm::cli::run(args)
}

#[test]
fn install_populates_the_store_transitively_via_cli() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("cplus");
    let store = temp.path().join("store");
    let project = temp.path().join("app");
    monorepo(&repo);

    // A consumer project: bare deps resolved through the toolchain flags.
    write(
        &project.join("Cplus.toml"),
        "[package]\nname = \"app\"\nversion = \"0.0.1\"\nedition = \"2026\"\n\n\
         [dependencies]\njson = \"*\"\n",
    );

    let result = run_install(&project, &repo, &store, &[]);
    assert!(result.is_ok(), "install failed: {result:?}");

    // Pinned dep + its transitive sibling landed in the store tier, with
    // sources; the project itself grew no vendor/.
    let sv = store.join("v0.0.26/vendor");
    assert!(sv.join("json/Cplus.toml").is_file());
    assert!(sv.join("json/src/lib/json.cplus").is_file());
    assert!(sv.join("stdlib/Cplus.toml").is_file());
    assert!(sv.join("stdlib/src/lib/io.cplus").is_file());
    assert!(!project.join("vendor").exists());
    // .git metadata from the checkout is not copied.
    assert!(!sv.join("json/.git").exists());
    // The clone cache and the tag record live under the store root.
    assert!(store.join("cache").is_dir());
    assert!(store
        .join("tags/github.com_2fnetdur_2fcplus/v0.0.26")
        .is_file());
}

#[test]
fn install_local_populates_the_project_vendor() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("cplus");
    let store = temp.path().join("store");
    let project = temp.path().join("app");
    monorepo(&repo);
    write(
        &project.join("Cplus.toml"),
        "[package]\nname = \"app\"\nversion = \"0.0.1\"\nedition = \"2026\"\n\n\
         [dependencies]\njson = \"https://github.com/netdur/cplus/tree/main/vendor/json@0.0.26\"\n",
    );

    let result = run_install(&project, &repo, &store, &["--local"]);
    assert!(result.is_ok(), "install failed: {result:?}");

    assert!(project.join("vendor/json/Cplus.toml").is_file());
    assert!(project.join("vendor/stdlib/Cplus.toml").is_file());
    assert!(!store.join("v0.0.26/vendor/json").exists());
}

#[test]
fn install_fetches_platform_scoped_deps_on_every_host() {
    // The store must serve every OS the manifest supports, so install
    // fetches the UNION of `[dependencies]` and every
    // `[<platform>.dependencies]` section — platform filtering is the build
    // driver's job, not the fetcher's. Covers the transitive case too: a
    // platform-scoped package's own platform-scoped deps are walked.
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("cplus");
    let store = temp.path().join("store");
    let project = temp.path().join("app");

    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    write(
        &repo.join("vendor/stdlib/Cplus.toml"),
        "[package]\nname = \"stdlib\"\nversion = \"0.0.26\"\n",
    );
    write(&repo.join("vendor/stdlib/src/lib/io.cplus"), "// io\n");
    // facet_gtk is linux-only for consumers AND has its own linux-scoped
    // transitive sibling (gtk4).
    write(
        &repo.join("vendor/facet_gtk/Cplus.toml"),
        "[package]\nname = \"facet_gtk\"\nversion = \"0.0.26\"\n\n[linux.dependencies]\ngtk4 = \"*\"\n",
    );
    write(&repo.join("vendor/facet_gtk/src/lib/gtk.cplus"), "// gtk\n");
    write(
        &repo.join("vendor/gtk4/Cplus.toml"),
        "[package]\nname = \"gtk4\"\nversion = \"0.0.26\"\n",
    );
    write(&repo.join("vendor/gtk4/src/lib/gtk4.cplus"), "// gtk4\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "release"]);
    git(&repo, &["tag", "v0.0.26"]);

    write(
        &project.join("Cplus.toml"),
        "[package]\nname = \"app\"\nversion = \"0.0.1\"\nedition = \"2026\"\n\n\
         [dependencies]\nstdlib = \"*\"\n\n\
         [linux.dependencies]\nfacet_gtk = \"*\"\n",
    );

    let result = run_install(&project, &repo, &store, &[]);
    assert!(result.is_ok(), "install failed: {result:?}");

    // Base dep, linux-scoped dep, AND its linux-scoped transitive all land —
    // on macOS/Windows hosts too.
    let sv = store.join("v0.0.26/vendor");
    assert!(sv.join("stdlib/Cplus.toml").is_file());
    assert!(sv.join("facet_gtk/Cplus.toml").is_file());
    assert!(sv.join("gtk4/Cplus.toml").is_file());
}

#[test]
fn install_reports_a_clear_error_for_an_unpinned_root_dep_without_context() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("app");
    write(
        &project.join("Cplus.toml"),
        "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nstdlib = \"*\"\n",
    );

    // No toolchain flags: a bare root dep has nowhere to come from. --local
    // isolates that error from the store-tier requirement.
    let err = cplus_pm::cli::run(vec![
        "install".into(),
        project.to_string_lossy().into_owned(),
        "--local".into(),
        "--store".into(),
        temp.path().join("store").to_string_lossy().into_owned(),
    ])
    .unwrap_err();
    assert!(err.contains("stdlib"), "unexpected error: {err}");
}

#[test]
fn global_install_without_toolchain_version_names_the_fix() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("app");
    write(
        &project.join("Cplus.toml"),
        "[package]\nname = \"app\"\nversion = \"0.0.1\"\n\n[dependencies]\nstdlib = \"https://github.com/netdur/cplus/tree/main/vendor/stdlib@0.0.26\"\n",
    );

    let err = cplus_pm::cli::run(vec![
        "install".into(),
        project.to_string_lossy().into_owned(),
        "--store".into(),
        temp.path().join("store").to_string_lossy().into_owned(),
    ])
    .unwrap_err();
    assert!(
        err.contains("--toolchain-version") && err.contains("--local"),
        "unexpected error: {err}"
    );
}

// ---- the clobbered checkout --------------------------------------------------
// A project INSIDE the toolchain monorepo reaches the packages through
// `vendor -> ../../vendor` — every `examples/*` is laid out that way. Install
// treated an unstamped `vendor/<name>` as absent, and its "vendor locally"
// branch is `remove_dir_all` + `copy_tree`: it deleted the monorepo's own
// working sources and replaced them with the last RELEASE copy, through the
// symlink. Found by doing it — `agent_core`, `agent_inapp` and `agent_mcp`
// came back as their v0.0.27 selves, and the next build failed on a function
// the newer source had and the older one did not.
//
// An unstamped local package is now honoured, which is both the right answer
// (it is rung one of the ladder the BUILD walks, so it is what gets compiled)
// and a refusal to write over sources this tool did not put there.

#[test]
fn install_does_not_overwrite_a_package_the_project_already_vendors() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("cplus");
    let store = temp.path().join("store");
    let project = temp.path().join("app");
    monorepo(&repo);

    write(
        &project.join("Cplus.toml"),
        "[package]\nname = \"app\"\nversion = \"0.0.1\"\nedition = \"2026\"\n\n\
         [dependencies]\njson = \"*\"\n",
    );
    // The working copy: same package name, content the release does not have.
    write(
        &project.join("vendor/json/Cplus.toml"),
        "[package]\nname = \"json\"\nversion = \"0.0.26\"\n\n[dependencies]\nstdlib = \"*\"\n",
    );
    write(
        &project.join("vendor/json/src/lib/json.cplus"),
        "// the WORKING source, newer than any release\n",
    );
    write(
        &project.join("vendor/stdlib/Cplus.toml"),
        "[package]\nname = \"stdlib\"\nversion = \"0.0.26\"\n",
    );

    run_install(&project, &repo, &store, &[]).expect("install failed");

    // Byte-for-byte what was there. The release's `// json` must NOT be here.
    let src = fs::read_to_string(project.join("vendor/json/src/lib/json.cplus")).unwrap();
    assert_eq!(
        src, "// the WORKING source, newer than any release\n",
        "install overwrote the project's own vendored source"
    );
    // And no stamp was dropped into a tree this tool does not own.
    assert!(
        !project.join("vendor/json/.cplus-vendor").exists(),
        "install stamped a package it did not install"
    );
}

#[test]
fn pure_toolchain_project_produces_no_lockfile_and_verifies_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("cplus");
    let store = temp.path().join("store");
    let project = temp.path().join("app");
    monorepo(&repo);

    write(
        &project.join("Cplus.toml"),
        "[package]\nname = \"app\"\nversion = \"0.0.1\"\nedition = \"2026\"\nlicense = \"MIT\"\n\n\
         [dependencies]\nstdlib = \"*\"\n",
    );

    run_install(&project, &repo, &store, &[]).expect("install failed");
    assert!(
        !project.join("Cplus.lock").exists(),
        "pure toolchain (*) project must not create Cplus.lock"
    );

    cplus_pm::cli::run(vec![
        "verify".into(),
        project.to_string_lossy().into_owned(),
        "--store".into(),
        store.to_string_lossy().into_owned(),
        "--toolchain-repo".into(),
        "github.com/netdur/cplus".into(),
        "--toolchain-version".into(),
        "0.0.26".into(),
    ])
    .expect("verify on pure toolchain project should succeed");
}

#[test]
fn remote_lockfile_verifies_detects_tampering_and_enforces_locked_flag() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("cplus");
    let store = temp.path().join("store");
    let project = temp.path().join("app");
    monorepo(&repo);

    write(
        &project.join("Cplus.toml"),
        "[package]\nname = \"app\"\nversion = \"0.0.1\"\nedition = \"2026\"\nlicense = \"MIT\"\n\n\
         [dependencies]\nstdlib = \"https://github.com/acme/tools/tree/main/vendor/stdlib@0.0.26\"\n",
    );

    // 1. `--locked` before Cplus.lock exists must fail with LockMissing.
    let err = run_install(&project, &repo, &store, &["--local", "--locked"]).unwrap_err();
    assert!(
        err.contains("Cplus.lock") && err.contains("missing"),
        "expected missing lockfile error, got: {err}"
    );

    // 2. Unlocked install creates Cplus.lock with sha256 tree digest.
    run_install(&project, &repo, &store, &["--local"]).expect("unlocked install failed");
    let lock_path = project.join("Cplus.lock");
    assert!(lock_path.is_file(), "remote dep must generate Cplus.lock");
    let lock_txt = fs::read_to_string(&lock_path).unwrap();
    assert!(lock_txt.contains("tree = \"sha256:"));

    // 3. `--locked` and `verify` succeed while bytes match.
    run_install(&project, &repo, &store, &["--local", "--locked"]).expect("locked install failed");
    cplus_pm::cli::run(vec![
        "verify".into(),
        project.to_string_lossy().into_owned(),
    ])
    .expect("verify should pass on untampered tree");

    // 4. Local tampering is caught offline by both `verify` and `install --locked`.
    write(
        &project.join("vendor/stdlib/src/lib/stdlib.cplus"),
        "// TAMPERED\n",
    );
    let verify_err = cplus_pm::cli::run(vec![
        "verify".into(),
        project.to_string_lossy().into_owned(),
    ])
    .unwrap_err();
    assert!(
        verify_err.contains("tree mismatch"),
        "expected tree mismatch from verify, got: {verify_err}"
    );
    let locked_err = run_install(&project, &repo, &store, &["--local", "--locked"]).unwrap_err();
    assert!(
        locked_err.contains("tree mismatch"),
        "expected tree mismatch from --locked install, got: {locked_err}"
    );
}

#[test]
fn audit_enforces_licenses_conflicts_and_osv_advisories_with_ndjson() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("app");

    write(
        &project.join("Cplus.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2026\"\nlicense = \"MIT\"\n\n\
         [policy]\n\
         allow-licenses = [\"MIT\", \"Apache-2.0\"]\n\
         deny-missing-license = true\n\
         deny-version-conflicts = true\n\n\
         [dependencies]\n\
         good = \"*\"\n\
         copyleft = \"*\"\n\
         unlicensed = \"*\"\n",
    );
    write(
        &project.join("vendor/good/Cplus.toml"),
        "[package]\nname = \"good\"\nversion = \"1.2.3\"\nlicense = \"MIT OR Apache-2.0\"\n",
    );
    write(
        &project.join("vendor/copyleft/Cplus.toml"),
        "[package]\nname = \"copyleft\"\nversion = \"0.5.0\"\nlicense = \"GPL-3.0\"\n\n\
         [dependencies]\ngood = \"https://github.com/other/pkg/tree/main/good@2.0.0\"\n",
    );
    write(
        &project.join("vendor/unlicensed/Cplus.toml"),
        "[package]\nname = \"unlicensed\"\nversion = \"0.1.0\"\n",
    );

    let adv_path = temp.path().join("osv.json");
    write(
        &adv_path,
        r#"[
          {
            "id": "GHSA-test-0001",
            "summary": "Buffer overread in good 1.2.3",
            "severity": "HIGH",
            "affected": [
              { "package": { "name": "good" }, "versions": ["1.2.3"] }
            ]
          }
        ]"#,
    );

    let opts = cplus_pm::vendor::InstallOptions::new();
    let report = cplus_pm::audit::audit(&project, &opts, Some(&adv_path)).unwrap();
    assert!(report.has_errors());
    let codes: Vec<&str> = report.findings.iter().map(|f| f.code.as_str()).collect();
    assert!(codes.contains(&"PM_DENIED_LICENSE"), "got {codes:?}");
    assert!(codes.contains(&"PM_MISSING_LICENSE"), "got {codes:?}");
    assert!(codes.contains(&"PM_VERSION_CONFLICT"), "got {codes:?}");
    assert!(codes.contains(&"GHSA-test-0001"), "got {codes:?}");

    let ndjson = cplus_pm::audit::format_ndjson(&report);
    for line in ndjson.lines() {
        let parsed: serde_json::Value = serde_json::from_str(line).expect("valid NDJSON line");
        assert!(parsed.is_object());
    }
}
