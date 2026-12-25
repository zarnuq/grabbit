//! Transcript tests: each runs grabbit in a throwaway HOME and snapshots the whole transcript
//! (command, exit status, stdout, stderr, store tree) in tests/snapshots/. A change in any of
//! them fails with a full diff. After a deliberate change, rerun with `INSTA_UPDATE=always`
//! and read the snapshot diff before committing it.

mod common;

use common::Fixture;
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::process::Command;

/// Snapshot several transcripts as one, so related cases read top to bottom.
fn snap(name: &str, f: &Fixture, runs: &[&[&str]]) {
    let text: Vec<String> = runs.iter().map(|args| f.transcript(args)).collect();
    insta::with_settings!({
        // the host's tool count depends on what the test machine has installed
        filters => vec![(r"tools +\d+ / \d+ available", "tools    [N] / [N] available")],
        prepend_module_to_snapshot => false,
    }, {
        insta::assert_snapshot!(name, text.join("\n\n"));
    });
}

// ---------- help and usage ----------

#[test]
fn help_pages() {
    let f = Fixture::new();
    snap("help_pages", &f, &[
        &["--help"],
        &["help", "sync"],
        &["doctor", "--help"],
        &["why", "--help"],
        &["env", "--help"],
        &["env", "x", "run", "--help"],
    ]);
}

#[test]
fn usage_errors() {
    let f = Fixture::new();
    f.manifest("{}\n");
    snap("usage_errors", &f, &[
        &[],
        &["frobnicate"],
        &["sync", "--bogus"],
        &["sync", "--dry-run", "extra"],
        &["doctor", "extra"],
        &["why"],
        &["why", "a", "b"],
        &["why", "dir/cmd"],
        &["why", ".."],
        &["env", "kali", "run", "--"],
        &["env", "nope", "run", "--", "true"],
    ]);
}

#[test]
fn a_closed_pipe_ends_quietly() {
    let f = Fixture::new();
    f.seed();
    f.manifest("github:\n  demo: o/demo\n");
    for args in [&["why", "demo"][..], &["list"], &["--help"]] {
        // `| head` that has already left
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let out = f.command(args).stdout(writer).stderr(std::process::Stdio::piped()).spawn().unwrap().wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{args:?}");
    }
}

// ---------- sync --dry-run ----------

#[test]
fn dry_run_with_nothing_to_do() {
    let f = Fixture::new();
    f.manifest("{}\n");
    snap("dry_run_empty", &f, &[&["sync", "--dry-run"]]);
    f.seed();
    f.manifest("github:\n  demo: { src: owner/demo, bin: [demo] }\n");
    snap("dry_run_in_sync", &f, &[&["sync", "--dry-run"]]);
}

#[test]
fn dry_run_lists_installs_removals_and_env_builds() {
    let f = Fixture::new();
    f.seed();
    f.install("keep", "2", "keep");
    let config = "github:\n  keep: { src: owner/keep, bin: [keep] }\n  pending: owner/pending\nalpine:\n  packages: {jq: null}\n";
    f.manifest(config);
    let lock = fs::read(f.path("config/grabbit/grabbit.lock")).unwrap();
    let before = f.tree("data/grabbit");
    snap("dry_run_changes", &f, &[&["sync", "--dry-run"]]);
    assert_eq!(f.tree("data/grabbit"), before, "dry run changed the store");
    assert_eq!(fs::read(f.path("config/grabbit/grabbit.lock")).unwrap(), lock, "dry run changed the lock");
    assert_eq!(fs::read_to_string(f.path("config/grabbit/packages.yaml")).unwrap(), config);
}

#[test]
fn dry_run_shows_a_relink_to_another_provider() {
    let f = Fixture::new();
    f.install("one", "1", "tool");
    f.install("two", "1", "tool");
    // the profile points at two's copy; dropping two hands `tool` back to one
    f.manifest("github:\n  one: { src: owner/one, bin: [tool] }\n");
    snap("dry_run_relink", &f, &[&["sync", "--dry-run"]]);
}

#[test]
fn dry_run_refuses_a_broken_manifest() {
    let f = Fixture::new();
    f.manifest("github:\n  x: { bogus: 1 }\n");
    snap("dry_run_broken_manifest", &f, &[&["sync", "--dry-run"]]);
    f.manifest("npm:\n  \"@openai/codex\":\n");
    assert!(failure(&f, &["sync", "--dry-run"]).contains("write codex: \"@openai/codex\""));
}

// ---------- doctor ----------

#[test]
fn doctor_on_a_healthy_store() {
    let f = Fixture::new();
    f.seed();
    f.manifest("github:\n  demo: { src: owner/demo, bin: [demo] }\n");
    snap("doctor_healthy", &f, &[&["doctor"]]);
}

#[test]
fn doctor_without_a_manifest() {
    let f = Fixture::new();
    snap("doctor_no_manifest", &f, &[&["doctor"]]);
}

#[test]
fn doctor_with_a_broken_manifest() {
    let f = Fixture::new();
    f.manifest("github:\n  x: { bogus: 1 }\n");
    snap("doctor_broken_manifest", &f, &[&["doctor"]]);
}

#[test]
fn doctor_finds_dangling_links_and_leftover_staging() {
    let f = Fixture::new();
    f.seed();
    f.manifest("github:\n  demo: { src: owner/demo, bin: [demo] }\n");
    symlink(f.path("data/grabbit/gone/1/gone"), f.path("data/grabbit/bin/gone")).unwrap();
    f.write("data/grabbit/bin.new/x", "");
    f.write("config/grabbit/grabbit.lock.tmp", "");
    f.write("data/grabbit/demo/.dl-123", "");
    snap("doctor_problems", &f, &[&["doctor"]]);
}

#[test]
fn doctor_reports_skipped_checks_while_a_writer_runs() {
    let f = Fixture::new();
    f.seed();
    f.manifest("github:\n  demo: { src: owner/demo, bin: [demo] }\n");
    let writer = File::create(f.path("data/grabbit/.lock")).unwrap();
    writer.lock().unwrap();
    snap("doctor_locked", &f, &[&["doctor"]]);
}

// ---------- why ----------

#[test]
fn why_traces_packages_clashes_and_path() {
    let f = Fixture::new();
    f.install("one", "1", "tool");
    f.install("two", "3", "tool");
    f.manifest("github:\n  one: { src: owner/one, bin: [tool] }\n  two: { src: owner/two, bin: [tool] }\n");
    f.write("data/grabbit/bin/handmade", "");
    snap("why", &f, &[
        &["why", "tool"],
        &["why", "handmade"],
        &["why", "curl"],
        &["why", "no-such-command-anywhere"],
    ]);
}

