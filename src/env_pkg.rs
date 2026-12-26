//! Distro environments: a `<env>:` section of packages.yaml, settings plus `packages:`.
//!
//! An environment is a root filesystem: a Docker Hub image (generation 0) plus what its package
//! manager (apt, or pacman) installs on top, rebuilt as numbered generations you can roll back. Commands run
//! through the grabbit-run runner (bubblewrap, the generation as `/`; embedded below and
//! installed beside grabbit's links). Ported from kbinbox, whose names survive only inside the
//! generations (/root/.kbinbox, /usr/lib/kbinbox) so old generations keep working; the
//! on-disk layout is unchanged, so generations it built keep working. An environment lives in
//! the store beside the packages (`~/.local/share/grabbit/<env>`), which is also the only place
//! raw mode's setuid helper looks.

use crate::{Pkg, Res, run, run_with_input, verify};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsString, c_int, c_long, c_uint};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::ui;

/// Builtin source kinds; an environment can't take one of these names.
pub const RESERVED: &[&str] = &[
    "github", "gitlab", "codeberg", "forgejo", "appimage", "flathub", "npm", "pypi", "cargo", "go", "gem", "feed", "https", "http", "bin", "share", "defaults", "options", "toolchains",
];

const RUNNER: &str = include_str!("../runner/grabbit-run");
const DESKTOP_OPEN: &str = include_str!("../runner/xdg-open");
const GENERATION_BIN: &str = "gen.bin";
const GENERATION_RUNTIME: &str = "gen.runtime";
const ACTIVE_BIN: &str = "current/gen.bin";

/// Exchange directory entries in one operation, including a directory and a symlink.
pub fn exchange_paths(a: &Path, b: &Path) -> std::io::Result<()> {
    // the raw syscall: musl (the static release builds) has no renameat2 wrapper
    unsafe extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
    }
    #[cfg(target_arch = "x86_64")]
    const SYS_RENAMEAT2: c_long = 316;
    #[cfg(target_arch = "aarch64")]
    const SYS_RENAMEAT2: c_long = 276;
    const AT_FDCWD: c_int = -100;
    const RENAME_EXCHANGE: c_uint = 2;
    let a = CString::new(a.as_os_str().as_bytes())?;
    let b = CString::new(b.as_os_str().as_bytes())?;
    if unsafe { syscall(SYS_RENAMEAT2, AT_FDCWD, a.as_ptr(), AT_FDCWD, b.as_ptr(), RENAME_EXCHANGE) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Put the runner in the store as `.grabbit-run` when it differs; return its path. Environments'
/// commands are links or wrappers that run it; the profile links `grabbit-run` to it.
pub fn install_runner(store: &Path) -> Res<PathBuf> {
    let p = store.join(".grabbit-run");
    install_script(&store.join(".desktop-bin/xdg-open"), DESKTOP_OPEN)?;
    install_script(&p, RUNNER)?;
    Ok(p)
}

fn install_script(p: &Path, script: &str) -> Res<()> {
    if fs::read_to_string(p).is_ok_and(|cur| cur == script) {
        return Ok(());
    }
    let store = p.parent().expect("installed script has a parent");
    fs::create_dir_all(store).map_err(es)?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_nanos());
    let tmp = store.join(format!(".{}.{}.{stamp}.new", p.file_name().expect("installed script has a name").to_string_lossy(), std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(es)?;
    if let Err(e) = file
        .write_all(script.as_bytes())
        .and_then(|_| file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o755)))
        .and_then(|_| fs::rename(&tmp, p))
    {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", p.display()));
    }
    Ok(())
}

/// A name that is safe as a file name in bin/ and inside a generated shell wrapper.
fn safe_cmd(n: &str) -> bool {
    !n.is_empty() && !n.starts_with(['.', '-']) && n.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c))
}

/// A built-in distro preset: settings an environment section gets unless it writes them, and
/// packages it gets unless it lists them. A section named after one uses it; `module: NAME`
/// picks one for any section, and `module: none` turns it off.
pub struct Module {
    pub name: &'static str,
    /// YAML, the same keys as a section
    pub settings: &'static str,
    pub packages: &'static [&'static str],
}

pub const MODULES: &[Module] = &[
    Module {
        name: "kali",
        settings: "image: kalilinux/kali-last-release\nsources: ['deb http://http.kali.org/kali kali-last-snapshot main contrib non-free non-free-firmware']",
        // the menu entries and icons grabbit exports for listed tools (the Wayland plugin: display)
        packages: &["kali-menu"],
    },
    Module {
        name: "debian",
        settings: "image: debian:stable-slim\nsources: ['deb http://deb.debian.org/debian stable main contrib non-free non-free-firmware', 'deb http://deb.debian.org/debian stable-updates main contrib non-free non-free-firmware', 'deb http://deb.debian.org/debian-security stable-security main contrib non-free non-free-firmware']",
        packages: &[],
    },
    Module {
        name: "ubuntu",
        settings: "image: ubuntu:24.04\nsources: ['deb http://archive.ubuntu.com/ubuntu noble main restricted universe multiverse', 'deb http://archive.ubuntu.com/ubuntu noble-updates main restricted universe multiverse', 'deb http://security.ubuntu.com/ubuntu noble-security main restricted universe multiverse']",
        packages: &[],
    },
    Module {
        name: "arch",
        settings: "backend: pacman\nimage: archlinux:base\nsources: ['https://geo.mirror.pkgbuild.com/$repo/os/$arch']",
        packages: &[],
    },
    Module { name: "alpine", settings: "backend: apk\nimage: alpine:latest", packages: &[] },
    Module { name: "void", settings: "backend: xbps\nimage: ghcr.io/void-linux/void-glibc:latest", packages: &[] },
    Module { name: "fedora", settings: "backend: dnf\nimage: fedora:latest", packages: &[] },
];

pub fn module(name: &str) -> Option<&'static Module> {
    MODULES.iter().find(|m| m.name == name)
}

/// Command names never put on PATH: they'd shadow the host's.
const NO_EXPORT: &[&str] = &["grabbit", "grabbit-run", "sudo", "doas", "su", "sh", "bash", "env"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Env {
    /// "apt" (Debian, Kali, Ubuntu images), "pacman" (archlinux images), "apk" (alpine images),
    /// "xbps" (Void images) or "dnf" (Fedora images)
    #[serde(default = "apt")]
    backend: String,
    /// image for generation 0, [registry/]name[:tag] (Docker Hub without a registry)
    image: String,
    /// apt: source lines, signed by keys the image already has.
    /// pacman: mirror URLs using $repo and $arch; empty keeps the image's mirrorlist.
    /// apk: repository URLs (https://dl-cdn.alpinelinux.org/alpine/v3.23/main); empty keeps
    /// the image's /etc/apk/repositories. xbps: repository URLs; empty keeps the image's.
    /// dnf: none (the image's repositories).
    #[serde(default)]
    sources: Vec<String>,
    /// where generations live; default: the store, as <env>/
    home: Option<String>,
    #[serde(default = "yes")]
    minimal: bool,
    #[serde(default)]
    recommends: bool,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default = "two")]
    keep: u32,
    #[serde(default = "yes")]
    auto_gc: bool,
    #[serde(default)]
    elevate: String,
    #[serde(default)]
    raw: Vec<String>,
    #[serde(default)]
    binds: Vec<String>,
    #[serde(default)]
    ro_binds: Vec<String>,
    #[serde(default)]
    testcmd: Vec<String>,
    #[serde(default)]
    hooks: Vec<String>,
    /// auto (follow the host), wayland or x11: the Wayland plugins GUIs need, and how they run
    #[serde(default = "auto")]
    display: String,
    /// auto (the host's GPUs), amd, intel, nvidia or none: the GPU's OpenCL and Vulkan drivers
    /// (nvidia: the host driver's libraries, mapped in by the runner)
    #[serde(default = "auto")]
    gpu: String,
}

#[cfg(test)]
impl Env {
    pub fn backend_image(&self) -> (&str, &str) {
        (&self.backend, &self.image)
    }
}

fn apt() -> String {
    "apt".into()
}
fn auto() -> String {
    "auto".into()
}
fn yes() -> bool {
    true
}
fn two() -> u32 {
    2
}

macro_rules! log {
    ($($a:tt)*) => { eprintln!("{}", crate::ui::step(format!($($a)*))) };
}

fn es<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

struct Ids {
    uid: u64,
    gid: u64,
    user: String,
    su: u64,
    sc: u64,
    sg: u64,
    gc: u64,
}

impl Ids {
    fn load() -> Option<Ids> {
        let num = |args: &[&str]| run(Command::new("id").args(args)).ok()?.parse().ok();
        let (uid, gid) = (num(&["-u"])?, num(&["-g"])?);
        let user = run(Command::new("id").arg("-un")).ok()?;
        let sub = |file: &str| -> Option<(u64, u64)> {
            let text = fs::read_to_string(file).ok()?;
            let line = text.lines().find(|l| l.split(':').next() == Some(user.as_str()))?;
            let mut f = line.split(':').skip(1);
            let mut number = || {
                let v = f.next()?;
                v.bytes().all(|b| b.is_ascii_digit()).then(|| v.parse().ok()).flatten()
            };
            Some((number()?, number()?))
        };
        let (su, sc) = sub("/etc/subuid")?;
        let (sg, gc) = sub("/etc/subgid")?;
        let max = u64::from(u32::MAX);
        let fits = |first: u64, count: u64, id: u64| {
            id < max && count > id + 1 && first.checked_add(count).is_some_and(|end| end <= max)
        };
        (fits(su, sc, uid) && fits(sg, gc, gid)).then_some(Ids { uid, gid, user, su, sc, sg, gc })
    }
}

/// One environment and the manifest entries that use it.
pub struct Ctx<'a> {
    pub name: String,
    env: &'a Env,
    pkgs: Vec<&'a Pkg>,
    home: PathBuf,
    gens: PathBuf,
    live_conf: PathBuf,
    /// grabbit-run, as installed by install_runner
    runner: PathBuf,
    default_home: bool,
    /// in ~/.local/share/grabbit/<name>, where raw mode's helper looks
    raw_ok: bool,
    user_home: PathBuf,
    arch: &'static str,
    ids: Option<Ids>,
}

impl<'a> Ctx<'a> {
    pub fn new(name: &str, env: &'a Env, pkgs: Vec<&'a Pkg>, store: &Path, runner: PathBuf) -> Res<Self> {
        let user_home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
        // The runner defaults to this path, not to $XDG_DATA_HOME; the raw helper only looks
        // in ~/.local/share/grabbit.
        let raw_home = user_home.join(".local/share/grabbit/kali");
        let home = match env.home.as_deref() {
            Some("~") => user_home.clone(),
            Some(h) => match h.strip_prefix("~/") {
                Some(rest) => user_home.join(rest),
                None => PathBuf::from(h),
            },
            None => store.join(name),
        };
        // prune leaves only <store>/<env> alone
        if !home.is_absolute() || (home.starts_with(store) && home != store.join(name)) {
            return Err(format!("{name}: home must be an absolute path, {} or outside {}", store.join(name).display(), store.display()));
        }
        let default_home = home == raw_home;
        let raw_ok = home == user_home.join(".local/share/grabbit").join(name);
        let live_conf = home.join("live.conf");
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            _ => "",
        };
        let ctx = Ctx {
            name: name.to_string(),
            env,
            pkgs,
            gens: home.join("gens"),
            home,
            live_conf,
            runner,
            default_home,
            raw_ok,
            user_home,
            arch,
            ids: Ids::load(),
        };
        ctx.migrate_meta_names();
        Ok(ctx)
    }

    /// Older generations name their metadata `cyber.*` (kbinbox's name): rename it
    /// to `gen.*` once, and the `bin` link with it. A running build (lock held) or a failure
    /// leaves it for the next command; until then only reads of the old names miss.
    fn migrate_meta_names(&self) {
        let old = |g: u64| crate::read_dir(&self.gen_dir(g)).iter().any(|e| e.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("cyber.")));
        if !self.gens().into_iter().any(old) {
            return;
        }
        let Ok(_l) = self.lock() else { return };
        let script = r#"set -e
