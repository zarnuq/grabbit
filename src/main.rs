//! grabbit: declarative user-level package manager.
//! packages.yaml says what you want, grabbit.lock pins what you have, `sync` makes disk match.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

mod env_pkg;
mod help;
mod search;
mod tui;
mod ui;

type Res<T> = Result<T, String>;

const OK_MARK: &str = ".grabbit-ok";
/// Every pypi venv is built on the system python, never whatever python3 is first on PATH
/// (that may be grabbit's own libs venv, or a profile that gets garbage-collected).
const PYTHON: &str = "/usr/bin/python3";

/// A package is either a bare `src` string or a table with `src` plus overrides.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Pkg {
    /// github:owner/repo, npm:name, pypi:name, cargo:crate, or an https:// feed URL
    /// (set by grabbit from the section the entry is in)
    #[serde(default)]
    src: String,
    /// github: suffix of the release asset to use instead of guessing
    asset: Option<String>,
    /// feed: JSON pointer to the version; without it the feed body is the version
    version: Option<String>,
    /// feed: JSON pointer to the download URL, or a template using {version}
    url: Option<String>,
    /// feed: JSON pointer to a sha256/sha512 hex digest
    hash: Option<String>,
    /// github: build the source tarball with this shell command; install into $OUT
    build: Option<String>,
    /// command name -> path inside the install dir, instead of guessing;
    /// for an environment package, extra commands to put on PATH -> command inside it.
    /// A list ["a", "b"] means each name maps to itself.
    #[serde(default, deserialize_with = "bin_spec")]
    bin: Option<BTreeMap<String, String>>,
    /// environment package (testcmd): a command that must succeed in a new generation before it goes live
    testcmd: Option<String>,
    /// pypi: libraries installed together into this one venv, whose python goes on PATH
    libs: Option<Vec<String>>,
    /// github/feed: also link this path (~ allowed) to the install, for things that aren't
    /// commands (a Steam compatibility tool, a theme). Without `bin` nothing goes on PATH.
    dest: Option<String>,
}

fn bin_spec<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<BTreeMap<String, String>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Spec {
        Map(BTreeMap<String, String>),
        List(Vec<String>),
    }
    Ok(Some(match Spec::deserialize(d)? {
        Spec::Map(m) => m,
        Spec::List(l) => l.into_iter().map(|c| (c.clone(), c)).collect(),
    }))
}

