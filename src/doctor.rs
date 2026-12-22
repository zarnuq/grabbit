//! Local diagnostics for the configured profile and its environments.

use crate::{Lock, OK_MARK, PYTHON, Paths, Pkg, Res, env_pkg, read_dir};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const RAW: &str = "/usr/local/libexec/grabbit-raw";

#[derive(Default)]
struct Findings {
    failed: usize,
    skipped: usize,
}

impl Findings {
    fn issue(&mut self, message: impl std::fmt::Display, fix: impl std::fmt::Display) {
        self.failed += 1;
        println!("problem  {message}\n         Fix: {fix}");
    }
}

fn executable(m: &Metadata) -> bool {
    m.is_file() && m.mode() & 0o111 != 0
}

fn available(tool: &str, path: &[PathBuf]) -> bool {
    if tool.starts_with('/') {
        return fs::metadata(tool).is_ok_and(|m| executable(&m));
    }
    path.iter().any(|dir| fs::metadata(dir.join(tool)).is_ok_and(|m| executable(&m)))
}

/// Keep the shared lock while inspecting staging paths. A missing lock is normal in a new store.
fn idle(path: &Path) -> Result<Option<File>, ()> {
    match File::open(path) {
        Ok(file) => file.try_lock_shared().map(|()| Some(file)).map_err(|_| ()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

fn check_links(findings: &mut Findings, directory: &Path, repair: &str) {
    for link in read_dir(directory) {
        check_link(findings, &link, repair);
    }
}

fn check_link(findings: &mut Findings, link: &Path, repair: &str) {
    if let Ok(target) = fs::read_link(link)
        && let Err(error) = fs::metadata(link)
    {
        findings.issue(format!("{} -> {}: {error}", link.display(), target.display()), repair);
    }
}

fn stage(findings: &mut Findings, path: &Path, fix: &str) {
    if fs::symlink_metadata(path).is_ok() {
        findings.issue(format!("leftover staging path {}", path.display()), fix);
    }
}

fn check_raw(findings: &mut Findings, environment: &str, elevate: &str, path: &[PathBuf]) {
    match fs::metadata(RAW) {
        Ok(m) if executable(&m) && m.uid() == 0 && m.mode() & 0o022 == 0 => {
            if m.mode() & 0o4000 != 0 {
                println!("ok       env {environment}: root-owned setuid helper at {RAW}, mode {:04o}, GID {} (group eligibility unchecked)", m.mode() & 0o7777, m.gid());
                return;
            }
            let tool = if elevate.is_empty() && available("doas", path) {
                "doas"
            } else if elevate.is_empty() {
                "sudo"
            } else {
                elevate
            };
            if matches!(tool, "sudo" | "doas") && available(tool, path) {
                println!("ok       env {environment}: root-owned helper at {RAW}, elevation via {tool} (policy unchecked)");
            } else {
                findings.issue(format!("env {environment}: elevation tool {tool} is unavailable or unsupported"), "set elevate: sudo or elevate: doas and install the selected tool");
            }
        }
        _ => findings.issue(format!("env {environment}: {RAW} is missing or has unsafe ownership or mode"), "install the root-owned raw helper as described in Environments.md"),
    }
}

pub(super) fn run(paths: &Paths, pkgs: &BTreeMap<String, Pkg>, envs: &[env_pkg::Ctx], lock: &BTreeMap<String, Lock>) -> Res<()> {
    let path = env::var_os("PATH").map(|v| env::split_paths(&v).collect::<Vec<_>>()).unwrap_or_default();
    let mut findings = Findings::default();
    let store_lock = idle(&paths.store.join(".lock"));
    let store_idle = store_lock.is_ok();
    let mut expected_commands = BTreeSet::new();
    if fs::metadata(&paths.config).is_err_and(|error| error.kind() == ErrorKind::NotFound) {
        findings.issue(format!("manifest {} is missing", paths.config.display()), "create packages.yaml with the sources described in Configuration.md");
    }
    let mut tools = BTreeSet::new();
    if !pkgs.is_empty() || !envs.is_empty() {
        tools.insert("sha256sum");
    }
    if !envs.is_empty() {
        tools.extend(["bash", "curl", "tar", "unshare", "newuidmap", "newgidmap", "hardlink"]);
        if !available("/usr/bin/bwrap", &path) {
            tools.insert("bwrap");
        }
        if envs.iter().any(|c| !c.has_subids()) {
            findings.issue("no usable subordinate UID/GID ranges", "assign ranges for your account in /etc/subuid and /etc/subgid");
        }
    }
    for (name, pkg) in pkgs {
        tools.extend(match pkg.kind().0 {
            "npm" => &["npm"][..],
            "pypi" => &[PYTHON],
            "cargo" => &["cargo", "rustc"],
            "flathub" => &["flatpak"],
            "go" => &["go"],
            "gem" => &["gem", "ruby"],
            "github" | "gitlab" | "codeberg" | "forgejo" | "feed" | "appimage" => &["curl"],
            _ => &[],
        });
        if pkg.build.is_some() {
            tools.insert("tar");
        }
        if let Some(entry) = lock.get(name) {
            let artifact = paths.installed_dir(name, entry);
            if store_idle && !artifact.join(OK_MARK).is_file() {
                findings.issue(format!("{name}: locked artifact {} is missing or incomplete", entry.version), "run grabbit sync");
            } else if store_idle && let Ok(commands) = crate::bins(name, pkg, &artifact) {
                expected_commands.extend(commands.into_iter()
                    .filter(|(cmd, target)| !matches!(cmd.as_str(), "" | "." | "..") && !cmd.contains('/') && target.is_file())
                    .map(|(cmd, _)| cmd));
            }
            if store_idle && let Some(dest) = &entry.dest {
                let repair = "run grabbit sync to recreate the destination";
                match fs::read_link(dest) {
                    Ok(target) if crate::is_dest_target(&target, &artifact) => check_link(&mut findings, Path::new(dest), repair),
                    Err(error) if error.kind() == ErrorKind::NotFound => findings.issue(format!("{name}: destination {dest} is missing"), repair),
                    _ => findings.issue(format!("{name}: destination {dest} does not point at its locked artifact"), "inspect the destination and move any conflicting entry before running grabbit sync"),
                }
            }
            if let Some(url) = &entry.url {
                let url = url.split(['?', '#']).next().unwrap_or(url);
                if url.ends_with(".zip") {
                    tools.insert("unzip");
                } else if url.ends_with(".tar") || crate::ARCHIVES.iter().any(|suffix| url.ends_with(suffix)) {
                    tools.insert("tar");
                }
            }
            if entry.hash.as_deref().is_some_and(|h| h.starts_with("sha512:")) {
                tools.insert("sha512sum");
            }
        }
    }
    let total = tools.len();
    let mut missing = 0;
    for tool in tools {
        if !available(tool, &path) {
            missing += 1;
            findings.issue(format!("{tool} is unavailable"), format!("install the package providing {tool}"));
        }
    }
    println!("tools    {} / {total} available", total - missing);
    if !(pkgs.is_empty() && envs.is_empty()) && !path.iter().any(|p| p == &paths.bin) {
        let real = paths.bin.canonicalize();
        if !path.iter().any(|p| p.canonicalize().is_ok_and(|p| real.as_ref().is_ok_and(|r| *r == p))) {
            findings.issue(format!("profile {} is missing from PATH", paths.bin.display()), format!("add {} to PATH in your shell configuration", paths.bin.display()));
        }
    }

    if store_idle {
        check_links(&mut findings, &paths.bin, "run grabbit sync to refresh the profile");
        stage(&mut findings, &paths.store.join("bin.new"), "run grabbit sync to refresh the profile");
        stage(&mut findings, &paths.store.join("bin.old"), "inspect the older profile and remove it if it is no longer needed");
        stage(&mut findings, &paths.lock.with_extension("lock.tmp"), "run grabbit sync to publish the lockfile");
        stage(&mut findings, &paths.config.with_extension("yaml.new"), "compare the staged manifest with packages.yaml before removing it");
        for name in pkgs.keys() {
            for path in read_dir(&paths.store.join(name)) {
                if path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n == ".src" || n.starts_with(".dl-")) {
                    stage(&mut findings, &path, "run grabbit sync to prune the staged package files");
                }
            }
        }
    } else {
        findings.skipped += 1;
        println!("skipped  store: profile inspection, because the writer lock is held or unreadable");
    }
    for ctx in envs {
        let bin = ctx.bin_dir();
        let home = bin.parent().expect("an environment's bin has a parent");
        let restore = format!("run grabbit env {} switch", ctx.name);
        let env_lock = if store_idle { idle(&home.join(".lock")) } else { Err(()) };
        if store_idle && env_lock.is_err() {
            findings.skipped += 1;
            println!("skipped  env {}: its lock is held or unreadable", ctx.name);
        }
        if let Ok(_env_lock) = env_lock {
            let current = home.join("current");
            match fs::read_link(&current) {
                Ok(_) => check_link(&mut findings, &current, &restore),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    println!("env      {} has no active generation; run grabbit sync or grabbit env {} bootstrap", ctx.name, ctx.name);
                }
                Err(error) => findings.issue(format!("{}: {error}", current.display()), &restore),
            }
            check_link(&mut findings, &bin, &restore);
            check_links(&mut findings, &bin, &restore);
            expected_commands.extend(read_dir(&bin).into_iter()
                .filter(|link| link.is_file())
                .filter_map(|link| Some(link.file_name()?.to_str()?.to_string())));
            for name in ["bin.new", "current.new", ".bin.next"] {
                stage(&mut findings, &home.join(name), &restore);
            }
            for generation in read_dir(&home.join("gens")) {
                if generation.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.strip_suffix(".tmp").is_some_and(|n| n.parse::<u64>().is_ok())) {
                    stage(&mut findings, &generation, &restore);
                }
            }
        }
        let (raw, elevate) = ctx.raw_settings();
        if !raw.is_empty() || !elevate.is_empty() {
            let default = env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share/grabbit").join(&ctx.name));
            if default.as_deref() != Some(home) {
                findings.issue(format!("env {}: raw mode cannot use {}", ctx.name, home.display()), "use the standard ~/.local/share/grabbit/NAME path for raw mode");
            }
            check_raw(&mut findings, &ctx.name, elevate, &path);
        }
    }
    for cmd in expected_commands {
        let link = paths.bin.join(cmd);
        if fs::symlink_metadata(&link).is_err_and(|error| error.kind() == ErrorKind::NotFound) {
            findings.issue(format!("expected profile command {} is missing", link.display()), "run grabbit sync to refresh the profile");
        }
    }
    match (findings.failed, findings.skipped) {
        (0, 0) => {
            println!("ok       no local problems found");
            Ok(())
        }
        (0, s) => Err(format!("doctor skipped {s} check(s); run it again when no other grabbit command is running")),
        (n, _) => Err(format!("doctor found {n} local problem(s)")),
    }
}