for g in "$1"/gens/*/; do
  for x in lock conf date runtime base image bin; do
    if [ -e "$g/cyber.$x" ] && [ ! -e "$g/gen.$x" ]; then mv -T -- "$g/cyber.$x" "$g/gen.$x"; fi
  done
done
if [ "$(readlink -- "$1/bin")" = current/cyber.bin ]; then
  rm -f -- "$1/.bin.lnk"; ln -s current/gen.bin "$1/.bin.lnk"; mv -T -- "$1/.bin.lnk" "$1/bin"
fi"#;
        match self.ns_sh(script, &[&self.home]).and_then(|mut c| status(&mut c)) {
            Ok(()) => log!("{}: renamed generation metadata cyber.* to gen.*", self.name),
            Err(e) => log!("warning: {}: generation metadata keeps its old cyber.* names: {e}", self.name),
        }
    }

    /// Where this environment's exported commands are; the profile links into it.
    pub fn bin_dir(&self) -> PathBuf {
        self.home.join("bin")
    }

    pub(super) fn desktop_settings(&self) -> (&str, &[String], &[String]) {
        (&self.env.display, &self.env.binds, &self.env.ro_binds)
    }

    pub(super) fn generation_has_tool(root: &Path, command: &str) -> bool {
        ["/usr/local/sbin", "/usr/local/bin", "/usr/sbin", "/usr/bin", "/sbin", "/bin"].into_iter()
            .any(|dir| generation_executable(root, &format!("{dir}/{command}")))
    }

    /// The current generation's packages and versions (its gen.lock), and its number.
    pub fn current_versions(&self) -> Option<(u64, BTreeMap<String, String>)> {
        let g = self.current()?;
        let lock = fs::read_to_string(self.gen_dir(g).join("gen.lock")).ok()?;
        Some((g, lock.lines().filter_map(|l| l.split_once('\t')).map(|(n, v)| (n.to_string(), v.to_string())).collect()))
    }

    /// A listed spec's installed name (aur/x -> x, apt x=1.2 -> x).
    pub fn installed_name<'s>(&self, spec: &'s str) -> &'s str {
        self.pkg_name(spec)
    }

    pub(super) fn has_subids(&self) -> bool {
        self.ids.is_some()
    }

    pub(super) fn raw_settings(&self) -> (&[String], &str) {
        (&self.env.raw, &self.env.elevate)
    }

    /// Run in this environment's current generation, using its runtime settings.
    pub fn command(&self, args: &[OsString]) -> Res<Command> {
        if args.first().is_none_or(|arg| arg.is_empty()) {
            return Err("expected a command after --".into());
        }
        if !self.home.join("current/usr").is_dir() {
            return Err(format!("env {}: no active root filesystem; run grabbit sync or grabbit env {} bootstrap", self.name, self.name));
        }
        let mut command = Command::new(&self.runner);
        command.env("GRABBIT_HOME", &self.home).arg("--").args(args);
        for var in ["GRABBIT_ROOT", "GRABBIT_GEN", "GRABBIT_CONFIG", "GRABBIT_PKG_LISTS", "GRABBIT_LISTS_AT", "GRABBIT_PKG_CACHE", "GRABBIT_CACHE_AT", "GRABBIT_CONTAIN"] {
            command.env_remove(var);
        }
        Ok(command)
    }

    fn apt(&self) -> bool {
        self.env.backend == "apt"
    }

    fn apk(&self) -> bool {
        self.env.backend == "apk"
    }

    /// The installed package's name for a listed spec: apt pkg=version and pkg/suite,
    /// pacman repo/pkg and aur/pkg, apk pkg=version.
    fn pkg_name<'s>(&self, spec: &'s str) -> &'s str {
        pkg_name(&self.env.backend, spec)
    }

    /// apk's database (/lib/apk/db/installed): per package, (name, version, files).
    fn apk_db(&self, root: bool, d: &Path) -> Res<Vec<(String, String, Vec<String>)>> {
        let db = run(self.runner(root, d).args(["cat", "/lib/apk/db/installed"]))?;
        Ok(db
            .split("\n\n")
            .filter_map(|block| {
                let (mut name, mut ver, mut dir, mut files) = (None, String::new(), String::new(), vec![]);
                for l in block.lines() {
                    match l.split_at_checked(2) {
                        Some(("P:", v)) => name = Some(v.to_string()),
                        Some(("V:", v)) => ver = v.to_string(),
                        Some(("F:", v)) => dir = v.to_string(),
                        Some(("R:", v)) => files.push(format!("/{dir}/{v}")),
                        _ => {}
                    }
                }
                Some((name?, ver, files))
            })
            .collect())
    }

    /// The installed packages as `name\tversion` lines.
    fn installed(&self, root: bool, d: &Path) -> Res<String> {
        match self.env.backend.as_str() {
            "apt" => run(self.runner(root, d).args(["dpkg-query", "-W", "-f=${Package}\\t${Version}\\n"])),
            "apk" => Ok(self.apk_db(root, d)?.into_iter().map(|(n, v, _)| format!("{n}\t{v}")).collect::<Vec<_>>().join("\n")),
            // "ii name-1.2_1  description"
            "xbps" => Ok(run(self.runner(root, d).args(["xbps-query", "-l"]))?
                .lines()
                .filter_map(|l| xbps_split(l.split_whitespace().nth(1)?))
                .map(|(n, v)| format!("{n}\t{v}"))
                .collect::<Vec<_>>()
                .join("\n")),
            // the version as the cached file names it (name-VERSION.rpm); rpm's own keys aren't packages
            "dnf" => {
                let out = run(self.runner(root, d).args(["rpm", "-qa", "--qf", "%{NAME}\\t%{VERSION}-%{RELEASE}.%{ARCH}\\n"]))?;
                let mut v: Vec<&str> = out.lines().filter(|l| !l.starts_with("gpg-pubkey\t")).collect();
                v.sort();
                Ok(v.join("\n"))
            }
            _ => {
                let mut c = self.runner(root, d);
                self.share_dirs(&mut c); // without the sync dir pacman warns about every repo
                Ok(run(c.args(["pacman", "-Q"]))?.replace(' ', "\t"))
            }
        }
    }

    fn validate(&self) -> Res<()> {
        self.validate_env()?;
        if self.pkgs.is_empty() {
            return Err(format!("{}: no packages under {}: packages: (for search only: grabbit env {} bootstrap)", self.name, self.name, self.name));
        }
        self.validate_pkgs()
    }

    /// The section's own settings, packages aside.
    fn validate_env(&self) -> Res<()> {
        let e = self.env;
        let who = self.name.to_string();
        if !["apt", "pacman", "apk", "xbps", "dnf"].contains(&e.backend.as_str()) {
            return Err(format!("{who}: backend {:?} is not supported (apt, pacman, apk, xbps or dnf)", e.backend));
        }
        if e.backend == "dnf" && !e.sources.is_empty() {
            return Err(format!("{who}: dnf environments use the image's repositories; drop sources"));
        }
        if self.arch.is_empty() {
            return Err(format!("unsupported architecture {} (amd64 and arm64 only)", std::env::consts::ARCH));
        }
        if e.image.is_empty() || (self.apt() && e.sources.is_empty()) {
            return Err(format!("{who}: needs image{}", if self.apt() { " and sources" } else { "" }));
        }
        if !self.apt() && e.backend != "dnf" && e.recommends {
            return Err(format!("{who}: recommends is for apt and dnf ({} never installs optional dependencies)", e.backend));
        }
        if let Some(s) = e.sources.iter().find(|s| !self.apt() && (!s.starts_with("https://") && !s.starts_with("http://") || s.contains(char::is_whitespace))) {
            return Err(match e.backend.as_str() {
                "apk" => format!("{who}: apk sources are repository URLs (https://.../alpine/v3.23/main), not {s:?}"),
                "xbps" => format!("{who}: xbps sources are repository URLs (https://repo-default.voidlinux.org/current), not {s:?}"),
                _ => format!("{who}: pacman sources are mirror URLs (https://.../$repo/os/$arch), not {s:?}"),
            });
        }
        if !e.raw.is_empty() && !self.raw_ok {
            return Err(format!("{who}: raw needs the environment in ~/.local/share/grabbit/{} (raw mode's helper looks nowhere else)", self.name));
        }
        if !["auto", "wayland", "x11"].contains(&e.display.as_str()) {
            return Err(format!("{who}: display is auto, wayland or x11, not {:?}", e.display));
        }
        if !["auto", "amd", "intel", "nvidia", "none"].contains(&e.gpu.as_str()) {
            return Err(format!("{who}: gpu is auto, amd, intel, nvidia or none, not {:?}", e.gpu));
        }
        if let Some(b) = e.binds.iter().find(|b| !b.starts_with('/')) {
            return Err(format!("{who}: binds entries must be absolute paths: {b}"));
        }
        if let Some(b) = e.ro_binds.iter().find(|b| !b.starts_with('/') || b.trim_matches('/').is_empty() || b.split('/').any(|s| matches!(s, "." | ".."))) {
            return Err(format!("{who}: ro_binds entries must name absolute paths below /: {b}"));
        }
        Ok(())
    }

    fn validate_pkgs(&self) -> Res<()> {
        let e = self.env;
        for p in &self.pkgs {
            // apt: pkg, pkg=version or pkg/suite; pacman: pkg or repo/pkg; apk: pkg or
            // pkg=version (no @tag: sources can't declare tagged repositories). Each reaches the
            // install command unquoted.
            let pkg = p.kind().1;
            if pkg.starts_with("aur/") && (!self.is_pacman() || pkg.len() == 4) {
                return Err(format!("{}: aur/NAME needs backend: pacman and a name", p.src));
            }
            // xbps and dnf: plain names, which may have capitals (Fedora's perl-Text-CSV, Void's SDL2)
            let (extra, upper) = match e.backend.as_str() {
                "apt" => ("+.:=/~-", false),
                "apk" => ("+._-=~", false),
                "xbps" | "dnf" => ("+._-", true),
                _ => ("+.@_/-", false),
            };
            let letter = |c: char| c.is_ascii_lowercase() || (upper && c.is_ascii_uppercase());
            // a pinned version may have capitals too (Debian's 1.0+git20210101.A)
            let version = pkg.find('=').unwrap_or(pkg.len());
            let ok = pkg.starts_with(|c: char| letter(c) || c.is_ascii_digit())
                && pkg.char_indices().all(|(i, c)| letter(c) || c.is_ascii_digit() || extra.contains(c) || (i > version && c.is_ascii_uppercase()));
            if !ok {
                return Err(format!("{}: not a{} {} package name", p.src, if self.apt() || self.apk() { "n" } else { "" }, e.backend));
            }
            for (cmd, inner) in p.bin.iter().flatten() {
                if !safe_cmd(cmd) || !safe_cmd(inner) || NO_EXPORT.contains(&cmd.as_str()) {
                    return Err(format!("{}: bin = {{ {cmd} = \"{inner}\" }}: both sides must be plain command names, not {}", p.src, NO_EXPORT.join("/")));
                }
            }
        }
        Ok(())
    }

    // ---- the generated config ---------------------------------------------------------

    fn smoke_commands(&self) -> impl Iterator<Item = &str> {
        self.env.testcmd.iter().chain(self.pkgs.iter().filter_map(|p| p.testcmd.as_ref())).map(String::as_str)
    }

    /// Preserve the generation config format used for rebuild comparisons and diffs.
    pub fn render(&self) -> String {
        let q = |s: &str| format!("'{}'", s.replace('\'', r"'\''"));
        let arr = |name: &str, items: &[String]| {
            let mut s = format!("{name}=(\n");
            for i in items {
                s += &format!("  {}\n", q(i));
            }
            s + ")\n"
        };
        let flag = |b: bool| if b { "1" } else { "0" };
        let e = self.env;
        let (mut packages, mut exports) = (vec![], vec![]);
        for p in &self.pkgs {
            packages.push(p.kind().1.to_string());
            for (cmd, inner) in p.bin.iter().flatten() {
                exports.push(if cmd == inner { cmd.clone() } else { format!("{cmd}={inner}") });
            }
        }
        let mut s = format!("# Generated by grabbit from the {0}: section of packages.yaml.\n", self.name);
        s += "# Edit packages.yaml, not this file: grabbit sync rewrites it.\n";
        if !self.apt() {
            s += &format!("backend={}\n", q(&e.backend));
        }
        s += &format!("image={}\n", q(&e.image));
        s += &arr("sources", &e.sources);
        s += &format!("minimal={}\nrecommends={}\n", flag(e.minimal), flag(e.recommends));
        s += &arr("exclude", &e.exclude);
        s += &format!("keep={}\nauto_gc={}\nelevate={}\n", e.keep, flag(e.auto_gc), q(&e.elevate));
        s += &arr("packages", &packages);
        s += &arr("exports", &exports);
        s += &arr("raw", &e.raw);
        s += &arr("binds", &e.binds);
        if !e.ro_binds.is_empty() {
            s += &arr("ro_binds", &e.ro_binds);
        }
        s += &arr("smoke", &self.smoke_commands().map(String::from).collect::<Vec<_>>());
        s += &arr("hooks", &e.hooks);
        // only when set: a new key in every config would rebuild every environment once
        for (k, v) in [("display", &e.display), ("gpu", &e.gpu)] {
            if v != "auto" {
                s += &format!("{k}={}\n", q(v));
            }
        }
        s += &arr("locales", &host_locales());
        s += &arr("extras", &self.host_extras());
        s
    }

    /// Packages that follow the host, as `trigger extra` lines: the build installs an extra
    /// when its trigger is installed, so the Wayland plugin comes only with Qt and an OpenCL
    /// driver only with the OpenCL loader. Like locales, never a rebuild on its own.
    fn host_extras(&self) -> Vec<String> {
        let e = self.env;
        type Extras = &'static [(&'static str, &'static str)];
        let by_backend = |apt: Extras, pacman: Extras, apk: Extras, xbps: Extras, dnf: Extras| match e.backend.as_str() {
            "apt" => apt,
            "pacman" => pacman,
            "xbps" => xbps,
            "dnf" => dnf,
            _ => apk,
        };
        let mut v: Vec<(&str, &str)> = vec![];
        if e.display != "x11" {
            v.extend(by_backend(
                &[("libqt6gui6", "qt6-wayland"), ("libqt6gui6t64", "qt6-wayland"), ("libqt5gui5", "qtwayland5"), ("libqt5gui5t64", "qtwayland5")],
                &[("qt6-base", "qt6-wayland"), ("qt5-base", "qt5-wayland")],
                &[("qt6-qtbase", "qt6-qtwayland"), ("qt5-qtbase", "qt5-qtwayland")],
                &[("qt6-base", "qt6-wayland"), ("qt5", "qt5-wayland")],
                &[("qt6-qtbase-gui", "qt6-qtwayland"), ("qt5-qtbase-gui", "qt5-qtwayland")],
            ));
        }
        // the host themes Qt through qt6ct (its config is in your shared home)
        if std::env::var("QT_QPA_PLATFORMTHEME").is_ok_and(|t| t == "qt6ct") {
            v.extend(by_backend(
                &[("libqt6gui6", "qt6ct"), ("libqt6gui6t64", "qt6ct")],
                &[("qt6-base", "qt6ct")],
                &[("qt6-qtbase", "qt6ct")],
                &[("qt6-base", "qt6ct")],
                &[("qt6-qtbase-gui", "qt6ct")],
            ));
        }
        let gpus = match e.gpu.as_str() {
            "auto" => host_gpus(),
            "none" => vec![],
            g => vec![g.to_string()],
        };
        for g in gpus {
            // nvidia: no driver package; the runner maps in the host driver's own libraries.
            // `@virtual pkg` (pacman): when the install pulls in a provider of `virtual`
            // (steam needs lib32-vulkan-driver), this one instead of pacman's first pick
            // (nvidia-utils, whose version never matches the host's kernel module). NVK is
            // the nvidia pick: tiny, and it shows no device beside the proprietary driver.
            v.extend(match (e.backend.as_str(), g.as_str()) {
                ("apt", "amd") => &[("ocl-icd-libopencl1", "mesa-opencl-icd"), ("libvulkan1", "mesa-vulkan-drivers")][..],
                ("apt", "intel") => &[("ocl-icd-libopencl1", "intel-opencl-icd"), ("libvulkan1", "mesa-vulkan-drivers")],
                ("pacman", "amd") => &[
                    ("ocl-icd", "opencl-mesa"),
                    ("vulkan-icd-loader", "vulkan-radeon"),
                    ("lib32-vulkan-icd-loader", "lib32-vulkan-radeon"),
                    ("@vulkan-driver", "vulkan-radeon"),
                    ("@lib32-vulkan-driver", "lib32-vulkan-radeon"),
                ],
                ("pacman", "intel") => &[
                    ("ocl-icd", "intel-compute-runtime"),
                    ("vulkan-icd-loader", "vulkan-intel"),
                    ("lib32-vulkan-icd-loader", "lib32-vulkan-intel"),
                    ("@vulkan-driver", "vulkan-intel"),
                    ("@lib32-vulkan-driver", "lib32-vulkan-intel"),
                ],
                ("pacman", "nvidia") => &[("@vulkan-driver", "vulkan-nouveau"), ("@lib32-vulkan-driver", "lib32-vulkan-nouveau")],
                ("xbps", "amd") => &[("ocl-icd", "mesa-opencl"), ("vulkan-loader", "mesa-vulkan-radeon")],
                ("xbps", "intel") => &[("vulkan-loader", "mesa-vulkan-intel")],
                ("apk", "amd") => &[("vulkan-loader", "mesa-vulkan-ati")],
                ("apk", "intel") => &[("vulkan-loader", "mesa-vulkan-intel")],
                ("dnf", "amd") => &[("ocl-icd", "mesa-libOpenCL"), ("vulkan-loader", "mesa-vulkan-drivers")],
                ("dnf", "intel") => &[("ocl-icd", "intel-compute-runtime"), ("vulkan-loader", "mesa-vulkan-drivers")],
                _ => &[],
            });
        }
        let mut v: Vec<String> = v.iter().map(|(t, x)| format!("{t} {x}")).collect();
        v.sort();
        v.dedup();
        v
    }

    fn write_live_conf(&self, text: &str) -> Res<()> {
        if fs::read_to_string(&self.live_conf).is_ok_and(|cur| cur == text) {
            return Ok(());
        }
        let dir = self.live_conf.parent().unwrap();
        fs::create_dir_all(dir).map_err(es)?;
        // A hand-written config (or a stow link) is kept aside once, never lost.
        let ours = fs::read_to_string(&self.live_conf).is_ok_and(|c| c.starts_with("# Generated by grabbit"));
        if fs::symlink_metadata(&self.live_conf).is_ok() && !ours {
            let bak = self.live_conf.with_extension("conf.pre-grabbit");
            if fs::symlink_metadata(&bak).is_err() {
                fs::copy(&self.live_conf, &bak).map_err(|e| format!("{}: {e}", bak.display()))?;
                log!("kept your previous {} as {}", self.live_conf.display(), bak.display());
            }
        }
        let tmp = self.live_conf.with_extension("conf.grabbit");
        fs::write(&tmp, text).and_then(|_| fs::rename(&tmp, &self.live_conf)).map_err(|e| format!("{}: {e}", self.live_conf.display()))
    }

    fn refresh_live_conf(&self, text: &str) {
        if let Err(e) = self.write_live_conf(text) {
            log!("warning: {}: live.conf snapshot not updated: {e}", self.name);
        }
    }

    // ---- process helpers ---------------------------------------------------------------

    /// A host command as namespace root, with the same uid map the runner uses.
    fn ns(&self) -> Res<Command> {
        ns_cmd(self.ids.as_ref())
    }

    fn ns_sh(&self, script: &str, args: &[&Path]) -> Res<Command> {
        let mut c = self.ns()?;
        c.args(["sh", "-c", script, "_"]).args(args);
        Ok(c)
    }

    fn ns_rm(&self, path: &Path) -> Res<()> {
        status(self.ns()?.args(["rm", "-rf", "--"]).arg(path))
    }

    /// The runner on generation `gen`, as namespace root (builds) or as you. Neither reads the
    /// live config: builds never depend on its binds=() or raw=(), or break on its syntax.
    fn runner(&self, root: bool, generation: &Path) -> Command {
        let mut c = Command::new(&self.runner);
        c.env("GRABBIT_CONFIG", "/dev/null").env("GRABBIT_GEN", generation).env("GRABBIT_HOME", &self.home);
        match root {
            true => c.env("GRABBIT_ROOT", "1"),
            // GRABBIT_CONTAIN: a daemon a testcmd starts must not outlive it, in a generation
            // that may be dropped next
            false => c.env("GRABBIT_ROOT", "0").env("GRABBIT_RAW", "0").env("GRABBIT_CONTAIN", "1"),
        };
        c
    }

    /// Write a generation's metadata file by rename, never in place: generations share inodes,
    /// so an in-place write would change older ones too. Build-time code runs as the same
    /// namespace root, so never follow a planted `$1.new` symlink.
    fn put(&self, path: &Path, text: &str) -> Res<()> {
        let script = r#"rm -f -- "$1.new" && set -C && cat > "$1.new" && chmod 444 "$1.new" && mv -fT "$1.new" "$1""#;
        run_with_input(&mut self.ns_sh(script, &[path])?, Some(text)).map(drop)
    }

    /// Mutating commands run one at a time.
    fn lock(&self) -> Res<File> {
        fs::create_dir_all(&self.home).map_err(es)?;
        let p = self.home.join(".lock");
        let f = OpenOptions::new().create(true).write(true).truncate(false).open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        f.try_lock().map_err(|_| format!("another build of env {} is running (lock: {})", self.name, p.display()))?;
        Ok(f)
    }

    // ---- generations -------------------------------------------------------------------

    fn gens(&self) -> Vec<u64> {
        let mut v: Vec<u64> = crate::read_dir(&self.gens)
            .iter()
            .filter(|p| p.is_dir())
            .filter_map(|p| p.file_name()?.to_str()?.parse().ok())
            .collect();
        v.sort();
        v
    }

    fn gen_dir(&self, n: u64) -> PathBuf {
        self.gens.join(n.to_string())
    }

    fn current(&self) -> Option<u64> {
        fs::read_link(self.home.join("current")).ok()?.file_name()?.to_str()?.parse().ok()
    }

    /// Each generation by its root's device and inode, which a rename doesn't change. (A path in
    /// mountinfo is relative to its filesystem or subvolume.)
    fn gen_roots(&self) -> BTreeMap<(u64, u64), u64> {
        self.gens().into_iter().filter_map(|g| Some((dir_id(&self.gen_dir(g))?, g))).collect()
    }

    /// The generations programs still run from, with those programs' names. Deleting one takes the
    /// whole filesystem away from under them, /home and /tmp included.
    fn gens_in_use(&self, roots: &BTreeMap<(u64, u64), u64>) -> BTreeMap<u64, BTreeSet<String>> {
        let mut used: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
        for p in crate::read_dir(Path::new("/proc")) {
            if !p.file_name().is_some_and(|n| n.as_bytes().iter().all(u8::is_ascii_digit)) {
                continue;
            }
            let comm = fs::read_to_string(p.join("comm")).unwrap_or_default();
            let comm = comm.trim();
            let mut found: Vec<u64> = dir_id(&p.join("root")).and_then(|i| roots.get(&i).copied()).into_iter().collect();
            if found.is_empty() {
                let cmdline = fs::read(p.join("cmdline")).unwrap_or_default();
                // A raw-mode command has capabilities, which hides its root; the helper waiting
                // for it names the generation in its arguments, which anyone can read.
                let raw = raw_generation(&cmdline, &self.name);
                // The sandbox being set up: its root isn't the generation yet.
                let starting = ["unshare", "bwrap"].contains(&comm);
                found.extend(roots.values().filter(|g| {
                    // `current` may have moved since the helper read it: any of them
                    raw.is_some_and(|r| r == b"current" || r == g.to_string().as_bytes())
                        || starting && cmdline.split(|b| *b == 0).any(|a| a == self.gen_dir(**g).as_os_str().as_bytes())
                }));
            }
            for g in found {
                let names = used.entry(g).or_default();
                if !["", "bwrap", "bash", "unshare"].contains(&comm) {
                    names.insert(comm.to_string()); // not the runner's own processes
                }
            }
        }
        used
    }

    /// Delete generation `g` unless a program runs from it. It is renamed before the last look, so
    /// a command that read `current` before a switch can't enter it any more: it fails to start.
    fn drop_generation(&self, g: u64) -> Res<()> {
        let (dir, tmp) = (self.gen_dir(g), self.gens.join(format!("{g}.tmp")));
        let roots = self.gen_roots();
        let mut names = self.gens_in_use(&roots).remove(&g);
        if names.is_none() {
            fs::rename(&dir, &tmp).map_err(es)?;
            names = self.gens_in_use(&roots).remove(&g);
            if names.is_some() {
                fs::rename(&tmp, &dir).map_err(es)?;
            }
        }
        if let Some(names) = names {
            let by = if names.is_empty() { String::new() } else { format!(" by {}", names.into_iter().collect::<Vec<_>>().join(", ")) };
            log!("{}: keeping generation {g}, still in use{by}", self.name);
            return Ok(());
        }
        log!("{}: deleting generation {g}", self.name);
        self.ns_rm(&tmp)
    }

    fn prev_of(&self, c: u64) -> Option<u64> {
        self.gens().into_iter().rfind(|g| *g > 0 && *g < c)
    }

    /// Like a Nix profile: only the commands of listed packages (plus exports=()) go on PATH,
    /// as links to the runner. Stage the generation's command directory and runtime settings.
    fn build_bins(&self, d: &Path) -> Res<()> {
        let out = self.home.join("bin.new");
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).map_err(es)?;
        let result = self.prepare_bins(d, &out);
        let _ = fs::remove_dir_all(&out);
        result
    }

    fn prepare_bins(&self, d: &Path, out: &Path) -> Res<()> {
        let path = d.join("gen.conf");
        let settings = if d == self.gen_dir(0) || d == self.gens.join("0.tmp") {
            BTreeMap::new()
        } else {
            let conf = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            parse_config(&conf).map_err(|e| format!("{}: {e}", path.display()))?
        };
        let mut runtime = String::new();
        for key in ["raw", "binds", "ro_binds", "exports", "elevate", "display"] {
            for value in settings.get(key).into_iter().flatten() {
                if value.contains('\0') {
                    return Err(format!("{key}: embedded NUL in {}", path.display()));
                }
                runtime.push_str(key);
                runtime.push('\0');
                runtime.push_str(value);
                runtime.push('\0');
            }
        }
        if !settings.is_empty() {
            self.populate_bins(d, out, &settings)?;
        }
        self.put(&d.join(GENERATION_RUNTIME), &runtime)?;
        status(self.ns()?.args(["mv", "-T", "--"]).arg(out).arg(d.join(GENERATION_BIN)))
    }

    fn populate_bins(&self, d: &Path, out: &Path, settings: &BTreeMap<String, Vec<String>>) -> Res<()> {
        let runner = &self.runner;
        run(self.runner(false, d).arg("true")).map_err(|_| format!("cannot run {}; current and bin unchanged", d.display()))?;
        let backend = settings.get("backend").and_then(|b| b.first()).map_or("apt", String::as_str);
        // dpkg -L / pacman -Qlq exit non-zero if any name isn't an installed package (a virtual
        // name the package manager resolved): list the rest anyway.
        let pkgs: Vec<&str> = settings.get("packages").into_iter().flatten().filter(|p| !p.is_empty()).map(|p| pkg_name(backend, p)).collect();
        let files = match backend {
            "apk" => {
                let want: BTreeSet<&str> = pkgs.iter().copied().collect();
                self.apk_db(false, d)?.into_iter().filter(|(n, _, _)| want.contains(n.as_str())).flat_map(|(_, _, f)| f).map(|f| f + "\n").collect()
            }
            // one package per call; a link is listed as `path -> target`
            "xbps" => pkgs
                .iter()
                .flat_map(|p| output(self.runner(false, d).args(["xbps-query", "-f", p])).lines().map(|l| l.split(" -> ").next().unwrap_or(l).to_string() + "\n").collect::<Vec<_>>())
                .collect(),
            "dnf" => output(self.runner(false, d).args(["rpm", "-ql", "--"]).args(&pkgs)),
            b => output(self.runner(false, d).args(if b == "apt" { ["dpkg", "-L"] } else { ["pacman", "-Qlq"] }).arg("--").args(&pkgs)),
        };
        // A listed file can be missing: `exclude` (path-exclude / NoExtract) kept it out.
        let present = |f: &&str| fs::symlink_metadata(d.join(f.trim_start_matches('/'))).is_ok();
        let mut names: BTreeSet<&str> = files.lines().filter(present).filter_map(bin_name).collect();
        // Commands a package makes as links at install time (metasploit's msf*, alternatives
        // like nc -> nc.openbsd) aren't in its file list: export a link in a bin dir when it
        // resolves, inside the generation, to a file a listed package installed.
        let linked = linked_cmds(d, &files);
        names.extend(linked.iter().map(String::as_str));
        let exported: BTreeSet<&str> = settings.get("exports").into_iter().flatten().map(|e| e.split('=').next().unwrap()).collect();
        names.extend(exported.iter().copied());
        // A command the host has stays the host's (inetutils' hostname, ifconfig), unless it is
        // a listed package's own name or listed under bin:.
        let listed: BTreeSet<&str> = pkgs.iter().copied().collect();
        let on_host = |n: &str| ["/usr/bin", "/bin", "/usr/sbin", "/sbin"].iter().any(|d| Path::new(d).join(n).exists());
        let (mut ours, mut host) = (vec![], vec![]);
        // Names come from package file lists, which packages and hooks control.
        for n in names.into_iter().filter(|n| safe_cmd(n) && !NO_EXPORT.contains(n)) {
            match !listed.contains(n) && !exported.contains(n) && on_host(n) {
                true => host.push(n),
                false => ours.push(n),
            }
        }
        if !host.is_empty() {
            let g = d.file_name().unwrap_or_default().to_string_lossy();
            log!("{}: generation {}: left to the host: {} (to export one anyway: bin: [CMD] on its package)", self.name, g.trim_end_matches(".tmp"), host.join(" "));
        }
        for n in ours {
            let lp = out.join(n);
            match self.default_home {
                true => symlink(runner, &lp).map_err(es)?,
                false => {
                    // The runner finds a generation through GRABBIT_HOME: a symlink can't carry it.
                    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''"));
                    let body = format!(
                        "#!/bin/sh\nexport GRABBIT_HOME={}\nexec {} '{n}' \"$@\"\n",
                        q(&self.home),
                        q(runner)
                    );
                    fs::write(&lp, body).map_err(es)?;
                    fs::set_permissions(&lp, std::os::unix::fs::PermissionsExt::from_mode(0o755)).map_err(es)?;
                }
            }
        }
        Ok(())
    }

    fn bins_prepared(&self, n: u64) -> bool {
        let d = self.gen_dir(n);
        fs::symlink_metadata(d.join(GENERATION_BIN)).is_ok_and(|m| m.is_dir())
            && fs::symlink_metadata(d.join(GENERATION_RUNTIME)).is_ok_and(|m| m.is_file())
    }

    /// Commands and runtime settings follow the same current symlink as the root filesystem.
    fn flip(&self, n: u64) -> Res<()> {
        self.activate(n)?;
        let bin = self.bin_dir();
        log!("{}: current -> generation {n} ({} commands in {})", self.name, crate::read_dir(&bin).len(), bin.display());
        self.refresh_desktop(n);
        Ok(())
    }

    fn refresh_desktop(&self, n: u64) {
        if let Err(e) = self.export_desktop(&self.gen_dir(n)) {
            log!("warning: {}: menu entries not updated: {e}", self.name);
        }
    }

    fn activate(&self, n: u64) -> Res<()> {
        if !self.bins_prepared(n) {
            self.build_bins(&self.gen_dir(n))?;
        }
        let cur_new = self.home.join("current.new");
        let _ = fs::remove_file(&cur_new);
        symlink(format!("gens/{n}"), &cur_new).map_err(es)?;
        let activated = self.link_generation_bin().and_then(|()| fs::rename(&cur_new, self.home.join("current")).map_err(es));
        if let Err(e) = activated {
            let _ = fs::remove_file(&cur_new);
            return Err(e);
        }
        Ok(())
    }

    fn link_generation_bin(&self) -> Res<()> {
        let bin = self.bin_dir();
        if self.has_generation_bin() {
            return Ok(());
        }
        if let Some(cur) = self.current().filter(|g| !self.bins_prepared(*g)) {
            self.build_bins(&self.gen_dir(cur))?;
        }
        let migration = self.home.join(".bin.next");
        let _ = fs::remove_file(&migration);
        symlink(ACTIVE_BIN, &migration).map_err(es)?;
        let result = match fs::symlink_metadata(&bin) {
            Ok(m) if m.is_dir() => exchange_paths(&migration, &bin),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::rename(&migration, &bin),
            Ok(_) => Err(std::io::Error::other(format!("{} is not a grabbit bin directory", bin.display()))),
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            let _ = fs::remove_file(&migration);
            return Err(es(e));
        }
        let _ = fs::remove_dir_all(&migration);
        Ok(())
    }

    fn has_generation_bin(&self) -> bool {
        fs::read_link(self.bin_dir()).is_ok_and(|p| p == Path::new(ACTIVE_BIN))
    }

    /// Desktop entries for the exported commands, as ~/.local/share/applications/grabbit-<env>-*:
    /// a .desktop in the generation whose program is a command in bin/, with Exec pointing at
    /// bin/<cmd> and Icon at the icon file through `current` (the host can't see inside).
    fn export_desktop(&self, d: &Path) -> Res<()> {
        let data = std::env::var_os("XDG_DATA_HOME").map_or(self.user_home.join(".local/share"), PathBuf::from);
        let apps = data.join("applications");
        let prefix = format!("grabbit-{}-", self.name);
        let bin = self.home.join("bin");
        let exported: BTreeSet<String> = crate::read_dir(&bin).iter().filter_map(|p| p.file_name()?.to_str().map(String::from)).collect();
        // Distro menus keep entries elsewhere too (Kali: /usr/share/kali-menu/applications).
        let mut dirs = vec![d.join("usr/share/applications")];
        dirs.extend(crate::read_dir(&d.join("usr/share")).into_iter().map(|p| p.join("applications")).filter(|p| p.is_dir()));
        let mut want: BTreeMap<String, String> = BTreeMap::new();
        let mut seen_cmds = BTreeSet::new();
        // Entries first, then originals a menu package renamed aside (Kali: org.wireshark.
        // Wireshark.desktop.disabled-by-kali-menu, replaced by one that runs a pkexec script):
        // they count only for commands no entry runs directly. In each half the ones a menu
        // shows come before the hidden ones (remmina's URL handler runs its launcher's command).
        let mut files: Vec<(bool, bool, String, String)> = vec![];
        for aside in [false, true] {
            for dir in &dirs {
                for f in crate::read_dir(dir) {
                    let Some(n) = f.file_name().and_then(|n| n.to_str()) else { continue };
                    let file = match (aside, n.split_once(".desktop")) {
                        (false, Some((b, ""))) => format!("{b}.desktop"),
                        (true, Some((b, rest))) if rest.starts_with('.') => format!("{b}.desktop"),
                        _ => continue,
                    };
                    let Ok(text) = fs::read_to_string(&f) else { continue };
                    files.push((aside, desktop_hidden(&text), file, text));
                }
            }
        }
        files.sort_by_key(|(aside, hidden, ..)| (*aside, *hidden)); // stable: earlier directories stay first
        {
            for (_, hidden, file, text) in files {
                let file = file.as_str();
                if hidden && want.contains_key(&format!("{prefix}{file}")) {
                    continue; // the same file name in another directory, running another command
                }
                let Some(cmd) = desktop_cmd(&text).filter(|c| exported.contains(c)) else { continue };
                if !safe_cmd(file.trim_end_matches(".desktop")) || !seen_cmds.insert(cmd.clone()) {
                    continue; // one entry per command: the package's own comes first
                }
                let out = rewrite_desktop(&text, &bin, &exported, |icon| self.icon_path(d, icon), |command| {
                    let cmd = command.rsplit('/').next()?;
                    if !safe_cmd(cmd) || (command.contains('/') && !command.starts_with('/')) {
                        return None;
                    }
                    let path = if command.starts_with('/') {
                        generation_executable(d, command).then(|| command.to_owned())?
                    } else {
                        Self::generation_has_tool(d, cmd).then(|| cmd.to_owned())?
                    };
                    let home = PathBuf::from(format!("GRABBIT_HOME={}", self.home.display()));
                    Some(format!("/usr/bin/env {} {} -- {}", desktop_exec_path(&home), desktop_exec_path(&self.runner), desktop_exec_path(Path::new(&path))))
                });
                want.insert(format!("{prefix}{file}"), out);
            }
        }
        fs::create_dir_all(&apps).map_err(es)?;
        for old in crate::read_dir(&apps) {
            let name = old.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.starts_with(&prefix) && !want.contains_key(name) {
                let _ = fs::remove_file(&old);
            }
        }
        for (name, text) in &want {
            let p = apps.join(name);
            if fs::read_to_string(&p).is_ok_and(|cur| &cur == text) {
                continue;
            }
            let tmp = apps.join(format!(".{name}.new"));
            fs::write(&tmp, text).and_then(|_| fs::rename(&tmp, &p)).map_err(|e| format!("{}: {e}", p.display()))?;
        }
        Ok(())
    }

    /// An icon name (or absolute path) from a .desktop, as a host path through `current`.
    fn icon_path(&self, d: &Path, icon: &str) -> Option<String> {
        let through = |rel: &str| self.home.join("current").join(rel).display().to_string();
        if let Some(rel) = icon.strip_prefix('/') {
            return d.join(rel).is_file().then(|| through(rel));
        }
        if icon.contains('/') {
            return None;
        }
        let sizes = ["scalable", "512x512", "256x256", "128x128", "96x96", "64x64", "48x48", "32x32"];
        let mut cands: Vec<String> = vec![];
        for theme in ["hicolor", "Adwaita"] {
            for s in sizes {
                for ext in ["svg", "png"] {
                    cands.push(format!("usr/share/icons/{theme}/{s}/apps/{icon}.{ext}"));
                }
            }
        }
        for ext in ["svg", "png", "xpm"] {
            cands.push(format!("usr/share/pixmaps/{icon}.{ext}"));
        }
        cands.into_iter().find(|c| d.join(c).is_file()).map(|c| through(&c))
    }

    // ---- Docker Hub, no daemon -----------------------------------------------------------

    /// Layer digests of `image` for this machine's architecture, and the Hub repository.
    fn image_layers(&self, image: &str) -> Res<(Vec<String>, String)> {
        let (host, repo, tag) = image_ref(image)?;
        let tok = hub_token(&host, &repo)?;
        let url = format!("https://{host}/v2/{repo}/manifests/{tag}");
        let idx = hub_json(&url, &tok).map_err(|e| format!("no image {image} on {} ({e})", registry_name(&host)))?;
        let man = match idx["manifests"].as_array() {
            Some(list) => {
                let dg = list
                    .iter()
                    .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == self.arch)
                    .and_then(|m| m["digest"].as_str())
                    .ok_or(format!("no linux/{} image for {image}", self.arch))?;
                hub_json(&format!("https://{host}/v2/{repo}/manifests/{dg}"), &tok)?
            }
            None => idx, // a single-platform image
        };
        let layers: Vec<String> = man["layers"].as_array().into_iter().flatten().filter_map(|l| l["digest"].as_str().map(String::from)).collect();
        if layers.is_empty() {
            return Err(format!("no layers found for {image}"));
        }
        Ok((layers, format!("{host}/{repo}")))
    }

    /// Unpack `image`'s layers in order into `dest`; return the layer digests.
    fn pull_image(&self, image: &str, dest: &Path) -> Res<Vec<String>> {
        let (layers, repo) = self.image_layers(image)?;
        let cache = self.home.join("cache");
        fs::create_dir_all(&cache).and_then(|_| fs::create_dir_all(dest)).map_err(es)?;
        for l in &layers {
            let hex = l
                .strip_prefix("sha256:")
                .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                .ok_or(format!("unsupported layer digest {l:?}"))?;
            let blob = cache.join(format!("{hex}.layer"));
            let legacy = cache.join(format!("{hex}.tar.gz"));
            if legacy.exists() {
                fs::rename(&legacy, &blob).map_err(es)?;
            }
            if !blob.exists() {
                log!("downloading {image} sha256:{}", &hex[..12]);
                let (host, repo) = repo.split_once('/').ok_or("bad repository")?;
                let tok = hub_token(host, repo)?; // tokens expire after minutes; a big layer can outlast one
                let part = cache.join(format!("{hex}.layer.part"));
                let url = format!("https://{host}/v2/{repo}/blobs/{l}");
                // curl drops the header when a redirect leaves the registry (ghcr.io's blob storage)
                status(Command::new("curl").args(["-fL#", "-H", &format!("Authorization: Bearer {tok}"), "-o"]).arg(&part).arg(url))?;
                fs::rename(&part, &blob).map_err(es)?;
            }
            if verify(&blob, Some(l)).is_err() {
                let _ = fs::remove_file(&blob);
                return Err(format!("layer digest mismatch: {l}"));
            }
            // OCI whiteouts from upper layers apply before this layer's own files.
            let list = run(Command::new("tar").arg("-tf").arg(&blob))?;
            let wh: String = list.lines().filter(|p| p.rsplit('/').next().is_some_and(|b| b.starts_with(".wh."))).map(|p| format!("{p}\n")).collect();
            run_with_input(&mut self.ns_sh(WHITEOUTS, &[dest])?, Some(&wh))?;
            status(self.ns()?.args(["tar", "--numeric-owner", "-xpf"]).arg(&blob).arg("-C").arg(dest).arg("--exclude=.wh.*"))?;
        }
        Ok(layers)
    }

    // ---- commands ------------------------------------------------------------------------

    /// Bootstrap generation 0 (the bare image), then build from the config.
    pub fn init(&self, force: bool) -> Res<()> {
        let _l = self.lock()?;
        self.init_locked(force)
    }

    fn init_locked(&self, force: bool) -> Res<()> {
        self.validate()?;
        let g0 = self.gen_dir(0);
        if g0.exists() && !force {
            return Err(format!("env {} is already initialised ({} exists); use init --force to rebuild generation 0", self.name, g0.display()));
        }
        self.make_gen0(false, || self.switch_locked(false, false))
    }

    /// Replace generation 0 only after the root, metadata, and any bootstrap index runs are ready.
    fn make_gen0(&self, fetch_indexes: bool, finish: impl FnOnce() -> Res<()>) -> Res<()> {
        let g0 = self.gen_dir(0);
        fs::create_dir_all(&self.gens).map_err(es)?;
        let tmp = self.gens.join("0.tmp");
        self.ns_rm(&tmp)?;
        let mut restore_failed = false;
        let result = self.stage_gen0(&tmp, fetch_indexes).and_then(|count| {
            if self.current() == Some(0) {
                self.link_generation_bin()?;
            }
            let replacing = g0.exists();
            if replacing {
                exchange_paths(&tmp, &g0).map_err(es)?;
            } else {
                fs::rename(&tmp, &g0).map_err(es)?;
            }
            log!("generation 0 ready ({count} base packages)");
            // A forced init needs the staged base at gen0 for its build. Retain the earlier
            // root and its records until the new build commits its generation.
            if let Err(e) = finish() {
                if replacing && let Err(restore) = exchange_paths(&tmp, &g0) {
                    restore_failed = true;
                    return Err(format!("{e}; could not restore generation 0 from {}: {restore}", tmp.display()));
                }
                return Err(e);
            }
            Ok(())
        });
        if !restore_failed && let Err(e) = self.ns_rm(&tmp) {
            log!("warning: {}: generation 0 staging cleanup failed: {e}", self.name);
        }
        result
    }

    fn stage_gen0(&self, tmp: &Path, fetch_indexes: bool) -> Res<usize> {
        let layers = self.pull_image(&self.env.image, tmp)?;
        log!("preparing generation 0");
        status(&mut self.ns_sh(PREPARE, &[tmp])?)?;
        // Images may already use your ids (ubuntu ships user "ubuntu" at 1000): rename that entry.
        let i = self.ids.as_ref().ok_or("no /etc/subuid entry")?;
        status(
            self.runner(true, tmp)
                .args(["sh", "-ec", USER_SETUP, "_", &i.user, &i.gid.to_string(), &i.uid.to_string()])
                .arg(&self.user_home),
        )?;
        // Everything shipped in the base image is pinned manual, so autoremove never strips it.
        let base: String = self.installed(true, tmp)?.lines().filter_map(|l| l.split('\t').next()).collect::<Vec<_>>().join("\n");
        if fetch_indexes {
            self.fetch_indexes(tmp)?;
        }
        self.put(&tmp.join("gen.base"), &format!("{base}\n"))?;
        self.put(&tmp.join("gen.image"), &format!("{}\n{}\n", self.env.image, layers.join(" ")))?;
        self.build_bins(tmp)?;
        Ok(base.lines().count())
    }

    /// Search-only: generation 0 and fresh package indexes, nothing installed or exported.
    /// `current` points at generation 0 until the first real build.
    pub fn bootstrap(&self, force: bool) -> Res<()> {
        let _l = self.lock()?;
        self.validate_env()?;
        if force || !self.gen_dir(0).exists() {
            self.make_gen0(true, || Ok(()))?;
        } else {
            self.fetch_indexes(&self.gen_dir(0))?;
        }
        let current = self.current();
        if current.is_none() || (current == Some(0) && (!self.bins_prepared(0) || !self.has_generation_bin())) {
            self.flip(0)?;
        }
        log!("{}: ready to search (grabbit search {}:NAME); add packages and sync to install", self.name, self.name);
        Ok(())
    }

    fn fetch_indexes(&self, generation: &Path) -> Res<()> {
        log!("{}: fetching package indexes", self.name);
        let mut c = self.runner(true, generation);
        self.share_dirs(&mut c);
        c.env("SOURCES", self.env.sources.join("\n"));
        let pacman = format!("{MULTILIB}\n{INDEX_PACMAN}");
        c.args(match self.env.backend.as_str() {
            "apt" => ["bash", "-c", INDEX_APT],
            "apk" => ["sh", "-c", INDEX_APK],
            "xbps" => ["sh", "-c", INDEX_XBPS],
            "dnf" => ["bash", "-c", INDEX_DNF],
            _ => ["bash", "-c", &pacman],
        });
        // quiet like a build: the progress line and one size total; the rest goes to the log
        let logs = self.home.join("logs");
        fs::create_dir_all(&logs).map_err(es)?;
        tee(c, &logs.join("bootstrap.log"))
    }

    fn gen0_record(&self, name: &str, legacy: &str) -> std::io::Result<String> {
        match fs::read_to_string(self.gen_dir(0).join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::read_to_string(self.home.join(legacy)),
            result => result,
        }
    }

    fn check_image_unchanged(&self) -> Res<()> {
        let rec = self.gen0_record("gen.image", "image").unwrap_or_default();
        match rec.lines().next() {
            Some(r) if !r.is_empty() && r != self.env.image => Err(format!(
                "env {}: image changed from {r} to {}; generation 0 must be rebuilt: grabbit env {} init --force",
                self.name, self.env.image, self.name
            )),
            _ => Ok(()),
        }
    }

    /// Build generation 0 (or current, with incremental) + exactly what the config says,
    /// run its testcmds, and make it current. With if_changed, drop it when nothing changed.
    pub fn switch(&self, incremental: bool, if_changed: bool) -> Res<()> {
        let _l = self.lock()?;
        self.switch_locked(incremental, if_changed)
    }

    fn switch_locked(&self, incremental: bool, if_changed: bool) -> Res<()> {
        if !self.gen_dir(0).exists() {
            return Err(format!("env {} is not initialised; run: grabbit env {} init", self.name, self.name));
        }
        // Built from this snapshot: edits to packages.yaml during the build can't leak in.
        let conf = self.render();
        self.validate()?;
        self.check_image_unchanged()?;
        let cur = self.current().unwrap_or(0);
        let src = if incremental { cur } else { 0 };
        let n = self.gens().last().copied().unwrap_or(0) + 1;
        let new = self.gens.join(format!("{n}.tmp"));
        let (logs, pkg_cache, lists) = (self.home.join("logs"), self.cache_dir(), self.lists_dir());
        for d in [&logs, &pkg_cache, &lists] {
            fs::create_dir_all(d).map_err(es)?;
        }
        let logf = logs.join(format!("{n}.log"));
        let mut guard = SwitchGuard { ctx: self, new: new.clone(), n, log: logf.clone(), ok: false, report: true };

        log!("{}: generation {n}: cloning generation {src}", self.name);
        self.ns_rm(&new)?;
        // Build in independent inodes. Reflinks share storage on filesystems that support them.
        status(self.ns()?.args(["bash", "-c", CLONE, "_"]).arg(self.gen_dir(src)).arg(&new))?;
        let fresh = r#"[ ! -L "$1/root" ] && rm -rf -- "$1/root/.kbinbox" && mkdir -p "$1/root/.kbinbox""#;
        status(&mut self.ns_sh(fresh, &[&new])?)
            .map_err(|_| format!("generation {src} has a symlinked /root; rebuild without --incremental"))?;
        let base = self.gen0_record("gen.base", "base.list").map_err(|e| format!("base.list: {e}"))?;
        // aur/ packages are built after the repo install (PACMAN_APPLY's AUR part)
        let (aur, repo): (Vec<&str>, Vec<&str>) = self.pkgs.iter().map(|p| p.kind().1).partition(|n| n.starts_with("aur/"));
        let packages: String = repo.iter().map(|n| format!("{n}\n")).collect();
        let aur: String = aur.iter().map(|n| format!("{}\n", self.pkg_name(n))).collect();
        let hooks: String = self.env.hooks.iter().map(|h| format!("{h}\n")).collect();
        for (file, text) in [("base.list", &base), ("packages", &packages), ("aur", &aur), ("hooks", &hooks)] {
            let dest = new.join("root/.kbinbox").join(file);
            run_with_input(&mut self.ns_sh(r#"cat > "$1""#, &[&dest])?, Some(text))?;
        }
        self.mount_points(&new)?;

        log!("{}: generation {n}: installing {} packages on {}", self.name, self.pkgs.len(), self.env.image);
        // what packages.yaml added and dropped since the current generation, before the build's
        // own output (the list after the build leaves these out)
        let announced = self.print_plan(cur, &conf);
        let mut apply = self.runner(true, &new);
        self.share_dirs(&mut apply);
        apply
            .env("EXCLUDE", self.env.exclude.join("\n"))
            .env("SOURCES", self.env.sources.join("\n"))
            .env("MINIMAL", if self.env.minimal { "1" } else { "0" })
            .env("RECOMMENDS", if self.env.recommends { "1" } else { "0" })
            .env("LOCALES", host_locales().join("\n"))
            .env("EXTRAS", self.host_extras().join("\n"))
            .args(match self.env.backend.as_str() {
                "apt" => vec!["bash".into(), "-c".into(), format!("{APPLY}\n{FIXUPS}\n{APT_TAIL}")],
                // Alpine has no bash until this installs it
                "apk" => vec!["sh".into(), "-c".into(), APK_BOOT.into(), "_".into(), format!("{APK_APPLY}\n{FIXUPS}")],
                // Void's base image may have no bash either
                "xbps" => vec!["sh".into(), "-c".into(), XBPS_BOOT.into(), "_".into(), format!("{XBPS_APPLY}\n{FIXUPS}")],
                "dnf" => vec!["bash".into(), "-c".into(), format!("{DNF_APPLY}\n{FIXUPS}")],
                _ => vec!["bash".into(), "-c".into(), format!("{MULTILIB}\n{AUR}\n{PACMAN_APPLY}\n{FIXUPS}")],
            });
        tee(apply, &logf)?;

        log!("{}: generation {n}: testcmds", self.name);
        for t in self.smoke_commands() {
            eprint!("  {t} ... ");
            let lf = OpenOptions::new().append(true).open(&logf).map_err(es)?;
            let ok = self
                .runner(false, &new)
                .args(["bash", "-c", t])
                .stdin(Stdio::null())
                .stdout(lf.try_clone().map_err(es)?)
                .stderr(lf)
                .status()
                .is_ok_and(|s| s.success());
            eprintln!("{}", if ok { ui::green("ok") } else { ui::red("FAIL") });
            if !ok {
                return Err(format!("testcmd failed: {t}"));
            }
        }

        // Everything below still happens in N.tmp: a failure anywhere leaves no gens/N behind.
        let lock = self.installed(false, &new)?;
        self.put(&new.join("gen.lock"), &format!("{lock}\n"))?;
        self.put(&new.join("gen.conf"), &conf)?;
        self.put(&new.join("gen.date"), &format!("{}\n", run(Command::new("date").arg("-Is"))?))?;
        if if_changed && cur != 0 {
            // extras follow whoever runs the build (cron has no WAYLAND_DISPLAY): never a change alone
            let extras: BTreeSet<String> = self.host_extras().iter().filter_map(|l| l.split(' ').nth(1).map(String::from)).collect();
            let no_extras = |t: String| t.lines().filter(|l| !extras.contains(l.split('\t').next().unwrap_or(""))).map(|l| format!("{l}\n")).collect::<String>();
            let read = |d: &Path, f: &str| fs::read_to_string(d.join(f)).ok().map(|t| no_extras(conf_body(&t)));
            let same = |f: &str| read(&new, f).is_some_and(|a| read(&self.gen_dir(cur), f) == Some(a));
            if same("gen.lock") && same("gen.conf") {
                log!("{}: no package or config changes; generation {cur} stays current", self.name);
                guard.report = false; // not a failure; the guard still removes N.tmp
                let _ = fs::remove_file(&logf);
                return Ok(());
            }
        }
        // Like nix-store --optimise: identical files across generations become one inode.
        // etc, var, root and the gen.* metadata stay private per generation. -t: install-time
        // files (Python bytecode) match in content but not mtime.
        log!("{}: generation {n}: deduplicating against generations 0 and {cur}", self.name);
        let re = regex_escape(&self.gens.display().to_string());
        let mut hl = self.ns()?;
        hl.args(["hardlink", "-t", "-q", "--exclude-subtree"])
            .arg(format!("^{re}/[0-9]+(\\.tmp)?/(etc|var|root|home|tmp|run|proc|dev|gen\\.bin)$"))
            .arg("--exclude")
            .arg(format!("^{re}/[0-9]+(\\.tmp)?/gen\\.(lock|conf|date|runtime|base|image)$"))
            .arg(self.gen_dir(0));
        if cur != 0 {
            hl.arg(self.gen_dir(cur));
        }
        if status(hl.arg(&new)).is_err() {
            log!("warning: deduplication failed (generation still valid)");
        }
        self.build_bins(&new)?;
        let finished = self.gen_dir(n);
        fs::rename(&new, &finished).map_err(es)?;
        guard.new = finished;
        self.flip(n)?;
        guard.ok = true;
        drop(guard);
        if let (true, Ok(a), Ok(b)) = (cur != 0, fs::read_to_string(self.gen_dir(cur).join("gen.lock")), fs::read_to_string(self.gen_dir(n).join("gen.lock"))) {
            let changes: Vec<_> = lock_changes(&a, &b).into_iter().filter(|(name, _, _)| !announced.contains(name)).collect();
            self.print_changes(&changes);
        }
        self.refresh_live_conf(&conf);
        if self.env.auto_gc && let Err(e) = self.gc_locked(self.env.keep) {
            log!("warning: {}: generation cleanup failed: {e}", self.name);
        }
        Ok(())
    }

    /// The runner's rootfs is read-only, so bwrap can't create mount points: make them here
    /// for a home outside /home and for binds. Never through a symlink inside the generation.
    fn mount_points(&self, root: &Path) -> Res<()> {
        let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let (h, hs) = (real(&self.user_home), real(Path::new("/home")));
        let mut pts: Vec<PathBuf> = vec![];
        if !h.starts_with(&hs) {
            pts.push(PathBuf::from(format!("d{}", h.display())));
        }
        if hs != Path::new("/home") {
            pts.push(PathBuf::from(format!("d{}", hs.display()))); // Silverblue: /home -> /var/home
        }
        for b in self.env.binds.iter().chain(&self.env.ro_binds) {
            let p = Path::new(b);
            if p.is_dir() {
                pts.push(PathBuf::from(format!("d{b}")));
            } else if p.exists() {
                pts.push(PathBuf::from(format!("f{b}")));
            }
        }
        if pts.is_empty() {
            return Ok(());
        }
        let mut args: Vec<&Path> = vec![root];
        args.extend(pts.iter().map(PathBuf::as_path));
        status(&mut self.ns_sh(MOUNT_POINTS, &args)?)
    }

    pub fn rollback(&self, to: Option<&str>) -> Res<()> {
        let _l = self.lock()?;
        let cur = self.current().ok_or("no current generation")?;
        let tgt = match to {
            Some(t) => Some(t.parse::<u64>().map_err(|_| format!("not a generation number: {t}"))?),
            None => self.prev_of(cur),
        };
        let tgt = tgt.filter(|t| self.gen_dir(*t).is_dir()).ok_or("no generation to roll back to")?;
        self.flip(tgt)?;
        eprintln!("note: grabbit sync returns {} to what packages.yaml says; to stay here, change packages.yaml to match", self.name);
        Ok(())
    }

    /// Run a sync or update, then one line if it changed nothing, or the packages and their
    /// versions if it built a new current generation.
    pub fn report(&self, f: impl FnOnce() -> Res<()>) -> Res<()> {
        let before = self.current();
        let r = f();
        let Some(g) = self.current() else { return r };
        let lock = fs::read_to_string(self.gen_dir(g).join("gen.lock")).unwrap_or_default();
        let v: BTreeMap<&str, &str> = lock.lines().filter_map(|l| l.split_once('\t')).collect();
        let note = format!("({} {}, {} packages, {} with dependencies, generation {g})", self.env.backend, self.env.image, self.pkgs.len(), v.len());
        if before == Some(g) {
            ui::Group::new(&self.name, note, 0).finish();
            return r;
        }
        eprintln!("{}", ui::section(&self.name, note));
        let cells: Vec<(String, String)> = self.pkgs.iter().map(|p| self.pkg_name(p.kind().1)).map(|n| (n.to_string(), v.get(n).unwrap_or(&"?").to_string())).collect();
        ui::grid(&cells).iter().for_each(|l| eprintln!("{l}"));
        r
    }

    /// `+ NAME` / `- NAME` for listed packages added to or dropped from the current
    /// generation's config; returns their installed names.
    fn print_plan(&self, cur: u64, conf: &str) -> BTreeSet<String> {
        let listed = |c: &str| -> BTreeSet<String> {
            parse_config(&conf_body(c)).ok().and_then(|m| m.get("packages").cloned()).unwrap_or_default().iter().map(|p| self.pkg_name(p).to_string()).collect()
        };
        // generation 0 current: a bootstrapped (empty) section, so every listed package is new;
        // a first build right after init lists nothing (it is all new)
        let old = match cur {
            0 if self.current() == Some(0) => BTreeSet::new(),
            0 => return BTreeSet::new(),
            _ => match fs::read_to_string(self.gen_dir(cur).join("gen.conf")) {
                Ok(c) => listed(&c),
                Err(_) => return BTreeSet::new(),
            },
        };
        let new = listed(conf);
        let width = old.iter().chain(&new).map(|n| n.chars().count()).max().unwrap_or(0);
        for name in old.difference(&new) {
            eprintln!("{}", ui::pkg_line(name, width, ui::Change::Gone));
        }
        for name in new.difference(&old) {
            eprintln!("  {} {name}", ui::green("+"));
        }
        old.symmetric_difference(&new).cloned().collect()
    }

    fn print_changes(&self, changes: &[(String, String, String)]) {
        let mine: BTreeSet<&str> = self.pkgs.iter().map(|p| self.pkg_name(p.kind().1)).collect();
        change_lines(&mine, changes, &self.name).iter().for_each(|l| eprintln!("{l}"));
    }

    pub fn list(&self) {
        let cur = self.current();
        println!("{}", ui::paint("1;4", format!("{:<4}  {:<16}  {:>8}", "GEN", "BUILT", "PACKAGES")));
        for g in self.gens() {
            let d = self.gen_dir(g);
            // gen.date is `date -Is`: 2026-12-20T14:26:29-05:00 -> 2026-12-20 14:26
            let date = fs::read_to_string(d.join("gen.date")).map_or(String::from("base image"), |s| s.trim().replacen('T', " ", 1).chars().take(16).collect());
            let pkgs = fs::read_to_string(d.join("gen.lock")).map_or("-".into(), |s| s.lines().count().to_string());
            let row = format!("{g:<4}  {date:<16}  {pkgs:>8}");
            match cur == Some(g) {
                true => println!("{} {}", ui::paint("1;32", row), ui::green("← current")),
                false => println!("{}", ui::dim(row)),
            }
        }
    }

    pub fn diff(&self, a: Option<&str>, b: Option<&str>) -> Res<()> {
        let num = |s: &str| s.parse::<u64>().map_err(|_| format!("not a generation number: {s}"));
        let cur = self.current().ok_or("no current generation")?;
        let b = b.map(num).transpose()?.unwrap_or(cur);
        let a = match a {
            Some(a) => num(a)?,
            None => self.prev_of(b).ok_or("no earlier generation")?,
        };
        let (da, db) = (self.gen_dir(a), self.gen_dir(b));
        let (la, lb) = (fs::read_to_string(da.join("gen.lock")), fs::read_to_string(db.join("gen.lock")));
        let (Ok(la), Ok(lb)) = (la, lb) else { return Err("need two generations with lock files".into()) };
        if da.join("gen.conf").exists() && db.join("gen.conf").exists() {
            println!("config {a} -> {b}:");
            let d = output(
                Command::new("diff")
                    .args(["-u", "--label", &format!("gen {a}"), "--label", &format!("gen {b}")])
                    .arg(da.join("gen.conf"))
                    .arg(db.join("gen.conf")),
            );
            let changed: Vec<&str> = d.lines().skip(2).filter(|l| l.starts_with(['-', '+'])).collect();
            match changed.is_empty() {
                true => println!("  (unchanged)"),
                false => changed.iter().for_each(|l| println!("{l}")),
            }
        }
        println!("packages {a} -> {b}:");
        diff_locks(&la, &lb).iter().for_each(|l| println!("{l}"));
        Ok(())
    }

    pub fn gc(&self, keep: Option<&str>) -> Res<()> {
        let _l = self.lock()?;
        let keep = match keep {
            Some(k) => k.parse().map_err(|_| format!("not a number: {k}"))?,
            None => self.env.keep,
        };
        self.gc_locked(keep)
    }

    /// Delete all but the newest `keep` generations (0, current and any a program still runs
    /// from stay; a later gc gets those), their logs, image
    /// layers other than generation 0's, and cached packages no remaining generation uses.
    fn gc_locked(&self, keep: u32) -> Res<()> {
        let cur = self.current();
        let gens: Vec<u64> = self.gens().into_iter().filter(|g| *g > 0).collect();
        for g in pruned_generations(&gens, keep, cur) {
            self.drop_generation(g)?;
        }
        status(&mut self.ns_sh(r#"rm -rf "$1"/*.tmp"#, &[&self.gens])?)?;
        // Logs of deleted generations go too; a failed build's log (newer than any generation) stays.
        let newest = self.gens().last().copied().unwrap_or(0);
        for f in crate::read_dir(&self.home.join("logs")) {
            let Some(n) = f.file_name().and_then(|s| s.to_str()).and_then(|s| s.strip_suffix(".log")).and_then(|s| s.parse::<u64>().ok()) else {
                continue;
            };
            if !self.gen_dir(n).is_dir() && n <= newest {
                let _ = fs::remove_file(&f);
            }
        }
        let cache = self.home.join("cache");
        let image = self.gen0_record("gen.image", "image").unwrap_or_default();
        if !image.trim().is_empty() {
            let layers = image.lines().nth(1).unwrap_or("");
            for f in crate::read_dir(&cache) {
                let name = f.file_name().unwrap().to_string_lossy().into_owned();
                if name.ends_with(".part") {
                    let _ = fs::remove_file(&f);
                } else if name.ends_with(".layer") || name.ends_with(".tar.gz") {
                    let hex = name.split('.').next().unwrap_or("");
                    if !layers.contains(&format!("sha256:{hex}")) {
                        let _ = fs::remove_file(&f);
                    }
                }
            }
        }
        let mut wanted = BTreeSet::new();
        for g in self.gens() {
            for l in fs::read_to_string(self.gen_dir(g).join("gen.lock")).unwrap_or_default().lines() {
                if let Some((p, v)) = l.split_once('\t') {
                    wanted.insert(match self.env.backend.as_str() {
                        "apt" => format!("{p}_{}_", v.replace(':', "%3a")),
                        "apk" | "xbps" => format!("{p}-{v}."),
                        "dnf" => format!("{p}-{v}.rpm"),
                        _ => format!("{p}-{v}-"),
                    });
                }
            }
        }
        // dnf keeps packages per repository: <repo>/packages/*.rpm
        let cached = match self.env.backend.as_str() {
            "dnf" => crate::read_dir(&self.cache_dir()).into_iter().flat_map(|d| crate::read_dir(&d.join("packages"))).collect(),
            _ => crate::read_dir(&self.cache_dir()),
        };
        let unused: Vec<PathBuf> = cached
            .into_iter()
            .filter(|f| {
                let name = f.file_name().unwrap().to_string_lossy();
                match self.env.backend.as_str() {
                    "apt" => name.ends_with(".deb") && !wanted.contains(&deb_prefix(&name)),
                    // name-version.hash.apk; the indexes (APKINDEX.*) live here too and are kept
                    "apk" => name.ends_with(".apk") && !wanted.iter().any(|w| name.starts_with(w.as_str())),
                    // name-1.2_1.x86_64.xbps and its .sig2
                    "xbps" => (name.ends_with(".xbps") || name.ends_with(".xbps.sig2")) && !wanted.iter().any(|w| name.starts_with(w.as_str())),
                    "dnf" => name.ends_with(".rpm") && !wanted.contains(name.as_ref()),
                    _ => name.contains(".pkg.tar") && !wanted.contains(&pkg_prefix(&name)),
                }
            })
            .collect();
        for chunk in unused.chunks(500) {
            status(self.ns()?.args(["rm", "-f", "--"]).args(chunk))?;
        }
        Ok(())
    }

    /// What installing packages would pull in, without changing anything.
    pub fn plan(&self, pkgs: &[String]) -> Res<()> {
        if pkgs.is_empty() {
            return Err(format!("usage: grabbit env {} plan PKG...", self.name));
        }
        let cur = self.current().ok_or("no current generation")?;
        let (aur, pkgs): (Vec<&String>, Vec<&String>) = pkgs.iter().partition(|p| self.is_pacman() && p.starts_with("aur/"));
        aur.iter().for_each(|p| println!("  {p} (built from the AUR; its repo dependencies are not listed)"));
        if pkgs.is_empty() {
            return Ok(());
        }
        let mut c = self.runner(false, &self.gen_dir(cur));
        self.share_dirs(&mut c);
        let out = match self.env.backend.as_str() {
            "apt" => run(c.args(["apt-get", "-s", "-o", "Debug::NoLocking=1", "-o", "APT::Install-Recommends=false", "install"]).args(pkgs))?,
            // "(1/3) Installing name (version)"
            "apk" => run(c.args(["apk", "add", "--simulate", "--"]).args(pkgs))?
                .lines()
                .filter_map(|l| l.split_once(") Installing ").map(|(_, r)| format!("Inst {r}\n")))
                .collect(),
            // "name-1.2_1 install x86_64 https://repo..."
            "xbps" => run(c.args(["xbps-install", "-n", "--"]).args(pkgs))?
                .lines()
                .filter_map(|l| {
                    let mut w = l.split_whitespace();
                    let (pkgver, action) = (w.next()?, w.next()?);
                    (action == "install").then(|| format!("Inst {}\n", xbps_split(pkgver).map_or(pkgver, |(n, _)| n)))
                })
                .collect(),
            "dnf" => dnf_plan(&output(c.args(["dnf", "install", "--assumeno", "-C", "--setopt=install_weak_deps=False", "--"]).args(pkgs))),
            _ => run(c.args(["pacman", "-Sp", "--needed", "--noconfirm", "--print-format", "Inst %n", "--"]).args(pkgs))?,
        };
        let new: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("Inst ")?.split_whitespace().next()).collect();
        new.iter().for_each(|p| println!("  {p}"));
        println!("{} new packages", new.len());
        Ok(())
    }

    /// Packages in this environment's repos whose name or description matches q, best first:
    /// (name, version, description). Reads the cached package lists; no network. With `want`,
    /// only names that match, at the newest version it takes: of all the repos have where a pin
    /// can ask for it (`pins`), else of the one that would be installed.
    pub fn search_pkgs(&self, q: &str, want: Option<&str>) -> Res<Vec<(String, String, String)>> {
        let cur = self.current().ok_or(format!("not built yet (for search only: grabbit env {} bootstrap)", self.name))?;
        let d = self.gen_dir(cur);
        let mut c = self.runner(false, &d);
        self.share_dirs(&mut c);
        let mut hits: Vec<(String, String, String)> = match self.env.backend.as_str() {
            // "name - description"; versions below, for the few that are shown
            "apt" => output(c.args(["apt-cache", "search", "--", &regex_escape(q)]))
                .lines()
                .filter_map(|l| l.split_once(" - ").map(|(n, d)| (n.to_string(), String::new(), d.to_string())))
                .collect(),
            // "name-1.2.3-r0 - description", names and descriptions searched (-d)
            "apk" => output(c.args(["apk", "search", "--no-network", "-v", "-d", "--", q]))
                .lines()
                .filter_map(|l| {
                    let (nv, d) = l.split_once(" - ")?;
                    let (n, v) = apk_split(nv)?;
                    Some((n.to_string(), v.to_string(), d.to_string()))
                })
                .collect(),
            // "[*] name-1.2_1   description"
            "xbps" => output(c.args(["xbps-query", "-Rs", q]))
                .lines()
                .filter_map(|l| {
                    let rest = l.split_once("] ")?.1.trim_start();
                    let (nv, d) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                    let (n, v) = xbps_split(nv)?;
                    Some((n.to_string(), v.to_string(), d.trim().to_string()))
                })
                .collect(),
            // names only: dnf's search output is meant for people
            "dnf" => output(c.args(["dnf", "repoquery", "-C", "--qf", "%{name}\\t%{version}-%{release}\\t%{summary}\\n", &format!("*{q}*")]))
                .lines()
                .filter_map(|l| {
                    let mut f = l.splitn(3, '\t');
                    Some((f.next()?.to_string(), f.next()?.to_string(), f.next().unwrap_or("").to_string()))
                })
                .collect(),
            // "repo/name version [installed]" then an indented description line
            _ => {
                let out = output(c.args(["pacman", "-Ss", "--", &regex_escape(q)]));
                let mut v = Vec::new();
                let mut lines = out.lines().peekable();
                while let Some(l) = lines.next() {
                    let mut w = l.split_whitespace();
                    let (Some(n), Some(ver)) = (w.next(), w.next()) else { continue };
                    let desc = lines.next_if(|d| d.starts_with(char::is_whitespace)).unwrap_or_default().trim();
                    v.push((n.rsplit('/').next().unwrap_or(n).to_string(), ver.to_string(), desc.to_string()));
                }
                v
            }
        };
        // apk and dnf list every version they know and install the newest; pacman and xbps take
        // the first repo that has the package, the order they print
        let newest = matches!(self.env.backend.as_str(), "apk" | "dnf");
        hits.sort_by_key(|(n, v, d)| (crate::search::score(q, n, d), n.len(), n.clone(), newest.then(|| std::cmp::Reverse(crate::version_key(v)))));
        if want.is_none() || !self.pins() {
            hits.dedup_by(|a, b| a.0 == b.0);
        }
        match want {
            // cut below, once the versions are known
            Some(_) => hits.retain(|h| crate::search::score(q, &h.0, "") < 3),
            None => hits.truncate(crate::search::PER_SOURCE),
        }
        if self.apt() && !hits.is_empty() {
            // the candidate, or with a version wanted all that the repos have, newest first
            // (policy's table also has ones that are only installed)
            let ask = if want.is_some() { "madison" } else { "policy" };
            let mut out = String::new();
            // bwrap takes at most 9000 arguments
            for some in hits.chunks(4000) {
                let mut c = self.runner(false, &d);
                self.share_dirs(&mut c);
                out += &output(c.args(["apt-cache", ask, "--"]).args(some.iter().map(|h| &h.0)));
            }
            let mut cand: BTreeMap<&str, &str> = BTreeMap::new();
            let mut cur_name = "";
            if let Some(w) = want {
                for (n, v) in madison(&out).filter(|(_, v)| crate::search::repo_has(w, v)) {
                    cand.entry(n).or_insert(v);
                }
            }
            for l in out.lines().filter(|_| want.is_none()) {
                if let Some(n) = l.strip_suffix(':').filter(|_| !l.starts_with(' ')) {
                    cur_name = n;
                } else if let Some(v) = l.trim().strip_prefix("Candidate: ") {
                    cand.insert(cur_name, v);
                }
            }
            for h in &mut hits {
                h.1 = cand.get(h.0.as_str()).unwrap_or(&"").to_string();
            }
        }
        if let Some(w) = want {
            hits.retain(|h| crate::search::repo_has(w, &h.1));
            hits.dedup_by(|a, b| a.0 == b.0);
            hits.truncate(crate::search::PER_SOURCE);
        }
        Ok(hits)
    }

    /// Whether an entry can name its version (`nmap=7.95-1`): pacman, xbps and dnf entries can't.
    pub fn pins(&self) -> bool {
        self.apt() || self.apk()
    }

    /// Every version of exactly NAME in this environment's repos (apt and apk), newest first.
    fn repo_versions(&self, name: &str) -> Res<Vec<String>> {
        let cur = self.current().ok_or(format!("not built yet (for search only: grabbit env {} bootstrap)", self.name))?;
        let mut c = self.runner(false, &self.gen_dir(cur));
        self.share_dirs(&mut c);
        if self.apt() {
            let out = output(c.args(["apt-cache", "madison", "--", name]));
            return Ok(madison(&out).filter(|(n, _)| *n == name).map(|(_, v)| v.to_string()).collect());
        }
        let out = output(c.args(["apk", "search", "--no-network", "-x", "-v", "--", name]));
        let mut all: Vec<String> = out.lines().filter_map(|l| apk_split(l.split(" - ").next()?)).filter(|(n, _)| *n == name).map(|(_, v)| v.to_string()).collect();
        all.sort_by_key(|v| std::cmp::Reverse(crate::version_key(v)));
        Ok(all)
    }

    /// `NAME=VERSION`: the version `want` is (`exact`), or the newest it takes, if the repos have it.
    pub fn pin(&self, name: &str, want: &str, exact: bool) -> Res<String> {
        if !self.pins() {
            let whole = if self.is_pacman() { "; an archive.archlinux.org date in sources: holds the whole environment" } else { "" };
            return Err(format!("{}: {} entries can't name a version, leave off @{want}{whole}", self.name, self.env.backend));
        }
        let all = self.repo_versions(name)?;
        match (all.iter().find(|v| if exact { *v == want } else { crate::search::repo_has(want, v) }), all.first()) {
            (Some(v), _) => Ok(format!("{name}={v}")),
            (None, Some(v)) => Err(format!("{} has no {name} {want}, its repos have {v}", self.name)),
            (None, None) => Err(format!("{} has no package {name}", self.name)),
        }
    }

    pub fn is_pacman(&self) -> bool {
        self.env.backend == "pacman"
    }

    pub fn backend(&self) -> &str {
        &self.env.backend
    }

    /// Which package provides command q, and whether it's on PATH.
    pub fn search(&self, q: &str) -> Res<()> {
        if q.is_empty() || q.starts_with('.') || !q.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c)) {
            return Err("a command name, like nmap".into());
        }
        let bin = self.home.join("bin").join(q);
        let exported = fs::symlink_metadata(&bin).is_ok();
        if exported {
            println!("{q}: exported (on PATH through {})", self.home.join("bin").display());
        }
        if let Some(cur) = self.current() {
            let d = self.gen_dir(cur);
            let hit = ["usr/bin", "usr/sbin", "bin", "sbin", "usr/local/bin", "usr/games"]
                .iter()
                .map(|dir| format!("/{dir}/{q}"))
                .find(|p| fs::symlink_metadata(d.join(&p[1..])).is_ok());
            if let Some(hit) = hit {
                let owner = match self.env.backend.as_str() {
                    "apt" => output(self.runner(false, &d).args(["dpkg", "-S", &hit])),
                    // "/usr/bin/x is owned by name-1.2-r0"
                    "apk" => output(self.runner(false, &d).args(["apk", "info", "--who-owns", &hit]))
                        .split_whitespace()
                        .last()
                        .and_then(apk_split)
                        .map_or(String::new(), |(n, _)| n.to_string()),
                    // "name-1.2_1: /usr/bin/x (regular file)"
                    "xbps" => output(self.runner(false, &d).args(["xbps-query", "-o", &hit]))
                        .split(':')
                        .next()
                        .and_then(xbps_split)
                        .map_or(String::new(), |(n, _)| n.to_string()),
                    "dnf" => output(self.runner(false, &d).args(["rpm", "-qf", "--qf", "%{NAME}\\n", &hit])),
                    _ => output(self.runner(false, &d).args(["pacman", "-Qqo", &hit])),
                };
                match owner.lines().next().and_then(|l| l.split(':').next()).filter(|p| !p.is_empty()) {
                    Some(p) => println!("{q}: installed in generation {cur} by package {p}"),
                    None => println!("{q}: installed in generation {cur} (a link no package owns, e.g. update-alternatives)"),
                }
                if !exported {
                    println!("  not on PATH: run it as 'grabbit-run {q}', or add it to that package's bin");
                }
                return Ok(());
            }
        }
        if self.apk() {
            return self.search_cmd_provides(q);
        }
        if self.env.backend == "xbps" {
            // xbps-query -Ro reads every package's remote file list: minutes per query
            let hits = self.search_pkgs(q, None)?;
            if hits.is_empty() {
                return Err(format!("no package in the {} repositories is named like {q}", self.name));
            }
            println!("xbps has no command index; packages named like {q}:");
            hits.iter().take(20).for_each(|(n, _, d)| println!("  {n:<24} {d}"));
            println!("add one under {}: packages: (size first: grabbit env {} plan PKG), then: grabbit sync", self.name, self.name);
            return Ok(());
        }
        if self.env.backend == "dnf" {
            return self.search_repo_files(q);
        }
        if !self.apt() {
            return self.search_files(q);
        }
        let idx = self.contents()?;
        if idx.is_empty() {
            return Err(format!("no Contents index found for the {} sources", self.name));
        }
        let re: String = q.chars().map(|c| if ".+".contains(c) { format!("\\{c}") } else { c.to_string() }).collect();
        let grep = |pat: String| {
            let mut c = Command::new("sh");
            c.args(["-c", r#"p=$1; shift; zcat -- "$@" | grep -E -- "$p""#, "_", &pat]).args(&idx);
            output(&mut c)
        };
        let mut hit = grep(format!("^(usr/)?(s?bin|games)/{re}[[:space:]]"));
        let mut cap = usize::MAX;
        match hit.trim().is_empty() {
            false => println!("packages with a command named {q}:"),
            true => {
                cap = 40;
                hit = grep(format!("^(usr/)?(s?bin|games)/[^/[:space:]]*{re}[^/[:space:]]*[[:space:]]"));
                if hit.trim().is_empty() {
                    return Err(format!("no package in the {} sources has a command matching {q}", self.name));
                }
                println!("no command named {q} exactly; commands containing it:");
            }
        }
        let rows: BTreeSet<String> = hit
            .lines()
            .take(cap)
            .filter_map(|l| {
                let (path, pkgs) = l.rsplit_once(char::is_whitespace)?;
                let pkgs: Vec<&str> = pkgs.split(',').map(|p| p.rsplit('/').next().unwrap_or(p)).collect();
                let row = format!("  /{:<40} {}", path.trim(), pkgs.join(", "));
                Some(row.chars().filter(|c| !c.is_control()).collect())
            })
            .collect();
        rows.iter().for_each(|r| println!("{r}"));
        println!("add one under {}: packages: (size first: grabbit env {} plan PKG), then: grabbit sync", self.name, self.name);
        Ok(())
    }

    /// Host dirs shared by every generation: the package cache (builds only) and the indexes.
    fn cache_dir(&self) -> PathBuf {
        self.home.join(match self.env.backend.as_str() {
            "apt" => "cache/apt",
            "apk" => "cache/apk",
            "xbps" => "cache/xbps",
            "dnf" => "cache/dnf",
            _ => "cache/pacman",
        })
    }

    /// apk keeps its indexes beside the packages, in the cache dir; so does dnf. xbps keeps
    /// them beside its package database, which is the generation's own: never shared.
    fn lists_dir(&self) -> PathBuf {
        self.home.join(match self.env.backend.as_str() {
            "apt" => "cache/lists",
            "apk" => "cache/apk",
            "xbps" => "cache/xbps",
            "dnf" => "cache/dnf",
            _ => "cache/pacman-sync",
        })
    }

    fn share_dirs(&self, c: &mut Command) {
        // bwrap can't bind a missing dir
        let _ = fs::create_dir_all(self.cache_dir()).and_then(|_| fs::create_dir_all(self.lists_dir()));
        c.env("GRABBIT_PKG_CACHE", self.cache_dir()).env("GRABBIT_PKG_LISTS", self.lists_dir());
        match self.env.backend.as_str() {
            "apk" => c.env("GRABBIT_CACHE_AT", "/var/cache/apk").env("GRABBIT_LISTS_AT", "/var/cache/apk"),
            "xbps" => c.env("GRABBIT_CACHE_AT", "/var/cache/xbps").env("GRABBIT_LISTS_AT", "/var/cache/xbps"),
            "dnf" => c.env("GRABBIT_CACHE_AT", "/var/cache/libdnf5").env("GRABBIT_LISTS_AT", "/var/cache/libdnf5"),
            "pacman" => c.env("GRABBIT_CACHE_AT", "/var/cache/pacman/pkg").env("GRABBIT_LISTS_AT", "/var/lib/pacman/sync"),
            _ => c,
        };
    }

    /// apk: which packages provide command q (their `cmd:` provides), from the cached indexes.
    fn search_cmd_provides(&self, q: &str) -> Res<()> {
        let cur = self.current().ok_or("no current generation")?;
        let find = |pat: &str| {
            let mut c = self.runner(false, &self.gen_dir(cur));
            self.share_dirs(&mut c);
            // -e: an exact provides match; a glob pattern still matches as a glob
            let out = output(c.args(["apk", "search", "--no-network", "-e", "-v", pat]));
            out.lines().filter_map(|l| l.split(" - ").next().and_then(apk_split)).map(|(n, _)| n.to_string()).collect::<BTreeSet<String>>()
        };
        let mut hit = find(&format!("cmd:{q}"));
        match hit.is_empty() {
            false => println!("packages with a command named {q}:"),
            true => {
                hit = find(&format!("cmd:*{q}*"));
                if hit.is_empty() {
                    return Err(format!("no package in the {} repositories has a command matching {q}", self.name));
                }
                println!("no command named {q} exactly; packages with a command containing it:");
            }
        }
        hit.iter().take(40).for_each(|p| println!("  {p}"));
        println!("add one under {}: packages: (size first: grabbit env {} plan PKG), then: grabbit sync", self.name, self.name);
        Ok(())
    }

    /// dnf: which packages in the repositories ship a command matching q (the filelists each
    /// build caches).
    fn search_repo_files(&self, q: &str) -> Res<()> {
        let cur = self.current().ok_or("no current generation")?;
        let find = |pat: &str| -> BTreeSet<String> {
            let mut c = self.runner(false, &self.gen_dir(cur));
            self.share_dirs(&mut c);
            let args = ["dnf", "repoquery", "-C", "--setopt=optional_metadata_types=filelists", "--qf", "%{name}\\n", "--whatprovides", pat];
            output(c.args(args)).lines().filter(|l| !l.is_empty()).map(String::from).collect()
        };
        let mut hit = find(&format!("/usr/bin/{q}"));
        match hit.is_empty() {
            false => println!("packages with a command named {q}:"),
            true => {
                hit = find(&format!("/usr/bin/*{q}*"));
                if hit.is_empty() {
                    return Err(format!("no package in the {} repositories has a command matching {q}", self.name));
                }
                println!("no command named {q} exactly; packages with a command containing it:");
            }
        }
        hit.iter().take(40).for_each(|p| println!("  {p}"));
        println!("add one under {}: packages: (size first: grabbit env {} plan PKG), then: grabbit sync", self.name, self.name);
        Ok(())
    }

    /// pacman: which package in the sync repos has a command matching q (the files databases
    /// each build fetches).
    fn search_files(&self, q: &str) -> Res<()> {
        let cur = self.current().ok_or("no current generation")?;
        let re = regex_escape(q);
        let find = |pat: String| {
            let mut c = self.runner(false, &self.gen_dir(cur));
            self.share_dirs(&mut c);
            output(c.args(["pacman", "-Fx", &pat]))
        };
        // The regex matches file base names. Output: `repo/pkg version`, then the matching
        // paths indented; only commands (usr/bin) count.
        let rows = |out: &str, cap: usize| -> BTreeSet<String> {
            let mut pkg = String::new();
            let mut rows = BTreeSet::new();
            for l in out.lines() {
                match l.strip_prefix("    ") {
                    None => pkg = l.split_whitespace().next().unwrap_or("").rsplit('/').next().unwrap_or("").to_string(),
                    Some(path) if rows.len() < cap && path.strip_prefix("usr/bin/").is_some_and(|n| !n.contains('/') && !n.is_empty()) => {
                        rows.insert(format!("  /{:<40} {pkg}", path).chars().filter(|c| !c.is_control()).collect());
                    }
                    Some(_) => {}
                }
            }
            rows
        };
        let mut hit = rows(&find(format!("^{re}$")), usize::MAX);
        match hit.is_empty() {
            false => println!("packages with a command named {q}:"),
            true => {
                hit = rows(&find(re.clone()), 40);
                if hit.is_empty() {
                    return Err(format!("no package in the {} repos has a command matching {q} (files databases come with each build)", self.name));
                }
                println!("no command named {q} exactly; commands containing it:");
            }
        }
        hit.iter().for_each(|r| println!("{r}"));
        println!("add one under {}: packages: (size first: grabbit env {} plan PKG), then: grabbit sync", self.name, self.name);
        Ok(())
    }

    /// Contents indexes (path -> package) of every source line, cached and refreshed daily.
    fn contents(&self) -> Res<Vec<PathBuf>> {
        let d = self.home.join("cache/contents");
        fs::create_dir_all(&d).map_err(es)?;
        let stale = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_none_or(|age| age.as_secs() > 86400);
        let mut found = vec![];
        for line in &self.env.sources {
            let mut w: Vec<&str> = line.split_whitespace().collect();
            if w.first() != Some(&"deb") {
                continue;
            }
            w.remove(0);
            if w.first().is_some_and(|x| x.starts_with('[')) {
                while !w.is_empty() && !w[0].ends_with(']') {
                    w.remove(0);
                }
                if !w.is_empty() {
                    w.remove(0);
                }
            }
            if w.len() < 2 {
                continue;
            }
            let (url, suite) = (w[0].trim_end_matches('/'), w[1]);
            let mut got = false;
            // Debian and Kali: one index per component; Ubuntu: one for the whole suite.
            let comps: Vec<String> = w[2..].iter().map(|c| format!("/{c}")).chain([String::new()]).collect();
            for c in comps {
                if c.is_empty() && got {
                    continue;
                }
                let base = format!("{url}/dists/{suite}{c}");
                let key = run_with_input(&mut Command::new("sha256sum"), Some(&base))?;
                let f = d.join(format!("{}.gz", &key[..16]));
                let none = d.join(format!("{}.gz.none", &key[..16]));
                let has = fs::metadata(&f).is_ok_and(|m| m.len() > 0);
                if (!has || stale(&f)) && (!none.exists() || stale(&none)) {
                    log!("fetching {base}/Contents-{}.gz", self.arch);
                    let part = d.join(format!("{}.gz.part.{}", &key[..16], std::process::id()));
                    let mut curl = Command::new("curl");
                    curl.args(["-fsSL", "-o"]).arg(&part);
                    if has {
                        curl.arg("-z").arg(&f);
                    }
                    curl.arg(format!("{base}/Contents-{}.gz", self.arch)).stderr(Stdio::null());
                    if status(&mut curl).is_ok() {
                        let _ = fs::remove_file(&none);
                        if fs::metadata(&part).is_ok_and(|m| m.len() > 0) {
                            fs::rename(&part, &f).map_err(es)?;
                        } else {
                            // not modified since our copy: just mark it fresh
                            let _ = fs::remove_file(&part);
                            let _ = File::options().append(true).create(true).open(&f).and_then(|h| h.set_modified(std::time::SystemTime::now()));
                        }
                    } else {
                        let _ = fs::remove_file(&part);
                        if !has {
                            let _ = File::create(&none);
                        }
                    }
                }
                if fs::metadata(&f).is_ok_and(|m| m.len() > 0) {
                    found.push(f);
                    got = true;
                }
            }
        }
        Ok(found)
    }

    /// Rebuild generation 0 if the image moved upstream, then rebuild and keep the result only
    /// if packages or config changed.
    pub fn update(&self, incremental: bool) -> Res<()> {
        let _l = self.lock()?;
        self.validate()?;
        if !self.gen_dir(0).exists() {
            return self.init_locked(false);
        }
        self.check_image_unchanged()?;
        log!("{}: checking {} upstream", self.name, self.env.image);
        let (want, _) = self.image_layers(&self.env.image)?;
        let have = self.gen0_record("gen.image", "image").unwrap_or_default();
        match have.lines().nth(1).filter(|l| !l.is_empty()) {
            None => log!("no record of generation 0's image; skipping that check (init --force records it)"),
            Some(h) if h != want.join(" ") => {
                log!("{} changed upstream; rebuilding generation 0", self.env.image);
                return self.init_locked(true);
            }
            _ => {}
        }
        self.switch_locked(incremental, true)
    }

    /// For `grabbit check`: has the base image moved upstream? (apt updates show on update.)
    pub fn check(&self) -> Res<Option<String>> {
        let have = self.gen0_record("gen.image", "image").unwrap_or_default();
        if !self.gen_dir(0).exists() {
            return Ok(Some(format!("env {}: not initialised", self.name)));
        }
        let Some(h) = have.lines().nth(1).filter(|h| !h.is_empty()) else { return Ok(None) }; // no record yet
        let (want, _) = self.image_layers(&self.env.image)?;
        Ok((h != want.join(" ")).then(|| format!("env {}: {} changed upstream", self.name, self.env.image)))
    }

    /// Make the environment match the manifest: initialise it, or build a generation when the
    /// config differs from the one current was built from.
    pub fn sync(&self) -> Res<()> {
        let _l = self.lock()?;
        self.validate()?;
        let conf = self.render();
        match self.sync_action(&conf) {
            SyncAction::Init => return self.init_locked(false),
            SyncAction::Build => self.switch_locked(false, false)?,
            SyncAction::Activate(g) | SyncAction::RefreshExports(g) => self.flip(g)?,
            SyncAction::Unchanged => {
                if let Some(g) = self.current() {
                    self.refresh_desktop(g);
                }
            }
        }
        self.refresh_live_conf(&conf);
        Ok(())
    }

    /// `sync` for a section with no packages: what `bootstrap` makes (generation 0 and package
    /// indexes, so search works), and generation 0 current, so nothing is exported. Generations
    /// an earlier package list built stay until gc, for rollback.
    pub fn sync_empty(&self) -> Res<()> {
        let _l = self.lock()?;
        self.validate_env()?;
        if !self.gen_dir(0).exists() {
            self.make_gen0(true, || Ok(()))?;
        }
        if self.current() != Some(0) || !self.bins_prepared(0) || !self.has_generation_bin() {
            self.flip(0)?;
        }
        self.refresh_live_conf(&self.render());
        let note = format!("({} {}, no packages, generation 0)", self.env.backend, self.env.image);
        eprintln!("{} {}", ui::section(&self.name, note), ui::green("✓ ready to search"));
        Ok(())
    }

    /// `sync --dry-run` for a section with no packages: what `sync_empty` would do, and the
    /// commands dir the profile would link (none until generation 0 exists).
    pub fn preview_empty(&self) -> (Option<String>, Option<PathBuf>) {
        if !self.gen_dir(0).exists() {
            return (Some(format!("bootstrap from {} (no packages: image and package indexes only)", self.env.image)), None);
        }
        match self.current() {
            Some(0) => (None, Some(self.bin_dir())),
            _ => (Some("switch to generation 0 (no packages listed; other generations stay for rollback)".into()), Some(self.gen_dir(0).join(GENERATION_BIN))),
        }
    }

    fn sync_action(&self, conf: &str) -> SyncAction {
        if !self.gen_dir(0).exists() {
            return SyncAction::Init;
        }
        let want = conf_body(conf);
        let matches = |g: u64| fs::read_to_string(self.gen_dir(g).join("gen.conf")).is_ok_and(|c| conf_body(&c) == want);
        if let Some(g) = self.current().filter(|g| matches(*g)) {
            return if self.bins_prepared(g) && self.has_generation_bin() {
                SyncAction::Unchanged
            } else {
                SyncAction::RefreshExports(g)
            };
        }
        // Reuse a generation that already matches the manifest, including after rollback.
        self.gens().into_iter().rfind(|g| matches(*g)).map_or(SyncAction::Build, SyncAction::Activate)
    }

    /// Describe the environment part of sync without running programs in the generation.
    pub fn preview_sync(&self) -> Res<(Vec<String>, Option<PathBuf>)> {
        self.validate()?;
        let conf = self.render();
        let action = self.sync_action(&conf);
        let exports = match action {
            SyncAction::Activate(g) | SyncAction::RefreshExports(g) if self.bins_prepared(g) => Some(self.gen_dir(g).join(GENERATION_BIN)),
            SyncAction::Unchanged => Some(self.bin_dir()),
            _ => None,
        };
        let summary = match action {
            SyncAction::Init => format!("initialize from {} and build (no base generation)", self.env.image),
            SyncAction::Build => {
                self.check_image_unchanged()?;
                format!("rebuild ({})", self.rebuild_reason(&conf))
            }
            SyncAction::Activate(g) => format!("activate existing generation {g} and refresh its command links (configuration matches)"),
            SyncAction::RefreshExports(g) => format!("refresh command links for generation {g} (export metadata needs updating)"),
            SyncAction::Unchanged => "keep current generation (configuration matches)".into(),
        };
        let mut lines = vec![summary];
        if self.env.auto_gc && matches!(action, SyncAction::Init | SyncAction::Build) {
            let gens: Vec<_> = self.gens().into_iter().filter(|&g| g > 0).collect();
            // The new active generation occupies one retention slot and is always protected.
            let in_use = self.gens_in_use(&self.gen_roots());
            let doomed = pruned_generations(&gens, self.env.keep.saturating_sub(1), None).filter(|g| !in_use.contains_key(g)).map(|g| g.to_string()).collect::<Vec<_>>();
            if !doomed.is_empty() {
                lines.push(format!("remove old generations after successful build: {}", doomed.join(", ")));
            }
        }
        if !fs::read_to_string(&self.live_conf).is_ok_and(|live| live == conf) {
            lines.push("refresh live.conf snapshot".into());
        }
        Ok((lines, exports))
    }

    fn rebuild_reason(&self, conf: &str) -> String {
        let Some(current) = self.current() else { return "no active generation".into() };
        if current == 0 {
            return "first build on the bootstrapped image".into();
        }
        let Ok(old) = fs::read_to_string(self.gen_dir(current).join("gen.conf")) else {
            return format!("generation {current} has no readable build configuration");
        };
        let fields = parse_config(&conf_body(&old)).and_then(|old| {
            let new = parse_config(&conf_body(conf))?;
            Ok(old.keys().chain(new.keys()).filter(|key| old.get(*key) != new.get(*key)).cloned().collect::<BTreeSet<_>>())
        });
        match fields {
            Ok(fields) if !fields.is_empty() => format!("generation {current} differs in {}", fields.into_iter().collect::<Vec<_>>().join(", ")),
            _ => format!("generation {current} has a different build configuration"),
        }
    }
}

enum SyncAction {
    Init,
    Build,
    Activate(u64),
    RefreshExports(u64),
    Unchanged,
}

fn pruned_generations(gens: &[u64], keep: u32, current: Option<u64>) -> impl Iterator<Item = u64> + '_ {
    let doomed = gens.len().saturating_sub(keep as usize);
    gens[..doomed].iter().copied().filter(move |g| Some(*g) != current)
}

fn dir_id(p: &Path) -> Option<(u64, u64)> {
    fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

/// The generation of environment `name` a raw-mode helper runs (a number or `current`), from its
/// /proc cmdline: `[doas] grabbit-raw --box NAME [--env N=V]... GEN CWD -- CMD...`.
fn raw_generation<'a>(cmdline: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let mut args = cmdline.split(|b| *b == 0);
    args.by_ref().take(2).find(|a| a.rsplit(|b| *b == b'/').next() == Some(b"grabbit-raw"))?;
    let mut ours = false;
    loop {
        match args.next()? {
            b"--box" => ours = args.next()? == name.as_bytes(),
            b"--env" | b"--terminfo" => _ = args.next()?,
            g => return ours.then_some(g),
        }
    }
}

/// Removes a failed build's N.tmp and bin.new, also on an early return.
struct SwitchGuard<'a> {
    ctx: &'a Ctx<'a>,
    new: PathBuf,
    n: u64,
    log: PathBuf,
    ok: bool,
    report: bool,
}

impl Drop for SwitchGuard<'_> {
    fn drop(&mut self) {
        if self.ok {
            return;
        }
        let _ = self.ctx.ns_rm(&self.new);
        let _ = fs::remove_dir_all(self.ctx.home.join("bin.new"));
        if self.report {
            eprintln!("{} env {}: generation {} failed; current unchanged (log: {})", ui::paint("1;31", "error:"), self.ctx.name, self.n, self.log.display());
        }
    }
}

/// The config without comments (rewording the header must not rebuild) and without `locales=()`
/// and `extras=()`: the host's locales come from
/// whatever shell runs sync (cron, ssh), so they never trigger a rebuild on their own. A
/// changed locale lands with the next build; until then the runner uses C.UTF-8.
/// Also without `keep=N`: it only tells gc how many generations to leave.
fn conf_body(s: &str) -> String {
    let mut in_host = false;
    s.lines()
        .filter(|l| {
            if *l == "locales=(" || *l == "extras=(" {
                in_host = true;
            }
            let keep = !in_host && !l.starts_with('#') && !l.strip_prefix("keep=").is_some_and(|n| n.parse::<u32>().is_ok());
            if in_host && *l == ")" {
                in_host = false;
            }
            keep
        })
        .map(|l| format!("{l}\n"))
        .collect()
}

const DOCKER_HUB: &str = "registry-1.docker.io";

fn registry_name(host: &str) -> &str {
    if host == DOCKER_HUB { "Docker Hub" } else { host }
}

/// `[registry/]name[:tag]` -> (registry host, repository, tag). Without a registry it is Docker
/// Hub, whose official images live in library/; a first part with a dot or colon is a registry
/// (ghcr.io/void-linux/void-glibc).
fn image_ref(image: &str) -> Res<(String, String, String)> {
    if image.contains('@') {
        return Err(format!("image={image}: digests are not supported, use name[:tag]"));
    }
    let ok = |c: char| c.is_ascii_alphanumeric() || "._-/:".contains(c);
    if image.is_empty() || image.starts_with(['/', '-', '.']) || !image.chars().all(ok) || image.split('/').any(|p| p.is_empty() || p == "..") {
        return Err(format!("image={image}: not [registry/]name[:tag]"));
    }
    let (host, rest) = match image.split_once('/') {
        Some((first, rest)) if first.contains(['.', ':']) => (first.to_string(), rest),
        _ => (DOCKER_HUB.to_string(), image),
    };
    let last = rest.rsplit('/').next().unwrap_or(rest);
    let (name, tag) = match last.split_once(':') {
        Some((_, t)) => (&rest[..rest.len() - t.len() - 1], t),
        None => (rest, "latest"),
    };
    if name.contains(':') || name.is_empty() || tag.is_empty() {
        return Err(format!("image={image}: not [registry/]name[:tag]"));
    }
    let repo = if host == DOCKER_HUB && !name.contains('/') { format!("library/{name}") } else { name.to_string() };
    Ok((host, repo, tag.to_string()))
}

/// An anonymous pull token. Docker Hub's endpoint is known; any other registry names its
/// own in the WWW-Authenticate challenge of /v2/ (none: it needs no token).
fn hub_token(host: &str, repo: &str) -> Res<String> {
    if host == DOCKER_HUB {
        let url = format!("https://auth.docker.io/token?service=registry.docker.io&scope=repository:{repo}:pull");
        let v = crate::json(&url).map_err(|e| format!("cannot reach Docker Hub: {e}"))?;
        return crate::text(&v["token"], "Docker Hub token");
    }
    // a GET: ghcr.io answers HEAD with 200 and no challenge
    let head = Command::new("curl").args(["-sS", "-D", "-", "-o", "/dev/null", "-A", "grabbit", &format!("https://{host}/v2/")]).stdin(Stdio::null()).output().map_err(es)?;
    let head = String::from_utf8_lossy(&head.stdout).into_owned();
    let Some(challenge) = head.lines().find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate")).map(|(_, v)| v.trim().to_string())) else {
        return Ok(String::new());
    };
    // Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="..."
    let field = |k: &str| {
        let pat = format!("{k}=\"");
        let rest = &challenge[challenge.find(&pat)? + pat.len()..];
        Some(rest[..rest.find('"')?].to_string())
    };
    let realm = field("realm").filter(|r| r.starts_with("https://")).ok_or(format!("{host}: no token service in its challenge"))?;
    let service = field("service").map(|s| format!("service={s}&")).unwrap_or_default();
    let v = crate::json(&format!("{realm}?{service}scope=repository:{repo}:pull")).map_err(|e| format!("cannot reach {host}: {e}"))?;
    crate::text(&v["token"], "registry token").or_else(|_| crate::text(&v["access_token"], "registry token"))
}

fn hub_json(url: &str, tok: &str) -> Res<Value> {
    const ACCEPT: &str = "application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.list.v2+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json";
    let body = run(Command::new("curl").args(["-fsS", "-A", "grabbit", "-H", &format!("Authorization: Bearer {tok}"), "-H", &format!("Accept: {ACCEPT}"), url]))?;
    serde_json::from_str(&body).map_err(|e| format!("{url}: {e}"))
}

/// The program a .desktop entry runs: the first word of Exec, without a path. None for
/// entries a launcher wouldn't show as apps (Type other than Application).
fn desktop_cmd(text: &str) -> Option<String> {
    let entry = desktop_section(text);
    if entry.iter().any(|l| l.starts_with("Type=") && l.trim() != "Type=Application") {
        return None;
    }
    let exec = entry.iter().find_map(|l| l.strip_prefix("Exec="))?;
    let (first, _) = desktop_exec(exec)?;
    let cmd = first.rsplit('/').next()?.to_string();
    (!cmd.is_empty()).then_some(cmd)
}

/// Whether menus leave the entry out: a URL or file handler, or one marked deleted.
fn desktop_hidden(text: &str) -> bool {
    desktop_section(text).iter().filter_map(|l| l.split_once('=')).any(|(k, v)| matches!(k.trim(), "NoDisplay" | "Hidden") && v.trim() == "true")
}

/// The lines of the [Desktop Entry] group.
fn desktop_section(text: &str) -> Vec<&str> {
    let mut on = false;
    text.lines()
        .filter(|l| {
            if l.starts_with('[') {
                on = l.trim() == "[Desktop Entry]";
                return false;
            }
            on
        })
        .collect()
}

fn desktop_exec(exec: &str) -> Option<(&str, &str)> {
    let exec = exec.trim_start();
    if let Some(quoted) = exec.strip_prefix('"') {
        let (path, rest) = quoted.split_once('"')?;
        return (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some((path, rest.trim_start()));
    }
    let end = exec.find(char::is_whitespace).unwrap_or(exec.len());
    (end > 0).then_some((&exec[..end], exec[end..].trim_start()))
}

pub fn desktop_exec_path(path: &Path) -> String {
    let path = path.to_string_lossy().replace('%', "%%");
    if !path.contains(|c: char| c.is_whitespace() || "\"'\\><~|`$&;*?#()".contains(c)) {
        return path;
    }
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            '\\' => out.push_str(r"\\\\"),
            '"' | '$' | '`' => {
                out.push_str(r"\\");
                out.push(c);
            }
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Import display fields and only commands routed through the environment's exported bin.
fn rewrite_desktop(text: &str, bin: &Path, exported: &BTreeSet<String>, icon: impl Fn(&str) -> Option<String>, action_exec: impl Fn(&str) -> Option<String>) -> String {
    let fields = |lines: &[&str], out: &mut String, action: bool| -> Option<()> {
        let (cmd, args) = desktop_exec(lines.iter().find_map(|l| l.strip_prefix("Exec="))?)?;
        let name = cmd.rsplit('/').next()?;
        let launcher = if action && cmd.starts_with('/') {
            action_exec(cmd)?
        } else if exported.contains(name) {
            desktop_exec_path(&bin.join(name))
        } else if action {
            action_exec(cmd)?
        } else {
            return None;
        };
        out.push_str(&format!("Exec={launcher}{}{args}\n", if args.is_empty() { "" } else { " " }));
        for line in lines {
            let Some((key, value)) = line.split_once('=') else { continue };
            match key.split('[').next().unwrap() {
                "Icon" => out.push_str(&format!("Icon={}\n", icon(value.trim()).unwrap_or_else(|| value.to_string()))),
                "Type" | "Version" | "Name" | "GenericName" | "Comment" | "Keywords" | "Categories" | "MimeType" | "Terminal" | "StartupNotify"
                | "StartupWMClass" | "NoDisplay" | "Hidden" | "OnlyShowIn" | "NotShowIn" | "PrefersNonDefaultGPU" => {
                    out.push_str(line);
                    out.push('\n');
                }
                _ => {}
            }
        }
        Some(())
    };
    let main = desktop_section(text);
    let mut out = String::from("[Desktop Entry]\n");
    if fields(&main, &mut out, false).is_none() {
        return String::new();
    }
    let requested = main.iter().find_map(|l| l.strip_prefix("Actions=")).unwrap_or("").split(';');
    let lines: Vec<_> = text.lines().collect();
    let mut actions = BTreeMap::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(action) = line.strip_prefix("[Desktop Action ").and_then(|s| s.strip_suffix(']')) else { continue };
        if !safe_cmd(action) {
            continue;
        }
        let end = lines[i + 1..].iter().position(|l| l.starts_with('[')).map_or(lines.len(), |n| i + 1 + n);
        let mut content = format!("[Desktop Action {action}]\n");
        if fields(&lines[i + 1..end], &mut content, true).is_some() {
            actions.insert(action, content);
        }
    }
    let actions: Vec<_> = requested.filter_map(|name| Some((name, actions.remove(name)?))).collect();
    if !actions.is_empty() {
        out.push_str("Actions=");
        for (action, _) in &actions {
            out.push_str(action);
            out.push(';');
        }
        out.push('\n');
        for (_, action) in &actions {
            out.push('\n');
            out.push_str(action);
        }
    }
    out
}

/// `path` with every symlink resolved inside `root` (as if root were /), or None on a loop.
fn resolve_in(root: &Path, path: &str) -> Option<String> {
    let mut left: std::collections::VecDeque<String> = path.split('/').filter(|c| !c.is_empty()).map(String::from).collect();
    let mut out: Vec<String> = vec![];
    let mut hops = 0;
    while let Some(c) = left.pop_front() {
        match c.as_str() {
            "." => continue,
            ".." => {
                out.pop();
                continue;
            }
            _ => out.push(c),
        }
        if let Ok(t) = fs::read_link(root.join(out.join("/"))) {
            hops += 1;
            if hops > 40 {
                return None;
            }
            out.pop();
            let t = t.to_string_lossy().into_owned();
            if t.starts_with('/') {
                out.clear();
            }
            let mut next: std::collections::VecDeque<String> = t.split('/').filter(|c| !c.is_empty()).map(String::from).collect();
            next.extend(left.drain(..));
            left = next;
        }
    }
    Some(format!("/{}", out.join("/")))
}

fn generation_executable(root: &Path, path: &str) -> bool {
    let owned = |path: &str| ["/usr/", "/bin/", "/sbin/", "/opt/"].iter().any(|prefix| path.starts_with(prefix));
    owned(path) && !path.split('/').any(|part| matches!(part, "." | "..")) &&
        resolve_in(root, path).is_some_and(|resolved| {
            owned(&resolved) &&
                fs::metadata(root.join(resolved.trim_start_matches('/')))
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

/// Links in the generation's bin dirs that resolve to one of `files` (a package file list).
fn linked_cmds(root: &Path, files: &str) -> BTreeSet<String> {
    // Compare canonical paths: lists say /bin/x where the generation has /usr/bin/x.
    let mut dirs: BTreeMap<&str, Option<String>> = BTreeMap::new();
    let mut owned = std::collections::HashSet::new();
    for f in files.lines().filter(|f| f.starts_with('/')) {
        let (dir, base) = f.rsplit_once('/').unwrap_or(("", f));
        if let Some(d) = dirs.entry(dir).or_insert_with(|| resolve_in(root, dir)) {
            owned.insert(format!("{}/{base}", d.trim_end_matches('/')));
        }
    }
    let mut out = BTreeSet::new();
    for dir in ["usr/bin", "usr/sbin", "bin", "sbin"] {
        for e in crate::read_dir(&root.join(dir)) {
            let Some(name) = e.file_name().and_then(|n| n.to_str()) else { continue };
            if !e.is_symlink() || !safe_cmd(name) {
                continue;
            }
            // t is canonical inside root, so root.join(t) crosses no symlink
            let t = resolve_in(root, &format!("/{dir}/{name}"));
            if t.is_some_and(|t| owned.contains(&t) && fs::symlink_metadata(root.join(&t[1..])).is_ok_and(|m| m.is_file())) {
                out.insert(name.to_string());
            }
        }
    }
    out
}

/// `apt-cache madison`'s (package, version) lines, each package's newest first:
/// ` nmap | 7.95-1 | http://host suite/main amd64 Packages`.
fn madison(out: &str) -> impl Iterator<Item = (&str, &str)> {
    out.lines().filter_map(|l| {
        let mut f = l.split('|').map(str::trim);
        let (n, v, from) = (f.next()?, f.next()?, f.next()?);
        from.ends_with("Packages").then_some((n, v))
    })
}

/// An entry without its version: `nmap=7.95-1`, `jq~1.8` -> the name. No distro's package names
/// have these characters.
pub fn unpinned(spec: &str) -> &str {
    spec.split(['=', '<', '>', '~']).next().unwrap_or(spec)
}

/// `/usr/bin/x`, `/sbin/x` ... -> `x`
fn pkg_name<'s>(backend: &str, spec: &'s str) -> &'s str {
    match backend {
        "apt" => spec.split(['=', '/']).next().unwrap_or(spec),
        "apk" => unpinned(spec),
        "xbps" | "dnf" => spec,
        _ => spec.rsplit('/').next().unwrap_or(spec),
    }
}

/// apk's `name-1.2.3-r0` -> (`name`, `1.2.3-r0`): the version is the last two dash parts.
fn apk_split(nv: &str) -> Option<(&str, &str)> {
    let r = nv.rfind("-r").filter(|&i| nv[i + 2..].chars().all(|c| c.is_ascii_digit()) && i + 2 < nv.len())?;
    let v = nv[..r].rfind('-')?;
    Some((&nv[..v], &nv[v + 1..]))
}

/// xbps's `name-1.2.3_1` -> (`name`, `1.2.3_1`): the version is after the last dash.
fn xbps_split(nv: &str) -> Option<(&str, &str)> {
    let (n, v) = nv.rsplit_once('-')?;
    (!n.is_empty() && v.contains('_')).then_some((n, v))
}

/// The packages a `dnf install --assumeno` transaction table would install: the first word of
/// each indented row under an `Installing...:` heading.
fn dnf_plan(out: &str) -> String {
    let mut on = false;
    let mut v = String::new();
    for l in out.lines().filter(|l| !l.trim().is_empty()) {
        if !l.starts_with(' ') {
            on = l.starts_with("Installing");
            continue;
        }
        if on && let Some(n) = l.split_whitespace().next() {
            v += &format!("Inst {n}\n");
        }
    }
    v
}

fn bin_name(path: &str) -> Option<&str> {
    let p = path.strip_prefix("/usr").unwrap_or(path);
    let name = p.strip_prefix("/bin/").or_else(|| p.strip_prefix("/sbin/"))?;
    (!name.is_empty() && !name.contains('/')).then_some(name)
}

/// `pkg_1.2-3_amd64.deb` -> `pkg_1.2-3_`, the form a lock line maps to.
fn deb_prefix(name: &str) -> String {
    match name.rfind('_') {
        Some(i) => name[..=i].to_string(),
        None => name.to_string(),
    }
}

/// `pkg-1.2-3-x86_64.pkg.tar.zst[.sig]` -> `pkg-1.2-3-`, the form a lock line maps to.
fn pkg_prefix(name: &str) -> String {
    match name.split(".pkg.tar").next().and_then(|n| n.rfind('-')) {
        Some(i) => name[..=i].to_string(),
        None => name.to_string(),
    }
}

/// Changed lines between two `package\tversion` locks.
/// A new generation's changes: packages.yaml packages one by one, their dependencies as counts.
fn change_lines(mine: &BTreeSet<&str>, changes: &[(String, String, String)], env: &str) -> Vec<String> {
    let width = mine.iter().map(|n| n.chars().count()).max().unwrap_or(0);
    let (mut out, mut added, mut removed, mut changed) = (Vec::new(), 0, 0, 0);
    for (name, a, b) in changes {
        match (mine.contains(name.as_str()), a.as_str(), b.as_str()) {
            (true, "-", v) => out.push(ui::pkg_line(name, width, ui::Change::New(v))),
            (true, _, "-") => out.push(ui::pkg_line(name, width, ui::Change::Gone)),
            (true, a, b) => out.push(ui::pkg_line(name, width, ui::Change::Up(a, b))),
            (false, "-", _) => added += 1,
            (false, _, "-") => removed += 1,
            (false, _, _) => changed += 1,
        }
    }
    if added + removed + changed > 0 {
        out.push(format!("  {}", ui::dim(format!("other packages: {added} added, {removed} removed, {changed} updated (grabbit env {env} diff)"))));
    }
    out
}

/// Packages whose version differs between two lock files: (name, old, new), `-` for absent.
fn lock_changes(a: &str, b: &str) -> Vec<(String, String, String)> {
    let map = |s: &str| -> BTreeMap<String, String> { s.lines().filter_map(|l| l.split_once('\t')).map(|(p, v)| (p.into(), v.into())).collect() };
    let (a, b) = (map(a), map(b));
    let keys: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    keys.into_iter()
        .filter_map(|k| {
            let (va, vb) = (a.get(k).map_or("-", String::as_str), b.get(k).map_or("-", String::as_str));
            (va != vb).then(|| (k.clone(), va.to_string(), vb.to_string()))
        })
        .collect()
}

fn diff_locks(a: &str, b: &str) -> Vec<String> {
    lock_changes(a, b).into_iter().map(|(k, va, vb)| format!("  {k:<40} {va} -> {vb}")).collect()
}

/// Read literal assignments in generation configs, including older inline arrays.
/// No expansion, commands, substitutions, or shell process is involved.
fn parse_config(conf: &str) -> Res<BTreeMap<String, Vec<String>>> {
    type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

    fn trivia(chars: &mut Chars<'_>) {
        loop {
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            if chars.peek() != Some(&'#') {
                break;
            }
            for c in chars.by_ref() {
                if c == '\n' {
                    break;
                }
            }
        }
    }

    fn word(chars: &mut Chars<'_>) -> Res<String> {
        let mut value = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || c == ')' {
                break;
            }
            chars.next();
            match c {
                '\'' | '"' => loop {
                    match chars.next().ok_or("unterminated quote")? {
                        end if end == c => break,
                        '\\' if c == '"' && chars.peek().is_some_and(|c| "\\\"`$\n".contains(*c)) => {
                            let escaped = chars.next().unwrap();
                            if escaped != '\n' {
                                value.push(escaped);
                            }
                        }
                        '$' | '`' if c == '"' => return Err("expected a literal value".into()),
                        ch => value.push(ch),
                    }
                },
                '\\' => {
                    let escaped = chars.next().ok_or("unfinished escape")?;
                    if escaped != '\n' {
                        value.push(escaped);
                    }
                }
                '$' | '`' | '(' | ';' | '<' | '>' | '|' | '&' => return Err("expected a literal value".into()),
                _ => value.push(c),
            }
        }
        Ok(value)
    }

    let mut chars = conf.chars().peekable();
    let mut settings = BTreeMap::new();
    loop {
        trivia(&mut chars);
        if chars.peek().is_none() {
            return Ok(settings);
        }
        let mut key = String::new();
        while chars.peek().is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_') {
            key.push(chars.next().unwrap());
        }
        if key.is_empty() || chars.next() != Some('=') {
            return Err("expected a literal setting assignment".into());
        }
        let values = if chars.next_if_eq(&'(').is_some() {
            let mut words = Vec::new();
            loop {
                trivia(&mut chars);
                match chars.peek() {
                    Some(')') => {
                        chars.next();
                        break words;
                    }
                    None => return Err(format!("{key}: unterminated array")),
                    _ => words.push(word(&mut chars)?),
                }
            }
        } else {
            vec![word(&mut chars)?]
        };
        while chars.next_if(|c| matches!(c, ' ' | '\t' | '\r')).is_some() {}
        if chars.peek().is_some_and(|c| *c != '\n' && *c != '#') {
            return Err(format!("{key}: expected end of assignment"));
        }
        settings.insert(key, values);
    }
}

fn regex_escape(s: &str) -> String {
    s.chars().map(|c| if r"[]\.*^$+?(){}|".contains(c) { format!("\\{c}") } else { c.to_string() }).collect()
}

/// Run with stdout and stderr on the terminal.
/// A host command as namespace root (your subuid range mapped), the way builds run.
fn ns_cmd(ids: Option<&Ids>) -> Res<Command> {
    let i = ids.ok_or("no usable /etc/subuid and /etc/subgid entries for you")?;
    let mut c = Command::new("unshare");
    c.arg("--user");
    if i.uid > 0 {
        c.arg(format!("--map-users=0:{}:{}", i.su, i.uid));
    }
    if i.gid > 0 {
        c.arg(format!("--map-groups=0:{}:{}", i.sg, i.gid));
    }
    c.arg(format!("--map-users={0}:{0}:1", i.uid))
        .arg(format!("--map-users={}:{}:{}", i.uid + 1, i.su + i.uid + 1, i.sc - i.uid - 1))
        .arg(format!("--map-groups={0}:{0}:1", i.gid))
        .arg(format!("--map-groups={}:{}:{}", i.gid + 1, i.sg + i.gid + 1, i.gc - i.gid - 1))
        .args(["--setuid", "0", "--setgid", "0"]);
    Ok(c)
}

/// Delete an environment's whole directory (generations, caches): its files belong to your
/// subordinate ids, so only namespace root can remove them.
pub fn remove_env_dir(dir: &Path) -> Res<()> {
    status(ns_cmd(Ids::load().as_ref())?.args(["rm", "-rf", "--"]).arg(dir))
}

fn status(cmd: &mut Command) -> Res<()> {
    let prog = cmd.get_program().to_string_lossy().into_owned();
    let st = cmd.stdin(Stdio::null()).status().map_err(|e| format!("{prog}: {e}"))?;
    match st.success() {
        true => Ok(()),
        false => Err(format!("{prog} exited with {st}")),
    }
}

/// Stdout of a command whose exit status doesn't matter.
fn output(cmd: &mut Command) -> String {
    cmd.stdin(Stdio::null()).stderr(Stdio::null()).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// Run with stdout and stderr written to `log`. The terminal gets only the package manager's
/// summary lines and warnings; on failure, the log's last lines too.
fn tee(mut cmd: Command, log: &Path) -> Res<()> {
    let (r, w) = std::io::pipe().map_err(es)?;
    let mut child = cmd.stdin(Stdio::null()).stdout(w.try_clone().map_err(es)?).stderr(w).spawn().map_err(|e| format!("grabbit-run: {e}"))?;
    drop(cmd); // closes our copies of the write end, so the read below sees EOF
    let mut lf = File::create(log).map_err(es)?;
    let mut tail: std::collections::VecDeque<String> = Default::default();
    let mut progress = Progress::new();
    let (mut downloaded, mut unpacked, mut sized) = (0f64, 0f64, false);
    for line in std::io::BufReader::new(r).split(b'\n') {
        let line = String::from_utf8_lossy(&line.map_err(es)?).into_owned();
        writeln!(lf, "{line}").map_err(es)?;
        progress.see(&line);
        // every package manager run prints its own sizes (the install, then each AUR build,
        // extra, fixup): add them up into one line at the end
        if let Some((down, unpack)) = run_totals(&line) {
            downloaded += down.unwrap_or(0.0);
            unpacked += unpack.unwrap_or(0.0);
            sized = true;
        } else if summary_line(&line) {
            progress.clear();
            let l = line.trim();
            eprintln!("  {}", match l {
                _ if l.starts_with("E: ") || l.starts_with("error: ") => ui::red(l),
                _ if l.starts_with("W: ") => ui::yellow(l),
                _ => ui::dim(l),
            });
        }
        if tail.len() == 20 {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    progress.clear();
    if sized {
        eprintln!("  {}", ui::dim(format!("downloaded {}, unpacked {}", human(downloaded), human(unpacked))));
    }
    let st = child.wait().map_err(es)?;
    if st.success() {
        return Ok(());
    }
    for l in &tail {
        eprintln!("  {} {l}", ui::red("|"));
    }
    Err(format!("build failed ({st}); log: {}", log.display()))
}

/// One terminal line, rewritten in place, counting packages as the package manager installs
/// them: `installing 120/412 firefox`. Silent when stderr isn't a terminal (the log has it all).
struct Progress {
    on: bool,
    shown: bool,
    done: usize,
    total: Option<usize>,
}

impl Progress {
    fn new() -> Self {
        use std::io::IsTerminal;
        Progress { on: std::io::stderr().is_terminal(), shown: false, done: 0, total: None }
    }

    fn see(&mut self, line: &str) {
        if !self.on {
            return;
        }
        let l = line.trim();
        let num = |s: &str| s.trim().parse::<usize>().ok();
        // totals: pacman "Packages (412) a b" or its table's "Package (412)", apt "3 upgraded, 40 newly installed", xbps
        // "40 packages will be installed"
        // (VerbosePkgLists, Arch's default, prints a table headed "Package (412)  Old Version ...")
        if let Some(n) = l.strip_prefix("Packages (").or_else(|| l.strip_prefix("Package (")).and_then(|r| r.split_once(')')).and_then(|(n, _)| num(n)) {
            (self.total, self.done) = (Some(n), 0);
            return;
        }
        if let Some((up, rest)) = l.split_once(" upgraded, ")
            && let (Some(up), Some(new)) = (num(up), rest.split_once(" newly installed").and_then(|(n, _)| num(n)))
        {
            (self.total, self.done) = (Some(up + new), 0);
            return;
        }
        // apk "(12/40) Installing name (1.0)", dnf "[ 12/40] Installing name": their own counts
        let counted = l.strip_prefix('(').and_then(|r| r.split_once(") ")).or_else(|| l.strip_prefix('[').and_then(|r| r.split_once("] ")));
        if let Some((frac, what)) = counted
            && let Some((d, t)) = frac.split_once('/')
            && let (Some(d), Some(t)) = (num(d), num(t))
            && let Some(name) = what.strip_prefix("Installing ").or_else(|| what.strip_prefix("Upgrading "))
        {
            (self.done, self.total) = (d, Some(t));
            return self.show(name.split_whitespace().next().unwrap_or(""));
        }
        // pacman "installing name...", apt "Setting up name (1.0) ...", xbps "name-1.0_1: installed successfully"
        let name = l.strip_prefix("installing ").or_else(|| l.strip_prefix("upgrading ")).or_else(|| l.strip_prefix("reinstalling ")).and_then(|r| r.strip_suffix("..."))
            .or_else(|| l.strip_prefix("Setting up ").and_then(|r| r.split_whitespace().next()))
            .or_else(|| l.strip_suffix(": installed successfully").or_else(|| l.strip_suffix(": updated successfully")));
        if let Some(name) = name {
            self.done += 1;
            self.show(name);
        }
    }

    fn show(&mut self, name: &str) {
        let count = match self.total {
            Some(t) => format!("{}/{t}", self.done.min(t)),
            None => self.done.to_string(),
        };
        let name: String = name.chars().take(40).collect();
        eprint!("\r\x1b[2K  {}", ui::dim(format!("installing {count} {name}")));
        self.shown = true;
    }

    fn clear(&mut self) {
        if std::mem::take(&mut self.shown) {
            eprint!("\r\x1b[2K");
        }
    }
}

/// A size line from a package manager run: (downloaded, unpacked) bytes, either may be absent.
/// Some(_) means the line is a size or count line and isn't shown on its own.
fn run_totals(line: &str) -> Option<(Option<f64>, Option<f64>)> {
    let l = line.trim();
    // pacman
    if let Some(r) = l.strip_prefix("Total Download Size:") {
        return Some((size_bytes(r), None));
    }
    if let Some(r) = l.strip_prefix("Total Installed Size:") {
        return Some((None, size_bytes(r)));
    }
    // apt: "Need to get 0 B/1815 MB of archives." (the part before / is what's not cached),
    // "After this operation, 6016 MB of additional disk space will be used." (or freed)
    if let Some(r) = l.strip_prefix("Need to get ").and_then(|r| r.strip_suffix(" of archives.")) {
        return Some((size_bytes(r.split('/').next().unwrap_or(r)), None));
    }
    if let Some(r) = l.strip_prefix("After this operation, ") {
        let used = r.split_once(" of additional disk space will be used").or_else(|| r.split_once(" extra will be used"));
        return Some((None, used.and_then(|(n, _)| size_bytes(n))));
    }
    // apt's own download report and counts: already in the line above / the progress line
    if l.starts_with("Fetched ") || (l.contains(" upgraded, ") && l.contains(" newly installed")) {
        return Some((None, None));
    }
    // dnf5: "Total size of inbound packages is 30 MiB. Need to download 12 MiB."
    if l.starts_with("Total size of inbound packages") {
        return Some((l.split_once("Need to download ").and_then(|(_, r)| size_bytes(r.trim_end_matches('.'))), None));
    }
    // xbps: "Size to download:  12MB", "Size required on disk: 40MB"
    if let Some(r) = l.strip_prefix("Size to download:") {
        return Some((size_bytes(r), None));
    }
    if let Some(r) = l.strip_prefix("Size required on disk:") {
        return Some((None, size_bytes(r)));
    }
    None
}

/// `56.41 MiB` (pacman, dnf), `1815 MB` / `1092 kB` (apt), `12MB` (xbps) in bytes.
fn size_bytes(s: &str) -> Option<f64> {
    let s = s.trim();
    let split = s.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))?;
    let (n, unit) = s.split_at(split);
    let scale = match unit.trim() {
        "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024f64.powi(2),
        "GiB" => 1024f64.powi(3),
        "TiB" => 1024f64.powi(4),
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    Some(n.replace(',', "").parse::<f64>().ok()? * scale)
}

fn human(bytes: f64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    match i {
        0 => format!("{v:.0} B"),
        _ => format!("{v:.1} {}", units[i]),
    }
}

/// Lines worth showing from an apt or pacman run: totals, warnings and errors.
fn summary_line(l: &str) -> bool {
    let l = l.trim_start();
    ["Need to get ", "Fetched ", "Total Download Size", "Total Installed Size", "E: ", "W: ", "error: ", "Total size of inbound packages", "Size to download", "ERROR: ", "Error: "]
        .iter()
        .any(|p| l.starts_with(p))
        || (l.contains(" upgraded, ") && l.contains(" newly installed"))
}

// ---- shell run inside the user namespace ----------------------------------------------
// These operate on files owned by subordinate ids, so they run as namespace root.

/// OCI whiteouts on stdin: .wh..wh..opq empties its directory of what lower layers put there,
/// .wh.NAME deletes NAME. Never through a symlink: a lower layer's absolute symlink would
/// point at the host.
const WHITEOUTS: &str = r##"
d=$1
while IFS= read -r w; do
  w=${w#./}
  case /$w/ in */../*) continue ;; esac
  dir=${w%/*}; [ "$dir" = "$w" ] && dir=.; base=${w##*/}
  p=$d bad=0 left=$dir
  while [ -n "$left" ]; do
    c=${left%%/*}; [ "$c" = "$left" ] && left= || left=${left#*/}
    p=$p/$c; [ -L "$p" ] && bad=1 && break
  done
  [ $bad = 0 ] || continue
  if [ "$base" = .wh..wh..opq ]; then
    [ -d "$d/$dir" ] && find "$d/$dir" -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +
  else
    rm -rf -- "$d/$dir/${base#.wh.}"
  fi