impl Pkg {
    fn kind(&self) -> (&str, &str) {
        match self.src.starts_with("https://") {
            true => ("feed", &self.src),
            false => self.src.split_once(':').unwrap_or(("", &self.src)),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct Lock {
    version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hash: Option<String>,
    /// pypi libs: every resolved distribution, name==version
    #[serde(skip_serializing_if = "Option::is_none")]
    pins: Option<Vec<String>>,
    /// the dest link this version made, so a removed or moved dest is cleaned up
    #[serde(skip_serializing_if = "Option::is_none")]
    dest: Option<String>,
}

struct Paths {
    config: PathBuf,
    lock: PathBuf,
    store: PathBuf,
    /// the profile: every grabbit command, one PATH entry (store/bin)
    bin: PathBuf,
    /// where commands were linked before the profile ($XDG_BIN_HOME), cleaned of grabbit's links
    legacy_bin: PathBuf,
}

impl Paths {
    fn new() -> Res<Self> {
        let home = PathBuf::from(env::var_os("HOME").ok_or("HOME is not set")?);
        let xdg = |var: &str, default: &str| env::var_os(var).map_or(home.join(default), PathBuf::from);
        let cfg = xdg("XDG_CONFIG_HOME", ".config").join("grabbit");
        Ok(Paths {
            config: cfg.join("packages.yaml"),
            lock: cfg.join("grabbit.lock"),
            store: xdg("XDG_DATA_HOME", ".local/share").join("grabbit"),
            bin: xdg("XDG_DATA_HOME", ".local/share").join("grabbit/bin"),
            legacy_bin: xdg("XDG_BIN_HOME", ".local/bin"),
        })
    }

    fn dir(&self, name: &str, version: &str) -> PathBuf {
        self.store.join(name).join(version.replace('/', "_"))
    }
}

fn main() {
    if let Err(e) = cli() {
        eprintln!("{} {e}", ui::paint("1;31", "error:"));
        std::process::exit(1);
    }
}

fn cli() -> Res<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str);
    if let Some(code) = help_or_version(&args) {
        std::process::exit(code);
    }
    if !matches!(cmd, Some("sync" | "update" | "check" | "env" | "search" | "add")) {
        let what = cmd.unwrap_or_default();
        eprintln!("{}", help::error(&format!("unrecognized subcommand '{what}'"), "grabbit [OPTIONS] <COMMAND>"));
        std::process::exit(2);
    }
    let paths = Paths::new()?;
    let (pkgs, envs) = load_manifest(&paths.config)?;
    // Environment packages are built together per environment, not one by one.
    let (env_pkgs, plain): (BTreeMap<String, Pkg>, BTreeMap<String, Pkg>) =
        pkgs.into_iter().partition(|(_, p)| envs.contains_key(p.kind().0));
    let env_names: Vec<&str> = envs.keys().map(String::as_str).collect();
    let ctx = |name: &str| {
        let users = env_pkgs.values().filter(|p| p.kind().0 == name).collect();
        env_pkg::Ctx::new(name, &envs[name], users, &paths.store, env_pkg::install_runner(&paths.store)?)
    };
    if cmd == Some("search") {
        let tsv = args.iter().any(|a| a == "--plain");
        let words: Vec<&String> = args[1..].iter().filter(|a| *a != "--plain").collect();
        if let [bad, ..] = words.iter().filter(|a| a.starts_with('-')).collect::<Vec<_>>()[..] {
            return Err(help::usage_error(&format!("unexpected argument '{bad}'"), "grabbit search [OPTIONS] [QUERY]"));
        }
        let ctxs: Vec<env_pkg::Ctx> = envs.keys().filter_map(|e| ctx(e).ok()).collect();
        let listed: std::collections::BTreeSet<String> = pkgs_listed(&plain_pkgs_and_envs(&env_pkgs, &plain));
        let q = match words[..] {
            [] => return tui::run(&ctxs, &listed),
            [q] => q.as_str(),
            _ => return Err(help::usage_error("one query at a time", "grabbit search [OPTIONS] [QUERY]")),
        };
        let (only, q) = search::parse_query(q, &search::sources(&ctxs))?;
        let (hits, warn) = search::search(q, only, &ctxs);
        for w in warn {
            eprintln!("{} {w}", ui::yellow("warning:"));
        }
        search::print(&hits, &listed, tsv);
        return Ok(());
    }
    if cmd == Some("add") {
        let [spec] = &args[1..] else {
            return Err(help::usage_error("give one SOURCE:NAME, as grabbit search shows it", "grabbit add <SOURCE:NAME>"));
        };
        let (section, name) = spec.split_once(':').ok_or_else(|| help::usage_error(&format!("'{spec}' is not SOURCE:NAME"), "grabbit add <SOURCE:NAME>"))?;
        if section == "lib" {
            return add_lib(&paths, name, &plain_pkgs_and_envs(&env_pkgs, &plain));
        }
        let appimage = section == "appimage";
        if section == "flathub" && !flathub_id_ok(name) {
            return Err(help::usage_error(&format!("'{name}' is not a Flathub app id"), "grabbit add flathub:<APP.ID> (e.g. flathub:com.usebottles.bottles)"));
        }
        let repo_ok = name.split_once('/').is_some_and(|(o, r)| !o.is_empty() && !r.is_empty() && !r.contains('/'));
        if appimage && !(repo_ok && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))) {
            return Err(help::usage_error(&format!("'{name}' is not OWNER/REPO"), "grabbit add appimage:<OWNER/REPO>"));
        }
        let is_env = envs.contains_key(section);
        if !is_env && !SOURCES.contains(&section) {
            let all: Vec<&str> = SOURCES.iter().copied().chain(["lib"]).chain(envs.keys().map(String::as_str)).collect();
            return Err(format!("unknown source '{section}' [possible values: {}]", all.join(", ")));
        }
        if name.is_empty() || name.chars().any(|c| c.is_whitespace() || "\"'#:{}[],&*!|>%`".contains(c)) {
            return Err(format!("'{name}' is not a package name"));
        }
        if pkgs_listed(&plain_pkgs_and_envs(&env_pkgs, &plain)).contains(&spec.to_lowercase()) {
            return Err(format!("{spec} is already in packages.yaml"));
        }
        let text = fs::read_to_string(&paths.config).map_err(|e| format!("{}: {e}", paths.config.display()))?;
        let new = match appimage {
            true => {
                // the app's name, unless another entry (any section) has it
                let taken = |k: &str| env_pkgs.contains_key(k) || plain.contains_key(k);
                let key = [search::appimage_key(name), name.rsplit('/').next().unwrap_or(name).to_lowercase()]
                    .into_iter()
                    .find(|k| !taken(k))
                    .ok_or(format!("both names for {name} are taken in packages.yaml; add it by hand"))?;
                search::add_keyed_to_yaml(&text, "appimage", &key, name)?
            }
            false if section == "flathub" => {
                let taken = |k: &str| env_pkgs.contains_key(k) || plain.contains_key(k);
                let last = name.rsplit('.').next().unwrap_or(name).to_lowercase();
                let key = [last, name.to_lowercase().replace('.', "-")].into_iter().find(|k| !taken(k)).ok_or(format!("both names for {name} are taken in packages.yaml; add it by hand"))?;
                search::add_keyed_to_yaml(&text, "flathub", &key, name)?
            }
            false => search::add_to_yaml(&text, section, name, is_env)?,
        };
        let tmp = paths.config.with_extension("yaml.new");
        fs::write(&tmp, &new).map_err(|e| e.to_string())?;
        // the edited file must load, and the entry must be new
        let check = load_manifest(&tmp).and_then(|(p, _)| match p.len() > pkgs_count(&env_pkgs, &plain) {
            true => Ok(()),
            false => Err(format!("{spec} is already in packages.yaml")),
        });
        if let Err(e) = check {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        fs::rename(&tmp, &paths.config).map_err(|e| e.to_string())?;
        eprintln!("{}", ui::step(format!("added {spec} to {}", paths.config.display())));
        let me = env::current_exe().map_err(|e| e.to_string())?;
        let ok = Command::new(me).arg("sync").status().is_ok_and(|s| s.success());
        return if ok { Ok(()) } else { Err("sync failed; the entry stays in packages.yaml".into()) };
    }
    let mut lock: BTreeMap<String, Lock> = match fs::read_to_string(&paths.lock) {
        Ok(s) => toml::from_str(&s).map_err(|e| format!("{}: {e}", paths.lock.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(format!("{}: {e}", paths.lock.display())),
    };
    // Environments with no packages are left alone (and keep their generations).
    let used: Vec<&str> = envs.keys().map(String::as_str).filter(|e| env_pkgs.values().any(|p| p.kind().0 == *e)).collect();
    let mut failed = Vec::new();
    match cmd {
        Some("sync") => {
            if let Err(e) = sync(&paths, &plain, &mut lock, &[], &env_names) {
                failed.push(e);
            }
            for e in &used {
                if let Err(err) = ctx(e).and_then(|c| c.report(|| c.sync())) {
                    failed.push(format!("env {e}: {err}"));
                }
            }
        }
        Some("update") => {
            let (mut names, mut update_envs) = (Vec::new(), Vec::new());
            for n in &args[1..] {
                let in_env = env_pkgs.get(n).or_else(|| env_pkgs.iter().find(|(k, _)| k.split_once('/').is_some_and(|(_, p)| p == n)).map(|(_, p)| p));
                match (plain.contains_key(n), in_env, envs.contains_key(n)) {
                    (true, _, _) => names.push(n.as_str()),
                    (_, Some(p), _) => update_envs.push(p.kind().0),
                    (_, _, true) => update_envs.push(n.as_str()),
                    _ => return Err(format!("unknown package {n}")),
                }
            }
            if args.len() == 1 {
                names = plain.keys().map(String::as_str).collect();
                update_envs = used.clone();
            }
            update_envs.sort();
            update_envs.dedup();
            if let Err(e) = sync(&paths, &plain, &mut lock, &names, &env_names) {
                failed.push(e);
            }
            for e in update_envs {
                if let Err(err) = ctx(e).and_then(|c| c.report(|| c.update(false))) {
                    failed.push(format!("env {e}: {err}"));
                }
            }
        }
        Some("check") => {
            let notify = args.iter().any(|a| a == "--notify");
            let env_news: Vec<String> = used.iter().filter_map(|e| ctx(e).and_then(|c| c.check()).unwrap_or_else(|err| Some(format!("env {e}: {err}")))).collect();
            return check(&plain, &lock, notify, env_news);
        }
        _ => {
            let r = env_cmd(&args[1..], &ctx, &envs);
            refresh_profile(&paths, &env_names, &ctx)?;
            return r;
        }
    }
    refresh_profile(&paths, &env_names, &ctx)?;
    match failed.is_empty() {
        true => Ok(()),
        false => Err(failed.join("\ngrabbit: ")),
    }
}

/// Rebuild the profile (`store/bin`) and swap it in with one rename: the single tools' links
/// that sync keeps there, plus every environment's commands as links into `<env>/bin` (so an
/// environment's rollback still swaps its commands at once), plus grabbit-run. A single tool
/// wins a name over an environment; between environments the first by name wins. Also drops
/// the links grabbit used to make in $XDG_BIN_HOME.
fn refresh_profile<'a, F>(paths: &Paths, envs: &[&str], ctx: &F) -> Res<()>
where
    F: Fn(&str) -> Res<env_pkg::Ctx<'a>>,
{
    for lp in read_dir(&paths.legacy_bin) {
        let ours = fs::read_link(&lp).is_ok_and(|t| t.starts_with(&paths.store))
            || (lp.file_name().is_some_and(|n| n == "grabbit-run") && fs::read_to_string(&lp).is_ok_and(|t| t.contains("grabbit-run <cmd>")));
        if ours {
            let _ = fs::remove_file(&lp);
        }
    }
    let env_bins: Vec<(&str, PathBuf)> = envs.iter().filter_map(|e| ctx(e).ok().map(|c| (*e, c.bin_dir()))).collect();
    let in_env = |t: &Path| env_bins.iter().any(|(_, b)| t.starts_with(b));
    let mut want: BTreeMap<String, (PathBuf, String)> = BTreeMap::new();
    for lp in read_dir(&paths.bin) {
        if let Ok(t) = fs::read_link(&lp)
            && t.starts_with(&paths.store)
            && !in_env(&t)
            && t.exists()
        {
            want.insert(lp.file_name().unwrap().to_string_lossy().into_owned(), (t, "grabbit".into()));
        }
    }
    if !env_bins.is_empty() {
        want.insert("grabbit-run".into(), (paths.store.join(".grabbit-run"), "grabbit".into()));
    }
    for (e, bin) in &env_bins {
        let mut names: Vec<PathBuf> = read_dir(bin);
        names.sort();
        for lp in names {
            let n = lp.file_name().unwrap().to_string_lossy().into_owned();
            match want.get(&n) {
                Some((_, owner)) => eprintln!("{} {n}: {owner}'s wins over env {e}'s (run env {e}'s as {})", ui::yellow("warning:"), lp.display()),
                None => {
                    want.insert(n, (lp, format!("env {e}")));
                }
            }
        }
    }
    let new = paths.store.join("bin.new");
    let old = paths.store.join("bin.old");
    let _ = fs::remove_dir_all(&new);
    fs::create_dir_all(&new).map_err(|e| format!("{}: {e}", new.display()))?;
    for (n, (t, _)) in &want {
        symlink(t, new.join(n)).map_err(|e| format!("{n}: {e}"))?;
    }
    let _ = fs::remove_dir_all(&old);
    if paths.bin.is_dir() {
        fs::rename(&paths.bin, &old).map_err(|e| e.to_string())?;
    }
    fs::rename(&new, &paths.bin).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&old);
    Ok(())
}

/// `grabbit env <name> <cmd> [args]`
/// Answer `help`, `-h`/`--help` (anywhere), `-V`/`--version` and a bare `grabbit`; the exit
/// code, or None to carry on.
fn pkgs_count(a: &BTreeMap<String, Pkg>, b: &BTreeMap<String, Pkg>) -> usize {
    a.len() + b.len()
}

fn plain_pkgs_and_envs<'a>(a: &'a BTreeMap<String, Pkg>, b: &'a BTreeMap<String, Pkg>) -> Vec<&'a Pkg> {
    a.values().chain(b.values()).collect()
}

/// `section:id` for every listed package, the way search names its hits; a pypi lib counts
/// as `pypi:NAME` and `lib:NAME`.
fn pkgs_listed(pkgs: &[&Pkg]) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for p in pkgs {
        let (k, id) = p.kind();
        out.insert(format!("{k}:{}", id.to_lowercase()));
        for lib in p.libs.iter().flatten() {
            let n = search::py_norm(lib);
            out.extend([format!("pypi:{n}"), format!("lib:{n}")]);
        }
    }
    out
}

/// `grabbit add lib:NAME`: into the shared venv's libs list, then sync (which re-resolves it).
fn add_lib(paths: &Paths, name: &str, pkgs: &[&Pkg]) -> Res<()> {
    let usage = "grabbit add lib:<NAME>";
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        return Err(help::usage_error(&format!("'{name}' is not a Python package name"), usage));
    }
    let libs = || pkgs.iter().flat_map(|p| p.libs.iter().flatten()).map(|l| search::py_norm(l)).collect::<Vec<_>>();
    let before = libs();
    if before.contains(&search::py_norm(name)) {
        return Err(format!("{name} is already in the libs list"));
    }
    let text = fs::read_to_string(&paths.config).map_err(|e| format!("{}: {e}", paths.config.display()))?;
    let new = search::add_lib_to_yaml(&text, name)?;
    let tmp = paths.config.with_extension("yaml.new");
    fs::write(&tmp, &new).map_err(|e| e.to_string())?;
    let check = load_manifest(&tmp).and_then(|(p, _)| {
        let n = p.values().flat_map(|p| p.libs.iter().flatten()).count();
        if n == before.len() + 1 { Ok(()) } else { Err(format!("adding {name} didn't land in the libs list; packages.yaml left as it was")) }
    });
    if let Err(e) = check {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, &paths.config).map_err(|e| e.to_string())?;
    eprintln!("{}", ui::step(format!("added {name} to the pypi libs list in {}", paths.config.display())));
    let me = env::current_exe().map_err(|e| e.to_string())?;
    let ok = Command::new(me).arg("sync").status().is_ok_and(|s| s.success());
    if ok { Ok(()) } else { Err("sync failed; the lib stays in packages.yaml".into()) }
}

