//! Local diagnostics for the configured profile and its environments.

use crate::{Lock, OK_MARK, Paths, Pkg, Res, env_pkg, read_dir, tools};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs::{self, File, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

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

fn desktop(path: &[PathBuf], x11: bool, wayland: Option<&Path>) {
    let socket = wayland.is_some_and(|p| fs::metadata(p).is_ok_and(|m| m.file_type().is_socket()));
    let display = match (socket, x11) {
        (true, true) => "Wayland and X11/XWayland",
        (true, false) => "Wayland",
        (false, true) => "X11",
        (false, false) => "no usable display detected",
    };
    println!("desktop  {display}");
    if let Some(p) = wayland.filter(|_| !socket) {
        println!("warning  Wayland socket {} is unavailable", p.display());
    }
    if let Some(p) = env::var_os("XAUTHORITY").map(PathBuf::from).filter(|p| x11 && !p.is_file()) {
        println!("warning  X11 authority file {} is unavailable", p.display());
    }
    if !available("gdbus", path) || env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|v| v.is_empty()) {
        println!("desktop  portal probe unavailable; requires gdbus and a session D-Bus address");
        return;
    }
    let interfaces = Command::new("gdbus").args([
        "call", "--session", "--timeout", "2", "--dest", "org.freedesktop.portal.Desktop",
        "--object-path", "/org/freedesktop/portal/desktop",
        "--method", "org.freedesktop.DBus.Introspectable.Introspect",
    ]).output();
    if let Ok(output) = interfaces && output.status.success() {
        let xml = String::from_utf8_lossy(&output.stdout);
        for name in ["OpenURI", "FileChooser", "ScreenCast", "Screenshot", "Settings"] {
            let state = if xml.contains(&format!("<interface name=\"org.freedesktop.portal.{name}\"")) { "available" } else { "unavailable" };
            println!("desktop  portal {name}: {state}");
        }
    } else {
        println!("desktop  portal unavailable on the session bus");
    }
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
    let mut needed = BTreeSet::new();
    if !pkgs.is_empty() || !envs.is_empty() {
        needed.insert("sha256sum");
    }
    if !envs.is_empty() {
        needed.extend(["bash", "curl", "tar", "unshare", "newuidmap", "newgidmap", "hardlink"]);
        if !available("/usr/bin/bwrap", &path) {
            needed.insert("bwrap");
        }
        if envs.iter().any(|c| !c.has_subids()) {
            findings.issue("no usable subordinate UID/GID ranges", "assign ranges for your account in /etc/subuid and /etc/subgid");
        }
    }
    let x11 = env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let wayland = env::var_os("WAYLAND_DISPLAY").filter(|v| !v.is_empty()).map(|name| {
        env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_default().join(name)
    });
    if !envs.is_empty() && (x11 || wayland.is_some()) {
        desktop(&path, x11, wayland.as_deref());
    }
    for (name, pkg) in pkgs {
        needed.extend(match pkg.kind().0 {
            // npm, pypi and go run on toolchains grabbit fetched
            tools::SECTION => &["curl", "tar"][..],
            "cargo" => &["cargo", "rustc"],
            "flathub" => &["flatpak"],
            "gem" => &["gem", "ruby"],
            "github" | "gitlab" | "codeberg" | "forgejo" | "feed" | "appimage" => &["curl"],
            _ => &[],
        });
        if pkg.build.is_some() {
            needed.insert("tar");
        }
        if let Some(entry) = lock.get(name) {
            let artifact = paths.installed_dir(name, entry);
            if store_idle && (!artifact.join(OK_MARK).is_file() || tools::broken(pkg, &artifact)) {
                findings.issue(format!("{name}: locked artifact {} is missing or incomplete", entry.version), "run grabbit sync");
            } else if store_idle && let Ok(commands) = crate::bins(name, pkg, &artifact) {
                let needs = crate::look(name, pkg, &artifact);
                match needs.unusable() {
                    Some(why) => findings.issue(format!("{name} {why}"), "install what it needs, or hold an older version that runs here"),
                    None => needs.notes().iter().for_each(|n| println!("warning  {name}: {n}")),
                }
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
                    needed.insert("unzip");
                } else if url.ends_with(".tar") || crate::ARCHIVES.iter().any(|suffix| url.ends_with(suffix)) {
                    needed.insert("tar");
                }
            }
            if entry.hash.as_deref().is_some_and(|h| h.starts_with("sha512:")) {
                needed.insert("sha512sum");
            }
        }
    }
    let total = needed.len();
    let mut missing = 0;
    for tool in needed {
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
            let (display, binds, ro_binds) = ctx.desktop_settings();
            if wayland.is_some() && !x11 && display == "x11" {
                println!("warning  env {}: display: x11 requires XWayland in this session", ctx.name);
            }
            if (x11 || wayland.is_some()) && current.is_dir() &&
                ["gio", "gdbus"].iter().any(|tool| !env_pkg::Ctx::generation_has_tool(&current, tool))
            {
                println!("desktop  env {}: portal opening needs gio and gdbus inside the generation", ctx.name);
            }
            for bind in binds.iter().chain(ro_binds) {
                if !Path::new(bind).exists() {
                    println!("warning  env {}: configured mount {bind} is unavailable on the host", ctx.name);
                } else if current.is_dir() && !current.join(bind.trim_start_matches('/')).exists() {
                    println!("warning  env {}: configured mount {bind} has no mount point in the active generation", ctx.name);
                }
            }
            if let Ok(root) = current.canonicalize() {
                for bind in ro_binds.iter().filter(|b| Path::new(b).exists()) {
                    let point = root.join(bind.trim_start_matches('/'));
                    if point.exists() && (point.canonicalize().ok().as_ref() != Some(&point) ||
                        if Path::new(bind).is_dir() { !point.is_dir() } else { !point.is_file() })
                    {
                        println!("warning  env {}: read-only mount {bind} targets a symlink or has the wrong type", ctx.name);
                    }
                }
            }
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