done"##;

const PREPARE: &str = r##"
d=$1
touch "$d/etc/hosts" "$d/etc/resolv.conf"
if [ -d "$d/etc/apt" ]; then printf "#!/bin/sh\nexit 101\n" > "$d/usr/sbin/policy-rc.d"; chmod 755 "$d/usr/sbin/policy-rc.d"; fi
mkdir -p "$d/home" "$d/run" "$d/tmp""##;

/// Runs inside the new generation 0 as namespace root: args user gid uid home.
const USER_SETUP: &str = r##"
g=$(getent group "$2" | cut -d: -f1)
if getent group "$1" >/dev/null; then :
elif [ -n "$g" ]; then groupmod -n "$1" "$g"
elif command -v groupadd >/dev/null; then groupadd -g "$2" "$1"
elif command -v addgroup >/dev/null; then addgroup -g "$2" "$1"   # busybox (Alpine)
else echo "$1:x:$2:" >> /etc/group; fi   # no tools at all (Void's base image)
u=$(getent passwd "$3" | cut -d: -f1)
if getent passwd "$1" >/dev/null; then :
elif [ -n "$u" ]; then usermod -l "$1" -d "$4" -g "$2" "$u"
elif command -v useradd >/dev/null; then useradd -u "$3" -g "$2" -M -d "$4" -s /bin/bash "$1"
elif command -v adduser >/dev/null; then adduser -D -H -u "$3" -G "$1" -h "$4" -s /bin/sh "$1"
else echo "$1:x:$3:$2::$4:/bin/sh" >> /etc/passwd; fi"##;