fn help_or_version(args: &[String]) -> Option<i32> {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    if a.is_empty() {
        eprint!("{}", help::render(&[], false)?);
        return Some(2);
    }
    if let ["-V" | "--version"] = a[..] {
        println!("grabbit {}", env!("CARGO_PKG_VERSION"));
        return Some(0);
    }
    let env_help = a[0] == "env" && (a.get(1) == Some(&"help") || a.get(2) == Some(&"help"));
    if a[0] != "help" && !env_help && !a.iter().any(|w| *w == "-h" || *w == "--help") {
        return None;
    }
    let words: Vec<&str> = a.iter().copied().enumerate().filter(|&(i, w)| !(w == "-h" || w == "--help" || (w == "help" && (i == 0 || env_help)))).map(|(_, w)| w).collect();
    // `env [NAME] [CMD]`: the environment name doesn't change the help.
    let path: Vec<&str> = match words[..] {
        [] => vec![],
        ["env", sub] if help::ENV.iter().any(|c| c.name == sub) => vec!["env", sub],
        ["env", _, sub, ..] => vec!["env", sub],
        ["env", ..] => vec!["env"],
        [top, ..] => vec![top],
    };
    match help::render(&path, true) {
        Some(text) => {
            print!("{text}");
            Some(0)
        }
        None => {
            eprintln!("{}", help::error(&format!("no help for '{}'", path.join(" ")), "grabbit help [COMMAND]..."));
            Some(2)
        }
    }
}

fn env_cmd<'a, F>(args: &[String], ctx: &F, envs: &BTreeMap<String, env_pkg::Env>) -> Res<()>
where
    F: Fn(&str) -> Res<env_pkg::Ctx<'a>>,
{
    let names: Vec<&str> = envs.keys().map(String::as_str).collect();
    if let Some(name) = args.first().filter(|n| !envs.contains_key(n.as_str())) {
        let msg = format!("unrecognized environment '{name}' [possible values: {}]", names.join(", "));
        return Err(help::usage_error(&msg, "grabbit env <NAME> <COMMAND>"));
    }
    let [name, cmd, rest @ ..] = args else {
        // Like clap with a missing subcommand: the help, on stderr, exit 2.
        eprint!("{}", help::env_page(&names, false));
        std::process::exit(2);
    };
    let bad = |what: &str| help::usage_error(what, &help::env_usage(cmd));
    let c = ctx(name)?;
    let opt = |flag: &str| match rest {
        [] => Ok(false),
        [f] if f == flag => Ok(true),
        [f, ..] => Err(bad(&format!("unexpected argument '{f}'"))),
    };
    let arg = |i: usize| rest.get(i).map(String::as_str);
    let most = match cmd.as_str() {
        "list" | "ls" => 0,
        "rollback" | "gc" => 1,
        "diff" => 2,
        _ => usize::MAX,
    };
    if rest.len() > most {
        return Err(bad(&format!("unexpected argument '{}'", rest[most])));
    }
    match cmd.as_str() {
        "init" => c.init(opt("--force")?),
        "bootstrap" => c.bootstrap(opt("--force")?),
        "switch" => match rest {
            [] => c.switch(false, false),
            flags if flags.iter().all(|f| f == "--incremental" || f == "--if-changed") => {
                c.switch(flags.iter().any(|f| f == "--incremental"), flags.iter().any(|f| f == "--if-changed"))
            }
            flags => Err(bad(&format!("unexpected argument '{}'", flags.iter().find(|f| *f != "--incremental" && *f != "--if-changed").unwrap()))),
        },
        "update" => c.update(opt("--incremental")?),
        "rollback" => c.rollback(arg(0)),
        "list" | "ls" => {
            c.list();
            Ok(())
        }
        "diff" => c.diff(arg(0), arg(1)),
        "gc" => c.gc(arg(0)),
        "plan" => c.plan(rest),
        "search" => match rest {
            [q] => c.search(q),
            [] => Err(bad("a command name is required")),
            [_, extra, ..] => Err(bad(&format!("unexpected argument '{extra}'"))),
        },
        _ => Err(help::usage_error(&format!("unrecognized subcommand '{cmd}'"), "grabbit env <NAME> <COMMAND>")),
    }
}

/// Sections that name a source; any other top-level section is an environment.
const SOURCES: &[&str] = &["github", "appimage", "flathub", "npm", "pypi", "cargo", "feed"];

fn load_manifest(path: &Path) -> Res<(BTreeMap<String, Pkg>, BTreeMap<String, env_pkg::Env>)> {
    use serde_norway::Value;
    let file = |e: String| format!("{}: {e}", path.display());
    let text = fs::read_to_string(path).map_err(|e| file(e.to_string()))?;
    let raw: BTreeMap<String, Value> = serde_norway::from_str::<Option<_>>(&text).map_err(|e| file(e.to_string()))?.unwrap_or_default();
    let section_map = |section: &str, v: Value| -> Res<BTreeMap<String, Value>> {
        match v {
            Value::Null => Ok(BTreeMap::new()),
            v => serde_norway::from_value(v).map_err(|e| file(format!("{section}: {e}"))),
        }
    };
    let mut pkgs = BTreeMap::new();
    let mut envs = BTreeMap::new();
    for (section, body) in raw {
        let mut entries = section_map(&section, body)?;
        if SOURCES.contains(&section.as_str()) {
            // `name:` or `name: id` or `name: { src: id, bin: ..., ... }`; feed src is an https:// URL.
            for (name, v) in entries {
                let at = |e: &str| file(format!("{section}.{name}: {e}"));
                let mut p = match v {
                    Value::Null => Pkg::default(),
                    Value::String(src) => Pkg { src, ..Default::default() },
                    m @ Value::Mapping(_) => serde_norway::from_value::<Pkg>(m).map_err(|e| at(&e.to_string()))?,
                    _ => return Err(at("use `name:`, `name: id` or `name: { ... }`")),
                };
                if p.testcmd.is_some() {
                    return Err(at("testcmd is only for environment packages"));
                }
                if p.libs.is_some() && section != "pypi" {
                    return Err(at("libs is only for pypi entries"));
                }
                if p.asset.is_some() && section != "github" && section != "appimage" {
                    return Err(at("asset is only for github and appimage entries"));
                }
                if p.build.is_some() && section != "github" {
                    return Err(at("build is only for github entries"));
                }
                if p.dest.is_some() && section != "github" && section != "feed" {
                    return Err(at("dest is only for github and feed entries"));
                }
                if let Some(d) = &p.dest {
                    expand_dest(d).map_err(|e| at(&e))?;
                }
                if section == "feed" {
                    if !p.src.starts_with("https://") {
                        return Err(at("a feed needs src: https://..."));
                    }
                } else {
                    if p.version.is_some() || p.url.is_some() || p.hash.is_some() {
                        return Err(at("version, url and hash are for feed entries"));
                    }
                    if p.src.contains(':') {
                        return Err(at(&format!("drop the prefix: the {section} section already says where it comes from")));
                    }
                    let id = if p.src.is_empty() { name.clone() } else { std::mem::take(&mut p.src) };
                    if section == "flathub" && !flathub_id_ok(&id) {
                        return Err(at(&format!("{id:?} is not a Flathub app id (like com.usebottles.bottles)")));
                    }
                    p.src = format!("{section}:{id}");
                }
                if name.starts_with('.') || name.contains('/') || ["bin", "bin.new", "bin.old"].contains(&name.as_str()) {
                    return Err(at("this name is taken by grabbit's own store layout"));
                }
                if pkgs.insert(name.clone(), p).is_some() {
                    return Err(at("listed in two sections"));
                }
            }
            continue;
        }
        // An environment: its settings, plus `packages:` with `pkg:` or `pkg: { testcmd, bin }`.
        let at = |e: &str| file(format!("{section}: {e}"));
        // The same rule as raw mode's helper (is_box_name in raw/src/main.rs).
        let plain = !section.starts_with('-') && section.len() <= 64 && section.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
        if env_pkg::RESERVED.contains(&section.as_str()) || !plain {
            return Err(at("pick another name (up to 64 letters, digits, - and _, not starting with -; not a source kind)"));
        }
        let mut packages = section_map(&format!("{section}.packages"), entries.remove("packages").unwrap_or(Value::Null))?;
        let module = match entries.remove("module") {
            None => env_pkg::module(&section),
            Some(Value::String(m)) if m == "none" => None,
            Some(Value::String(m)) => Some(env_pkg::module(&m).ok_or_else(|| {
                at(&format!("no module {m} (modules: {}, or none)", env_pkg::MODULES.iter().map(|m| m.name).collect::<Vec<_>>().join(", ")))
            })?),
            Some(_) => return Err(at("module: a module name, or none")),
        };
        // the module's defaults fill in whatever the section doesn't say
        if let Some(m) = module {
            let defaults: BTreeMap<String, Value> = serde_norway::from_str(m.settings).map_err(|e| at(&format!("module {}: {e}", m.name)))?;
            for (k, v) in defaults {
                entries.entry(k).or_insert(v);
            }
            for p in m.packages {
                packages.entry(p.to_string()).or_insert(Value::Null);
            }
        }
        let env: env_pkg::Env = serde_norway::to_value(&entries)
            .and_then(serde_norway::from_value)
            .map_err(|e| at(&format!("{e} (sources are {}; anything else is an environment)", SOURCES.join(", "))))?;
        for (pkg, v) in packages {
            let at = |e: &str| file(format!("{section}.packages.{pkg}: {e}"));
            let p = match v {
                Value::Null => Pkg::default(),
                m @ Value::Mapping(_) => serde_norway::from_value::<Pkg>(m).map_err(|e| at(&e.to_string()))?,
                _ => return Err(at(&format!("use `{pkg}:` or `{pkg}: {{ testcmd: ..., bin: [...] }}`"))),
            };
            if !p.src.is_empty() || p.libs.is_some() || p.dest.is_some() || p.asset.is_some() || p.version.is_some() || p.url.is_some() || p.hash.is_some() || p.build.is_some() {
                return Err(at("an environment package takes bin and testcmd only"));
            }
            pkgs.insert(format!("{section}/{pkg}"), Pkg { src: format!("{section}:{pkg}"), ..p });
        }
        envs.insert(section, env);
    }
    Ok((pkgs, envs))
}

