//! Shared fixture for the CLI tests: a throwaway HOME with XDG dirs, a fake `commands/` dir first
//! on PATH (curl fails by default, so nothing reaches the network), and transcripts that show
//! everything a failing test needs: the command, exit status, stdout, stderr and the store tree.
//!
//! Every transcript is also printed to stderr, so `cargo test -- --show-output` (or
//! `--nocapture`) shows the full run of every test, passing or not.
#![allow(dead_code)]

use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Fixture(pub PathBuf);

impl Fixture {
    pub fn new() -> Self {
        Self::under(&std::env::temp_dir())
    }

    pub fn under(base: &Path) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = loop {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("grabbit-test-{}-{n}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => break path,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        };
        let fixture = Self(root);
        for d in ["config/grabbit", "data/grabbit/bin", "commands"] {
            fs::create_dir_all(fixture.0.join(d)).unwrap();
        }
        fixture.executable("commands/curl", "#!/bin/sh\nexit 99\n");
        fixture
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }

    pub fn write(&self, path: &str, text: &str) {
        let p = self.0.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    pub fn executable(&self, path: &str, text: &str) {
        self.write(path, text);
        fs::set_permissions(self.0.join(path), fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A real program at PATH: a copy of grabbit whose loader is asked for other names (OLD to NEW,
    /// of one length), so it needs what this machine doesn't have. False when the tests are built
    /// without a dynamic libc, where there is nothing to patch.
    pub fn program(&self, path: &str, renames: &[(&str, &str)]) -> bool {
        let mut bytes = fs::read(env!("CARGO_BIN_EXE_grabbit")).unwrap();
        for (old, new) in renames {
            assert_eq!(old.len(), new.len());
            let at: Vec<usize> = bytes.windows(old.len()).enumerate().filter(|(_, w)| *w == old.as_bytes()).map(|(i, _)| i).collect();
            if at.is_empty() {
                return false;
            }
            at.into_iter().for_each(|i| bytes[i..i + old.len()].copy_from_slice(new.as_bytes()));
        }
        self.executable(path, "");
        fs::write(self.0.join(path), bytes).unwrap();
        true
    }

    /// Serve api.github.com and its downloads from files: me/tool, its newest release first, each
    /// (tag, [(asset, a directory of the fixture it packs)]).
    pub fn fake_github(&self, releases: &[(&str, &[(&str, &str)])]) {
        let list: Vec<String> = releases.iter().map(|(tag, assets)| {
            let assets: Vec<String> = assets.iter().map(|(name, dir)| {
                self.write(&format!("site/{tag}/{name}"), "");
                assert!(Command::new("tar").arg("-czf").arg(self.path(&format!("site/{tag}/{name}"))).arg("-C").arg(self.path(dir)).arg(".").status().unwrap().success());
                format!(r#"{{"name":"{name}","browser_download_url":"https://dl.invalid/{tag}/{name}"}}"#)
            }).collect();
            format!(r#"{{"tag_name":"{tag}","assets":[{}]}}"#, assets.join(","))
        }).collect();
        self.write("site/latest", &list[0]);
        self.write("site/releases", &format!("[{}]", list.join(",")));
        self.executable("commands/curl", &format!(
            "#!/bin/sh\nfor a; do case $a in https://*) url=$a ;; esac; done\nwhile [ $# -gt 1 ]; do [ \"$1\" = -o ] && out=$2; shift; done\n\
             case $url in https://dl.invalid/*) file=${{url#https://dl.invalid/}} ;; */releases/latest) file=latest ;; */releases\\?*) file=releases ;; esac\n\
             file={}/$file\n[ -f \"$file\" ] || exit 22\nif [ -n \"$out\" ]; then cp \"$file\" \"$out\"; else cat \"$file\"; fi\n",
            self.path("site").display()));
    }

    /// A fake `unshare` that runs its command directly: these tests need no namespaces, and
    /// CI's util-linux 2.39 can't build grabbit's ID map.
    pub fn fake_unshare(&self) {
        self.executable("commands/unshare", "#!/bin/sh\nwhile :; do case $1 in --setuid|--setgid) shift 2 ;; --*) shift ;; *) exec \"$@\" ;; esac; done\n");
    }

    pub fn manifest(&self, text: &str) {
        self.write("config/grabbit/packages.yaml", text);
    }

    /// An installed github package NAME at VERSION with one command CMD, locked and linked.
    pub fn install(&self, name: &str, version: &str, cmd: &str) -> PathBuf {
        let rel = format!("data/grabbit/{name}/{version}/{cmd}");
        self.executable(&rel, &format!("#!/bin/sh\necho {name} {version}\n"));
        self.write(&format!("data/grabbit/{name}/{version}/.grabbit-ok"), "");
        let lock = self.path("config/grabbit/grabbit.lock");
        let mut text = fs::read_to_string(&lock).unwrap_or_default();
        writeln!(text, "[{name}]\nversion = '{version}'\nurl = 'https://example.invalid/{name}'").unwrap();
        fs::write(&lock, text).unwrap();
        let link = self.path(&format!("data/grabbit/bin/{cmd}"));
        let _ = fs::remove_file(&link);
        symlink(self.path(&rel), &link).unwrap();
        self.path(&rel)
    }

    /// The `demo` package at version 1, as most publication tests start.
    pub fn seed(&self) -> PathBuf {
        self.install("demo", "1", "demo")
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut path = vec![self.0.join("commands"), self.0.join("data/grabbit/bin")];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        let mut c = Command::new(env!("CARGO_BIN_EXE_grabbit"));
        c.args(args)
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("HOME", &self.0)
            .env("XDG_CONFIG_HOME", self.0.join("config"))
            .env("XDG_DATA_HOME", self.0.join("data"))
            .env("XDG_BIN_HOME", self.0.join("legacy-bin"))
            .env("NO_COLOR", "1")
            .env_remove("GITHUB_TOKEN");
        c
    }

    pub fn run(&self, args: &[&str]) -> Output {
        let out = self.command(args).output().unwrap();
        eprintln!("{}", self.render(args, &out, false));
        out
    }

    /// Run and return the redacted transcript: command, exit, stdout, stderr and the store tree.
    pub fn transcript(&self, args: &[&str]) -> String {
        let out = self.run(args);
        self.render(args, &out, true)
    }

    fn render(&self, args: &[&str], out: &Output, tree: bool) -> String {
        let mut t = String::new();
        writeln!(t, "$ grabbit {}", args.join(" ")).unwrap();
        writeln!(t, "exit: {}", out.status.code().map_or("signal".into(), |c| c.to_string())).unwrap();
        for (name, bytes) in [("stdout", &out.stdout), ("stderr", &out.stderr)] {
            let text = String::from_utf8_lossy(bytes);
            if !text.is_empty() {
                writeln!(t, "--- {name}\n{}", text.trim_end()).unwrap();
            }
        }
        if tree {
            writeln!(t, "--- store\n{}", self.tree("data/grabbit").trim_end()).unwrap();
        }
        self.redact(&t)
    }

    /// Every path under REL, sorted, with link targets; empty dirs are listed with a slash.
    pub fn tree(&self, rel: &str) -> String {
        fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
            let Ok(entries) = fs::read_dir(dir) else { return };
            let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
            entries.sort();
            if entries.is_empty() && dir != base {
                out.push(format!("{}/", dir.strip_prefix(base).unwrap().display()));
            }
            for p in entries {
                let name = p.strip_prefix(base).unwrap().display().to_string();
                match fs::symlink_metadata(&p) {
                    Ok(m) if m.is_symlink() => out.push(format!("{name} -> {}", fs::read_link(&p).unwrap().display())),
                    Ok(m) if m.is_dir() => walk(&p, base, out),
                    _ => out.push(name),
                }
            }
        }
        let mut lines = Vec::new();
        walk(&self.path(rel), &self.path(rel), &mut lines);
        if lines.is_empty() { "(empty)".into() } else { lines.join("\n") }
    }

    pub fn redact(&self, text: &str) -> String {
        text.replace(self.0.to_str().unwrap(), "[ROOT]")
    }

    pub fn assert_installed(&self, old: &Path) {
        assert_eq!(fs::read_link(self.0.join("data/grabbit/bin/demo")).unwrap(), old);
        assert!(old.is_file());
        let lock = fs::read_to_string(self.0.join("config/grabbit/grabbit.lock")).unwrap();
        assert!(lock.contains("https://example.invalid/demo"));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.0).is_err() {
            // environment generations hold files owned by subordinate ids
            let _ = Command::new("unshare")
                .args(["--user", "--map-root-user", "--map-users=auto", "--map-groups=auto", "rm", "-rf"])
                .arg(&self.0)
                .status();
        }
    }
}