const CLONE: &str = r##"
set -e; s=$1 d=$2; mkdir "$d"; chmod --reference="$s" "$d"
shopt -s dotglob nullglob
for e in "$s"/*; do
  case ${e##*/} in gen.*) ;; *) cp -a --reflink=auto -- "$e" "$d/" ;; esac
done"##;

/// args: root, then d<path> (directory) or f<path> (file) mount points.
const MOUNT_POINTS: &str = r##"
r=$1; shift
for e; do
  t=${e%"${e#?}"} p=${e#?} cur=$r ok=1 left=${p#/}
  while [ -n "$left" ]; do
    c=${left%%/*}; [ "$c" = "$left" ] && left= || left=${left#*/}
    [ -n "$c" ] || continue
    case $c in .|..) ok=0; break ;; esac
    cur=$cur/$c
    if [ -L "$cur" ]; then ok=0; break; fi
    if [ -z "$left" ] && [ "$t" = f ]; then [ -e "$cur" ] || : > "$cur"
    else [ -d "$cur" ] || mkdir -- "$cur" || { ok=0; break; }; fi
  done
  [ $ok = 1 ] || echo "grabbit: no mount point for $p (symlink or not a directory in the generation)" >&2
done"##;

/// Runs as namespace root inside the new generation of an apt environment, before FIXUPS.
/// Inputs: env SOURCES MINIMAL RECOMMENDS EXCLUDE, files /root/.kbinbox/{base.list,packages,hooks}.
const APPLY: &str = r##"
set -eu
export DEBIAN_FRONTEND=noninteractive APT_LISTCHANGES_FRONTEND=none
r=$([ "$RECOMMENDS" = 1 ] && echo true || echo false)
rm -f /etc/apt/apt.conf.d/docker-clean   # it deletes .debs, defeating the shared cache
# No Recommends/Suggests; no pkgcache.bin files (~90 MB of rebuildable cache per generation).
printf "%s\n" "APT::Install-Recommends \"$r\";" "APT::Install-Suggests \"false\";" \
  "Dir::Cache::pkgcache \"\";" "Dir::Cache::srcpkgcache \"\";" > /etc/apt/apt.conf.d/99kbinboxctl
{
  if [ "$MINIMAL" = 1 ]; then
    printf "%s\n" "path-exclude=/usr/share/doc/*" "path-include=/usr/share/doc/*/copyright" \
      "path-exclude=/usr/share/man/*" "path-exclude=/usr/share/info/*" "path-exclude=/usr/share/lintian/*" \
      "path-exclude=/usr/share/locale/*" "path-include=/usr/share/locale/locale.alias"
  fi
  while IFS= read -r pat; do [ -z "$pat" ] || echo "path-exclude=$pat"; done <<< "$EXCLUDE"
} > /etc/dpkg/dpkg.cfg.d/99kbinboxctl
[ -s /etc/dpkg/dpkg.cfg.d/99kbinboxctl ] || rm -f /etc/dpkg/dpkg.cfg.d/99kbinboxctl
rm -f /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources
printf "%s\n" "$SOURCES" > /etc/apt/sources.list
# locales: the definitions localedef compiles the host's locales from (FIXUPS)
want=$( { cat /root/.kbinbox/base.list /root/.kbinbox/packages; [ -z "$LOCALES" ] || echo locales; } | sort -u)
apt-get update
apt-mark showmanual | xargs -r apt-mark auto >/dev/null
# pinned entries (name=version): until the build is done apt prefers that version to a newer one
# the sources also have (full-upgrade would move to it), also of the packages built from the same
# source, which often depend on each other's exact version
prefs=/etc/apt/preferences.d/99grabbit-pins down=
while IFS='=' read -r n v || [ -n "$n" ]; do
  [ -n "$v" ] || continue
  down=--allow-downgrades
  src=$(apt-cache show "$n=$v" 2>/dev/null | sed -n 's/^Source: *\([^ ]*\).*/\1/p' | head -n1)
  src=src:${src:-${n%%:*}}
  printf 'Package: %s\nPin: version %s\nPin-Priority: 1001\n\n' "$n" "$v"
  # a rebuild's +b2 is its own: the others have none, or another
  for w in "${v%+b[0-9]*}" "${v%+b[0-9]*}+b*"; do printf 'Package: %s\nPin: version %s\nPin-Priority: 1001\n\n' "$src" "$w"; done