/// `envs`: environment names, whose store dirs prune must leave alone.
fn sync(paths: &Paths, pkgs: &BTreeMap<String, Pkg>, lock: &mut BTreeMap<String, Lock>, refresh: &[&str], envs: &[&str]) -> Res<()> {
    let mut failed = Vec::new();
    let mut linked = Vec::new();
    let mut owner: BTreeMap<String, &str> = BTreeMap::new();
    let mut clashes = Vec::new();
    // Grouped by source, so the output reads as one list per package manager.
    let mut groups: BTreeMap<&str, Vec<(&String, &Pkg)>> = BTreeMap::new();
    for (name, pkg) in pkgs {
        groups.entry(pkg.kind().0).or_default().push((name, pkg));
    }
    let width = pkgs.keys().map(|n| n.chars().count()).max().unwrap_or(0);
    for (kind, group) in groups {
        let mut out = ui::Group::new(kind, format!("({})", group.len()), width);
        for (name, pkg) in group {
            match sync_one(paths, name, pkg, lock, refresh.contains(&name.as_str()), &mut out) {
                Ok(bins) => {
                    // packages link in this order, so a later one takes the command over
                    for b in &bins {
                        if let Some(prev) = owner.insert(b.clone(), name.as_str()) {
                            clashes.push(format!("{b}: {name}'s wins over {prev}'s (rename one with bin: {{ NEW: path }})"));
                        }
                    }
                    linked.extend(bins)
                }
                Err(e) => {
                    out.line(ui::pkg_line(name, width, ui::Change::Failed(&e)), true);
                    failed.push(name.as_str());
                    // keep whatever the old version still links
                    if let Some(l) = lock.get(name.as_str()) {
                        let bins = bins(name, pkg, &paths.dir(name, &l.version)).unwrap_or_default();
                        linked.extend(bins.into_iter().map(|(b, _)| b));
                    }
                }
            }
            save_lock(paths, lock)?;
        }
        out.finish();
    }
    for c in clashes {
        eprintln!("{} {c}", ui::yellow("warning:"));
    }
    for (_, l) in lock.iter().filter(|(name, _)| !pkgs.contains_key(*name)) {
        if let Some(d) = &l.dest {
            unlink_dest(paths, Path::new(d));
        }
    }
    lock.retain(|name, _| pkgs.contains_key(name));
    save_lock(paths, lock)?;
    prune(paths, pkgs, lock, &linked, envs);
    match failed.is_empty() {
        true => Ok(()),
        false => Err(format!("failed: {}", failed.join(", "))),
    }
}

/// Install and link one package; return the command names it links.
/// The lock entry only changes once the new version is in place,
/// so a failed update leaves the old version installed and linked.
fn sync_one(paths: &Paths, name: &str, pkg: &Pkg, lock: &mut BTreeMap<String, Lock>, refresh: bool, out: &mut ui::Group) -> Res<Vec<String>> {
    let old = lock.get(name);
    // a libs venv's version starts with its list's hash: an edited list re-resolves
    let edited = libs_hash(pkg)?.is_some_and(|h| old.is_some_and(|o| !o.version.starts_with(&h)));
    // a flathub entry pointed at another app id: its lock's commit is the old app's
    let edited = edited || matches!((pkg.kind(), old), (("flathub", id), Some(o)) if o.url.as_deref() != Some(id));
    let mut want = match old {
        Some(o) if !refresh && !edited => o.clone(),
        _ => match (resolve(pkg)?, old) {
            (new, Some(o)) if new.version == o.version => o.clone(),
            (new, _) => new,
        },
    };
    let v = &want.version;
    if v.is_empty() || v == "." || v == ".." || v.len() > 100 || v.contains(char::is_whitespace) {
        return Err(format!("refusing odd version {v:?}"));
    }
    let dir = paths.dir(name, v);
    let (change, changed) = match old.map(|o| o.version.as_str()) {
        None => (ui::Change::New(v), true),
        Some(o) if o != v => (ui::Change::Up(o, v), true),
        Some(_) => (ui::Change::Same(v), false),
    };
    // Printed before the download, so a slow one shows what it is waiting on.
    out.line(ui::pkg_line(name, out.width, change), changed);
    // a Flathub app lives in flatpak's installation, so it's re-pinned every sync (a hand
    // `flatpak update` or uninstall is undone)
    if !dir.join(OK_MARK).exists() || pkg.kind().0 == "flathub" {
        install(pkg, &mut want, &dir)?;
    }
    let bins = bins(name, pkg, &dir)?;
    link(paths, &bins)?;
    if dir.join(APPIMAGE_RUN).exists() {
        export_appimage_desktop(paths, name, &dir)?;
    }
    if let Ok(id) = fs::read_to_string(dir.join(FLATPAK_ID)) {
        export_flatpak_desktop(paths, name, &id)?;
    }
    if let Some(d) = &pkg.dest {
        let d = expand_dest(d)?;
        link_dest(paths, &d, &dir)?;
        want.dest = Some(d.display().to_string());
    } else {
        want.dest = None;
    }
    if let Some(old) = old.and_then(|o| o.dest.as_deref()).filter(|o| Some(*o) != want.dest.as_deref()) {
        unlink_dest(paths, Path::new(old)); // dest moved or dropped
    }
    lock.insert(name.to_string(), want);
    Ok(bins.into_iter().map(|(b, _)| b).collect())
}

fn check(pkgs: &BTreeMap<String, Pkg>, lock: &BTreeMap<String, Lock>, notify: bool, env_news: Vec<String>) -> Res<()> {
    let env_count = env_news.len();
    let mut updates = env_news;
    for (name, pkg) in pkgs {
        match resolve(pkg) {
            Ok(new) => {
                let cur = lock.get(name).map_or("not installed", |l| l.version.as_str());
                if cur != new.version {
                    updates.push(format!("{name}: {cur} -> {}", new.version));
                    let width = pkgs.keys().map(|n| n.chars().count()).max().unwrap_or(0);
                    println!("{}", ui::pkg_line(name, width, ui::Change::Up(cur, &new.version)));
                }
            }
            Err(e) => eprintln!("{}", ui::pkg_line(name, 0, ui::Change::Failed(&e))),
        }
    }
    for n in &updates[..updates.len().min(env_count)] {
        println!("  {} {n}", ui::yellow("↑"));
    }
    if updates.is_empty() {
        println!("{}", ui::green("✓ everything up to date"));
        return Ok(());
    }
    let body = updates.join("\n");
    if notify {
        let title = format!("{} grabbit update(s)", updates.len());
        run(Command::new("notify-send").args(["-a", "grabbit", &title, &body]))?;
    }
    Ok(())
}

