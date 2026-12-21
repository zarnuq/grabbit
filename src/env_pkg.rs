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
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::ui;

/// Builtin source kinds; an environment can't take one of these names.
pub const RESERVED: &[&str] = &["github", "appimage", "flathub", "npm", "pypi", "cargo", "feed", "https", "http", "bin"];

const RUNNER: &str = include_str!("../runner/grabbit-run");

/// Put the runner in the store as `.grabbit-run` when it differs; return its path. Environments'
/// commands are links or wrappers that run it; the profile links `grabbit-run` to it.
pub fn install_runner(store: &Path) -> Res<PathBuf> {
    let bin = store;
    let p = bin.join(".grabbit-run");
    if fs::read_to_string(&p).is_ok_and(|cur| cur == RUNNER) {
        return Ok(p);
    }
    fs::create_dir_all(bin).map_err(es)?;
    let tmp = bin.join(".grabbit-run.new");
    fs::write(&tmp, RUNNER)
        .and_then(|_| fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o755)))
        .and_then(|_| fs::rename(&tmp, &p))
        .map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p)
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
        // the menu entries and icons grabbit exports for listed tools; Qt GUIs on Wayland (a Recommends)
        packages: &["kali-menu", "qt6-wayland"],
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
];

pub fn module(name: &str) -> Option<&'static Module> {
    MODULES.iter().find(|m| m.name == name)
}