done < /root/.kbinbox/packages > /tmp/pins
[ -z "$down" ] || cp /tmp/pins $prefs
apt-get -y $down -o Dpkg::Options::=--force-confold install $want util-linux
# EXTRAS ("trigger extra" lines): host-following packages, wherever their trigger got installed
# (one these repositories don't carry is skipped, not fatal)
ex=$(while read -r t x; do if [ -n "${x:-}" ] && [ "$(dpkg-query -W -f='${db:Status-Status}' "$t" 2>/dev/null)" = installed ]; then
  if apt-cache show "$x" >/dev/null 2>&1; then echo "$x"; else echo "extra $x: not in these sources, skipped" >&2; fi; fi; done <<< "$EXTRAS" | sort -u)
[ -z "$ex" ] || apt-get -y $down -o Dpkg::Options::=--force-confold install $ex
apt-get -y $down -o Dpkg::Options::=--force-confold full-upgrade
rm -f $prefs
apt-get -y autoremove --purge
command -v setpriv >/dev/null || apt-get -y install setpriv
command -v setpriv >/dev/null
"##;

/// apt's last checks, after FIXUPS (hooks must not leave dpkg broken).
const APT_TAIL: &str = r##"
apt-get check
test -z "$(dpkg --audit)" || { dpkg --audit; exit 1; }
rm -f /var/cache/apt/*.bin
"##;

/// Runs as namespace root inside the new generation of a pacman environment, before FIXUPS.
/// Same inputs as APPLY; SOURCES are mirror URLs.
const PACMAN_APPLY: &str = r##"
set -euo pipefail
c=/etc/pacman.conf
[ -f $c.image ] || cp $c $c.image   # the image's own, rebuilt from each time
# No download user or Landlock sandbox (namespace root can't drop to alpm usefully here), no
# free-space check (no real mounts in here).
{
  echo DisableSandbox
  if [ "$MINIMAL" = 1 ]; then
    echo "NoExtract = usr/share/doc/* usr/share/man/* usr/share/info/* usr/share/help/* usr/share/gtk-doc/*"
    echo "NoExtract = usr/share/locale/* !usr/share/locale/locale.alias"
  fi
  while IFS= read -r pat; do [ -z "$pat" ] || echo "NoExtract = ${pat#/}"; done <<< "$EXCLUDE"
} > /tmp/opts
sed -E 's/^[[:space:]]*(DownloadUser|CheckSpace|DisableSandbox)/#&/' $c.image |
  awk 'FNR==NR { x = x $0 "\n"; next } { print } /^\[options\]/ && !done++ { printf "%s", x }' /tmp/opts - > $c
if [ -n "$SOURCES" ]; then
  while IFS= read -r s; do [ -z "$s" ] || echo "Server = $s"; done <<< "$SOURCES" > /etc/pacman.d/mirrorlist
fi
multilib $c
pacman-key --list-keys >/dev/null 2>&1 || { pacman-key --init; pacman-key --populate; }
want=$(cat /root/.kbinbox/base.list /root/.kbinbox/packages | sort -u)
pacman -Syy --noconfirm
pacman -S --needed --noconfirm archlinux-keyring || true   # newer packager keys; -Suu fails loudly if it mattered
# The real package names behind groups and provides, so the install reasons below are right.
names=$(pacman -Spdd --noconfirm --print-format %n $want | sort -u)
[ -n "$names" ]
# Provider picks (EXTRAS "@virtual pkg", this machine's GPU): when the install would pull in
# pacman's default provider of `virtual`, name this one in the same transaction instead.
deps=$(pacman -Sp --noconfirm --print-format %n $names 2>/dev/null || true)
[ -n "$deps" ] || echo "warning: couldn't list dependencies; pacman picks providers itself (steam may get nvidia-utils)" >&2
pick=$(while read -r t x; do case $t in @?*)
  d=$(pacman -Sddp --noconfirm --print-format %n "${t#@}" 2>/dev/null | head -n1 || true)
  if [ -n "$d" ] && grep -qxF -- "$d" <<< "$deps"; then
    if pacman -Si "$x" >/dev/null 2>&1; then echo "$x"; else echo "driver $x: not in these mirrors, skipped" >&2; fi
  fi ;; esac; done <<< "$EXTRAS" | sort -u)
# -uu: a pinned (archive) mirror may be older than the image; follow it down.
pacman -Suu --needed --noconfirm $names $pick util-linux
aur=$(cat /root/.kbinbox/aur 2>/dev/null || true)
[ -z "$aur" ] || aur_all $aur
ex=$(while read -r t x; do if [ -n "${x:-}" ] && pacman -Q "$t" >/dev/null 2>&1; then
  if pacman -Si "$x" >/dev/null 2>&1; then echo "$x"; else echo "extra $x: not in these mirrors, skipped" >&2; fi; fi; done <<< "$EXTRAS" | sort -u)
[ -z "$ex" ] || pacman -S --needed --noconfirm $ex
# Exactly what is listed stays explicit; everything else is a dependency, and orphans go.
pacman -D --asdeps $(pacman -Qqe) >/dev/null
pacman -D --asexplicit $names $aur $ex util-linux >/dev/null
orphans=$(pacman -Qdttq || true)   # tt: optional deps (base-devel for pacman) do not keep a package
[ -z "$orphans" ] || pacman -Rns --noconfirm $orphans
pacman -Fy --noconfirm   # files databases, for `grabbit env NAME search`
command -v setpriv >/dev/null
pacman -Dk
"##;

/// AUR builds for PACMAN_APPLY (`aur_all NAME...`), after the repo install. A PKGBUILD is
/// code from strangers: it runs as `aurbuild`, an unprivileged user of the generation (a
/// subuid on the host, never you), in the build's private /tmp with no host files. Repo
/// dependencies come from pacman, AUR ones are built first; everything is installed --asdeps
/// and the caller marks the listed names explicit, so base-devel and makedepends go with the
/// orphans. Built packages are cached by file name in the shared pacman cache (aur/).
const AUR: &str = r##"
AC=/var/cache/pacman/pkg/aur B=/tmp/aurbuild
declare -A aur_done=()
aur_used=()
asuser() { setpriv --reuid aurbuild --regid aurbuild --init-groups env HOME=$B PKGDEST=$B/out BUILDDIR=$B/build "$@"; }
aur_rpc() { curl -fsSLg --retry 3 "https://aur.archlinux.org/rpc/v5/$1"; }
aur_setup() {
  pacman -S --needed --noconfirm --asdeps base-devel jq
  # A fixed uid well inside the subuid-mapped span; useradd fails if it is taken (the host
  # user's account in the generation included), so a PKGBUILD never runs as you.
  id aurbuild >/dev/null 2>&1 || useradd -r -u 60000 -U -M -d $B -s /bin/bash aurbuild
  [ "$(id -u aurbuild)" = 60000 ]
  mkdir -p $B/src $B/out $AC
  printf '%s\n' 'OPTIONS+=(!debug)' "MAKEFLAGS=-j$(nproc)" > $B/.makepkg.conf
  chown -R aurbuild: $B
}
aur_all() {
  local n f keep
  aur_setup
  for n; do aur_one "$n" top; done
  # nothing a PKGBUILD started outlives the build (gpg leaves its agent and dirmngr). A killed
  # process takes a moment to go, and userdel refuses while one is there
  for _ in {1..100}; do pkill -KILL -u aurbuild || break; sleep 0.1; done
  userdel aurbuild
  # keep only what this build used: the cache is for rebuilds, not rollbacks
  for f in "$AC"/*; do
    keep=0; for u in "${aur_used[@]}"; do [ "$f" = "$u" ] && keep=1; done
    [ $keep = 1 ] || rm -f -- "$f"
  done
}
# The .SRCINFO deps of pkgbase plus pkgname $2 (not the other split packages').
aur_deps() {
  awk -v want="$2" -v arch="$(uname -m)" '
    /^pkgbase = / { on = 1; next }
    /^pkgname = / { on = ($3 == want); next }
    on && ($1 == "depends" || $1 == "makedepends" || $1 == "depends_" arch || $1 == "makedepends_" arch) {
      sub(/[<>=].*/, "", $3); print $3 }' "$1" | sort -u
}
# $1: a package name, or (for a dependency only) a name an AUR package provides
aur_one() {
  local n=$1 info name base dir d f list files=()
  [ -z "${aur_done[$n]:-}" ] || return 0
  aur_done[$n]=1
  info=$(aur_rpc "info?arg[]=$n" | jq -c '.results[0] // empty')
  [ -n "$info" ] || [ "${2:-}" = top ] || info=$(aur_rpc "search/$n?by=provides" | jq -c '.results[0] // empty')
  [ -n "$info" ] || { echo "aur: no package named $n" >&2; return 1; }
  name=$(jq -r .Name <<< "$info") base=$(jq -r .PackageBase <<< "$info")
  aur_done[$name]=1
  dir=$B/src/$base
  rm -rf -- "$dir"   # never trust a tree an earlier PKGBUILD could have planted
  curl -fsSLg --retry 3 "https://aur.archlinux.org/cgit/aur.git/snapshot/$base.tar.gz" | asuser tar -xz -C $B/src
  echo "aur: $name ($base $(jq -r .Version <<< "$info"))"
  asuser sh -c 'cd "$1" && makepkg --printsrcinfo > "$1/.SRCINFO"' _ "$dir"
  for d in $(aur_deps "$dir/.SRCINFO" "$name"); do
    [[ $d =~ ^[a-z0-9@_+][a-z0-9@._+-]*$ ]] || { echo "aur: $name: odd dependency name $d" >&2; return 1; }
    if pacman -T -- "$d" >/dev/null; then continue; fi
    if pacman -Sp --noconfirm --print-format %n -- "$d" >/dev/null 2>&1; then pacman -S --needed --noconfirm --asdeps -- "$d"
    else aur_one "$d"; fi
  done
  # zq: the cache key is the predicted file name, so -git packages rebuild only when the
  # PKGBUILD changes, and a cached build is reused across repo soname bumps until pkgrel moves.
  # Upgrade: rm -r the environment's cache/pacman/aur.
  list=$(cd "$dir" && asuser makepkg --packagelist)
  for f in $list; do [ -f "$AC/${f##*/}" ] && files+=("$AC/${f##*/}"); done
  if [ "${#files[@]}" = 0 ] || [ "${#files[@]}" != "$(wc -w <<< "$list")" ]; then
    files=()
    rm -rf -- $B/out; asuser mkdir $B/out
    for k in $(sed -nE 's/^\tvalidpgpkeys = ([0-9A-Fa-f]+)$/\1/p' "$dir/.SRCINFO"); do
      asuser gpg --batch --keyserver hkps://keyserver.ubuntu.com --recv-keys "$k" || true
    done
    (cd "$dir" && asuser makepkg -f --noconfirm --nocheck)
    # only regular files whose package belongs to this base, never links or strays
    for f in $B/out/*.pkg.tar.*; do
      [ -f "$f" ] && [ ! -L "$f" ] || continue
      [ "$(bsdtar -xOqf "$f" .PKGINFO | sed -n 's/^pkgbase = //p')" = "$base" ] || continue
      cp --no-dereference -- "$f" "$AC/"; files+=("$AC/${f##*/}")
    done
  fi
  aur_used+=("${files[@]}")
  for f in "${files[@]}"; do
    if [ "$(pacman -Qqp -- "$f")" = "$name" ]; then pacman -U --needed --noconfirm --asdeps -- "$f"; fi
  done
  pacman -Q -- "$name" >/dev/null || { echo "aur: $base built no package $name" >&2; return 1; }
}
"##;