/// Ask upstream for its newest version.
fn resolve(p: &Pkg) -> Res<Lock> {
    let lock = |version, url, hash| Ok(Lock { version, url, hash, pins: None, dest: None });
    if let (Some(libs), Some(h)) = (&p.libs, libs_hash(p)?) {
        let pins = resolve_libs(libs)?;
        let version = format!("{h}-{}", &sha256(&pins.join("\n"))?[..8]);
        return Ok(Lock { version, url: None, hash: None, pins: Some(pins), dest: None });
    }
    match p.kind() {
        // appimage: a GitHub release's AppImage
        (kind @ ("github" | "appimage"), repo) => {
            let rel = json(&format!("https://api.github.com/repos/{repo}/releases/latest"))?;
            let tag = text(&rel["tag_name"], "release tag")?;
            if p.build.is_some() {
                let url = format!("https://github.com/{repo}/archive/refs/tags/{tag}.tar.gz");
                return lock(tag, Some(url), None);
            }
            let assets = rel["assets"].as_array().map_or(&[][..], Vec::as_slice);
            let asset = match &p.asset {
                Some(want) => assets.iter().find(|a| a["name"].as_str().is_some_and(|n| n.ends_with(want.as_str()))),
                None if kind == "appimage" => pick_appimage(assets),
                None => pick_asset(assets, repo.rsplit('/').next().unwrap_or(repo)),
            };
            let asset = asset.ok_or(format!("{tag} has no linux {} asset; set `asset`", env::consts::ARCH))?;
            let url = text(&asset["browser_download_url"], "asset url")?;
            lock(tag, Some(url), asset["digest"].as_str().map(String::from))
        }
        // flathub: the remote's current commit; the version shown is the app's own plus the commit
        ("flathub", id) => {
            flathub_remote()?;
            let info = run(Command::new("flatpak").env("LC_ALL", "C").args(["remote-info", "--user", "flathub", id]))?;
            let field = |k: &str| info.lines().find_map(|l| l.trim().strip_prefix(k)?.strip_prefix(':').map(|v| v.trim().to_string()));
            let commit = field("Commit").filter(|c| c.len() >= 12 && c.chars().all(|c| c.is_ascii_hexdigit())).ok_or("flatpak remote-info shows no commit")?;
            let version = match field("Version").map(|v| v.replace(char::is_whitespace, "_")) {
                Some(v) if !v.is_empty() => format!("{v}-{}", &commit[..10]),
                _ => commit[..12].to_string(),
            };
            lock(version, Some(id.to_string()), Some(commit))
        }
        ("npm", name) => {
            let v = json(&format!("https://registry.npmjs.org/{name}/latest"))?;
            lock(text(&v["version"], "npm version")?, None, None)
        }
        ("pypi", name) => {
            let v = json(&format!("https://pypi.org/pypi/{name}/json"))?;
            lock(text(&v["info"]["version"], "pypi version")?, None, None)
        }
        ("cargo", name) => {
            let v = json(&format!("https://crates.io/api/v1/crates/{name}"))?;
            let c = &v["crate"];
            let version = text(&c["max_stable_version"], "crate version").or_else(|_| text(&c["max_version"], "crate version"))?;
            lock(version, None, None)
        }
        ("feed", url) => {
            let body = curl(url)?;
            let doc: Option<Value> = serde_json::from_str(&body).ok();
            let field = |ptr: &str| -> Res<String> {
                let v = doc.as_ref().and_then(|d| d.pointer(ptr)).ok_or(format!("{url} has no {ptr}"))?;
                Ok(v.as_str().map_or_else(|| v.to_string(), String::from))
            };
            let version = match &p.version {
                Some(ptr) => field(ptr)?,
                None => body.trim().to_string(),
            };
            let url = match p.url.as_deref().ok_or("feed source needs `url`")? {
                ptr if ptr.starts_with('/') => field(ptr)?,
                template => template.replace("{version}", &version),
            };
            let hash = match p.hash.as_deref().map(field).transpose()? {
                Some(h) if h.contains(':') => Some(h),
                Some(h) if h.len() == 128 => Some(format!("sha512:{h}")),
                Some(h) => Some(format!("sha256:{h}")),
                None => None,
            };
            lock(version, Some(url), hash)
        }
        _ => Err(format!("unknown src {:?}; use github:, appimage:, flathub:, npm:, pypi:, cargo: or an https:// feed", p.src)),
    }
}

/// Short hash of a libs entry's list, or None for anything else.
fn libs_hash(p: &Pkg) -> Res<Option<String>> {
    let Some(libs) = &p.libs else { return Ok(None) };
    let mut sorted: Vec<_> = libs.iter().map(|l| l.trim().to_lowercase()).collect();
    sorted.sort();
    Ok(Some(sha256(&sorted.join("\n"))?[..8].to_string()))
}

fn sha256(s: &str) -> Res<String> {
    let out = run_with_input(&mut Command::new("sha256sum"), Some(s))?;
    Ok(out.split_whitespace().next().unwrap_or_default().to_string())
}

/// Let pip resolve the whole list together (a dry run in a throwaway venv); return name==version for each.
fn resolve_libs(libs: &[String]) -> Res<Vec<String>> {
    let tmp = env::temp_dir().join(format!("grabbit-resolve-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    let result = (|| {
        run(Command::new(PYTHON).args(["-m", "venv", "--without-scm-ignore-files"]).arg(&tmp))?;
        let args = ["install", "-q", "--disable-pip-version-check", "--dry-run", "--ignore-installed", "--report", "-"];
        let report: Value = serde_json::from_str(&run(Command::new(tmp.join("bin/pip")).args(args).args(libs))?)
            .map_err(|e| format!("pip report: {e}"))?;
        let mut pins = Vec::new();
        for i in report["install"].as_array().ok_or("pip report has no install list")? {
            let m = &i["metadata"];
            pins.push(format!("{}=={}", text(&m["name"], "pip name")?, text(&m["version"], "pip version")?));
        }
        pins.sort_by_key(|p| p.to_lowercase());
        Ok(pins)
    })();
    let _ = fs::remove_dir_all(&tmp);
    result
}

// Release-asset guessing. Tokens are what's left of a name after splitting on - _ .
const ARCHES: &[&[&str]] = &[
    &["x64", "amd64"],
    &["aarch64", "arm64"],
    &["x86", "i386", "i686", "386"],
    &["arm", "armv6", "armv7", "armhf"],
    &["riscv64", "ppc64le", "s390x", "loong64", "mips", "mips64"],
];
const OTHER_OS: &[&str] = &[
    "darwin", "macos", "mac", "osx", "apple", "windows", "win", "win32", "win64", "freebsd", "netbsd", "openbsd",
    "android", "ios",
];
const ARCHIVES: &[&str] = &[".tar.gz", ".tgz", ".tar.xz", ".tar.zst", ".tar.bz2", ".zip"];
const SKIP_EXT: &[&str] = &[
    ".sha256", ".sha512", ".sig", ".sigstore", ".asc", ".pem", ".sbom", ".json", ".yml", ".yaml", ".txt", ".deb",
    ".rpm", ".apk", ".whl", ".msi", ".exe", ".dmg", ".pkg", ".zst", ".gz", ".xz", ".bz2",
];
const NOISE: &[&str] = &["linux", "unknown", "gnu", "musl", "static", "pc", "tar", "tgz", "zip", "gz", "xz", "zst", "bz2"];

/// Pick the release asset for this OS/arch/libc: fewest unexplained name tokens wins,
/// so `codex-x86_64-unknown-linux-musl.tar.gz` beats `codex-npm-linux-x64-0.1.tgz`.
fn pick_asset<'a>(assets: &'a [Value], repo: &str) -> Option<&'a Value> {
    let mine = match env::consts::ARCH {
        "x86_64" => ARCHES[0],
        "aarch64" => ARCHES[1],
        _ => &[],
    };
    let musl_system = fs::read_dir("/lib").into_iter().flatten().flatten().any(|e| e.file_name().to_string_lossy().starts_with("ld-musl-"));
    let is_version = |t: &str| t.trim_start_matches('v').starts_with(|c: char| c.is_ascii_digit());
    assets
        .iter()
        .filter_map(|a| {
            let name = a["name"].as_str()?.to_lowercase();
            if !ARCHIVES.iter().any(|e| name.ends_with(e)) && SKIP_EXT.iter().any(|e| name.ends_with(e)) {
                return None;
            }
            let norm = name.replace("x86_64", "x64").replace("x86-64", "x64");
            let toks: Vec<&str> = norm.split(['-', '_', '.']).filter(|t| !t.is_empty()).collect();
            let has = |set: &[&str]| toks.iter().any(|t| set.contains(t));
            let musl = toks.contains(&"musl");
            let foreign_arch = ARCHES.iter().any(|set| *set != mine && has(set));
            if !toks.contains(&"linux") || has(OTHER_OS) || foreign_arch || (musl_system && !musl) {
                return None;
            }
            let unexplained = toks.iter().filter(|t| !NOISE.contains(t) && !mine.contains(t) && **t != repo && !is_version(t)).count();
            // glibc system: prefer glibc builds (musl ones may be dynamically linked to musl)
            Some(((unexplained, !has(mine), musl != musl_system, name.len()), a))
        })
        .min_by_key(|(score, _)| *score)
        .map(|(_, a)| a)
}

/// The release's AppImage for this arch: one naming the arch, else one naming no arch.
fn pick_appimage(assets: &[Value]) -> Option<&Value> {
    let mine = match env::consts::ARCH {
        "x86_64" => ARCHES[0],
        "aarch64" => ARCHES[1],
        _ => &[],
    };
    assets
        .iter()
        .filter_map(|a| {
            let name = a["name"].as_str()?.to_lowercase();
            let toks: Vec<String> = name.strip_suffix(".appimage")?.replace("x86_64", "x64").replace("x86-64", "x64").split(['-', '_', '.']).map(String::from).collect();
            let has = |set: &[&str]| toks.iter().any(|t| set.contains(&t.as_str()));
            (!ARCHES.iter().any(|set| *set != mine && has(set))).then_some(((!has(mine), name.len()), a))
        })
        .min_by_key(|(k, _)| *k)
        .map(|(_, a)| a)
}