#[test]
fn why_names_a_store_entry_outside_the_manifest() {
    let f = Fixture::new();
    f.seed();
    f.manifest("{}\n");
    f.write("config/grabbit/grabbit.lock", "");
    snap("why_orphan", &f, &[&["why", "demo"]]);
}

// ---------- list, info, remove ----------

#[test]
fn list_and_info_show_sources_holds_and_versions() {
    let f = Fixture::new();
    f.seed();
    f.manifest("github:\n  demo: { src: owner/demo, bin: [demo], hold: \"1\" }\n  new: owner/new\nnpm:\n  semver: { hold: true }\nalpine:\n  packages: {jq: null}\n");
    snap("list_info", &f, &[
        &["list"],
        &["info", "demo"],
        &["info", "github:owner/new"],
        &["info", "jq"],
        &["info", "nope"],
        &["info"],
    ]);
}

#[test]
fn add_checks_the_version_before_writing() {
    let f = Fixture::new();
    f.executable("commands/curl", "#!/bin/sh\nprintf '{\"versions\":{\"3.8.1\":{},\"3.9.4\":{}}}'\n");
    let config = "# mine\nnpm:\n  semver:\npypi:\n  python: { libs: [rich] }\nalpine:\n  packages: {jq=1.8.2-r0: null}\narch:\n  packages: {}\n";
    f.manifest(config);
    snap("add_version", &f, &[
        &["add", "npm:prettier@4"],
        &["add", "npm:prettier@latest"],
        &["add", "npm:prettier@"],
        &["add", "npm:prettier@1 }"],
        &["add", "npm:semver@7.5"],
        &["add", "pypi:rich@13"],
        &["add", "alpine:nmap@7.9"],
        &["add", "alpine:jq"],
        &["add", "alpine:jq=1.7.1-r0"],
        &["add", "alpine:nmap=7: x"],
        &["add", "arch:nmap@7.9"],
        &["add", "flathub:org.gimp.GIMP@3"],
    ]);
    assert_eq!(fs::read_to_string(f.path("config/grabbit/packages.yaml")).unwrap(), config);
}

#[test]
fn a_pinned_module_package_is_listed_once() {
    let f = Fixture::new();
    f.manifest("kali:\n  packages:\n    kali-menu=2026.1.0:\n    nmap:\n    nmap=2:7.9~rc1-1:\n");
    snap("pinned_entries", &f, &[&["list"], &["info", "kali-menu"], &["info", "kali:nmap"], &["info", "nmap=2:7.9~rc1-1"], &["add", "kali:nmap=8"]]);
}

#[test]
fn remove_edits_packages_yaml_and_syncs() {
    let f = Fixture::new();
    f.install("keep", "1", "keep");
    f.install("gone", "2", "gone");
    let config = "# mine\ngithub:\n  keep: { src: owner/keep, bin: [keep] }\n  # going\n  gone:\n    src: owner/gone\n    bin: [gone]\n\nnpm:\n";
    f.manifest(config);
    snap("remove", &f, &[&["remove", "nope:x"], &["remove"], &["remove", "github:owner/gone"]]);
    assert_eq!(
        fs::read_to_string(f.path("config/grabbit/packages.yaml")).unwrap(),
        config.replace("  gone:\n    src: owner/gone\n    bin: [gone]\n", "")
    );
}

// ---------- toolchains ----------

/// Serve nodejs.org from files: one release per version, whose `node` echoes its version and
/// whose `npm` installs one command, a node script.
fn fake_node_site(f: &Fixture, versions: &[&str]) {
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    let mut index = Vec::new();
    for v in versions {
        let top = format!("node-v{v}-linux-{arch}");
        let dir = format!("build/{top}");
        f.executable(&format!("{dir}/bin/node"), &format!("#!/bin/sh\necho node {v}: \"$@\"\n"));
        f.executable(&format!("{dir}/bin/npm"), &concat!(
            "#!/bin/sh\n",
            "[ -e SITE/registry-down ] && exit 1\n",
            "while [ $# -gt 0 ]; do case $1 in --prefix) dir=$2; shift 2 ;; -*) shift ;; *) spec=$1; shift ;; esac; done\n",
            "mkdir -p \"$dir/bin\"\n",
            "printf '#!/usr/bin/env -S node --quiet\\n' > \"$dir/bin/${spec%@*}\"\n",
            "printf '#!/bin/sh\\nnode native\\n' > \"$dir/bin/plain\"\n",
            "chmod +x \"$dir/bin/\"*\n",
        ).replace("SITE", f.path("site").to_str().unwrap()));
        f.executable(&format!("{dir}/bin/npx"), "#!/bin/sh\n");
        f.write(&format!("{dir}/lib/node_modules/npm/package.json"), "{}");
        let tar = f.path(&format!("site/{top}.tar.gz"));
        fs::create_dir_all(tar.parent().unwrap()).unwrap();
        assert!(Command::new("tar").arg("-czf").arg(&tar).arg("-C").arg(f.path("build")).arg(&top).status().unwrap().success());
        let sum = Command::new("sha256sum").arg(&tar).output().unwrap().stdout;
        let sum = String::from_utf8(sum).unwrap();
        f.write(&format!("site/v{v}.sums"), &format!("{}  {top}.tar.gz\n", sum.split(' ').next().unwrap()));
        let lts = if v.ends_with(".0.0") { "false" } else { "\"Name\"" };
        index.push(format!("{{\"version\":\"v{v}\",\"lts\":{lts},\"files\":[\"linux-{arch}\"]}}"));
    }
    f.write("site/index.json", &format!("[{}]", index.join(",")));
    f.write("site/latest", "{\"version\":\"1.0.0\"}");
    let site = f.path("site").display().to_string();
    f.executable("commands/curl", &format!(
        "#!/bin/sh\nfor a; do case $a in https://*) url=$a ;; esac; done\nwhile [ $# -gt 1 ]; do [ \"$1\" = -o ] && out=$2; shift; done\n\
         case $url in */SHASUMS256.txt) v=${{url%/*}}; file={site}/${{v##*/}}.sums ;; *) file={site}/${{url##*/}} ;; esac\n\
         [ -f \"$file\" ] || exit 22\nif [ -n \"$out\" ]; then cp \"$file\" \"$out\"; else cat \"$file\"; fi\n"));
}