/// Command names never put on PATH: they'd shadow the host's.
const NO_EXPORT: &[&str] = &["grabbit", "grabbit-run", "sudo", "doas", "su", "sh", "bash", "env"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Env {
    /// "apt" (Debian, Kali, Ubuntu images), "pacman" (archlinux images) or "apk" (alpine images)
    #[serde(default = "apt")]
    backend: String,
    /// Docker Hub image for generation 0, name[:tag]
    image: String,
    /// apt: source lines, signed by keys the image already has.
    /// pacman: mirror URLs using $repo and $arch; empty keeps the image's mirrorlist.
    /// apk: repository URLs (https://dl-cdn.alpinelinux.org/alpine/v3.23/main); empty keeps
    /// the image's /etc/apk/repositories.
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
    #[serde(default = "three")]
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
    testcmd: Vec<String>,
    #[serde(default)]
    hooks: Vec<String>,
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
fn yes() -> bool {
    true
}
fn three() -> u32 {
    3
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
            Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
        };
        let (su, sc) = sub("/etc/subuid")?;
        let (sg, gc) = sub("/etc/subgid")?;
        (sc > uid + 1 && gc > gid + 1).then_some(Ids { uid, gid, user, su, sc, sg, gc })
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
        Ok(Ctx {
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
        })
    }

    /// Where this environment's exported commands are; the profile links into it.
    pub fn bin_dir(&self) -> PathBuf {
        self.home.join("bin")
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
        if !["apt", "pacman", "apk"].contains(&e.backend.as_str()) {
            return Err(format!("{who}: backend {:?} is not supported (apt, pacman or apk)", e.backend));
        }
        if self.arch.is_empty() {
            return Err(format!("unsupported architecture {} (amd64 and arm64 only)", std::env::consts::ARCH));
        }
        if e.image.is_empty() || (self.apt() && e.sources.is_empty()) {
            return Err(format!("{who}: needs image{}", if self.apt() { " and sources" } else { "" }));
        }
        if !self.apt() && e.recommends {
            return Err(format!("{who}: recommends is apt-only ({} never installs optional dependencies)", e.backend));
        }
        if let Some(s) = e.sources.iter().find(|s| !self.apt() && (!s.starts_with("https://") && !s.starts_with("http://") || s.contains(char::is_whitespace))) {
            return Err(match self.apk() {
                true => format!("{who}: apk sources are repository URLs (https://.../alpine/v3.23/main), not {s:?}"),
                false => format!("{who}: pacman sources are mirror URLs (https://.../$repo/os/$arch), not {s:?}"),
            });
        }
        if !e.raw.is_empty() && !self.raw_ok {
            return Err(format!("{who}: raw needs the environment in ~/.local/share/grabbit/{} (raw mode's helper looks nowhere else)", self.name));
        }
        if let Some(b) = e.binds.iter().find(|b| !b.starts_with('/')) {
            return Err(format!("{who}: binds entries must be absolute paths: {b}"));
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
            let extra = match e.backend.as_str() {
                "apt" => "+.:=/~-",
                "apk" => "+._-=~",
                _ => "+.@_/-",
            };
            let ok = pkg.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
                && pkg.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || extra.contains(c));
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

    /// The runner's config (bash) for this environment. Each generation keeps the copy that
    /// built it; the runner reads the live one for raw=(), binds=(), exports=() and elevate=.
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
        let (mut packages, mut exports, mut smoke) = (vec![], vec![], e.testcmd.clone());
        for p in &self.pkgs {
            packages.push(p.kind().1.to_string());
            for (cmd, inner) in p.bin.iter().flatten() {
                exports.push(if cmd == inner { cmd.clone() } else { format!("{cmd}={inner}") });
            }
            smoke.extend(p.testcmd.clone());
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
        s += &arr("smoke", &smoke);
        s += &arr("hooks", &e.hooks);
        s += &arr("locales", &host_locales());
        s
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
            false => c.env("GRABBIT_ROOT", "0").env("GRABBIT_RAW", "0"),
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

    fn prev_of(&self, c: u64) -> Option<u64> {
        self.gens().into_iter().rfind(|g| *g > 0 && *g < c)
    }

    /// Like a Nix profile: only the commands of listed packages (plus exports=()) go on PATH,
    /// as links to the runner. Dependencies stay inside the sandbox. Writes `bin.new` from
    /// that generation's own config.
    fn build_bins(&self, d: &Path) -> Res<()> {
        let out = self.home.join("bin.new");
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).map_err(es)?;
        let conf = d.join("cyber.conf");
        if !conf.exists() {
            return Ok(()); // generation 0: nothing listed
        }
        let runner = &self.runner;
        run(self.runner(false, d).arg("true")).map_err(|_| format!("cannot run {}; current and bin unchanged", d.display()))?;
        // Older generations' configs were written by hand: read them the way bash does.
        let script = r#"packages=() exports=(); . "$1"; printf '%s\n' "${packages[@]}"; echo ---; printf '%s\n' "${exports[@]%%=*}""#;
        let lists = run(Command::new("bash").args(["-c", script, "_"]).arg(&conf))?;
        let (pkgs, exports) = lists.split_once("---").ok_or("cannot read the generation's config")?;
        let pkgs: Vec<&str> = pkgs.lines().filter(|l| !l.is_empty()).collect();
        // dpkg -L / pacman -Qlq exit non-zero if any name isn't an installed package (a virtual
        // name the package manager resolved): list the rest anyway.
        let pkgs: Vec<&str> = pkgs.iter().map(|p| self.pkg_name(p)).collect();
        let files = match self.env.backend.as_str() {
            "apk" => {
                let want: BTreeSet<&str> = pkgs.iter().copied().collect();
                self.apk_db(false, d)?.into_iter().filter(|(n, _, _)| want.contains(n.as_str())).flat_map(|(_, _, f)| f).map(|f| f + "\n").collect()
            }
            b => output(self.runner(false, d).args(if b == "apt" { ["dpkg", "-L"] } else { ["pacman", "-Qlq"] }).args(&pkgs)),
        };
        // A listed file can be missing: `exclude` (path-exclude / NoExtract) kept it out.
        let present = |f: &&str| fs::symlink_metadata(d.join(f.trim_start_matches('/'))).is_ok();
        let mut names: BTreeSet<&str> = files.lines().filter(present).filter_map(bin_name).collect();
        // Commands a package makes as links at install time (metasploit's msf*, alternatives
        // like nc -> nc.openbsd) aren't in its file list: export a link in a bin dir when it
        // resolves, inside the generation, to a file a listed package installed.
        let linked = linked_cmds(d, &files);
        names.extend(linked.iter().map(String::as_str));
        names.extend(exports.lines().filter(|l| !l.is_empty()));
        // Names come from package file lists, which packages and hooks control.
        for n in names.into_iter().filter(|n| safe_cmd(n) && !NO_EXPORT.contains(n)) {
            let lp = out.join(n);
            match self.default_home {
                true => symlink(runner, &lp).map_err(es)?,
                false => {
                    // The runner finds a generation through GRABBIT_HOME: a symlink can't carry it.
                    let q = |p: &Path| format!("'{}'", p.display().to_string().replace('\'', r"'\''"));
                    let body = format!(
                        "#!/bin/sh\nexport GRABBIT_HOME={} GRABBIT_CONFIG={}\nexec {} '{n}' \"$@\"\n",
                        q(&self.home),
                        q(&self.live_conf),
                        q(runner)
                    );
                    fs::write(&lp, body).map_err(es)?;
                    fs::set_permissions(&lp, std::os::unix::fs::PermissionsExt::from_mode(0o755)).map_err(es)?;
                }
            }
        }
        Ok(())
    }

    /// Point current at generation n. Bins are built first, so a failure leaves current and
    /// bin as they were.
    fn flip(&self, n: u64, prebuilt: bool) -> Res<()> {
        if !prebuilt {
            self.build_bins(&self.gen_dir(n))?;
        }
        let h = &self.home;
        let cur_new = h.join("current.new");
        let _ = fs::remove_file(&cur_new);
        symlink(format!("gens/{n}"), &cur_new).and_then(|_| fs::rename(&cur_new, h.join("current"))).map_err(es)?;
        let (bin, old, new) = (h.join("bin"), h.join("bin.old"), h.join("bin.new"));
        let _ = fs::remove_dir_all(&old);
        if bin.is_dir() {
            fs::rename(&bin, &old).map_err(es)?;
        }
        fs::rename(&new, &bin).map_err(es)?;
        let _ = fs::remove_dir_all(&old);
        log!("{}: current -> generation {n} ({} commands in {})", self.name, crate::read_dir(&bin).len(), bin.display());
        // Menu entries are a convenience: a failure here never undoes the flip.
        if let Err(e) = self.export_desktop(&self.gen_dir(n)) {
            log!("warning: {}: menu entries not updated: {e}", self.name);
        }
        Ok(())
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
        // they count only for commands no entry runs directly.
        let mut files: Vec<(PathBuf, String)> = vec![];
        for aside in [false, true] {
            for dir in &dirs {
                for f in crate::read_dir(dir) {
                    let Some(n) = f.file_name().and_then(|n| n.to_str()) else { continue };
                    let file = match (aside, n.split_once(".desktop")) {
                        (false, Some((b, ""))) => format!("{b}.desktop"),
                        (true, Some((b, rest))) if rest.starts_with('.') => format!("{b}.desktop"),
                        _ => continue,
                    };
                    files.push((f, file));
                }
            }
        }
        {
            for (f, file) in files {
                let file = file.as_str();
                let Ok(text) = fs::read_to_string(&f) else { continue };
                let Some(cmd) = desktop_cmd(&text).filter(|c| exported.contains(c)) else { continue };
                if !safe_cmd(file.trim_end_matches(".desktop")) || !seen_cmds.insert(cmd.clone()) {
                    continue; // one entry per command: the package's own comes first
                }
                let out = rewrite_desktop(&text, &bin, &exported, |icon| self.icon_path(d, icon));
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
        let (repo, tag) = image_ref(image)?;
        let tok = hub_token(&repo)?;
        let url = format!("https://registry-1.docker.io/v2/{repo}/manifests/{tag}");
        let idx = hub_json(&url, &tok).map_err(|e| format!("no image {image} on Docker Hub ({e})"))?;
        let man = match idx["manifests"].as_array() {
            Some(list) => {
                let dg = list
                    .iter()
                    .find(|m| m["platform"]["os"] == "linux" && m["platform"]["architecture"] == self.arch)
                    .and_then(|m| m["digest"].as_str())
                    .ok_or(format!("no linux/{} image for {image}", self.arch))?;
                hub_json(&format!("https://registry-1.docker.io/v2/{repo}/manifests/{dg}"), &tok)?
            }
            None => idx, // a single-platform image
        };
        let layers: Vec<String> = man["layers"].as_array().into_iter().flatten().filter_map(|l| l["digest"].as_str().map(String::from)).collect();
        if layers.is_empty() {
            return Err(format!("no layers found for {image}"));
        }
        Ok((layers, repo))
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
                let tok = hub_token(&repo)?; // tokens expire after minutes; a big layer can outlast one
                let part = cache.join(format!("{hex}.layer.part"));
                let url = format!("https://registry-1.docker.io/v2/{repo}/blobs/{l}");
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
        self.make_gen0()?;
        self.switch_locked(false, false)
    }

    /// Generation 0: the image as pulled, with your user, and base.list (its own packages).
    fn make_gen0(&self) -> Res<()> {
        let g0 = self.gen_dir(0);
        fs::create_dir_all(&self.gens).map_err(es)?;
        let tmp = self.gens.join("0.tmp");
        self.ns_rm(&tmp)?;
        let layers = self.pull_image(&self.env.image, &tmp)?;
        log!("preparing generation 0");
        status(&mut self.ns_sh(PREPARE, &[&tmp])?)?;
        // Images may already use your ids (ubuntu ships user "ubuntu" at 1000): rename that entry.
        let i = self.ids.as_ref().ok_or("no /etc/subuid entry")?;
        status(
            self.runner(true, &tmp)
                .args(["sh", "-ec", USER_SETUP, "_", &i.user, &i.gid.to_string(), &i.uid.to_string()])
                .arg(&self.user_home),
        )?;
        // Everything shipped in the base image is pinned manual, so autoremove never strips it.
        let base: String = self.installed(true, &tmp)?.lines().filter_map(|l| l.split('\t').next()).collect::<Vec<_>>().join("\n");
        let base_new = self.home.join("base.list.new");
        fs::write(&base_new, format!("{base}\n")).map_err(es)?;
        // The old generation 0 goes only once the new one is complete.
        let old = self.gens.join("0.old");
        self.ns_rm(&old)?;
        if g0.exists() {
            fs::rename(&g0, &old).map_err(es)?;
        }
        fs::rename(&tmp, &g0).map_err(es)?;
        fs::rename(&base_new, self.home.join("base.list")).map_err(es)?;
        self.ns_rm(&old)?;
        fs::write(self.home.join("image"), format!("{}\n{}\n", self.env.image, layers.join(" "))).map_err(es)?;
        log!("generation 0 ready ({} base packages)", base.lines().count());
        Ok(())
    }

    /// Search-only: generation 0 and fresh package indexes, nothing installed or exported.
    /// `current` points at generation 0 until the first real build.
    pub fn bootstrap(&self, force: bool) -> Res<()> {
        let _l = self.lock()?;
        self.validate_env()?;
        if force || !self.gen_dir(0).exists() {
            self.make_gen0()?;
        }
        log!("{}: fetching package indexes", self.name);
        let mut c = self.runner(true, &self.gen_dir(0));
        self.share_dirs(&mut c);
        c.env("SOURCES", self.env.sources.join("\n"));
        status(c.args(match self.env.backend.as_str() {
            "apt" => ["bash", "-c", INDEX_APT],
            "apk" => ["sh", "-c", INDEX_APK],
            _ => ["bash", "-c", INDEX_PACMAN],
        }))?;
        if self.current().is_none() {
            let cur_new = self.home.join("current.new");
            let _ = fs::remove_file(&cur_new);
            symlink("gens/0", &cur_new).and_then(|_| fs::rename(&cur_new, self.home.join("current"))).map_err(es)?;
        }
        log!("{}: ready to search (grabbit search {}:NAME); add packages and sync to install", self.name, self.name);
        Ok(())
    }

    fn check_image_unchanged(&self) -> Res<()> {
        let rec = fs::read_to_string(self.home.join("image")).unwrap_or_default();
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
        // Hardlinked except what is written in place: etc, var, root (private copies) and the
        // cyber.* metadata (written fresh below).
        status(self.ns()?.args(["bash", "-c", CLONE, "_"]).arg(self.gen_dir(src)).arg(&new))?;
        let fresh = r#"[ ! -L "$1/root" ] && rm -rf -- "$1/root/.kbinbox" && mkdir -p "$1/root/.kbinbox""#;
        status(&mut self.ns_sh(fresh, &[&new])?)
            .map_err(|_| format!("generation {src} has a symlinked /root; rebuild without --incremental"))?;
        let base = fs::read_to_string(self.home.join("base.list")).map_err(|e| format!("base.list: {e}"))?;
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
        let mut apply = self.runner(true, &new);
        self.share_dirs(&mut apply);
        apply
            .env("EXCLUDE", self.env.exclude.join("\n"))
            .env("SOURCES", self.env.sources.join("\n"))
            .env("MINIMAL", if self.env.minimal { "1" } else { "0" })
            .env("RECOMMENDS", if self.env.recommends { "1" } else { "0" })
            .env("LOCALES", host_locales().join("\n"))
            .args(match self.env.backend.as_str() {
                "apt" => vec!["bash".into(), "-c".into(), format!("{APPLY}\n{FIXUPS}\n{APT_TAIL}")],
                // Alpine has no bash until this installs it
                "apk" => vec!["sh".into(), "-c".into(), APK_BOOT.into(), "_".into(), format!("{APK_APPLY}\n{FIXUPS}")],
                _ => vec!["bash".into(), "-c".into(), format!("{AUR}\n{PACMAN_APPLY}\n{FIXUPS}")],
            });
        tee(apply, &logf)?;

        log!("{}: generation {n}: testcmds", self.name);
        let smoke = conf_array(&conf, "smoke")?;
        for t in &smoke {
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
        self.put(&new.join("cyber.lock"), &format!("{lock}\n"))?;
        self.put(&new.join("cyber.conf"), &conf)?;
        self.put(&new.join("cyber.date"), &format!("{}\n", run(Command::new("date").arg("-Is"))?))?;
        if if_changed && cur != 0 {
            let read = |d: &Path, f: &str| fs::read_to_string(d.join(f)).ok().map(|t| conf_body(&t));
            let same = |f: &str| read(&new, f).is_some_and(|a| read(&self.gen_dir(cur), f) == Some(a));
            if same("cyber.lock") && same("cyber.conf") {
                log!("{}: no package or config changes; generation {cur} stays current", self.name);
                guard.report = false; // not a failure; the guard still removes N.tmp
                let _ = fs::remove_file(&logf);
                return Ok(());
            }
        }
        // Like nix-store --optimise: identical files across generations become one inode.
        // etc, var, root and the cyber.* metadata stay private per generation. -t: install-time
        // files (Python bytecode) match in content but not mtime.
        log!("{}: generation {n}: deduplicating against generations 0 and {cur}", self.name);
        let re = regex_escape(&self.gens.display().to_string());
        let mut hl = self.ns()?;
        hl.args(["hardlink", "-t", "-q", "--exclude-subtree"])
            .arg(format!("^{re}/[0-9]+(\\.tmp)?/(etc|var|root|home|tmp|run|proc|dev)$"))
            .arg("--exclude")
            .arg(format!("^{re}/[0-9]+(\\.tmp)?/cyber\\.(lock|conf|date)$"))
            .arg(self.gen_dir(0));
        if cur != 0 {
            hl.arg(self.gen_dir(cur));
        }
        if status(hl.arg(&new)).is_err() {
            log!("warning: deduplication failed (generation still valid)");
        }
        self.build_bins(&new)?;
        fs::rename(&new, self.gen_dir(n)).map_err(es)?;
        guard.ok = true;
        drop(guard);
        if let (true, Ok(a), Ok(b)) = (cur != 0, fs::read_to_string(self.gen_dir(cur).join("cyber.lock")), fs::read_to_string(self.gen_dir(n).join("cyber.lock"))) {
            self.print_changes(&lock_changes(&a, &b));
        }
        self.flip(n, true)?;
        self.write_live_conf(&conf)?;
        if self.env.auto_gc {
            self.gc_locked(self.env.keep)?;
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
        for b in &self.env.binds {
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
        self.flip(tgt, false)?;
        eprintln!("note: grabbit sync returns {} to what packages.yaml says; to stay here, change packages.yaml to match", self.name);
        Ok(())
    }

    /// Run a sync or update, then one line if it changed nothing, or the packages and their
    /// versions if it built a new current generation.
    pub fn report(&self, f: impl FnOnce() -> Res<()>) -> Res<()> {
        let before = self.current();
        let r = f();
        let Some(g) = self.current() else { return r };
        let lock = fs::read_to_string(self.gen_dir(g).join("cyber.lock")).unwrap_or_default();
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

    fn print_changes(&self, changes: &[(String, String, String)]) {
        let mine: BTreeSet<&str> = self.pkgs.iter().map(|p| self.pkg_name(p.kind().1)).collect();
        change_lines(&mine, changes, &self.name).iter().for_each(|l| eprintln!("{l}"));
    }

    pub fn list(&self) {
        let cur = self.current();
        println!("{}", ui::paint("1;4", format!("{:<4}  {:<16}  {:>8}", "GEN", "BUILT", "PACKAGES")));
        for g in self.gens() {
            let d = self.gen_dir(g);
            // cyber.date is `date -Is`: 2026-12-20T14:26:29-05:00 -> 2026-12-20 14:26
            let date = fs::read_to_string(d.join("cyber.date")).map_or(String::from("base image"), |s| s.trim().replacen('T', " ", 1).chars().take(16).collect());
            let pkgs = fs::read_to_string(d.join("cyber.lock")).map_or("-".into(), |s| s.lines().count().to_string());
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
        let (la, lb) = (fs::read_to_string(da.join("cyber.lock")), fs::read_to_string(db.join("cyber.lock")));
        let (Ok(la), Ok(lb)) = (la, lb) else { return Err("need two generations with lock files".into()) };
        if da.join("cyber.conf").exists() && db.join("cyber.conf").exists() {
            println!("config {a} -> {b}:");
            let d = output(
                Command::new("diff")
                    .args(["-u", "--label", &format!("gen {a}"), "--label", &format!("gen {b}")])
                    .arg(da.join("cyber.conf"))
                    .arg(db.join("cyber.conf")),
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

    /// Delete all but the newest `keep` generations (0 and current stay), their logs, image
    /// layers other than generation 0's, and cached packages no remaining generation uses.
    fn gc_locked(&self, keep: u32) -> Res<()> {
        let cur = self.current();
        let gens: Vec<u64> = self.gens().into_iter().filter(|g| *g > 0).collect();
        let doomed = gens.len().saturating_sub(keep as usize);
        for g in gens[..doomed].iter().filter(|g| Some(**g) != cur) {
            log!("{}: deleting generation {g}", self.name);
            self.ns_rm(&self.gen_dir(*g))?;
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
        let image = fs::read_to_string(self.home.join("image")).unwrap_or_default();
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
            for l in fs::read_to_string(self.gen_dir(g).join("cyber.lock")).unwrap_or_default().lines() {
                if let Some((p, v)) = l.split_once('\t') {
                    wanted.insert(match self.env.backend.as_str() {
                        "apt" => format!("{p}_{}_", v.replace(':', "%3a")),
                        "apk" => format!("{p}-{v}."),
                        _ => format!("{p}-{v}-"),
                    });
                }
            }
        }
        let unused: Vec<PathBuf> = crate::read_dir(&self.cache_dir())
            .into_iter()
            .filter(|f| {
                let name = f.file_name().unwrap().to_string_lossy();
                match self.env.backend.as_str() {
                    "apt" => name.ends_with(".deb") && !wanted.contains(&deb_prefix(&name)),
                    // name-version.hash.apk; the indexes (APKINDEX.*) live here too and are kept
                    "apk" => name.ends_with(".apk") && !wanted.iter().any(|w| name.starts_with(w.as_str())),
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
            _ => run(c.args(["pacman", "-Sp", "--needed", "--noconfirm", "--print-format", "Inst %n", "--"]).args(pkgs))?,
        };
        let new: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("Inst ")?.split_whitespace().next()).collect();
        new.iter().for_each(|p| println!("  {p}"));
        println!("{} new packages", new.len());
        Ok(())
    }

    /// Packages in this environment's repos whose name or description matches q, best first:
    /// (name, version, description). Reads the cached package lists; no network.
    pub fn search_pkgs(&self, q: &str) -> Res<Vec<(String, String, String)>> {
        let cur = self.current().ok_or(format!("not built yet (for search only: grabbit env {} bootstrap)", self.name))?;
        let d = self.gen_dir(cur);
        let mut c = self.runner(false, &d);
        self.share_dirs(&mut c);
        let mut hits: Vec<(String, String, String)> = match self.env.backend.as_str() {
            // "name - description"; versions below, for the few that are shown
            "apt" => output(c.args(["apt-cache", "search", "--", q]))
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
            // "repo/name version [installed]" then an indented description line
            _ => {
                let out = output(c.args(["pacman", "-Ss", "--", q]));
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
        hits.sort_by_key(|(n, _, d)| (crate::search::score(q, n, d), n.len(), n.clone()));
        hits.dedup_by(|a, b| a.0 == b.0); // apk -d lists every version it knows
        hits.truncate(crate::search::PER_SOURCE);
        if self.apt() && !hits.is_empty() {
            let mut c = self.runner(false, &d);
            self.share_dirs(&mut c);
            let names: Vec<&str> = hits.iter().map(|h| h.0.as_str()).collect();
            let pol = output(c.args(["apt-cache", "policy", "--"]).args(&names));
            let mut cand: BTreeMap<&str, &str> = BTreeMap::new();
            let mut cur_name = "";
            for l in pol.lines() {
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
        Ok(hits)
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
            _ => "cache/pacman",
        })
    }

    /// apk keeps its indexes beside the packages, in the cache dir.
    fn lists_dir(&self) -> PathBuf {
        self.home.join(match self.env.backend.as_str() {
            "apt" => "cache/lists",
            "apk" => "cache/apk",
            _ => "cache/pacman-sync",
        })
    }

    fn share_dirs(&self, c: &mut Command) {
        // bwrap can't bind a missing dir
        let _ = fs::create_dir_all(self.cache_dir()).and_then(|_| fs::create_dir_all(self.lists_dir()));
        c.env("GRABBIT_PKG_CACHE", self.cache_dir()).env("GRABBIT_PKG_LISTS", self.lists_dir());
        match self.env.backend.as_str() {
            "apk" => c.env("GRABBIT_CACHE_AT", "/var/cache/apk").env("GRABBIT_LISTS_AT", "/var/cache/apk"),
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
        let have = fs::read_to_string(self.home.join("image")).unwrap_or_default();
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
        let have = fs::read_to_string(self.home.join("image")).unwrap_or_default();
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
        if !self.gen_dir(0).exists() {
            return self.init_locked(false);
        }
        let conf = self.render();
        let built = |g: u64| fs::read_to_string(self.gen_dir(g).join("cyber.conf")).ok().map(|c| conf_body(&c));
        let want = Some(conf_body(&conf));
        if self.current().and_then(built) != want {
            // After a rollback, the newer generation still matches: go back to it, don't rebuild.
            let same = self.gens().into_iter().rev().find(|g| built(*g) == want);
            match same {
                Some(g) => self.flip(g, false)?,
                None => self.switch_locked(false, false)?,
            }
        }
        self.write_live_conf(&conf)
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

/// A config without its comment lines: rewording the header must not trigger a rebuild.
/// The config without comments and without `locales=()`: the host's locales come from
/// whatever shell runs sync (cron, ssh), so they never trigger a rebuild on their own. A
/// changed locale lands with the next build; until then the runner uses C.UTF-8.
fn conf_body(s: &str) -> String {
    let mut in_locales = false;
    s.lines()
        .filter(|l| {
            if *l == "locales=(" {
                in_locales = true;
            }
            let keep = !in_locales && !l.starts_with('#');
            if in_locales && *l == ")" {
                in_locales = false;
            }
            keep
        })
        .map(|l| format!("{l}\n"))
        .collect()
}

/// `name[:tag]` on Docker Hub -> (repository, tag); official images live in library/.
fn image_ref(image: &str) -> Res<(String, String)> {
    if image.contains('@') {
        return Err(format!("image={image}: digests are not supported, use name[:tag]"));
    }
    let first = image.split('/').next().unwrap_or("");
    if first != image && first.contains(['.', ':']) {
        return Err(format!("image={image}: only Docker Hub images are supported"));
    }
    let last = image.rsplit('/').next().unwrap_or(image);
    let (name, tag) = match last.split_once(':') {
        Some((_, t)) => (&image[..image.len() - t.len() - 1], t),
        None => (image, "latest"),
    };
    let repo = if name.contains('/') { name.to_string() } else { format!("library/{name}") };
    Ok((repo, tag.to_string()))
}

fn hub_token(repo: &str) -> Res<String> {
    let url = format!("https://auth.docker.io/token?service=registry.docker.io&scope=repository:{repo}:pull");
    let v = crate::json(&url).map_err(|e| format!("cannot reach Docker Hub: {e}"))?;
    crate::text(&v["token"], "Docker Hub token")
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
    let first = exec.split_whitespace().next()?.trim_matches('"');
    let cmd = first.rsplit('/').next()?.to_string();
    (!cmd.is_empty()).then_some(cmd)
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

/// Point each Exec (actions included) whose program is exported at `bin`/<cmd>, drop TryExec,
/// and resolve Icon with `icon`.
fn rewrite_desktop(text: &str, bin: &Path, exported: &BTreeSet<String>, icon: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    for l in text.lines() {
        if l.starts_with("TryExec=") {
            continue;
        }
        if let Some(exec) = l.strip_prefix("Exec=") {
            let cmd = desktop_cmd(&format!("[Desktop Entry]\n{l}")).filter(|c| exported.contains(c));
            if let Some(cmd) = cmd {
                let rest = exec.trim_start().split_once(char::is_whitespace).map_or("", |(_, r)| r);
                out += &format!("Exec={}{}{rest}\n", bin.join(cmd).display(), if rest.is_empty() { "" } else { " " });
                continue;
            }
        }
        if let Some(name) = l.strip_prefix("Icon=") {
            match icon(name.trim()) {
                Some(p) => out += &format!("Icon={p}\n"),
                None => out += &format!("{l}\n"),
            }
            continue;
        }
        out += &format!("{l}\n");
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

/// `/usr/bin/x`, `/sbin/x` ... -> `x`
fn pkg_name<'s>(backend: &str, spec: &'s str) -> &'s str {
    match backend {
        "apt" => spec.split(['=', '/']).next().unwrap_or(spec),
        "apk" => spec.split(['=', '<', '>', '~']).next().unwrap_or(spec),
        _ => spec.rsplit('/').next().unwrap_or(spec),
    }
}

/// apk's `name-1.2.3-r0` -> (`name`, `1.2.3-r0`): the version is the last two dash parts.
fn apk_split(nv: &str) -> Option<(&str, &str)> {
    let r = nv.rfind("-r").filter(|&i| nv[i + 2..].chars().all(|c| c.is_ascii_digit()) && i + 2 < nv.len())?;
    let v = nv[..r].rfind('-')?;
    Some((&nv[..v], &nv[v + 1..]))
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

/// One array from a config this module rendered (bash, one single-quoted item per line).
fn conf_array(conf: &str, name: &str) -> Res<Vec<String>> {
    let script = format!("{name}=(); . /dev/stdin; printf '%s\\0' \"${{{name}[@]}}\"");
    let out = run_with_input(Command::new("bash").args(["-c", &script]), Some(conf))?;
    Ok(out.split('\0').filter(|s| !s.is_empty()).map(String::from).collect())
}

fn regex_escape(s: &str) -> String {
    s.chars().map(|c| if r"[]\.*^$+?(){}|".contains(c) { format!("\\{c}") } else { c.to_string() }).collect()
}

/// Run with stdout and stderr on the terminal.
/// A host command as namespace root (your subuid range mapped), the way builds run.
fn ns_cmd(ids: Option<&Ids>) -> Res<Command> {
    let i = ids.ok_or("no usable /etc/subuid and /etc/subgid entries for you")?;
    let mut c = Command::new("unshare");
    c.arg("--user")
        .arg(format!("--map-users=0:{}:{}", i.su, i.uid))
        .arg(format!("--map-users={0}:{0}:1", i.uid))
        .arg(format!("--map-users={}:{}:{}", i.uid + 1, i.su + i.uid + 1, i.sc - i.uid - 1))
        .arg(format!("--map-groups=0:{}:{}", i.sg, i.gid))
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
    for line in std::io::BufReader::new(r).split(b'\n') {
        let line = String::from_utf8_lossy(&line.map_err(es)?).into_owned();
        writeln!(lf, "{line}").map_err(es)?;
        if summary_line(&line) {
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
    let st = child.wait().map_err(es)?;
    if st.success() {
        return Ok(());
    }
    for l in &tail {
        eprintln!("  {} {l}", ui::red("|"));
    }
    Err(format!("build failed ({st}); log: {}", log.display()))
}

/// Lines worth showing from an apt or pacman run: totals, warnings and errors.
fn summary_line(l: &str) -> bool {
    let l = l.trim_start();
    ["Need to get ", "Fetched ", "Total Download Size", "Total Installed Size", "E: ", "W: ", "error: "].iter().any(|p| l.starts_with(p))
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
else addgroup -g "$2" "$1"; fi   # busybox (Alpine)
u=$(getent passwd "$3" | cut -d: -f1)
if getent passwd "$1" >/dev/null; then :
elif [ -n "$u" ]; then usermod -l "$1" -d "$4" -g "$2" "$u"
elif command -v useradd >/dev/null; then useradd -u "$3" -g "$2" -M -d "$4" -s /bin/bash "$1"
else adduser -D -H -u "$3" -G "$1" -h "$4" -s /bin/sh "$1"; fi"##;

const CLONE: &str = r##"
set -e; s=$1 d=$2; mkdir "$d"; chmod --reference="$s" "$d"
shopt -s dotglob nullglob
for e in "$s"/*; do
  case ${e##*/} in cyber.*) ;; etc|var|root) cp -a "$e" "$d/" ;; *) cp -al "$e" "$d/" ;; esac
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
apt-get -y -o Dpkg::Options::=--force-confold install $want util-linux
apt-get -y -o Dpkg::Options::=--force-confold full-upgrade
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
pacman-key --list-keys >/dev/null 2>&1 || { pacman-key --init; pacman-key --populate; }
want=$(cat /root/.kbinbox/base.list /root/.kbinbox/packages | sort -u)
pacman -Syy --noconfirm
pacman -S --needed --noconfirm archlinux-keyring || true   # newer packager keys; -Suu fails loudly if it mattered
# The real package names behind groups and provides, so the install reasons below are right.
names=$(pacman -Spdd --noconfirm --print-format %n $want | sort -u)
[ -n "$names" ]
# -uu: a pinned (archive) mirror may be older than the image; follow it down.
pacman -Suu --needed --noconfirm $names util-linux
aur=$(cat /root/.kbinbox/aur 2>/dev/null || true)
[ -z "$aur" ] || aur_all $aur
# Exactly what is listed stays explicit; everything else is a dependency, and orphans go.
pacman -D --asdeps $(pacman -Qqe) >/dev/null
pacman -D --asexplicit $names $aur util-linux >/dev/null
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
  pkill -KILL -u aurbuild || true   # nothing a PKGBUILD started outlives the build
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

/// pacman's sandboxing options can't work as namespace root; a copy of the config drops them.
const INDEX_PACMAN: &str = r##"
set -euo pipefail
if [ -n "$SOURCES" ]; then
  while IFS= read -r s; do [ -z "$s" ] || echo "Server = $s"; done <<< "$SOURCES" > /etc/pacman.d/mirrorlist
fi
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
# Mount points for the host NVIDIA compute libraries (hashcat GPU); the runner binds them
# when the host has them. Empty placeholders are skipped by the OpenCL loader.
mkdir -p /usr/lib/kbinbox/nvidia
for f in libnvidia-opencl.so.1 libcuda.so.1 libnvidia-ptxjitcompiler.so.1 libnvidia-nvvm.so.4; do
  touch /usr/lib/kbinbox/nvidia/$f
done
if [ -d /etc/OpenCL/vendors ]; then
  echo /usr/lib/kbinbox/nvidia/libnvidia-opencl.so.1 > /etc/OpenCL/vendors/host-nvidia.icd
fi
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_refs() {
        let r = |s| image_ref(s).unwrap();
        assert_eq!(r("debian:trixie"), ("library/debian".into(), "trixie".into()));
        assert_eq!(r("kalilinux/kali-last-release"), ("kalilinux/kali-last-release".into(), "latest".into()));
        assert_eq!(r("ubuntu"), ("library/ubuntu".into(), "latest".into()));
        assert!(image_ref("ghcr.io/x/y:1").is_err());
        assert!(image_ref("x@sha256:00").is_err());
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
    }

    #[test]
    fn desktop_entries() {
        let text = "[Desktop Entry]\nType=Application\nName=Wireshark\nTryExec=wireshark\nExec=wireshark %f\nIcon=org.wireshark.Wireshark\n[Desktop Action x]\nExec=/usr/bin/other\n";
        assert_eq!(desktop_cmd(text).as_deref(), Some("wireshark"));
        assert_eq!(desktop_cmd("[Desktop Entry]\nType=Link\nExec=x\n"), None);
        assert_eq!(desktop_cmd("[Desktop Entry]\nExec=\"/usr/bin/ghidra\"\n").as_deref(), Some("ghidra"));
        let exported: BTreeSet<String> = ["wireshark".to_string()].into();
        let out = rewrite_desktop(text, Path::new("/b"), &exported, |i| Some(format!("/c/{i}.svg")));
        assert!(out.contains("Exec=/b/wireshark %f\n") && out.contains("Icon=/c/org.wireshark.Wireshark.svg\n"));
        assert!(!out.contains("TryExec") && out.contains("Exec=/usr/bin/other\n"));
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
    fn rendered_config_round_trips_through_bash() {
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
        assert_eq!(conf_array(&conf, "packages").unwrap(), ["nmap"]);
        assert_eq!(conf_array(&conf, "exports").unwrap(), ["certipy=certipy-ad", "nc"]);
        assert_eq!(conf_array(&conf, "smoke").unwrap(), ["python3 -c 'import impacket'", "nmap --version"]);
        assert_eq!(conf_array(&conf, "sources").unwrap(), ["deb http://x kali main"]);
    }
}