/// Commands a package provides: (link name, file). Explicit `bin` wins; otherwise
/// npm/pypi/cargo expose their bin/ dir, and archives link the executable named after the package.
fn bins(name: &str, p: &Pkg, dir: &Path) -> Res<Vec<(String, PathBuf)>> {
    if let Some(b) = &p.bin {
        return Ok(b.iter().map(|(cmd, rel)| (cmd.clone(), dir.join(rel))).collect());
    }
    if p.dest.is_some() {
        return Ok(vec![]); // installed for its dest, not for commands
    }
    for launcher in [APPIMAGE_RUN, FLATPAK_RUN] {
        if dir.join(launcher).exists() {
            return Ok(vec![(name.to_string(), dir.join(launcher))]);
        }
    }
    let (kind, pkg) = p.kind();
    if let Some(libs) = &p.libs {
        // the interpreter (through shims: a symlinked venv python doesn't find its venv), pip, and the libs' own scripts
        let mut out: Vec<_> = ["python", "python3"].iter().map(|c| (c.to_string(), dir.join("shims").join(c))).collect();
        out.extend(["pip", "pip3"].iter().map(|c| (c.to_string(), dir.join("bin").join(c))));
        for lib in libs {
            out.extend(pypi_scripts(lib, dir).into_iter().map(|s| (s.clone(), dir.join("bin").join(s))));
        }
        return Ok(out);
    }
    if matches!(kind, "npm" | "pypi" | "cargo") {
        // a venv's bin/ also holds every dependency's scripts; keep only the package's own
        let own = (kind == "pypi").then(|| pypi_scripts(pkg, dir));
        let found: Vec<_> = read_dir(&dir.join("bin"))
            .into_iter()
            .filter_map(|f| Some((f.file_name()?.to_str()?.to_string(), f)))
            .filter(|(cmd, _)| own.as_ref().is_none_or(|own| own.contains(cmd)))
            .collect();
        return match found.is_empty() {
            true => Err(format!("no commands in {}/bin", dir.display())),
            false => Ok(found),
        };
    }
    let mut exes = Vec::new();
    executables(dir, &mut exes);
    let named = |f: &&PathBuf| f.file_name().and_then(|n| n.to_str()).is_some_and(|n| n == name || n.starts_with(&format!("{name}-")));
    let in_bin = |f: &PathBuf| f.parent().is_some_and(|d| d.ends_with("bin"));
    let exact = |f: &PathBuf| f.file_name().is_some_and(|n| n == name);
    let best = exes.iter().filter(named).min_by_key(|f| (!exact(f), !in_bin(f), f.components().count()));
    let pick = best.or(if exes.len() == 1 { exes.first() } else { None });
    let file = pick.ok_or(format!("can't tell which file to run; set bin = {{ {name} = \"path/in/package\" }}"))?;
    Ok(vec![(name.to_string(), file.clone())])
}

/// Script names a pip package installed into bin/, from its dist-info RECORD.
fn pypi_scripts(pkg: &str, venv: &Path) -> Vec<String> {
    let norm = |s: &str| s.to_lowercase().replace(['-', '.'], "_");
    let site_dirs = read_dir(&venv.join("lib")).into_iter().map(|py| py.join("site-packages"));
    let dist_info = site_dirs.flat_map(|d| read_dir(&d)).find(|d| {
        let n = d.file_name().unwrap_or_default().to_string_lossy();
        n.ends_with(".dist-info") && n.split_once('-').is_some_and(|(project, _)| norm(project) == norm(pkg))
    });
    let record = dist_info.and_then(|d| fs::read_to_string(d.join("RECORD")).ok()).unwrap_or_default();
    record
        .lines()
        .filter_map(|l| l.split(',').next()?.strip_prefix("../../../bin/").map(String::from))
        .filter(|s| !s.contains('/')) // bin/__pycache__/*.pyc of .py scripts
        .collect()
}

fn executables(dir: &Path, out: &mut Vec<PathBuf>) {
    for p in read_dir(dir) {
        let Ok(m) = fs::symlink_metadata(&p) else { continue };
        if m.is_dir() {
            executables(&p, out);
        } else if m.is_file() && m.permissions().mode() & 0o111 != 0 {
            out.push(p);
        }
    }
}

/// Install one locked package into `dir`. Fills in `lock.hash` on first download.
/// (A flathub lock's `url` is the app id and `hash` its commit.)
fn install(p: &Pkg, lock: &mut Lock, dir: &Path) -> Res<()> {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let v = lock.version.clone();
    match p.kind() {
        ("npm", name) => {
            let args = ["install", "-g", "--no-fund", "--no-audit", "--loglevel=error", "--prefix"];
            run(Command::new("npm").args(args).arg(dir).arg(format!("{name}@{v}")))?;
        }
        ("pypi", name) => {
            // zq: the venv pins today's system python; after a python slot change, delete the store dir and re-sync.
            run(Command::new(PYTHON).args(["-m", "venv"]).arg(dir))?;
            let pip = dir.join("bin/pip");
            let quiet = ["install", "-q", "--disable-pip-version-check"];
            match &lock.pins {
                // exactly the resolved set, nothing re-resolved at install time
                Some(pins) => run(Command::new(pip).args(quiet).arg("--no-deps").args(pins))?,
                None => run(Command::new(pip).args(quiet).arg(format!("{name}=={v}")))?,
            };
            if p.libs.is_some() {
                let shims = dir.join("shims");
                fs::create_dir_all(&shims).map_err(|e| e.to_string())?;
                for cmd in ["python", "python3"] {
                    let f = shims.join(cmd);
                    let body = format!("#!/bin/sh\nexec '{}' \"$@\"\n", dir.join("bin").join(cmd).display());
                    fs::write(&f, body).and_then(|_| fs::set_permissions(&f, fs::Permissions::from_mode(0o755))).map_err(|e| e.to_string())?;
                }
            }
        }
        ("flathub", id) => {
            flathub_remote()?;
            let commit = lock.hash.clone().ok_or("lock entry has no commit")?;
            let have = Command::new("flatpak").args(["info", "--user", "--show-commit", id]).output().ok().filter(|o| o.status.success());
            let have = have.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
            if have.is_none() {
                run(Command::new("flatpak").args(["install", "--user", "-y", "--noninteractive", "flathub", id]))?;
            }
            // to the locked commit: an update or a rollback (a no-op when it's already there)
            if have.as_deref() != Some(commit.as_str()) {
                let now = run(Command::new("flatpak").args(["info", "--user", "--show-commit", id]))?;
                if now != commit {
                    let up = ["update", "--user", "-y", "--noninteractive", &format!("--commit={commit}"), id];
                    run(Command::new("flatpak").args(up)).map_err(|e| format!("{e} (moving to commit {commit}; Flathub may not keep it)"))?;
                }
            }
            fs::write(dir.join(FLATPAK_ID), id).map_err(|e| e.to_string())?;
            let f = dir.join(FLATPAK_RUN);
            let body = format!("#!/bin/sh\nexec flatpak run {id} \"$@\"\n");
            fs::write(&f, body).and_then(|_| fs::set_permissions(&f, fs::Permissions::from_mode(0o755))).map_err(|e| e.to_string())?;
        }
        ("cargo", name) => {
            run(Command::new("cargo").args(["install", "--locked", "--quiet", "--version", &v, "--root"]).arg(dir).arg(name))?;
        }
        _ => {
            let url = lock.url.clone().ok_or("lock entry has no url")?;
            let file_name = url.rsplit('/').next().and_then(|s| s.split('?').next()).unwrap_or("download");
            let parent = dir.parent().unwrap();
            let file = parent.join(format!(".dl-{file_name}"));
            run(Command::new("curl").args(["-fL", "--progress-bar", "-A", "grabbit", "-o"]).arg(&file).arg(&url))?;
            let got = verify(&file, lock.hash.as_deref())?;
            lock.hash.get_or_insert(got);
            match &p.build {
                Some(build) => {
                    let src = parent.join(".src");
                    let _ = fs::remove_dir_all(&src);
                    extract(&file, &src, file_name, true)?;
                    run(Command::new("sh").args(["-c", build]).current_dir(&src).env("OUT", dir))?;
                    let _ = fs::remove_dir_all(&src);
                }
                None => extract(&file, dir, file_name, false)?,
            }
            let _ = fs::remove_file(&file);
        }
    }
    fs::write(dir.join(OK_MARK), "").map_err(|e| e.to_string())
}

/// Check `file` against `expected` ("sha256:<hex>" or "sha512:<hex>").
/// With no expectation, return the file's sha256 so the lock can pin it.
fn verify(file: &Path, expected: Option<&str>) -> Res<String> {
    let (algo, want) = match expected {
        Some(h) => h.split_once(':').ok_or(format!("bad hash {h}"))?,
        None => ("sha256", ""),
    };
    if algo != "sha256" && algo != "sha512" {
        return Err(format!("unsupported hash {algo}"));
    }
    let out = run(Command::new(format!("{algo}sum")).arg(file))?;
    let got = out.split_whitespace().next().unwrap_or_default().to_lowercase();
    if !want.is_empty() && got != want.to_lowercase() {
        return Err(format!("checksum mismatch: want {algo}:{want}, got {algo}:{got}"));
    }
    Ok(format!("{algo}:{got}"))
}

/// A Flathub app's launcher (`flatpak run ID`) and the file naming its id, for prune.
const FLATPAK_RUN: &str = "flatpak-run";
const FLATPAK_ID: &str = "flatpak-id";

fn flathub_id_ok(id: &str) -> bool {
    let part = |p: &str| p.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') && p.chars().all(|c| c.is_ascii_alphanumeric() || "_-".contains(c));
    id.split('.').count() >= 3 && id.split('.').all(part)
}

/// The user installation's flathub remote, added once.
fn flathub_remote() -> Res<()> {
    let add = ["remote-add", "--user", "--if-not-exists", "flathub", "https://dl.flathub.org/repo/flathub.flatpakrepo"];
    run(Command::new("flatpak").args(add)).map(|_| ()).map_err(|e| match e.contains("No such file") {
        true => "flatpak is not installed (install it with your distro's package manager)".into(),
        false => e,
    })
}

