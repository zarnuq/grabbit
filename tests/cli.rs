//! Transcript tests: each runs grabbit in a throwaway HOME and snapshots the whole transcript
//! (command, exit status, stdout, stderr, store tree) in tests/snapshots/. A change in any of
//! them fails with a full diff. After a deliberate change, rerun with `INSTA_UPDATE=always`
//! and read the snapshot diff before committing it.

mod common;

use common::Fixture;
use std::fs::{self, File};
use std::os::unix::fs::symlink;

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
