//! Real environment builds: they pull the Alpine image and packages, need bwrap, user
//! namespaces and subordinate ids, and take about a minute. Skipped by default; run with
//!   cargo test --release --test env_live -- --ignored --nocapture
//! Each step's full transcript is printed, so a failure shows the build log.

mod common;

use common::Fixture;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::thread::sleep;
use std::time::{Duration, Instant};

fn text(out: &Output) -> (String, String) {
    (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

fn ok(f: &Fixture, args: &[&str]) -> String {
    let out = f.run(args);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "grabbit {} failed:\n{stdout}\n{stderr}", args.join(" "));
    stdout
}

fn live() -> Fixture {
    let f = Fixture::new();
    fs::remove_file(f.path("commands/curl")).unwrap(); // the real network this time
    f
}

#[test]
#[ignore = "builds a real Alpine environment: network, bwrap and subordinate ids"]
fn alpine_build_run_shadow_and_rollback() {
    let f = live();
    let host_has_ls = ["/usr/bin/ls", "/bin/ls"].iter().any(|p| fs::metadata(p).is_ok());
    let bin = |c: &str| f.path(&format!("data/grabbit/bin/{c}"));

    // generation 1: jq is the package's own name, so it is exported; coreutils' ls is the host's
    f.manifest("alpine:\n  packages:\n    jq: { testcmd: jq --version }\n    coreutils:\n");
    let preview = ok(&f, &["sync", "--dry-run"]);
    assert!(preview.contains("env alpine: initialize"), "{preview}");
    ok(&f, &["sync"]);
    assert!(bin("jq").exists(), "jq not exported");
    assert_eq!(bin("ls").exists(), !host_has_ls, "host-shadow rule: ls exported although the host has one");
    assert!(ok(&f, &["sync", "--dry-run"]).contains("keep current generation"), "a second sync would rebuild");

    // env run: arguments verbatim (spaces, a leading dash, a literal --) and the exit status
    let out = f.run(&["env", "alpine", "run", "--", "sh", "-c", r#"printf '<%s>' "$@"; exit 7"#, "sh", "a b", "-x", "--", ""]);
    assert_eq!(out.status.code(), Some(7), "{:?}", text(&out));
    assert_eq!(text(&out).0, "<a b><-x><--><>");
    let out = f.run(&["env", "alpine", "run", "--", "cat", "/etc/alpine-release"]);
    assert!(out.status.success() && !out.stdout.is_empty(), "{:?}", text(&out));

    // generation 2: a bin rename and listing ls under bin: makes the environment's copy win
    f.manifest("alpine:\n  packages:\n    jq: { testcmd: jq --version, bin: { jqq: jq } }\n    coreutils: { bin: [ls] }\n");
    assert!(ok(&f, &["sync", "--dry-run"]).contains("env alpine:"));
    ok(&f, &["sync"]);
    assert!(bin("ls").exists(), "ls listed under bin: but not exported");
    let out = f.run(&["why", "ls"]);
    assert!(text(&out).0.contains("environment alpine (generation 2)"), "{:?}", text(&out));
    let jqq = std::process::Command::new(bin("jqq")).arg("--version").output().unwrap();
    assert!(String::from_utf8_lossy(&jqq.stdout).starts_with("jq-"), "{:?}", text(&jqq));

    // rollback to generation 1 drops what generation 2 exported
    let list = ok(&f, &["env", "alpine", "list"]);
    assert!(list.contains('1') && list.contains('2'), "{list}");
    ok(&f, &["env", "alpine", "diff", "1", "2"]);
    ok(&f, &["env", "alpine", "rollback", "1"]);
    assert!(!bin("jqq").exists(), "rollback kept generation 2's exports");
    let out = f.run(&["doctor"]);
    assert!(out.status.success(), "doctor after rollback: {:?}", text(&out));
}

/// Wait up to ten seconds for a file.
fn appears(p: &Path) -> bool {
    (0..100).any(|_| p.exists() || { sleep(Duration::from_millis(100)); false })
}

/// What happens to processes around a command: daemons outlive it without holding it up, a
/// killed runner takes everything down, and a build's testcmds leave nothing.
#[test]
#[ignore = "builds a real Alpine environment: network, bwrap and subordinate ids"]
fn background_processes() {
    let f = live();
    let (tested, kept) = (f.path("testcmd-ran"), f.path("testcmd-left"));
    let testcmd = format!("touch {}; setsid sh -c 'sleep 2; touch {}' >/dev/null 2>&1 </dev/null & sleep 0.5", tested.display(), kept.display());
    f.manifest(&format!("alpine:\n  packages:\n    jq:\n      testcmd: \"{testcmd}\"\n"));
    ok(&f, &["sync"]);
    let synced = Instant::now();
    assert!(tested.exists(), "the testcmd did not run");

    let runner = f.path("data/grabbit/.grabbit-run");
    // env resets signals the test's own caller may ignore; it execs, so the pid is the runner's
    let cmd = |script: &str| {
        let mut c = Command::new("env");
        c.args(["--default-signal=INT,HUP,TERM"]).arg(&runner).args(["sh", "-c", script]).env("GRABBIT_HOME", f.path("data/grabbit/alpine"));
        c
    };

    // A daemon holds up neither the command nor a caller reading its output to the end.
    let left = f.path("left");
    let start = Instant::now();
    let out = cmd(&format!("setsid sh -c 'sleep 4; touch {}' >/dev/null 2>&1 </dev/null & echo out; echo err >&2; exit 3", left.display())).output().unwrap();
    assert!(start.elapsed() < Duration::from_secs(3), "waited for the daemon: {:?}", start.elapsed());
    assert_eq!((out.status.code(), text(&out)), (Some(3), ("out\n".into(), "err\n".into())));
    // Nor a writer on its stdin.
    let start = Instant::now();
    let piped = format!("yes | GRABBIT_HOME={} {} sh -c 'head -n1; setsid sleep 4 >/dev/null 2>&1 </dev/null &'", f.path("data/grabbit/alpine").display(), runner.display());
    assert_eq!(text(&Command::new("bash").args(["-c", &piped]).output().unwrap()).0, "y\n");
    assert!(start.elapsed() < Duration::from_secs(3), "the writer was held up: {:?}", start.elapsed());

    // Every way of killing the runner reaches the command and what it put in the background.
    let mut leaks = Vec::new();
    for sig in ["KILL", "TERM", "INT", "HUP"] {
        let (up, fg, bg) = (f.path(&format!("{sig}-up")), f.path(&format!("{sig}-fg")), f.path(&format!("{sig}-bg")));
        let script = format!("setsid sh -c 'sleep 2; touch {}' & touch {}; sleep 2; touch {}", bg.display(), up.display(), fg.display());
        let mut child = cmd(&script).spawn().unwrap();
        assert!(appears(&up), "{sig}: the command never started");
        assert!(child.try_wait().unwrap().is_none(), "{sig}: the command ended early");
        assert!(Command::new("bash").args(["-c", &format!("kill -{sig} {}", child.id())]).status().unwrap().success());
        assert!(!child.wait().unwrap().success(), "{sig}");
        leaks.extend([fg, bg]);
    }
    // Also while the sandbox is still being set up.
    for ms in (0..200).step_by(10) {
        let leak = f.path(&format!("early-{ms}"));
        let mut child = cmd(&format!("sleep 2; touch {}", leak.display())).spawn().unwrap();
        sleep(Duration::from_millis(ms));
        child.kill().unwrap();
        child.wait().unwrap();
        leaks.push(leak);
    }

    // A stream the caller closed is closed for the command too; setup errors are shown.
    let closed = format!("GRABBIT_HOME={} {} sh -c 'echo x' >&-", f.path("data/grabbit/alpine").display(), runner.display());
    assert!(!Command::new("bash").args(["-c", &closed]).status().unwrap().success(), "a write to a closed stdout succeeded");
    fs::create_dir_all(f.path("empty/usr")).unwrap();
    let out = cmd("true").env("GRABBIT_GEN", f.path("empty")).output().unwrap();
    assert!(!out.status.success() && text(&out).1.contains("bwrap: "), "{:?}", text(&out));

    assert!(appears(&left), "the daemon died with its command");
    sleep(Duration::from_secs(3));
    assert!(synced.elapsed() > Duration::from_secs(3) && !kept.exists(), "a testcmd's background process outlived it");
    leaks.retain(|p| p.exists());
    assert!(leaks.is_empty(), "outlived the killed runner: {leaks:?}");
}

/// A build's gc and an explicit one leave a generation alone while a program runs from it, and
/// delete it once the program has ended.
#[test]
#[ignore = "builds a real Alpine environment: network, bwrap and subordinate ids"]
fn gc_keeps_a_generation_in_use() {
    let f = live();
    let generation = |n: u32| f.path(&format!("data/grabbit/alpine/gens/{n}"));
    let build = |pkgs: &[&str]| {
        let listed: String = pkgs.iter().map(|p| format!("    {p}:\n")).collect();
        f.manifest(&format!("alpine:\n  keep: 1\n  packages:\n{listed}"));
        let preview = ok(&f, &["sync", "--dry-run"]);
        let out = f.run(&["sync"]);
        assert!(out.status.success(), "{:?}", text(&out));
        (preview, text(&out).1)
    };
    build(&["jq"]);
    let (up, go, wrote) = (f.path("up"), f.path("go"), f.path("wrote"));
    let script = format!("touch {}; i=0; while [ ! -e {} ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; touch {}", up.display(), go.display(), wrote.display());
    let mut app = f.command(&["env", "alpine", "run", "--", "sh", "-c", &script]).spawn().unwrap();
    assert!(appears(&up), "the program never started");

    let (preview, log) = build(&["jq", "tree"]);
    assert!(!preview.contains("remove old generations"), "{preview}");
    assert!(log.contains("keeping generation 1, still in use"), "{log}");
    ok(&f, &["env", "alpine", "gc"]);
    assert!(generation(1).is_dir(), "deleted under a running program");

    // the program still sees its files; an unused generation goes as before
    build(&["jq", "tree", "less"]);
    assert!(generation(1).is_dir() && !generation(2).exists());
    fs::write(&go, "").unwrap();
    assert!(app.wait().unwrap().success() && wrote.exists(), "the program lost its filesystem");
    ok(&f, &["env", "alpine", "gc"]);
    assert!(!generation(1).exists() && generation(3).is_dir(), "not deleted after the program ended");

    // A sandbox still being set up, and the raw-mode helper (stand-ins: only the names and
    // arguments count, the real helper serves the real store alone).
    let old = generation(3).display().to_string();
    for (n, (name, args)) in [("bwrap", vec!["--ro-bind", &old, "/"]), ("grabbit-raw", vec!["--box", "alpine", "current", "/"])].into_iter().enumerate() {
        let (old, new) = (3 + n as u32, 4 + n as u32);
        f.executable(&format!("stand-in/{name}"), "#!/bin/sh\nread x\n");
        let mut held = Command::new(f.path(&format!("stand-in/{name}"))).args(&args).stdin(std::process::Stdio::piped()).spawn().unwrap();
        build(if n == 0 { &["jq"] } else { &["jq", "tree"] });
        assert!(generation(old).is_dir() && generation(new).is_dir(), "{name}: deleted generation {old}");
        drop(held.stdin.take());
        held.wait().unwrap();
        ok(&f, &["env", "alpine", "gc"]);
        assert!(!generation(old).exists() && generation(new).is_dir(), "{name}: generation {old} left");
    }
}