/// An unpacked AppImage's launcher, and where it unpacks.
const APPIMAGE_RUN: &str = "appimage-run";
const APPIMAGE_ROOT: &str = "squashfs-root";

/// Unpack archives into `into`; an AppImage unpacks itself; anything else is treated as a
/// bare executable.
fn extract(file: &Path, into: &Path, name: &str, strip: bool) -> Res<()> {
    fs::create_dir_all(into).map_err(|e| e.to_string())?;
    if name.ends_with(".zip") {
        run(Command::new("unzip").arg("-q").arg(file).arg("-d").arg(into))?;
    } else if name.ends_with(".tar") || ARCHIVES.iter().any(|e| name.ends_with(e)) {
        let mut tar = Command::new("tar");
        tar.arg("-xf").arg(file).arg("-C").arg(into);
        if strip {
            tar.arg("--strip-components=1");
        }
        run(&mut tar)?;
    } else if name.to_lowercase().ends_with(".appimage") {
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        // the AppImage's own runtime unpacks it, without mounting, so no FUSE is needed
        run(Command::new(file).arg("--appimage-extract").current_dir(into).stdout(std::process::Stdio::null()))?;
        let root = into.join(APPIMAGE_ROOT);
        if !root.join("AppRun").exists() {
            return Err(format!("{name}: no AppRun after --appimage-extract"));
        }
        // a launcher, not a link to AppRun: script AppRuns find their files from $0
        let f = into.join(APPIMAGE_RUN);
        let body = format!("#!/bin/sh\nexport APPDIR='{0}'\nexec '{0}/AppRun' \"$@\"\n", root.display());
        fs::write(&f, body).and_then(|_| fs::set_permissions(&f, fs::Permissions::from_mode(0o755))).map_err(|e| e.to_string())?;
    } else {
        let dest = into.join(name);
        fs::rename(file, &dest).map_err(|e| e.to_string())?;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Point each bin link at its file. Never replaces a file grabbit doesn't own.
fn link(paths: &Paths, bins: &[(String, PathBuf)]) -> Res<()> {
    fs::create_dir_all(&paths.bin).map_err(|e| e.to_string())?;
    for (cmd, target) in bins {
        if cmd.contains('/') {
            return Err(format!("bad bin name {cmd}"));
        }
        if !target.exists() {
            return Err(format!("{} not found", target.display()));
        }
        let lp = paths.bin.join(cmd);
        match fs::read_link(&lp) {
            Ok(cur) if cur == *target => continue,
            Ok(cur) if cur.starts_with(&paths.store) => {}
            Err(_) if fs::symlink_metadata(&lp).is_err() => {}
            _ => {
                eprintln!("{} skipping {}: exists and is not managed by grabbit", ui::yellow("warning:"), lp.display());
                continue;
            }
        }
        let tmp = paths.bin.join(format!(".{cmd}.grabbit"));
        let _ = fs::remove_file(&tmp);
        symlink(target, &tmp).and_then(|_| fs::rename(&tmp, &lp)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// `~/x` or `$HOME/x` -> absolute path; anything else must already be absolute.
fn expand_dest(d: &str) -> Res<PathBuf> {
    let home = env::var("HOME").map_err(|_| "HOME is not set")?;
    let p = match d.strip_prefix("~/").or_else(|| d.strip_prefix("$HOME/")) {
        Some(rest) => Path::new(&home).join(rest),
        None => PathBuf::from(d),
    };
    match p.is_absolute() && !p.components().any(|c| c == std::path::Component::ParentDir) {
        true => Ok(p),
        false => Err(format!("dest must be an absolute path or start with ~/, not {d:?}")),
    }
}

/// Point `dest` at the install: at its one top-level directory when it has exactly one (how
/// most tarballs unpack), else at the install dir. Never replaces anything grabbit didn't make.
fn link_dest(paths: &Paths, dest: &Path, dir: &Path) -> Res<()> {
    let entries: Vec<_> = read_dir(dir).into_iter().filter(|e| !e.file_name().is_some_and(|n| n == OK_MARK)).collect();
    let target = match entries.as_slice() {
        [one] if one.is_dir() => one.clone(),
        _ => dir.to_path_buf(),
    };
    match fs::read_link(dest) {
        Ok(cur) if cur == target => return Ok(()),
        Ok(cur) if cur.starts_with(&paths.store) => {}
        Err(_) if fs::symlink_metadata(dest).is_err() => {}
        _ => return Err(format!("dest {} exists and is not grabbit's link; move it away", dest.display())),
    }
    let parent = dest.parent().ok_or("dest has no parent")?;
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let tmp = parent.join(format!(".{}.grabbit", dest.file_name().unwrap_or_default().to_string_lossy()));
    let _ = fs::remove_file(&tmp);
    symlink(&target, &tmp).and_then(|_| fs::rename(&tmp, dest)).map_err(|e| format!("{}: {e}", dest.display()))
}

fn unlink_dest(paths: &Paths, dest: &Path) {
    if fs::read_link(dest).is_ok_and(|t| t.starts_with(&paths.store)) {
        let _ = fs::remove_file(dest);
        eprintln!("{}", ui::pkg_line(&dest.display().to_string(), 0, ui::Change::Gone));
    }
}

/// Delete store entries that aren't the locked version, and grabbit links nothing wants.
fn prune(paths: &Paths, pkgs: &BTreeMap<String, Pkg>, lock: &BTreeMap<String, Lock>, linked: &[String], envs: &[&str]) {
    let mut header = false;
    for pkg_dir in read_dir(&paths.store) {
        let name = pkg_dir.file_name().unwrap().to_string_lossy().into_owned();
        if envs.contains(&name.as_str()) || name.starts_with('.') || ["bin", "bin.new", "bin.old"].contains(&name.as_str()) {
            continue; // an environment's generations, the profile, the runner
        }
        if !pkgs.contains_key(&name) {
            if !std::mem::replace(&mut header, true) {
                eprintln!("{}", ui::section("removed", "(no longer in packages.yaml)"));
            }
            eprintln!("{}", ui::pkg_line(&name, 0, ui::Change::Gone));
            // a removed environment's section: its files are owned by your subordinate ids
            let is_env = pkg_dir.join("gens").is_dir() || pkg_dir.join("live.conf").exists();
            if is_env {
                let prefix = format!("grabbit-{name}-");
                for f in read_dir(&applications(paths)) {
                    if f.file_name().is_some_and(|n| n.to_string_lossy().starts_with(&prefix)) {
                        let _ = fs::remove_file(&f);
                    }
                }
            }
            if read_dir(&pkg_dir).iter().any(|d| !forget_flatpak(d, pkgs)) {
                continue; // kept, so the next sync retries the uninstall
            }
            let gone = match is_env {
                true => env_pkg::remove_env_dir(&pkg_dir),
                false => fs::remove_dir_all(&pkg_dir).map_err(|e| e.to_string()),
            };
            if let Err(e) = gone {
                eprintln!("{} {}: {e}", ui::yellow("warning:"), pkg_dir.display());
            }
            continue;
        }
        let keep = lock.get(&name).map(|l| paths.dir(&name, &l.version));
        for entry in read_dir(&pkg_dir).into_iter().filter(|e| Some(e) != keep.as_ref()) {
            if !forget_flatpak(&entry, pkgs) {
                continue; // an entry whose app id changed: the old app's uninstall failed
            }
            let _ = fs::remove_dir_all(&entry).or_else(|_| fs::remove_file(&entry));
        }
    }
    // AppImage and Flathub menu entries whose package is gone or is something else now
    for f in read_dir(&applications(paths)) {
        let n = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let Some(pkg) = n.strip_prefix("grabbit-app-").and_then(|r| r.strip_suffix(".desktop")) else { continue };
        let keep = lock.get(pkg).is_some_and(|l| [APPIMAGE_RUN, FLATPAK_RUN].iter().any(|f| paths.dir(pkg, &l.version).join(f).exists()));
        if !pkgs.contains_key(pkg) || !keep {
            let _ = fs::remove_file(&f);
        }
    }
    for lp in read_dir(&paths.bin) {
        let Ok(target) = fs::read_link(&lp) else { continue };
        let cmd = lp.file_name().unwrap().to_string_lossy().into_owned();
        let env_link = envs.iter().any(|e| target.starts_with(paths.store.join(e)));
        if target.starts_with(&paths.store) && !env_link && (!target.exists() || !linked.contains(&cmd)) {
            let _ = fs::remove_file(&lp);
        }
    }
}

/// Uninstall the Flathub app a store dir installed (and runtimes nothing needs any more),
/// unless an entry still lists its id. False when the uninstall failed: keep the dir.
fn forget_flatpak(dir: &Path, pkgs: &BTreeMap<String, Pkg>) -> bool {
    let Ok(id) = fs::read_to_string(dir.join(FLATPAK_ID)) else { return true };
    if !flathub_id_ok(&id) || pkgs.values().any(|p| p.src == format!("flathub:{id}")) {
        return true;
    }
    let installed = Command::new("flatpak").args(["info", "--user", &id]).output().is_ok_and(|o| o.status.success());
    let un = |extra: &[&str]| run(Command::new("flatpak").args(["uninstall", "--user", "-y", "--noninteractive"]).args(extra));
    match installed.then(|| un(&[&id]).and_then(|_| un(&["--unused"]))) {
        Some(Err(e)) => {
            eprintln!("{} flatpak uninstall {id}: {e}", ui::yellow("warning:"));
            false
        }
        _ => true,
    }
}

fn applications(paths: &Paths) -> PathBuf {
    paths.store.parent().unwrap_or(&paths.store).join("applications")
}

/// The AppImage's own .desktop, as applications/grabbit-app-<name>.desktop: Exec runs the
/// command on PATH, Icon is the bundled icon's path, TryExec is dropped.
fn export_appimage_desktop(paths: &Paths, name: &str, dir: &Path) -> Res<()> {
    let root = dir.join(APPIMAGE_ROOT);
    let Some(src) = read_dir(&root).into_iter().find(|f| f.extension().is_some_and(|e| e == "desktop")) else { return Ok(()) };
    let text = fs::read_to_string(&src).map_err(|e| e.to_string())?;
    let icon = |n: &str| {
        let n = n.trim();
        ["png", "svg", "xpm"].iter().map(|e| root.join(format!("{n}.{e}"))).chain([root.join(".DirIcon")]).find(|f| f.exists())
    };
    let bin = paths.bin.join(name);
    let out: Vec<String> = text
        .lines()
        .filter(|l| !l.starts_with("TryExec="))
        .map(|l| match l.split_once('=') {
            Some(("Exec", v)) => {
                let args = v.trim().split_once(' ').map_or("", |(_, a)| a);
                format!("Exec={} {args}", bin.display()).trim_end().to_string()
            }
            Some(("Icon", v)) => icon(v).map_or(l.to_string(), |f| format!("Icon={}", f.display())),
            _ => l.to_string(),
        })
        .collect();
    let apps = applications(paths);
    fs::create_dir_all(&apps).map_err(|e| e.to_string())?;
    fs::write(apps.join(format!("grabbit-app-{name}.desktop")), out.join("\n") + "\n").map_err(|e| e.to_string())
}

/// The app's exported .desktop, as applications/grabbit-app-<name>.desktop (flatpak's own
/// export dir isn't in XDG_DATA_DIRS here): Exec stays flatpak's, Icon becomes the largest
/// exported icon's path.
fn export_flatpak_desktop(paths: &Paths, name: &str, id: &str) -> Res<()> {
    let user = env::var_os("FLATPAK_USER_DIR").map_or_else(|| paths.store.parent().unwrap_or(&paths.store).join("flatpak"), PathBuf::from);
    let share = user.join("exports/share");
    let Ok(text) = fs::read_to_string(share.join(format!("applications/{id}.desktop"))) else { return Ok(()) };
    let hicolor = share.join("icons/hicolor");
    let size = |d: &PathBuf| match d.file_name().unwrap_or_default().to_string_lossy().split_once('x') {
        _ if d.ends_with("scalable") => u32::MAX,
        Some((w, _)) => w.parse().unwrap_or(0),
        None => 0,
    };
    let icon = |n: &str| {
        let mut dirs = read_dir(&hicolor);
        dirs.sort_by_key(|d| std::cmp::Reverse(size(d)));
        dirs.iter().flat_map(|d| ["svg", "png"].map(|e| d.join(format!("apps/{}.{e}", n.trim())))).find(|f| f.exists())
    };
    let out: Vec<String> = text
        .lines()
        .map(|l| match l.split_once('=') {
            Some(("Icon", v)) => icon(v).map_or(l.to_string(), |f| format!("Icon={}", f.display())),
            _ => l.to_string(),
        })
        .collect();
    let apps = applications(paths);
    fs::create_dir_all(&apps).map_err(|e| e.to_string())?;
    fs::write(apps.join(format!("grabbit-app-{name}.desktop")), out.join("\n") + "\n").map_err(|e| e.to_string())
}

fn read_dir(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect()
}

fn save_lock(paths: &Paths, lock: &BTreeMap<String, Lock>) -> Res<()> {
    let body = toml::to_string(lock).map_err(|e| e.to_string())?;
    let tmp = paths.lock.with_extension("lock.tmp");
    fs::write(&tmp, format!("# Written by grabbit. `grabbit update` bumps versions.\n\n{body}"))
        .and_then(|_| fs::rename(&tmp, &paths.lock))
        .map_err(|e| format!("{}: {e}", paths.lock.display()))
}

fn curl(url: &str) -> Res<String> {
    let mut cmd = Command::new("curl");
    cmd.args(["-fsSL", "-A", "grabbit", url]);
    match env::var("GITHUB_TOKEN") {
        // The token goes in on stdin so it never shows up in the process list.
        Ok(t) if url.starts_with("https://api.github.com/") => {
            run_with_input(cmd.args(["-H", "@-"]), Some(&format!("Authorization: Bearer {t}\n")))
        }
        _ => run(&mut cmd),
    }
}

fn json(url: &str) -> Res<Value> {
    serde_json::from_str(&curl(url)?).map_err(|e| format!("{url}: {e}"))
}

fn text(v: &Value, what: &str) -> Res<String> {
    v.as_str().map(String::from).ok_or(format!("upstream response has no {what}"))
}

fn run(cmd: &mut Command) -> Res<String> {
    run_with_input(cmd, None)
}

/// Run a command with stderr passed through; return its trimmed stdout.
fn run_with_input(cmd: &mut Command, input: Option<&str>) -> Res<String> {
    let prog = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("{prog}: {e}"))?;
    if let Some(s) = input {
        child.stdin.take().unwrap().write_all(s.as_bytes()).map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("{prog} exited with {}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_pins_and_rejects() {
        let f = env::temp_dir().join(format!("grabbit-test-{}", std::process::id()));
        fs::write(&f, "hello\n").unwrap();
        let pinned = verify(&f, None).unwrap();
        assert_eq!(pinned, "sha256:5891b5b522d5df086d0ff0b110fbd9d21bb4fc7163af34d08286a2e846f6be03");
        assert!(verify(&f, Some(&pinned)).is_ok());
        assert!(verify(&f, Some("sha256:00")).is_err());
        assert!(verify(&f, Some("md5:00")).is_err());
        fs::remove_file(f).unwrap();
    }

    #[test]
    fn modules_fill_in_sections() {
        let f = env::temp_dir().join(format!("grabbit-modules-{}.yaml", std::process::id()));
        fs::write(&f, "arch:\n  packages:\n    jq:\nbox:\n  module: kali\n  packages:\n    nmap:\nkali:\n  module: none\n  image: x/y\n  packages:\n    a:\n").unwrap();
        let (pkgs, envs) = load_manifest(&f).unwrap();
        assert_eq!(envs["arch"].backend_image(), ("pacman", "archlinux:base"));
        assert_eq!(envs["kali"].backend_image(), ("apt", "x/y"));
        assert!(pkgs.contains_key("arch/jq") && pkgs.contains_key("box/kali-menu") && pkgs.contains_key("box/nmap"));
        assert!(!pkgs.contains_key("kali/kali-menu"));
        fs::write(&f, "debian:\n  image: debian:trixie\n  sources: []\n  packages:\n    jq:\n").unwrap();
        let (_, envs) = load_manifest(&f).unwrap();
        assert_eq!(envs["debian"].backend_image(), ("apt", "debian:trixie"));
        fs::write(&f, "x:\n  module: nope\n").unwrap();
        assert!(load_manifest(&f).is_err_and(|e| e.contains("no module nope")));
        let _ = fs::remove_file(&f);
    }

    #[test]
    fn flathub_ids() {
        assert!(flathub_id_ok("com.usebottles.bottles") && flathub_id_ok("app.zen_browser.zen"));
        assert!(!flathub_id_ok("bottles") && !flathub_id_ok("a..b") && !flathub_id_ok("a.b/c.d") && !flathub_id_ok("a.b.c;rm") && !flathub_id_ok("-a.b.c"));
    }

    #[test]
    fn picks_plain_linux_asset() {
        let assets = |names: &[&str]| names.iter().map(|n| serde_json::json!({ "name": n })).collect::<Vec<_>>();
        let pick = |names: &[&str], repo| pick_asset(&assets(names), repo).map(|a| a["name"].as_str().unwrap().to_string());
        let codex = [
            "codex-aarch64-unknown-linux-musl.tar.gz",
            "codex-npm-linux-x64-0.171.0.tgz",
            "codex-package-x86_64-unknown-linux-musl.tar.gz",
            "codex-x86_64-unknown-linux-musl.sigstore",
            "codex-x86_64-unknown-linux-musl.zst",
            "codex-x86_64-unknown-linux-musl.tar.gz",
            "codex-x86_64-apple-darwin.tar.gz",
        ];
        assert_eq!(pick(&codex, "codex").as_deref(), Some("codex-x86_64-unknown-linux-musl.tar.gz"));
        let opencode = [
            "opencode-desktop-linux-x86_64.AppImage",
            "opencode-linux-x64-baseline.tar.gz",
            "opencode-linux-x64-musl.tar.gz",
            "opencode-linux-x64.tar.gz",
            "opencode-linux-arm64.tar.gz",
        ];
        assert_eq!(pick(&opencode, "opencode").as_deref(), Some("opencode-linux-x64.tar.gz"));
        assert_eq!(pick(&["tool-darwin-amd64.zip"], "tool"), None);
    }
}