/// `env NAME bootstrap`: the configured sources, then the indexes, into the shared lists dir.
const INDEX_APT: &str = r##"
set -eu
if [ -n "$SOURCES" ]; then
  rm -f /etc/apt/sources.list.d/*.list /etc/apt/sources.list.d/*.sources
  printf "%s\n" "$SOURCES" > /etc/apt/sources.list
fi
apt-get -o Dir::Cache::pkgcache= -o Dir::Cache::srcpkgcache= update
"##;

/// `multilib CONF`: Arch's [multilib] repo (32-bit libraries for steam and wine) from the same
/// mirrors as core and extra, on x86_64 only (no other arch has it). Written by rename.
const MULTILIB: &str = r##"
multilib() {
  [ "$(uname -m)" = x86_64 ] && ! grep -q '^[[:space:]]*\[multilib\]' "$1" || return 0
  { cat "$1"; printf '\n[multilib]\nInclude = /etc/pacman.d/mirrorlist\n'; } > "$1.new" && mv "$1.new" "$1"
}
"##;

/// pacman's sandboxing options can't work as namespace root; a copy of the config drops them.
const INDEX_PACMAN: &str = r##"
set -euo pipefail
if [ -n "$SOURCES" ]; then
  while IFS= read -r s; do [ -z "$s" ] || echo "Server = $s"; done <<< "$SOURCES" > /etc/pacman.d/mirrorlist
fi
multilib /etc/pacman.conf   # so `grabbit search arch:steam` finds it
sed -E 's/^[[:space:]]*(DownloadUser|CheckSpace|DisableSandbox)/#&/' /etc/pacman.conf |
  awk '{ print } /^\[options\]/ && !done++ { print "DisableSandbox" }' > /tmp/pacman.conf
pacman --config /tmp/pacman.conf -Syy --noconfirm
pacman --config /tmp/pacman.conf -Fy --noconfirm
"##;

const INDEX_APK: &str = r##"
set -e
[ -z "$SOURCES" ] || printf '%s\n' "$SOURCES" > /etc/apk/repositories
apk update
# what the runner needs to run anything as you: bash, and util-linux setpriv (busybox's can't)
apk add bash setpriv
"##;

/// apk environments: sh (Alpine images have no bash), then APK_APPLY ($1) under bash.
const APK_BOOT: &str = r##"
set -e
[ -z "$SOURCES" ] || printf '%s\n' "$SOURCES" > /etc/apk/repositories
ln -sfn /var/cache/apk /etc/apk/cache   # keep downloaded packages, in the shared cache
command -v bash >/dev/null || apk add -U bash
exec bash -c "$1"
"##;

/// Runs as namespace root inside the new generation of an apk environment, before FIXUPS.
/// Same inputs as APPLY; SOURCES (written by APK_BOOT) are repository URLs.
const APK_APPLY: &str = r##"
set -euo pipefail
want=$(cat /root/.kbinbox/base.list /root/.kbinbox/packages | sort -u)
# The world file is exactly what is listed, plus the image's own packages and what the runner
# needs (bash, setpriv; tzdata for the host time zone): apk installs it and removes whatever nothing in it needs.
printf '%s\n' $want bash setpriv tzdata | sort -u > /etc/apk/world
apk update
# --available: follow the repositories, even down (a pinned release older than the image)
apk upgrade --available
ex=$(while read -r t x; do if [ -n "${x:-}" ] && apk info -e "$t" >/dev/null 2>&1; then
  if [ -n "$(apk search -e "$x" 2>/dev/null)" ]; then echo "$x"; else echo "extra $x: not in these repositories, skipped" >&2; fi; fi; done <<< "$EXTRAS" | sort -u)
[ -z "$ex" ] || apk add $ex
command -v setpriv >/dev/null
"##;

/// `env NAME bootstrap` for xbps: the sources, the indexes, and what the runner needs.
const INDEX_XBPS: &str = r##"
set -e
if [ -n "$SOURCES" ]; then
  mkdir -p /etc/xbps.d
  printf '%s\n' "$SOURCES" | grep -v '^$' | sed 's/^/repository=/' > /etc/xbps.d/00-repository-main.conf
fi
xbps-install -Syu xbps   # xbps updates itself before it installs anything else
for p in bash util-linux; do xbps-query "$p" >/dev/null 2>&1 || xbps-install -y "$p"; done
"##;

/// xbps environments: sh, the sources, xbps itself and bash, then XBPS_APPLY ($1) under bash.
const XBPS_BOOT: &str = r##"
set -e
if [ -n "$SOURCES" ]; then
  mkdir -p /etc/xbps.d
  printf '%s\n' "$SOURCES" | grep -v '^$' | sed 's/^/repository=/' > /etc/xbps.d/00-repository-main.conf
fi
xbps-install -Syu xbps
command -v bash >/dev/null || xbps-install -y bash
exec bash -c "$1"
"##;

/// Runs as namespace root inside the new generation of an xbps environment, before FIXUPS.
/// Same inputs as APPLY; SOURCES (written by XBPS_BOOT) are repository URLs.
const XBPS_APPLY: &str = r##"
set -euo pipefail
{
  if [ "$MINIMAL" = 1 ]; then
    printf '%s\n' "noextract=/usr/share/doc/*" "noextract=/usr/share/man/*" "noextract=/usr/share/info/*"
  fi
  while IFS= read -r pat; do [ -z "$pat" ] || echo "noextract=$pat"; done <<< "$EXCLUDE"
} > /etc/xbps.d/99-kbinbox.conf
# bash and util-linux (setpriv) for the runner, findutils for FIXUPS: Void's base has none
want=$( { cat /root/.kbinbox/base.list /root/.kbinbox/packages; echo bash; echo util-linux; echo findutils; } | sort -u)
xbps-install -yu   # follow the repositories
missing=$(for p in $want; do xbps-query "$p" >/dev/null 2>&1 || echo "$p"; done)
[ -z "$missing" ] || xbps-install -y $missing
ex=$(while read -r t x; do if [ -n "${x:-}" ] && xbps-query "$t" >/dev/null 2>&1; then
  if xbps-query -R "$x" >/dev/null 2>&1; then echo "$x"; else echo "extra $x: not in these repositories, skipped" >&2; fi; fi; done <<< "$EXTRAS" | sort -u)
[ -z "$ex" ] || xbps-install -y $ex
# Exactly what is listed stays manual; everything else is a dependency, and orphans go.
xbps-pkgdb -m auto $(xbps-query -l | awk '{ print $2 }' | sed 's/-[^-]*$//')
xbps-pkgdb -m manual $want $ex
xbps-remove -Ryo
command -v setpriv >/dev/null
"##;

/// `env NAME bootstrap` for dnf: the image's repositories' metadata, kept in the shared cache.
const INDEX_DNF: &str = r##"
set -euo pipefail
dnf -y --setopt=keepcache=True --setopt=optional_metadata_types=filelists makecache
"##;

/// Runs as namespace root inside the new generation of a dnf environment, before FIXUPS.
/// Same inputs as APPLY, without SOURCES (the image's repositories).
const DNF_APPLY: &str = r##"
set -euo pipefail
# filelists: the file index `grabbit env NAME search` reads from the shared cache
opts=(-y --setopt=keepcache=True --setopt=optional_metadata_types=filelists --setopt=install_weak_deps=$([ "$RECOMMENDS" = 1 ] && echo True || echo False))
[ "$MINIMAL" = 1 ] && opts+=(--setopt=tsflags=nodocs)
want=$(cat /root/.kbinbox/base.list /root/.kbinbox/packages | sort -u)
dnf "${opts[@]}" distro-sync   # follow the repositories, even down
dnf "${opts[@]}" install $want util-linux
ex=$(while read -r t x; do if [ -n "${x:-}" ] && rpm -q "$t" >/dev/null 2>&1; then
  if dnf -q -C repoquery "$x" 2>/dev/null | grep -q .; then echo "$x"; else echo "extra $x: not in these repositories, skipped" >&2; fi; fi; done <<< "$EXTRAS" | sort -u)
[ -z "$ex" ] || dnf "${opts[@]}" install $ex
# Exactly what is listed (by the names that provide it) stays user-installed; everything
# else is a dependency, and what nothing needs goes.
dnf -yq mark dependency $(rpm -qa --qf '%{NAME}\n' | grep -vx gpg-pubkey | sort -u)
dnf -yq mark user $(rpm -q --qf '%{NAME}\n' --whatprovides $want util-linux $ex | sort -u)
dnf "${opts[@]}" autoremove
command -v setpriv >/dev/null
"##;

/// The variables glibc reads a locale from (not LC_TERMINAL and the like); the runner has the same list.
const LOCALE_VARS: &[&str] = &[
    "LANG", "LC_ALL", "LC_CTYPE", "LC_NUMERIC", "LC_TIME", "LC_COLLATE", "LC_MONETARY", "LC_MESSAGES", "LC_PAPER",
    "LC_NAME", "LC_ADDRESS", "LC_TELEPHONE", "LC_MEASUREMENT", "LC_IDENTIFICATION",
];

/// The host's locale names (LANG, LC_ALL, LC_*), without C/POSIX: compiled into each
/// generation by FIXUPS. In the rendered config, so a changed locale rebuilds.
pub fn host_locales() -> Vec<String> {
    let mut v: Vec<String> = LOCALE_VARS
        .iter()
        .filter_map(|k| std::env::var_os(k)?.into_string().ok())
        .filter(|l| {
            let plain = l.starts_with(|c: char| c.is_ascii_alphabetic()) && l.chars().all(|c| c.is_ascii_alphanumeric() || "_.@-".contains(c));
            plain && !["C", "POSIX"].contains(&l.as_str()) && !l.starts_with("C.")
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// The host's GPU vendors (amd, intel, nvidia), from the PCI vendor ids of its DRM cards.
fn host_gpus() -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir("/sys/class/drm")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|c| {
            let n = c.file_name().into_string().ok()?;
            (n.starts_with("card") && !n.contains('-')).then_some(())?;
            match fs::read_to_string(c.path().join("device/vendor")).ok()?.trim() {
                "0x1002" => Some("amd".into()),
                "0x8086" => Some("intel".into()),
                "0x10de" => Some("nvidia".into()),
                _ => None,
            }
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Shared tail of APPLY, PACMAN_APPLY and APK_APPLY.
const FIXUPS: &str = r##"
while IFS= read -r h; do
  [ -n "$h" ] || continue
  echo "hook: $h"
  bash -c "$h"
done < /root/.kbinbox/hooks
# Sandbox fixups: the Kali nmap wrapper forces --privileged for non-root users, relying on
# file capabilities that cannot apply here. Raw mode sets NMAP_PRIVILEGED instead.
if [ -f /usr/bin/nmap ]; then sed -i "s#/usr/lib/nmap/nmap --privileged#/usr/lib/nmap/nmap#" /usr/bin/nmap; fi
while IFS= read -r pat; do [ -z "$pat" ] || rm -rf $pat; done <<< "$EXCLUDE"
if [ "$MINIMAL" = 1 ]; then   # also strip what the base image shipped before the excludes existed
  if [ -d /usr/share/doc ]; then
    find /usr/share/doc -mindepth 1 ! -type d ! -name copyright -delete
    find /usr/share/doc -mindepth 1 -type d -empty -delete
  fi
  if [ -d /usr/share/locale ]; then
    find /usr/share/locale -mindepth 1 -maxdepth 1 ! -name locale.alias -exec rm -rf {} +
  fi
  rm -rf /usr/share/man/* /usr/share/info/* /usr/share/lintian/*
fi
mkdir -p /usr/lib/kbinbox/terminfo   # mount point for the host TERMINFO dir
mkdir -p /usr/local/share/fonts/host   # mount point for the host's /usr/share/fonts
mkdir -p /usr/local/share/themes /usr/local/share/icons   # ... and its themes and icons
# The host's locales (LANG, LC_*), compiled under the names glibc looks up (en_US.utf8), so the
# runner can pass your locale through. musl (Alpine) has no localedef and takes any name.
if [ -n "${LOCALES:-}" ] && command -v localedef >/dev/null && [ -d /usr/share/i18n/locales ]; then
  while IFS= read -r l; do
    [ -n "$l" ] || continue
    mod=; case $l in *@*) mod=@${l#*@}; l=${l%@*} ;; esac
    # the name glibc looks up: codeset lowercased without punctuation, iso before an all-digit one
    lang=${l%%.*}; cs=UTF-8; name=$lang
    case $l in *.*)
      cs=${l#*.}; norm=$(printf %s "$cs" | tr -cd '[:alnum:]' | tr '[:upper:]' '[:lower:]')
      case $norm in *[!0-9]*) ;; *) norm=iso$norm ;; esac
      [ "$norm" = utf8 ] && cs=UTF-8
      name=$lang.$norm ;;
    esac
    localedef --no-archive -i "$lang$mod" -f "$cs" -- "$name$mod" || echo "locale $name$mod: localedef failed; commands fall back to C.UTF-8" >&2
  done <<< "$LOCALES"
fi
# The runner mounts the host NVIDIA driver here (a tmpfs over this dir; the placeholders are
# for older runners). Empty placeholders are skipped by the OpenCL loader.
mkdir -p /usr/lib/kbinbox/nvidia
for f in libnvidia-opencl.so.1 libcuda.so.1 libnvidia-ptxjitcompiler.so.1 libnvidia-nvvm.so.4; do
  touch /usr/lib/kbinbox/nvidia/$f
done
# wherever there is an OpenCL loader, even with no driver package to make the vendors dir
if [ -d /etc/OpenCL/vendors ] || compgen -G '/usr/lib*/libOpenCL.so.1' >/dev/null || compgen -G '/usr/lib/*/libOpenCL.so.1' >/dev/null; then
  mkdir -p /etc/OpenCL/vendors
  echo /usr/lib/kbinbox/nvidia/libnvidia-opencl.so.1 > /etc/OpenCL/vendors/host-nvidia.icd
fi
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_swaps_a_dir_and_a_symlink() {
        let d = std::env::temp_dir().join(format!("grabbit-xchg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("dir")).unwrap();
        symlink("target", d.join("link")).unwrap();
        exchange_paths(&d.join("dir"), &d.join("link")).unwrap();
        assert!(fs::symlink_metadata(d.join("link")).unwrap().is_dir());
        assert_eq!(fs::read_link(d.join("dir")).unwrap(), Path::new("target"));
        assert!(exchange_paths(&d.join("dir"), &d.join("missing")).is_err());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn image_refs() {
        let r = |s| image_ref(s).unwrap();
        let hub = |r: &str, t: &str| (DOCKER_HUB.to_string(), r.to_string(), t.to_string());
        assert_eq!(r("debian:trixie"), hub("library/debian", "trixie"));
        assert_eq!(r("kalilinux/kali-last-release"), hub("kalilinux/kali-last-release", "latest"));
        assert_eq!(r("ubuntu"), hub("library/ubuntu", "latest"));
        assert_eq!(r("ghcr.io/void-linux/void-glibc:20260101R1"), ("ghcr.io".into(), "void-linux/void-glibc".into(), "20260101R1".into()));
        assert_eq!(r("localhost:5000/x"), ("localhost:5000".into(), "x".into(), "latest".into()));
        assert!(image_ref("x@sha256:00").is_err() && image_ref("ghcr.io//x").is_err() && image_ref("a/../b").is_err() && image_ref("x;y").is_err());
    }

    #[test]
    fn bin_names_and_debs() {
        assert_eq!(bin_name("/usr/bin/nmap"), Some("nmap"));
        assert_eq!(bin_name("/sbin/ip"), Some("ip"));
        assert_eq!(bin_name("/usr/share/nmap/x"), None);
        assert_eq!(bin_name("/usr/bin/"), None);
        assert_eq!(bin_name("/usr/lib/x/bin/y"), None);
        assert_eq!(deb_prefix("nmap_7.95%3a1_amd64.deb"), "nmap_7.95%3a1_");
    }

    #[test]
    fn package_names() {
        for (b, spec, name) in [("apt", "nmap=7.9", "nmap"), ("apt", "nmap/kali-dev", "nmap"), ("apt", "nmap", "nmap"),
            ("pacman", "extra/jq", "jq"), ("pacman", "aur/termius", "termius"), ("pacman", "jq", "jq"),
            ("apk", "jq=1.7", "jq"), ("apk", "py3-foo~1.2", "py3-foo"), ("apk", "jq", "jq")] {
            assert_eq!(pkg_name(b, spec), name);
        }
        assert_eq!(apk_split("py3-yaml-6.0.2-r1"), Some(("py3-yaml", "6.0.2-r1")));
        assert_eq!(apk_split("busybox-1.37.0-r30"), Some(("busybox", "1.37.0-r30")));
        assert_eq!(apk_split("nope"), None);
        assert_eq!(pkg_name("dnf", "perl-Text-CSV"), "perl-Text-CSV");
        assert_eq!(xbps_split("python3-yaml-6.0.2_1"), Some(("python3-yaml", "6.0.2_1")));
        assert_eq!(xbps_split("nope"), None);
        let table = "Package Arch Version Repository Size\nInstalling:\n ripgrep x86_64 15.2.0-1.fc45 fedora 4.6 MiB\nInstalling dependencies:\n libx x86_64 1-1 fedora 1 KiB\nUpgrading:\n zlib x86_64 2-1 fedora 1 KiB\n   replacing zlib x86_64 1-1\nTransaction Summary:\n Installing: 2 packages\n";
        assert_eq!(dnf_plan(table), "Inst ripgrep\nInst libx\n");
    }

    #[test]
    fn package_name_rules_per_backend() {
        let check = |backend: &str, image: &str, pkg: &str| {
            let y = format!("backend: {backend}\nimage: {image}\n");
            let env: Env = serde_norway::from_str(&y).unwrap();
            let p = Pkg { src: format!("x:{pkg}"), ..Default::default() };
            Ctx::new("x", &env, vec![&p], Path::new("/nonexistent"), PathBuf::from("/x")).unwrap().validate_pkgs().is_ok()
        };
        assert!(check("dnf", "fedora", "perl-Text-CSV") && check("xbps", "v", "SDL2") && check("dnf", "fedora", "gcc-c++"));
        // versions may have an epoch and capitals, names in apt and apk may not
        assert!(check("apt", "d", "a=2:1.0+git20210101.A~rc1-1") && check("apk", "a", "jq=1.8.2-r0"));
        assert!(!check("apt", "d", "A=1.0") && !check("apt", "d", "a=1;x") && !check("apt", "d", "a=$(x)") && !check("pacman", "a", "a=1.0"));
        assert_eq!((unpinned("nmap=1:7.95-1"), unpinned("jq~1.8"), unpinned("aur/x")), ("nmap", "jq", "aur/x"));
        assert!(!check("apt", "d", "Perl") && !check("dnf", "fedora", "-x") && !check("xbps", "v", "a;b") && !check("dnf", "fedora", "a/b"));
    }

    #[test]
    fn desktop_entries() {
        let text = "[Desktop Entry]\nType=Application\nName=Wireshark\nTryExec=wireshark\nExec=wireshark %f\nIcon=org.wireshark.Wireshark\nDBusActivatable=true\nActions=x;y;\n[Desktop Action x]\nExec=/usr/bin/other\n[Desktop Action y]\nExec=/usr/bin/wireshark -k\n";
        assert_eq!(desktop_cmd(text).as_deref(), Some("wireshark"));
        assert_eq!(desktop_cmd("[Desktop Entry]\nType=Link\nExec=x\n"), None);
        assert_eq!(desktop_cmd("[Desktop Entry]\nExec=\"/usr/bin/ghidra\"\n").as_deref(), Some("ghidra"));
        let exported: BTreeSet<String> = ["wireshark".to_string()].into();
        let out = rewrite_desktop(text, Path::new("/b"), &exported, |i| Some(format!("/c/{i}.svg")), |cmd| {
            (cmd == "/usr/bin/wireshark").then(|| format!("/runner -- {cmd}"))
        });
        assert!(out.contains("Exec=/b/wireshark %f\n") && out.contains("Icon=/c/org.wireshark.Wireshark.svg\n"));
        assert!(out.contains("Actions=y;\n") && out.contains("Exec=/runner -- /usr/bin/wireshark -k\n"));
        assert!(!out.contains("TryExec") && !out.contains("/usr/bin/other") && !out.contains("DBusActivatable"));
        let out = rewrite_desktop(&text.replace("Actions=x;y;", "Actions=y;x;"), Path::new("/b"), &exported, |_| None, |cmd| {
            Some(format!("/runner -- {cmd}"))
        });
        assert!(out.contains("Actions=y;x;\n") && out.contains("Exec=/runner -- /usr/bin/other\n"));
        assert_eq!(desktop_exec_path(Path::new("/a b/%c")), "\"/a b/%%c\"");
    }

    #[test]
    fn change_list() {
        let mine: BTreeSet<&str> = ["jq", "rg"].into();
        let c = lock_changes("jq\t1\nlibx\t1\nold\t1\n", "jq\t2\nlibx\t3\nrg\t5\nnew\t1\n");
        let l = change_lines(&mine, &c, "arch");
        assert_eq!(l.len(), 3, "{l:?}");
        assert!(l[0].contains("jq") && l[0].contains("1") && l[0].contains("2"));
        assert!(l[1].contains("rg") && l[1].contains("5"));
        assert!(l[2].contains("1 added, 1 removed, 1 updated"));
    }

    #[test]
    fn lock_diff() {
        let d = diff_locks("a\t1\nb\t2\n", "b\t3\nc\t4\n");
        assert_eq!(d.len(), 3);
        assert!(d[0].starts_with("  a ") && d[0].ends_with("1 -> -"));
        assert!(d[1].ends_with("2 -> 3") && d[2].ends_with("- -> 4"));
    }

    #[test]
    fn locales_never_trigger_a_rebuild() {
        let a = "# c\nimage='x'\nhooks=(\n)\nlocales=(\n  'en_US.utf8'\n)\n";
        assert_eq!(conf_body(a), conf_body("image='x'\nhooks=(\n)\n"));
        assert_eq!(conf_body(a), "image='x'\nhooks=(\n)\n");
    }

    #[test]
    fn blocked_generation_activation_keeps_old_exports() {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let temp = std::env::temp_dir().join(format!("grabbit-activation-test-{}-{stamp}", std::process::id()));
        fs::create_dir(&temp).unwrap();
        let env = toml::from_str::<Env>(r#"image = "alpine""#).unwrap();
        let ctx = Ctx::new("fixture", &env, vec![], &temp, temp.join("runner")).unwrap();
        for n in [1, 2] {
            let generation = ctx.gen_dir(n);
            let bin = generation.join(GENERATION_BIN);
            fs::create_dir_all(&bin).unwrap();
            fs::write(bin.join("example"), n.to_string()).unwrap();
            fs::write(generation.join(GENERATION_RUNTIME), format!("exports\0example=tool{n}\0")).unwrap();
        }
        symlink("gens/1", ctx.home.join("current")).unwrap();
        fs::create_dir(ctx.bin_dir()).unwrap();
        fs::write(ctx.bin_dir().join("example"), "1").unwrap();
        let blocked = ctx.home.join("current.new");
        fs::create_dir(&blocked).unwrap();
        assert!(ctx.activate(2).is_err());
        assert_eq!(ctx.current(), Some(1));
        assert_eq!(fs::read_to_string(ctx.bin_dir().join("example")).unwrap(), "1");
        fs::remove_dir(&blocked).unwrap();
        ctx.activate(2).unwrap();
        assert_eq!(ctx.current(), Some(2));
        assert_eq!(fs::read_link(ctx.bin_dir()).unwrap(), Path::new("current/gen.bin"));
        assert_eq!(fs::read_to_string(ctx.bin_dir().join("example")).unwrap(), "2");
        assert_eq!(fs::read_to_string(ctx.home.join("current").join(GENERATION_RUNTIME)).unwrap(), "exports\0example=tool2\0");
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn rendered_config_round_trips_as_data() {
        let env: Env = toml::from_str(
            r#"image = "kalilinux/kali-last-release"
               sources = ["deb http://x kali main"]
               testcmd = ["python3 -c 'import impacket'"]"#,
        )
        .unwrap();
        let mut nmap = Pkg { src: "kali:nmap".into(), testcmd: Some("nmap --version".into()), ..Default::default() };
        nmap.bin = Some([("certipy".to_string(), "certipy-ad".to_string()), ("nc".to_string(), "nc".to_string())].into());
        let ctx = Ctx::new("kali", &env, vec![&nmap], Path::new("/nonexistent/grabbit"), PathBuf::from("/nonexistent/grabbit-run")).unwrap();
        let conf = ctx.render();
        let settings = parse_config(&conf).unwrap();
        assert_eq!(settings["packages"], ["nmap"]);
        assert_eq!(settings["exports"], ["certipy=certipy-ad", "nc"]);
        assert_eq!(settings["smoke"], ["python3 -c 'import impacket'", "nmap --version"]);
        assert_eq!(settings["sources"], ["deb http://x kali main"]);
        assert_eq!(parse_config("packages=(vim jq) # legacy\nbinds=(\"/path with spaces\")\n").unwrap()["binds"], ["/path with spaces"]);
        assert!(parse_config("packages=(vim)\nsource another-file").is_err());
        assert!(parse_config("packages=($(date))").is_err());
    }

    fn kali_ctx<'a>(env: &'a Env, pkgs: Vec<&'a Pkg>) -> Ctx<'a> {
        Ctx::new("kali", env, pkgs, Path::new("/nonexistent/grabbit"), PathBuf::from("/nonexistent/grabbit-run")).unwrap()
    }

    #[test]
    fn raw_helper_names_its_generation() {
        let g = |args: &[&str], name| raw_generation((args.join("\0") + "\0").as_bytes(), name).map(|g| String::from_utf8_lossy(g).into_owned());
        let h = "/usr/local/libexec/grabbit-raw";
        assert_eq!(g(&[h, "--box", "kali", "31", "/tmp", "--", "nmap"], "kali").as_deref(), Some("31"));
        assert_eq!(g(&["doas", h, "--box", "kali", "--env", "TERM=9", "--terminfo", "/usr/x", "7", "/", "--", "nmap"], "kali").as_deref(), Some("7"));
        assert_eq!(g(&["grabbit-raw", "--box", "kali", "current", "/", "--", "nmap"], "kali").as_deref(), Some("current"));
        assert_eq!(g(&[h, "--box", "arch", "31", "/tmp", "--", "nmap"], "kali"), None);
        assert_eq!(g(&["vim", "x", h, "--box", "kali", "31"], "kali"), None);
        assert_eq!(g(&[h], "kali"), None);
        assert_eq!(g(&[], "kali"), None);
    }

    /// The whole rendered config, minus the host-derived blocks, so any change to the format shows
    /// up as a snapshot diff (and would rebuild every environment: review it as such).
    #[test]
    fn keep_never_rebuilds() {
        let env = |keep: &str| toml::from_str::<Env>(&format!("image = \"x/y\"\n{keep}")).unwrap();
        let (default, three) = (env(""), env("keep = 3"));
        assert_eq!(default.keep, 2);
        let (a, b) = (kali_ctx(&default, vec![]).render(), kali_ctx(&three, vec![]).render());
        assert!(b.contains("\nkeep=3\n") && a != b);
        assert_eq!(conf_body(&a), conf_body(&b));
    }

    #[test]
    fn rendered_config_snapshot() {
        let env: Env = toml::from_str(
            r#"image = "kalilinux/kali-last-release"
               sources = ["deb http://x kali main"]
               testcmd = ["python3 -c 'import impacket'"]
               raw = ["nmap"]
               display = "x11"
               gpu = "nvidia""#,
        )
        .unwrap();
        let mut nmap = Pkg { src: "kali:nmap".into(), testcmd: Some("nmap --version".into()), ..Default::default() };
        nmap.bin = Some([("nmap".to_string(), "nmap".to_string())].into());
        let certipy = Pkg { src: "kali:certipy-ad".into(), bin: Some([("certipy".to_string(), "certipy-ad".to_string())].into()), ..Default::default() };
        let ctx = kali_ctx(&env, vec![&nmap, &certipy]);
        insta::assert_snapshot!(conf_body(&ctx.render()));
    }

    proptest::proptest! {
        /// Any testcmd survives render -> parse unchanged: quotes, $(), backticks, globs.
        #[test]
        fn testcmds_round_trip_through_the_config(cmds in proptest::collection::vec("[ -~]{0,40}", 0..5)) {
            let env = Env { testcmd: cmds.clone(), ..toml::from_str(r#"image = "x/y""#).unwrap() };
            let conf = kali_ctx(&env, vec![]).render();
            let parsed = parse_config(&conf).unwrap();
            proptest::prop_assert_eq!(&parsed["smoke"], &cmds);
        }

        /// conf_body ignores comments and the host blocks, and is idempotent.
        #[test]
        fn conf_body_ignores_host_blocks(
            body in proptest::collection::vec("[a-z]{1,8}=\\(\\)", 0..6),
            locales in proptest::collection::vec("  '[a-z_.A-Z0-9]{1,12}'", 0..4),
            extras in proptest::collection::vec("  '[a-z0-9 -]{1,20}'", 0..4),
            comment in "# [ -~]{0,30}",
        ) {
            let plain = body.join("\n") + "\n";
            let host = format!("{comment}\n{plain}locales=(\n{}\n)\nextras=(\n{}\n)\n", locales.join("\n"), extras.join("\n"));
            proptest::prop_assert_eq!(conf_body(&host), conf_body(&plain));
            proptest::prop_assert_eq!(conf_body(&conf_body(&host)), conf_body(&host));
        }
    }
}

#[cfg(test)]
mod progress_tests {
    use super::Progress;

    fn run(lines: &[&str]) -> (usize, Option<usize>) {
        let mut p = Progress { on: true, shown: false, done: 0, total: None };
        lines.iter().for_each(|l| p.see(l));
        p.clear();
        (p.done, p.total)
    }

    #[test]
    fn pacman_sizes() {
        assert_eq!(super::size_bytes(" 56.41 MiB"), Some(56.41 * 1024.0 * 1024.0));
        assert_eq!(super::size_bytes("0.12 KiB"), Some(0.12 * 1024.0));
        assert_eq!(super::size_bytes("12 parsecs"), None);
        assert_eq!(super::size_bytes("1815 MB"), Some(1815e6));
        assert_eq!(super::size_bytes("12MB"), Some(12e6));
        let t = super::run_totals;
        assert_eq!(t("Need to get 0 B/1815 MB of archives."), Some((Some(0.0), None)));
        assert_eq!(t("Need to get 1092 kB of archives."), Some((Some(1092e3), None)));
        assert_eq!(t("After this operation, 6016 MB of additional disk space will be used."), Some((None, Some(6016e6))));
        assert_eq!(t("After this operation, 2 MB disk space will be freed."), Some((None, None)));
        assert_eq!(t("0 upgraded, 748 newly installed, 0 to remove and 0 not upgraded."), Some((None, None)));
        assert_eq!(t("Total size of inbound packages is 30 MiB. Need to download 12 MiB."), Some((Some(12.0 * 1024.0 * 1024.0), None)));
        assert_eq!(t("After this operation, 101 MiB extra will be used (install 101 MiB, remove 0 B)."), Some((None, Some(101.0 * 1024.0 * 1024.0))));
        assert_eq!(t("Size to download:            12MB"), Some((Some(12e6), None)));
        assert_eq!(t("E: Unable to locate package nope"), None);
        assert_eq!(super::human(5462.49 * 1024.0 * 1024.0), "5.3 GiB");
        assert_eq!(super::human(512.0), "512 B");
    }

    #[test]
    fn counts_each_backend() {
        assert_eq!(run(&["Packages (3) a-1 b-2 c-3", "", "installing a...", "upgrading b..."]), (2, Some(3)));
        assert_eq!(run(&["Package (313)                        Old Version     New Version", "installing zig..."]), (1, Some(313)));
        assert_eq!(run(&["2 upgraded, 5 newly installed, 0 to remove", "Setting up jq (1.7) ...", "Setting up libonig5 (6.9) ..."]), (2, Some(7)));
        assert_eq!(run(&["(12/40) Installing bash (5.2-r0)"]), (12, Some(40)));
        assert_eq!(run(&["[ 3/44] Installing btop-0:1.4-1.fc42.x86_64 100% |"]), (3, Some(44)));
        assert_eq!(run(&["xtools-0.68_1: installed successfully"]), (1, None));
        assert_eq!(run(&["Total Installed Size: 5907.58 MiB", "installing nothing"]), (0, None));
    }
}