#[test]
fn an_npm_entry_brings_its_own_node() {
    let f = Fixture::new();
    // yours, which grabbit's installs must not use
    f.executable("commands/node", "#!/bin/sh\necho system node: \"$@\"\n");
    f.executable("commands/npm", "#!/bin/sh\nexit 1\n");
    fake_node_site(&f, &["24.1.0", "26.0.0"]);
    f.manifest("npm:\n  demo:\n");
    let ok = |args: &[&str]| {
        let out = f.run(args);
        assert!(out.status.success(), "{args:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let out = |cmd: &str| {
        let path = std::env::join_paths([f.path("commands")].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
        let o = Command::new(f.path(&format!("data/grabbit/bin/{cmd}"))).args(["a b", "c"]).env("PATH", path).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let lock = || fs::read_to_string(f.path("config/grabbit/grabbit.lock")).unwrap();
    let links = || {
        let mut l: Vec<_> = fs::read_dir(f.path("data/grabbit/bin")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        l.sort();
        l.join(" ")
    };
    ok(&["sync"]);
    // 26.0.0 isn't a long-term release; node itself stays off PATH
    assert!(lock().contains("[\"node@lts\"]\nversion = \"24.1.0\""), "{}", lock());
    assert!(String::from_utf8_lossy(&f.run(&["info", "demo"]).stdout).contains("runs on:  node@lts-24\n"));
    assert_eq!(links(), "demo plain");
    let store = f.path("data/grabbit").display().to_string();
    assert_eq!(out("demo"), format!("node 24.1.0: --quiet {store}/demo/1.0.0/bin/demo a b c"));
    assert_eq!(out("plain"), "system node: native", "a node of yours comes first for what a command starts");
    assert!(ok(&["sync"]).contains(":: npm (1) ✓ up to date"));

    // a newer 24: the command follows without being installed again
    fake_node_site(&f, &["24.1.0", "24.2.0", "26.0.0"]);
    ok(&["update"]);
    assert!(out("demo").starts_with("node 24.2.0: ") && !lock().contains("artifact"), "{}", lock());
    assert!(!f.path("data/grabbit/node@lts/24.1.0").exists());

    // the next long-term line: installed again, at the version it had
    fake_node_site(&f, &["24.2.0", "26.1.0"]);
    ok(&["update", "toolchains"]);
    assert!(out("demo").starts_with("node 26.1.0: ") && lock().contains("artifact"), "{}", lock());
    assert!(!f.path("data/grabbit/.tools/node@lts-24").is_symlink() && !f.path("data/grabbit/node@lts/24.2.0").exists());

    // listed: the first is `node` and the one npm entries use, the rest carry their version
    f.manifest("toolchains:\n  node: [\"24\", \"26\"]\nnpm:\n  demo:\n");
    let plan = String::from_utf8_lossy(&f.run(&["sync", "--dry-run"]).stdout).into_owned();
    assert!(plan.contains("install demo 1.0.0 again on node@24") && plan.contains("remove node@lts"), "{plan}");
    ok(&["sync"]);
    assert_eq!(links(), "demo node node26 npm npm26 npx npx26 plain");
    assert_eq!((out("node"), out("node26")), ("node 24.2.0: a b c".into(), "node 26.1.0: a b c".into()));
    assert!(out("demo").starts_with("node 24.2.0: "));
    assert!(!f.path("data/grabbit/.tools/node@lts").is_symlink() && !f.path("data/grabbit/node@lts").exists());
    // renamed with bin:, it still runs on grabbit's node
    f.manifest("toolchains:\n  node: [\"24\", \"26\"]\nnpm:\n  demo: { bin: { dm: bin/demo } }\n");
    ok(&["sync"]);
    assert!(out("dm").starts_with("node 24.2.0: "));
    f.manifest("toolchains:\n  node: [\"24\", \"26\"]\nnpm:\n  demo:\n");
    ok(&["sync"]);
    assert_eq!(fs::read_to_string(f.path("data/grabbit/.tools/node@24/lib/node_modules/npm/npmrc")).unwrap(), "prefix=${HOME}/.local\n");
    assert!(String::from_utf8_lossy(&f.run(&["sync", "--dry-run"]).stdout).contains("Nothing to do"));

    // the last npm entry takes a node nobody listed with it
    f.manifest("npm:\n  demo:\n");
    ok(&["sync"]);
    ok(&["remove", "npm:demo"]);
    assert_eq!(links(), "");
    assert!(!lock().contains("node@"), "{}", lock());
}

fn stdout(f: &Fixture, cmd: &str) -> String {
    String::from_utf8_lossy(&Command::new(f.path(&format!("data/grabbit/bin/{cmd}"))).output().unwrap().stdout).trim().to_string()
}

fn failure(f: &Fixture, args: &[&str]) -> String {
    let out = f.run(args);
    assert!(!out.status.success(), "{args:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn a_failed_toolchain_change_leaves_what_is_installed() {
    let f = Fixture::new();
    fake_node_site(&f, &["24.1.0"]);
    f.manifest("npm:\n  demo:\n");
    assert!(f.run(&["sync"]).status.success());
    let works = |why: &str| assert!(stdout(&f, "demo").starts_with("node 24.1.0: "), "{why}");
    // a download that doesn't match its checksum
    fake_node_site(&f, &["24.1.0", "26.1.0"]);
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    let tar = f.path(&format!("site/node-v26.1.0-linux-{arch}.tar.gz"));
    let good = fs::read(&tar).unwrap();
    fs::write(&tar, "tampered").unwrap();
    let err = failure(&f, &["update"]);
    assert!(err.contains("checksum mismatch") && err.contains("failed: node@lts"), "{err}");
    works("the new node didn't install");
    // a listed version nobody has
    f.manifest("toolchains:\n  node: \"28\"\nnpm:\n  demo:\n");
    assert!(failure(&f, &["sync"]).contains("no node release for 28"));
    works("the listed node doesn't exist");
    f.manifest("npm:\n  demo:\n");
    let index = fs::read_to_string(f.path("site/index.json")).unwrap();
    fake_node_site(&f, &["24.1.0"]);
    assert!(f.run(&["sync"]).status.success());
    // the new node installs, the package on it doesn't
    f.write("site/index.json", &index);
    fs::write(&tar, good).unwrap();
    f.write("site/registry-down", "");
    assert!(failure(&f, &["update", "toolchains"]).contains("failed: demo"));
    works("npm failed on the new node");
    works("and after the prune");
    assert!(String::from_utf8_lossy(&f.run(&["sync", "--dry-run"]).stdout).contains("install demo 1.0.0 again on node@lts"));
    fs::remove_file(f.path("site/registry-down")).unwrap();
    assert!(f.run(&["sync"]).status.success());
    assert!(stdout(&f, "demo").starts_with("node 26.1.0: "));
    assert!(!f.path("data/grabbit/node@lts/24.1.0").exists(), "nothing runs on it now");
}

#[test]
fn an_install_kept_by_history_is_checked_for_its_node() {
    let f = Fixture::new();
    fake_node_site(&f, &["24.1.0"]);
    f.manifest("options: { keep: 5 }\nnpm:\n  demo:\n");
    assert!(f.run(&["sync"]).status.success());
    fake_node_site(&f, &["26.1.0"]);
    f.write("site/latest", "{\"version\":\"2.0.0\"}");
    assert!(f.run(&["update"]).status.success());
    assert!(f.run(&["rollback"]).status.success());
    assert!(stdout(&f, "demo").starts_with("node 24.1.0: "));
    // 2.0.0 is still on disk, installed on 26, while node is back at 24
    assert!(f.run(&["update", "demo"]).status.success());
    assert!(stdout(&f, "demo").starts_with("node 24.1.0: ") && stdout(&f, "demo").contains("/demo/"));
    assert!(fs::read_to_string(f.path("config/grabbit/grabbit.lock")).unwrap().contains("version = \"2.0.0\""));
}

#[test]
fn a_lock_from_another_cpu_gets_this_ones_node() {
    let f = Fixture::new();
    fake_node_site(&f, &["24.1.0", "24.2.0"]);
    f.manifest("npm:\n  demo:\n");
    let lock = "[\"node@lts\"]\nversion = \"24.1.0\"\nurl = \"https://nodejs.org/dist/v24.1.0/node-v24.1.0-linux-riscv64.tar.gz\"\nhash = \"sha256:00\"\n";
    f.write("config/grabbit/grabbit.lock", lock);
    assert!(f.run(&["sync"]).status.success());
    assert!(stdout(&f, "demo").starts_with("node 24.1.0: "), "the locked version, not the newest");
    assert!(!fs::read_to_string(f.path("config/grabbit/grabbit.lock")).unwrap().contains("riscv64"));
}

#[test]
fn x_runs_offline_after_the_store_changes_node() {
    let f = Fixture::new();
    fake_node_site(&f, &["24.1.0"]);
    f.manifest("npm:\n  demo:\n");
    assert!(f.run(&["sync"]).status.success());
    let x = || {
        let out = f.run(&["x", "npm:tool"]);
        (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    assert!(x().1.starts_with("node 24.1.0: "));
    assert!(!f.path("data/grabbit/.x/node@lts").exists(), "it uses the store's");
    fake_node_site(&f, &["26.1.0"]);
    assert!(f.run(&["update"]).status.success());
    let curl = fs::read_to_string(f.path("commands/curl")).unwrap();
    f.executable("commands/curl", "#!/bin/sh\nexit 6\n");
    f.write("site/registry-down", "");
    let (ok, out) = x();
    assert!(ok && out.starts_with("node 24.1.0: "), "offline: {out}");
    // nor does removing the last npm entry strand it
    f.manifest("{}\n");
    assert!(f.run(&["sync"]).status.success());
    let (ok, out) = x();
    assert!(ok && out.starts_with("node 24.1.0: "), "offline, no node in the store: {out}");
    // online again it gets a node of its own, and the store's goes
    f.executable("commands/curl", &curl);
    fs::remove_file(f.path("site/registry-down")).unwrap();
    assert!(x().1.starts_with("node 26.1.0: "));
    assert!(f.run(&["sync"]).status.success());
    assert!(!f.path("data/grabbit/node@lts").exists() && x().0);
}

const GNU: &str = if cfg!(target_arch = "aarch64") { "tool-aarch64-unknown-linux-gnu.tar.gz" } else { "tool-x86_64-unknown-linux-gnu.tar.gz" };
const MUSL: &str = if cfg!(target_arch = "aarch64") { "tool-aarch64-unknown-linux-musl.tar.gz" } else { "tool-x86_64-unknown-linux-musl.tar.gz" };
/// A library and a glibc no machine has.
const NO_LIB: (&str, &str) = ("libgcc_s.so.1", "libnope_.so.1");
const NEW_GLIBC: (&str, &str) = ("GLIBC_2.34", "GLIBC_2.94");
const NO_LOADER: (&str, &str) = ("/ld-linux-", "/no-linux-");

#[test]
fn a_program_that_cant_start_is_not_installed() {
    for (rename, why) in [
        (NO_LIB, "can't start here: libnope_.so.1 is missing"),
        (NEW_GLIBC, "can't start here: it needs GLIBC 2.94, newer than this system's"),
        (NO_LOADER, "which this system doesn't have"),
    ] {
        let f = Fixture::new();
        if !f.program("bad/tool", &[rename]) {
            return;
        }
        f.manifest("github:\n  tool: me/tool\n");
        f.fake_github(&[("v1", &[(GNU, "bad")])]);
        let err = failure(&f, &["sync"]);
        assert!(err.contains("tool") && err.contains(why), "{err}");
        assert_eq!(f.tree("data/grabbit/tool"), "(empty)", "nothing of it stays");
        assert!(!f.path("data/grabbit/bin/tool").is_symlink());

        // an update to it leaves the version that works
        f.program("good/tool", &[]);
        f.fake_github(&[("v1", &[(GNU, "good")])]);
        assert!(f.run(&["sync"]).status.success());
        f.fake_github(&[("v2", &[(GNU, "bad")]), ("v1", &[(GNU, "good")])]);
        assert!(failure(&f, &["update"]).contains(why));
        assert!(f.path("data/grabbit/bin/tool").exists());
        assert!(fs::read_to_string(f.path("config/grabbit/grabbit.lock")).unwrap().contains("version = \"v1\""));
    }
}

#[test]
fn the_other_libcs_build_is_used_when_the_first_cant_start() {
    let f = Fixture::new();
    if !f.program("bad/tool", &[NO_LIB]) {
        return;
    }
    f.program("good/tool", &[]);
    f.manifest("github:\n  tool: me/tool\n");
    let lock = || fs::read_to_string(f.path("config/grabbit/grabbit.lock")).unwrap();
    f.fake_github(&[("v1", &[(GNU, "bad"), (MUSL, "good")])]);
    assert!(f.run(&["sync"]).status.success());
    assert!(lock().contains(&format!("https://dl.invalid/v1/{MUSL}")), "{}", lock());
    assert!(String::from_utf8_lossy(&f.run(&["sync"]).stderr).contains("up to date"));
    // the next version: straight to the build that worked
    f.fake_github(&[("v2", &[(GNU, "bad"), (MUSL, "good")])]);
    fs::remove_file(f.path(&format!("site/v2/{GNU}"))).unwrap();
    assert!(f.run(&["update"]).status.success());
    assert!(lock().contains(&format!("https://dl.invalid/v2/{MUSL}")), "{}", lock());
    // a version without one: back to the build there is
    f.fake_github(&[("v3", &[(GNU, "good")])]);
    assert!(f.run(&["update"]).status.success());
    assert!(lock().contains(&format!("https://dl.invalid/v3/{GNU}")), "{}", lock());
    // neither starts: the first one's reason
    let f2 = Fixture::new();
    f2.program("bad/tool", &[NO_LIB]);
    f2.program("worse/tool", &[NEW_GLIBC]);
    f2.manifest("github:\n  tool: me/tool\n");
    f2.fake_github(&[("v1", &[(GNU, "bad"), (MUSL, "worse")])]);
    assert!(failure(&f2, &["sync"]).contains("libnope_.so.1 is missing"));
    // an asset you chose is the one you get
    f2.program("good/tool", &[]);
    f2.fake_github(&[("v1", &[(GNU, "bad"), (MUSL, "good")])]);
    f2.manifest(&format!("github:\n  tool: {{ src: me/tool, asset: {GNU} }}\n"));
    assert!(failure(&f2, &["sync"]).contains("libnope_.so.1 is missing"));
}

#[test]
fn a_part_that_cant_load_is_a_warning() {
    let f = Fixture::new();
    if !f.program("pack/bin/tool", &[]) {
        return;
    }
    f.program("pack/lib/helper", &[NO_LIB]);
    f.program("pack/lib/extension.so", &[NEW_GLIBC]);
    // what a package brings itself, another libc's or CPU's build, and what only looks like a program
    f.program("pack/lib/bundled", &[("libm.so.6", "libq.so.6")]);
    f.write("pack/lib/libq.so.6", "");
    f.program("pack/musl/helper", &[("libc.so.6", "libc.musl"), ("libm.so.6", "libz.so.9")]);
    f.program("pack/odd/helper", &[("libm.so.6", "libz.so.9")]);
    let odd = f.path("pack/odd/helper");
    let mut bytes = fs::read(&odd).unwrap();
    bytes[18] = 0xf3; // RISC-V
    fs::write(&odd, bytes).unwrap();
    f.program("pack/lib/libplugin.so", &[("libm.so.6", "libz.so.9")]);
    f.write("pack/lib/libtext.so", "INPUT(libc.so.6)\n");
    f.manifest("github:\n  tool: me/tool\n");
    f.fake_github(&[("v1", &[(GNU, "pack")])]);
    let out = f.run(&["sync"]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    let note = "a part of it (extension.so, helper) won't work: libnope_.so.1 is missing; it needs GLIBC 2.94, newer than this system's";
    assert!(out.status.success() && err.contains(note), "{err}");
    let doctor = String::from_utf8_lossy(&f.run(&["doctor"]).stdout).into_owned();
    assert!(doctor.contains(&format!("warning  tool: {note}")), "{doctor}");
}

#[test]
fn a_script_for_a_program_that_cant_start_is_a_warning() {
    let f = Fixture::new();
    if !f.program("pack/lib/tool", &[NO_LIB]) {
        return;
    }
    f.executable("pack/bin/tool", "#!/bin/sh\nexec ../lib/tool\n");
    f.manifest("github:\n  tool: me/tool\n  odd: me/tool\n");
    f.fake_github(&[("v1", &[(GNU, "pack")])]);
    let err = String::from_utf8_lossy(&f.run(&["sync"]).stderr).into_owned();
    assert!(err.contains("! tool can't start here: libnope_.so.1 is missing"), "{err}");
    // a copy that does start (the other libc's, say) is the one the script picks
    f.program("pack/other/tool", &[]);
    f.fake_github(&[("v2", &[(GNU, "pack")])]);
    assert!(!String::from_utf8_lossy(&f.run(&["update", "tool"]).stderr).contains("can't start"));
    // its own command as an interpreter
    f.executable("pack/bin/tool", "#!/usr/bin/env tool\n");
    f.fake_github(&[("v2b", &[(GNU, "pack")])]);
    assert!(!String::from_utf8_lossy(&f.run(&["update", "tool"]).stderr).contains("won't work"));
    // an interpreter this machine lacks
    f.executable("pack/bin/tool", "#!/usr/bin/env nope-lang\n");
    f.fake_github(&[("v3", &[(GNU, "pack")])]);
    let err = String::from_utf8_lossy(&f.run(&["update", "tool"]).stderr).into_owned();
    assert!(err.contains("a part of it (tool) won't work: it needs nope-lang, which isn't installed"), "{err}");
}

#[test]
fn a_node_that_cant_start_says_what_it_misses() {
    let f = Fixture::new();
    fake_node_site(&f, &["24.1.0"]);
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
    let top = format!("node-v26.1.0-linux-{arch}");
    fake_node_site(&f, &["24.1.0", "26.1.0"]);
    if !f.program(&format!("build/{top}/bin/node"), &[NO_LIB]) {
        return;
    }
    let tar = f.path(&format!("site/{top}.tar.gz"));
    assert!(Command::new("tar").arg("-czf").arg(&tar).arg("-C").arg(f.path("build")).arg(&top).status().unwrap().success());
    let sum = String::from_utf8(Command::new("sha256sum").arg(&tar).output().unwrap().stdout).unwrap();
    f.write("site/v26.1.0.sums", &format!("{}  {top}.tar.gz\n", sum.split(' ').next().unwrap()));
    // Debian's package manager names the package
    f.executable("commands/apt-cache", "#!/bin/sh\n[ \"$2\" = libnope-1 ] && echo Package: libnope-1\n");
    for other in ["dnf", "apk", "pacman"] {
        f.executable(&format!("commands/{other}"), "#!/bin/sh\nexit 1\n");
    }
    f.manifest("npm:\n  demo:\n");
    let err = failure(&f, &["sync"]);
    assert!(err.contains("node@lts") && err.contains("can't start here: libnope_.so.1 is missing (install libnope-1 with apt)"), "{err}");
    assert!(err.contains("✗ demo needs node@lts, which failed") && err.contains("failed: node@lts, and 1 that need what failed"), "{err}");
    assert!(!f.path("data/grabbit/bin/demo").is_symlink());
    // an older line that runs here is the way out
    f.manifest("toolchains: { node: \"24\" }\nnpm:\n  demo:\n");
    assert!(f.run(&["sync"]).status.success());
    assert!(stdout(&f, "demo").starts_with("node 24.1.0: "));
}

#[test]
fn an_appimage_that_cant_start_says_why() {
    let f = Fixture::new();
    if !f.program("bad/tool", &[NO_LOADER]) {
        return;
    }
    f.manifest("appimage:\n  tool: me/tool\n");
    f.fake_github(&[("v1", &[("tool.AppImage", "bad")])]);
    fs::copy(f.path("bad/tool"), f.path("site/v1/tool.AppImage")).unwrap();
    let err = failure(&f, &["sync"]);
    assert!(err.contains("its AppImage can't start here: it asks for the loader"), "{err}");
    // the one inside: libraries the image carries count as there
    let image = |lib: &str| f.executable("site/v1/tool.AppImage", &format!("#!/bin/sh\nmkdir -p squashfs-root/lib\ncp {} squashfs-root/AppRun\ntouch squashfs-root/lib/{lib}\n", f.path("inner/tool").display()));
    f.program("inner/tool", &[NO_LIB]);
    image("libother.so.1");
    assert!(failure(&f, &["sync"]).contains("tool can't start here: libnope_.so.1 is missing"));
    image("libnope_.so.1");
    assert!(f.run(&["sync"]).status.success());
}

#[test]
fn x_keeps_running_the_version_that_starts() {
    let f = Fixture::new();
    if !f.program("bad/tool", &[NO_LIB]) {
        return;
    }
    f.executable("good/tool", "#!/bin/sh\necho works\n");
    f.manifest("{}\n");
    f.fake_github(&[("v1", &[(GNU, "good")])]);
    let x = || {
        let out = f.run(&["x", "github:me/tool"]);
        (String::from_utf8_lossy(&out.stdout).trim().to_string(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    assert_eq!(x().0, "works");
    // a day later there is a version that can't start: said once, not downloaded on every run
    f.fake_github(&[("v2", &[(GNU, "bad")])]);
    let path = f.path("data/grabbit/.x/x.lock");
    let lock = fs::read_to_string(&path).unwrap();
    let old: String = lock.lines().map(|l| if l.starts_with("resolved") { "resolved = 1\n".into() } else { format!("{l}\n") }).collect();
    fs::write(&path, old).unwrap();
    let (out, err) = x();
    assert!(out == "works" && err.contains("libnope_.so.1 is missing") && err.contains("running the copy from an earlier run"), "{err}");
    let (out, err) = x();
    assert!(out == "works" && !err.contains("libnope_"), "{err}");
}

#[test]
fn an_electron_app_gets_a_menu_entry() {
    let f = Fixture::new();
    f.executable("app/Tool/bin/tool", "#!/bin/sh\n");
    f.write("app/Tool/chrome_100_percent.pak", "");
    f.write("app/Tool/resources/app/product.json", r#"{"nameLong":"The Tool\nExec=evil","nameShort":"Tool"}"#);
    f.write("app/Tool/resources/app/resources/linux/code.png", "");
    f.manifest("github:\n  tool: me/tool\n");
    f.fake_github(&[("v1", &[(GNU, "app")])]);
    assert!(f.run(&["sync"]).status.success());
    let entry = f.path("data/applications/grabbit-app-tool.desktop");
    let root = f.path("data/grabbit").display().to_string();
    assert_eq!(fs::read_to_string(&entry).unwrap(), format!(
        "[Desktop Entry]\nType=Application\nName=The Tool Exec=evil\nExec={root}/bin/tool %U\nIcon={root}/tool/v1/Tool/resources/app/resources/linux/code.png\nStartupNotify=true\nStartupWMClass=Tool\n"));
    f.manifest("{}\n");
    assert!(f.run(&["sync"]).status.success());
    assert!(!entry.exists(), "it goes with the package");
}

#[test]
fn doctor_finds_what_stopped_working() {
    let f = Fixture::new();
    let file = f.install("tool", "1", "tool");
    f.manifest("github:\n  tool: me/tool\n");
    if !f.program(file.strip_prefix(&f.0).unwrap().to_str().unwrap(), &[NO_LIB]) {
        return;
    }
    // a system update took a library away
    let out = f.run(&["doctor"]);
    let text = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    assert!(!out.status.success() && text.contains("tool can't start here: libnope_.so.1 is missing"), "{text}");
}

/// A uv that makes venvs and Pythons out of shell scripts and logs what it was asked.
fn fake_uv(f: &Fixture) {
    let arch = std::env::consts::ARCH;
    let top = format!("uv-{arch}-unknown-linux-gnu");
    let log = f.path("uv.log").display().to_string();
    f.executable(&format!("build/{top}/uv"), &format!(r##"#!/bin/sh
echo "$@" >> {log}
[ -n "$UV_NO_CONFIG$UV_CONFIG_FILE" ] || exit 9
for last; do :; done
case "$1 $2" in
"python list") v() {{ printf '{{"version":"%s","implementation":"cpython","variant":"default"}}' $1; }}; echo "[$(v 3.13.2),$(v 3.12.9),$(v 3.12.8)]" ;;
"python install") d=$last; while [ $# -gt 0 ]; do [ "$1" = --install-dir ] && dir=$2; shift; done
  h=$dir/cpython-$d-linux/bin; mkdir -p $h; printf '#!/bin/sh
echo python %s
' $d > $h/python3; chmod +x $h/python3 ;;
"venv "*) while [ $# -gt 0 ]; do [ "$1" = --python ] && py=$2; shift; done; mkdir -p "$last/bin"; ln -s "$py" "$last/bin/python"; touch "$last/bin/pip" "$last/bin/pip3" ;;
"pip install") [ -e {site}/pypi-down ] && exit 2
  while [ $# -gt 0 ]; do [ "$1" = --python ] && py=$2; shift; done; b=${{py%/python}}; n=${{last%%==*}}; v=${{last##*==}}
  printf '#!/bin/sh
echo %s on $("%s")
' "$last" "$py" > $b/$n; chmod +x $b/$n
  i=$b/../lib/python3/site-packages/$n-$v.dist-info; mkdir -p $i; echo "../../../bin/$n,," > $i/RECORD ;;
"pip compile") cat ;;
esac
"##, site = f.path("site").display()));
    f.executable(&format!("build/{top}/uvx"), "#!/bin/sh
");
    let tar = f.path(&format!("site/{top}.tar.gz"));
    assert!(Command::new("tar").arg("-czf").arg(&tar).arg("-C").arg(f.path("build")).arg(&top).status().unwrap().success());
    let sum = String::from_utf8(Command::new("sha256sum").arg(&tar).output().unwrap().stdout).unwrap();
    // https://api.github.com/repos/astral-sh/uv/releases/latest
    f.write("site/uv-release", &format!(
        "{{\"tag_name\":\"0.14.0\",\"assets\":[{{\"name\":\"{top}.tar.gz\",\"browser_download_url\":\"https://x.invalid/{top}.tar.gz\",\"digest\":\"sha256:{}\"}}]}}",
        sum.split(' ').next().unwrap()));
    let curl = fs::read_to_string(f.path("commands/curl")).unwrap();
    f.executable("commands/curl", &curl.replace("case $url in", &format!("case $url in *astral-sh/uv/releases/latest) file={} ;;", f.path("site/uv-release").display())));
}

#[test]
fn a_pypi_entry_changes_python_and_keeps_its_version() {
    let f = Fixture::new();
    fake_node_site(&f, &["24.1.0"]);
    fake_uv(&f);
    f.write("site/json", "{\"info\":{\"version\":\"1.0\"},\"releases\":{}}");
    f.manifest("pypi:\n  tool:\n");
    assert!(f.run(&["sync"]).status.success());
    assert!(f.path("data/grabbit/tool/1.0/bin/tool").exists());
    // 2.0 is out, but this is a sync: the same 1.0, on another python
    f.write("site/json", "{\"info\":{\"version\":\"2.0\"},\"releases\":{}}");
    f.manifest("pypi:\n  tool: { python: \"3.12\" }\n");
    let plan = String::from_utf8_lossy(&f.run(&["sync", "--dry-run"]).stdout).into_owned();
    assert!(plan.contains("install tool 1.0 again on python@3.12") && !plan.contains("resolve tool"), "{plan}");
    assert!(f.run(&["sync"]).status.success());
    assert_eq!(stdout(&f, "tool"), "tool==1.0 on python 3.12.9");
    // PyPI is down for the next change: 3.12 stays, with the tool that runs on it
    f.manifest("pypi:\n  tool: { python: \"3.13\" }\n");
    f.write("site/pypi-down", "");
    assert!(failure(&f, &["sync"]).contains("failed: tool"));
    assert_eq!(stdout(&f, "tool"), "tool==1.0 on python 3.12.9");
    fs::remove_file(f.path("site/pypi-down")).unwrap();
    assert!(f.run(&["sync"]).status.success());
    assert_eq!(stdout(&f, "tool"), "tool==1.0 on python 3.13.2");
    assert!(!f.path("data/grabbit/python@3.12").exists());
    // its python deleted by hand: doctor says so and sync mends it
    fs::remove_dir_all(f.path("data/grabbit/python@3.13")).unwrap();
    assert!(String::from_utf8_lossy(&f.run(&["doctor"]).stdout).contains("tool: locked artifact 1.0 is missing or incomplete"));
    assert!(f.run(&["sync"]).status.success());
    assert_eq!(stdout(&f, "tool"), "tool==1.0 on python 3.13.2");
    // a libs list resolves again for another python, and python on PATH is its venv's
    f.manifest("toolchains:\n  python: [\"3.12\"]\npypi:\n  libs: { libs: [tool==1.0], python: \"3.13\" }\n");
    assert!(f.run(&["sync"]).status.success());
    assert_eq!((stdout(&f, "python"), stdout(&f, "python3.12")), ("python 3.13.2".into(), "python 3.12.9".into()));
    let compiles = || fs::read_to_string(f.path("uv.log")).unwrap().matches("pip compile").count();
    assert_eq!(compiles(), 1);
    f.manifest("toolchains:\n  python: [\"3.12\"]\npypi:\n  libs: { libs: [tool==1.0], python: \"3.12\" }\n");
    assert!(f.run(&["sync"]).status.success());
    assert_eq!((stdout(&f, "python"), compiles()), ("python 3.12.9".into(), 2));
    assert!(String::from_utf8_lossy(&f.run(&["sync", "--dry-run"]).stdout).contains("Nothing to do"));
}

#[test]
fn uv_without_a_checksum_is_refused() {
    let f = Fixture::new();
    fake_node_site(&f, &["24.1.0"]);
    fake_uv(&f);
    let release = fs::read_to_string(f.path("site/uv-release")).unwrap();
    f.write("site/uv-release", &release.replace("\"digest\"", "\"other\""));
    f.manifest("toolchains:\n  uv:\n");
    assert!(failure(&f, &["sync"]).contains("uv 0.14.0 has no published checksum"));
    assert!(!f.path("data/grabbit/bin/uv").exists());
}

#[test]
fn toolchains_say_what_is_wrong() {
    let f = Fixture::new();
    let mut runs = Vec::new();
    for y in [
        "toolchains:\n  ruby: \"3.4\"\n",
        "toolchains:\n  go: 1.20\n",
        "toolchains:\n  python: \"3\"\n",
        "pypi:\n  ropper: { python: 3.10 }\n",
        "pypi:\n  ropper: { python: \"3\" }\n",
        "npm:\n  x: { python: \"3.12\" }\n",
        "npm:\n  node@24: y\n",
        "toolchains:\n  packages: { jq: }\n",
    ] {
        f.manifest(y);
        runs.push(format!("--- packages.yaml\n{y}{}", f.transcript(&["sync", "--dry-run"])));
    }
    f.manifest("toolchains:\n  node: [\"24\"]\npypi:\n  ropper: { python: \"3.12\" }\n");
    for args in [&["list"][..], &["sync", "--dry-run"], &["add", "toolchains:node@22"], &["remove", "toolchains:node@24"], &["remove", "uv@latest"]] {
        runs.push(f.transcript(args));
    }
    insta::with_settings!({ prepend_module_to_snapshot => false }, {
        insta::assert_snapshot!("toolchains", runs.join("\n\n"));
    });
}

// ---------- the read-only commands write nothing ----------

#[test]
fn read_only_commands_leave_the_store_alone() {
    let f = Fixture::new();
    f.seed();
    let config = "github:\n  demo: { src: owner/demo, bin: [demo] }\n  new: owner/new\nalpine:\n  packages: {jq: null}\n";
    f.manifest(config);
    let before = f.tree("data/grabbit");
    for args in [&["sync", "--dry-run"][..], &["doctor"], &["why", "demo"], &["why", "jq"], &["list"], &["info", "demo"], &["info", "jq"]] {
        f.run(args);
        assert_eq!(f.tree("data/grabbit"), before, "grabbit {} changed the store", args.join(" "));
        assert!(!f.path("data/grabbit/.lock").exists(), "grabbit {} created the writer lock", args.join(" "));
    }
}

// ---------- options: completions and man pages ----------

#[test]
fn completions_and_manpages_are_opt_in() {
    let f = Fixture::new();
    f.seed();
    f.write("data/grabbit/demo/1/complete/_demo", "#compdef demo\n");
    f.write("data/grabbit/demo/1/complete/demo.bash", "complete -F _demo demo\n");
    f.write("data/grabbit/demo/1/complete/demo.fish", "complete -c demo\n");
    f.write("data/grabbit/demo/1/lib/helpers.bash", "say() { echo hi; }\n");
    f.write("data/grabbit/demo/1/doc/demo.1", ".TH DEMO 1\n");
    f.write("data/grabbit/demo/1/lib/libdemo.so.1", "\x7fELF");
    f.write("data/grabbit/demo/1/node_modules/x/x.1", ".TH X 1\n");
    f.manifest("github:\n  demo: o/demo\n");
    let off = f.transcript(&["sync"]);
    f.manifest("options:\n  completions: true\n  manpages: true\ngithub:\n  demo: o/demo\n");
    let on = f.transcript(&["sync"]);
    f.manifest("options:\n  manpages: false\ngithub:\n  demo: o/demo\n");
    let off_again = f.transcript(&["sync"]);
    f.manifest("options:\n  colour: true\ngithub:\n  demo: o/demo\n");
    let bad = f.transcript(&["sync"]);
    f.manifest("github:\n  demo: o/demo\nshare:\n  image: alpine\n");
    let env_named_share = f.transcript(&["sync", "--dry-run"]);
    insta::with_settings!({ prepend_module_to_snapshot => false }, {
        insta::assert_snapshot!("completions_and_manpages", [off, on, off_again, bad, env_named_share].join("\n\n"));
    });
}

#[test]
fn a_removed_package_shows_in_its_section() {
    let f = Fixture::new();
    f.seed();
    f.install("other", "2", "other");
    f.manifest("github:\n  demo: o/demo\n  other: o/other\n");
    let first = f.transcript(&["sync"]); // records each package's section in the lock
    f.manifest("github:\n  demo: o/demo\n");
    let one_gone = f.transcript(&["sync"]);
    f.manifest("npm:\n");
    let section_empty = f.transcript(&["sync"]);
    insta::with_settings!({ prepend_module_to_snapshot => false }, {
        insta::assert_snapshot!("removed_in_section", [first, one_gone, section_empty].join("\n\n"));
    });
}

#[test]
fn bootstrap_adds_a_module_section() {
    let f = Fixture::new();
    f.fake_unshare();
    f.manifest("# mine\ngithub:\n  demo: o/demo\n");
    let unknown = f.transcript(&["env", "nope", "bootstrap"]);
    // the fixture's curl fails, so the image pull does; the section is added first
    let void = f.transcript(&["env", "void", "bootstrap"]);
    let config = fs::read_to_string(f.path("config/grabbit/packages.yaml")).unwrap();
    insta::with_settings!({ prepend_module_to_snapshot => false }, {
        insta::assert_snapshot!("bootstrap_adds_section", [unknown, void, format!("--- packages.yaml\n{config}")].join("\n\n"));
    });
}

#[test]
fn an_empty_section_is_bootstrapped() {
    let f = Fixture::new();
    f.fake_unshare();
    f.manifest("void:\n  packages:\n");
    snap("empty_section", &f, &[&["sync", "--dry-run"], &["sync"]]);
}

/// Two entries can run one command (remmina's launcher and its hidden URL handler). The menu
/// needs the visible one, whatever order the directory lists them in.
#[test]
fn a_hidden_desktop_entry_never_replaces_a_visible_one() {
    let f = Fixture::new();
    f.manifest("arch:\n  packages:\n    demo:\n");
    let gen_ = "data/grabbit/arch/gens/1";
    let entry = |dir: &str, file: &str, exec: &str, extra: &str| {
        f.write(&format!("{gen_}/usr/share/{dir}/{file}.desktop"), &format!("[Desktop Entry]\nType=Application\nName={file}\nExec={exec}\n{extra}"));
    };
    for cmd in ["first", "last", "deleted", "handler", "shown", "helper"] {
        f.executable(&format!("{gen_}/gen.bin/{cmd}"), "#!/bin/sh\n");
    }
    f.write(&format!("{gen_}/gen.runtime"), "");
    symlink("gens/1", f.path("data/grabbit/arch/current")).unwrap();
    symlink("current/gen.bin", f.path("data/grabbit/arch/bin")).unwrap();
    entry("applications", "org.first-file", "first -c %U", "NoDisplay=true\n");
    entry("applications", "org.first", "first %U", "");
    entry("applications", "org.last", "last %U", "NoDisplay=false\n");
    entry("applications", "org.last-file", "last -c %U", "NoDisplay=true\n");
    entry("applications", "deleted-a", "deleted", "Hidden=true\n");
    entry("applications", "deleted-b", "deleted", "");
    entry("applications", "deleted-c", "deleted", "Hidden=true\n");
    // nothing visible runs it: kept, it can be a file or URL handler
    entry("applications", "handler", "handler %u", "NoDisplay=true\n");
    // one file name in two directories
    entry("applications", "same", "shown", "");
    entry("menu/applications", "same", "helper", "NoDisplay=true\n");
    let out = f.run(&["env", "arch", "rollback", "1"]);
    assert!(out.status.success());
    let apps = f.path("data/applications");
    let mut names: Vec<_> = fs::read_dir(&apps).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["deleted-b", "handler", "org.first", "org.last", "same"].map(|n| format!("grabbit-arch-{n}.desktop")));
    let same = fs::read_to_string(apps.join("grabbit-arch-same.desktop")).unwrap();
    assert!(same.contains("/arch/bin/shown\n") && !same.contains("NoDisplay"), "{same}");
}
