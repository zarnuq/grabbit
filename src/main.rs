//! grabbit: declarative user-level package manager.
//! packages.yaml says what you want, grabbit.lock pins what you have, `sync` makes disk match.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, fs};

mod doctor;
mod env_pkg;
mod help;
mod history;
mod list;
mod needs;
mod preview;
mod search;
mod tools;
mod tui;
mod ui;
mod why;
mod x;

use needs::musl_system;

type Res<T> = Result<T, String>;

const OK_MARK: &str = ".grabbit-ok";
/// What a pypi venv is built on unless its entry sets `python:`; never whatever python3 is first
/// on PATH (that may be grabbit's own libs venv).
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
    /// pypi: the Python version its venv is made with ("3.12"), which grabbit fetches
    #[serde(default, deserialize_with = "python_spec")]
    python: Option<String>,
    /// github/feed: also link this path (~ allowed) to the install, for things that aren't
    /// commands (a Steam compatibility tool, a theme). Without `bin` nothing goes on PATH.
    dest: Option<String>,
    /// `true`: keep the locked version (update skips it); `"1.2"`: newest version in 1.2.x
    #[serde(default, deserialize_with = "hold_spec")]
    hold: Option<Hold>,
    /// download sources: also check the download's signature before unpacking it:
    /// `attestation` (GitHub artifact attestation, through `gh`), `attestation:OWNER/REPO` for a
    /// feed, or `minisign:PUBLIC_KEY` (the `<url>.minisig` beside it)
    verify: Option<String>,
    /// forge entries with `build`: build this branch, tag or commit instead of the latest
    /// release; the lock pins the commit, `update` moves to the ref's newest
    r#ref: Option<String>,
    /// the toolchain (a key, `node@24`) it installs and runs with; set by `tools::fill_in`
    #[serde(skip)]
    runtime: Option<String>,
    /// pypi: the uv that installs it (a key, `uv@latest`)
    #[serde(skip)]
    uv: Option<String>,
    /// a toolchain's commands on PATH
    #[serde(skip)]
    names: tools::Names,
}

/// The top-level `options:` section: grabbit-wide settings; the switches are off by default.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Options {
    /// link shell completions shipped in release archives into <store>/share
    #[serde(default)]
    completions: bool,
    /// link man pages shipped in release archives into <store>/share/man
    #[serde(default)]
    manpages: bool,
    /// how many generations of the plain packages to keep, the current one included
    #[serde(default)]
    keep: Option<std::num::NonZeroUsize>,
}

/// `options: keep:`, or the default. The manifest was loaded before, so its options are valid.
fn history_keep(paths: &Paths) -> usize {
    read_options(&paths.config).ok().and_then(|o| o.keep).unwrap_or(history::KEEP).get()
}

fn read_options(path: &Path) -> Res<Options> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let raw: BTreeMap<String, serde_norway::Value> = serde_norway::from_str::<Option<_>>(&text).map_err(|e| e.to_string())?.unwrap_or_default();
    match raw.get("options") {
        None | Some(serde_norway::Value::Null) => Ok(Options::default()),
        Some(v) => serde_norway::from_value(v.clone()).map_err(|e| format!("{}: options: {e}", path.display())),
    }
}

#[derive(Clone, PartialEq, Debug)]
enum Hold {
    Keep,
    Prefix(String),
}

fn hold_spec<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Hold>, D::Error> {
    use serde::de::Error;
    match serde_norway::Value::deserialize(d)? {
        serde_norway::Value::Bool(true) => Ok(Some(Hold::Keep)),
        serde_norway::Value::Bool(false) => Ok(None),
        serde_norway::Value::String(p) if hold_prefix(&p).is_some() => Ok(hold_prefix(&p).map(|p| Hold::Prefix(p.into()))),
        // `hold: 1.10` would be the float 1.1
        serde_norway::Value::Number(n) => Err(D::Error::custom(format!("quote the version: hold: \"{n}\""))),
        _ => Err(D::Error::custom("hold is true, or a version prefix like \"1.2\"")),
    }
}

fn python_spec<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    use serde::de::Error;
    match serde_norway::Value::deserialize(d)? {
        serde_norway::Value::String(v) if tools::version_ok("python", &v) => Ok(Some(v)),
        // `python: 3.10` would be the float 3.1
        serde_norway::Value::Number(n) => Err(D::Error::custom(format!("put the python version in quotes (YAML reads this one as the number {n})"))),
        _ => Err(D::Error::custom("python is a version like \"3.12\"")),
    }
}

/// A version prefix as `hold:` and NAME@VERSION take it, without its leading v.
fn hold_prefix(p: &str) -> Option<&str> {
    let v = p.trim_start_matches('v');
    (!v.is_empty() && p.len() <= 50 && p.chars().all(|c| c.is_ascii_alphanumeric() || "._-+".contains(c))).then_some(v)
}

/// `v` is `prefix` or starts with it at a component boundary (`1.2` takes 1.2, 1.2.7, 1.2-rc1).
fn hold_matches(prefix: &str, v: &str) -> bool {
    let v = v.trim_start_matches('v');
    v.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '-', '+']))
}

/// Order versions as numbers part by part (1.10 after 1.9), text parts as text.
/// A number that ends a text part counts as one too (r10 after r9, rc10 after rc9).
fn version_key(v: &str) -> Vec<(u64, String)> {
    v.trim_start_matches('v').split(['.', '-', '+', '_']).map(|p| match p.parse::<u64>() {
        Ok(n) => (n, String::new()),
        Err(_) => {
            let text = p.trim_end_matches(|c: char| c.is_ascii_digit());
            (0, format!("{text}{:0>20}", &p[text.len()..]))
        }
    }).collect()
}

/// The newest of `versions` the hold prefix takes; versions with letters (betas, rcs) only
/// when the prefix has them too.
fn newest_held<'a>(prefix: &str, versions: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let pre = prefix.contains(|c: char| c.is_ascii_alphabetic());
    // zq: "has a letter" stands in for "pre-release" across every registry; a stable version
    // with letters (1.2.0-linux) is skipped unless the prefix names it.
    versions.into_iter()
        .filter(|v| hold_matches(prefix, v) && (pre || !v.trim_start_matches('v').contains(|c: char| c.is_ascii_alphabetic())))
        .max_by_key(|v| version_key(v))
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

#[derive(Serialize, Deserialize, Clone, Default)]
struct Lock {
    version: String,
    /// Hash of the install inputs in packages.yaml.
    #[serde(skip_serializing_if = "Option::is_none")]
    spec: Option<String>,
    /// Different artifacts can share an upstream version. Legacy installs use the version as their directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    artifact: Option<String>,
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
    /// the packages.yaml section it was listed in, so a removal shows under it
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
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

    fn installed_dir(&self, name: &str, lock: &Lock) -> PathBuf {
        self.dir(name, lock.artifact.as_deref().unwrap_or(&lock.version))
    }

    fn write_guard(&self) -> Res<fs::File> {
        fs::create_dir_all(&self.store).map_err(|e| e.to_string())?;
        let path = self.store.join(".lock");
        let file = fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path).map_err(|e| e.to_string())?;
        file.try_lock().map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(file)
    }
}

/// `grabbit list | head -1`: println! panics once head has left. That is no error of ours, so
/// it ends without the report.
fn quiet_on_closed_pipe() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let closed = |m: &String| m.starts_with("failed printing to stdout") && m.contains("Broken pipe");
        if !info.payload().downcast_ref().is_some_and(closed) {
            report(info);
        }
    }));
}

fn main() {
    quiet_on_closed_pipe();
    if let Err(e) = cli() {
        eprintln!("{} {e}", ui::paint("1;31", "error:"));
        std::process::exit(1);
    }
}

fn cli() -> Res<()> {
    let raw_args: Vec<_> = env::args_os().skip(1).collect();
    // `x`: everything after the package goes to its command, unparsed (even --help)
    if raw_args.first().is_some_and(|a| a == "x") {
        if raw_args.len() == 1 || (raw_args.len() == 2 && (raw_args[1] == "-h" || raw_args[1] == "--help")) {
            print!("{}", help::render(&["x"], true).unwrap_or_default());
            return Ok(());
        }
        return x::cli(&raw_args[1..]);
    }
    let (options, run_args) = match raw_args.as_slice() {
        [env, _, run, separator, command @ ..] if env == "env" && run == "run" && separator == "--" => (&raw_args[..3], Some(command)),
        _ => (raw_args.as_slice(), None),
    };
    let args: Vec<String> = options.iter().map(|s| s.to_str().map(String::from).ok_or("command options must be UTF-8")).collect::<Result<_, _>>()?;
    let cmd = args.first().map(String::as_str);
    if run_args.is_none() && let Some(code) = help_or_version(&args) {
        std::process::exit(code);
    }
    if !matches!(cmd, Some("sync" | "update" | "check" | "env" | "search" | "add" | "remove" | "list" | "info" | "doctor" | "why" | "versions" | "history" | "rollback")) {
        let what = cmd.unwrap_or_default();
        eprintln!("{}", help::error(&format!("unrecognized subcommand '{what}'"), "grabbit [OPTIONS] <COMMAND>"));
        std::process::exit(2);
    }
    let paths = Paths::new()?;
    let dry_run = cmd == Some("sync") && args.len() == 2 && args[1] == "--dry-run";
    if cmd == Some("sync") && !dry_run && args.len() != 1 {
        let bad = args[1..].iter().find(|&arg| arg != "--dry-run").unwrap_or(&args[1]);
        return Err(help::usage_error(&format!("unexpected argument '{bad}'"), "grabbit sync [--dry-run]"));
    }
    if cmd == Some("env") && args.get(2).is_some_and(|arg| arg == "run")
        && run_args.is_none_or(|args| args.first().is_none_or(|command| command.is_empty()))
    {
        return Err(help::usage_error("give a command after --", &help::env_usage("run")));
    }
    if cmd == Some("doctor") && args.len() != 1 {
        return Err(help::usage_error(&format!("unexpected argument '{}'", args[1]), "grabbit doctor"));
    }
    if cmd == Some("why") && (args.len() != 2 || args[1].contains('/') || matches!(args[1].as_str(), "" | "." | "..")) {
        return Err(help::usage_error("give one command name", "grabbit why COMMAND"));
    }
    if cmd == Some("list") && args.len() != 1 {
        return Err(help::usage_error(&format!("unexpected argument '{}'", args[1]), "grabbit list"));
    }
    if cmd == Some("info") && args.len() != 2 {
        return Err(help::usage_error("give one package", "grabbit info <NAME>"));
    }
    if cmd == Some("remove") && args.len() != 2 {
        return Err(help::usage_error("give one SOURCE:NAME, as grabbit list shows it", "grabbit remove <SOURCE:NAME>"));
    }
    if cmd == Some("history") && args.len() != 1 {
        return Err(help::usage_error(&format!("unexpected argument '{}'", args[1]), "grabbit history"));
    }
    let rollback_to = match (cmd, &args[1..]) {
        (Some("rollback"), []) => None,
        (Some("rollback"), [n]) => Some(n.parse::<u64>().map_err(|_| help::usage_error(&format!("'{n}' is not a generation number"), "grabbit rollback [N]"))?),
        (Some("rollback"), _) => return Err(help::usage_error("give at most one generation", "grabbit rollback [N]")),
        _ => None,
    };
    let versions_all = args.iter().any(|a| a == "--all");
    if cmd == Some("versions") {
        let words: Vec<&String> = args[1..].iter().filter(|a| *a != "--all").collect();
        if let Some(bad) = words.iter().find(|a| a.starts_with('-')) {
            return Err(help::usage_error(&format!("unexpected argument '{bad}'"), "grabbit versions [OPTIONS] <SOURCE:NAME|KEY>"));
        }
        if words.len() != 1 {
            return Err(help::usage_error("give one package", "grabbit versions [OPTIONS] <SOURCE:NAME|KEY>"));
        }
    }
    let guard = match cmd {
        Some("sync" | "update" | "env" | "add" | "remove" | "rollback") if !dry_run && run_args.is_none() => Some(paths.write_guard()?),
        _ => None,
    };
    let (pkgs, envs) = if cmd == Some("doctor") && !paths.config.try_exists().map_err(|e| format!("{}: {e}", paths.config.display()))? {
        (BTreeMap::new(), BTreeMap::new())
    } else if cmd == Some("doctor") {
        match load_manifest(&paths.config) {
            Ok(manifest) => manifest,
            Err(e) => {
                println!("problem  {e}\n         Fix: correct packages.yaml (keys are in Configuration.md), then run grabbit doctor again");
                return Err("doctor stopped: the other checks need a readable packages.yaml".into());
            }
        }
    } else {
        load_manifest(&paths.config)?
    };
    // Environment packages are built together per environment, not one by one.
    let (env_pkgs, plain): (BTreeMap<String, Pkg>, BTreeMap<String, Pkg>) =
        pkgs.into_iter().partition(|(_, p)| envs.contains_key(p.kind().0));
    let env_names: Vec<&str> = envs.keys().map(String::as_str).collect();
    let context = |name: &str, runner| {
        let users = env_pkgs.values().filter(|p| p.kind().0 == name).collect();
        env_pkg::Ctx::new(name, &envs[name], users, &paths.store, runner)
    };
    let ctx = |name: &str| context(name, env_pkg::install_runner(&paths.store)?);
    if let Some(command) = run_args {
        let name = &args[1];
        if !envs.contains_key(name) {
            return Err(help::usage_error(&format!("unrecognized environment '{name}'"), &help::env_usage("run")));
        }
        let context = context(name, paths.store.join(".grabbit-run"))?;
        let mut command = context.command(command)?;
        env_pkg::install_runner(&paths.store)?;
        return Err(format!("run in {name}: {}", command.exec()));
    }
    if cmd == Some("search") {
        let tsv = args.iter().any(|a| a == "--plain");
        let words: Vec<&String> = args[1..].iter().filter(|a| *a != "--plain").collect();
        if let [bad, ..] = words.iter().filter(|a| a.starts_with('-')).collect::<Vec<_>>()[..] {
            return Err(help::usage_error(&format!("unexpected argument '{bad}'"), "grabbit search [OPTIONS] [QUERY]"));
        }
        SEARCHING.store(true, std::sync::atomic::Ordering::Relaxed);
        let ctxs: Vec<env_pkg::Ctx> = envs.keys().filter_map(|e| ctx(e).ok()).collect();
        let listed: std::collections::BTreeSet<String> = pkgs_listed(&plain_pkgs_and_envs(&env_pkgs, &plain));
        let q = match words[..] {
            [] => return tui::run(&ctxs, &listed),
            [q] => q.as_str(),
            _ => return Err(help::usage_error("one query at a time", "grabbit search [OPTIONS] [QUERY]")),
        };
        let (only, q, want) = search::parse_query(q, &search::sources(&ctxs))?;
        let (hits, warn) = search::search(q, want, only, &ctxs);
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
        let is_env = envs.contains_key(section);
        if section == tools::SECTION {
            return Err(tools::by_hand(None));
        }
        let (name, want) = search::split_version(name)?;
        if section == "lib" {
            return add_lib(&paths, name, want, &plain_pkgs_and_envs(&env_pkgs, &plain), guard);
        }
        if let Some(v) = want.filter(|_| section == "flathub") {
            return Err(format!("{section} only has the version it publishes now; leave off @{v}"));
        }
        let split = |name: &str| if is_env { env_pkg::unpinned(name).len() } else { name.len() };
        let (base, version) = name.split_at(split(name));
        let appimage = section == "appimage";
        if section == "flathub" && !flathub_id_ok(name) {
            return Err(help::usage_error(&format!("'{name}' is not a Flathub app id"), "grabbit add flathub:<APP.ID> (e.g. flathub:com.usebottles.bottles)"));
        }
        let repo_ok = name.split_once('/').is_some_and(|(o, r)| !o.is_empty() && !r.is_empty() && !r.contains('/'));
        if appimage && !(repo_ok && name.chars().all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))) {
            return Err(help::usage_error(&format!("'{name}' is not OWNER/REPO"), "grabbit add appimage:<OWNER/REPO>"));
        }
        if !is_env && !SOURCES.contains(&section) {
            let all: Vec<&str> = SOURCES.iter().copied().chain(["lib"]).chain(envs.keys().map(String::as_str)).collect();
            return Err(format!("unknown source '{section}' [possible values: {}]", all.join(", ")));
        }
        let version_ok = version.chars().all(|c| c.is_ascii_alphanumeric() || "=~.+:_-".contains(c)) && !version.ends_with([':', '=', '~']);
        if base.is_empty() || base.chars().any(|c| c.is_whitespace() || "\"'#:{}[],&*!|>%`".contains(c)) || !version_ok {
            return Err(format!("'{name}' is not a package name"));
        }
        // an environment's NAME@VERSION is its entry NAME=EXACT-VERSION; one typed that way has to
        // exist too (apk also takes NAME~VERSION, any version that starts so)
        let pinned = match (want, version.strip_prefix('=')) {
            _ if !is_env => None,
            (Some(_), _) if !version.is_empty() => return Err(format!("'{name}' already names a version; leave off the @")),
            (Some(v), _) => Some(ctx(section)?.pin(base, v, false)?),
            (None, Some(v)) => Some(ctx(section)?.pin(base, v, true)?),
            (None, None) if version.is_empty() => None,
            (None, None) => {
                let env = ctx(section)?;
                if env.backend() != "apk" {
                    return Err(format!("'{name}' is not a package name"));
                }
                env.pin(base, version.trim_start_matches(['~', '=']), false)?;
                None
            }
        };
        let (name, want) = if pinned.is_some() { (pinned.as_deref().unwrap_or(name), None) } else { (name, want) };
        let version = &name[split(name)..];
        let listed = pkgs_listed(&plain_pkgs_and_envs(&env_pkgs, &plain));
        if listed.contains(&format!("{section}:{base}").to_lowercase()) {
            let want = want.or(Some(version.trim_start_matches('=')).filter(|v| !v.is_empty()));
            return Err(search::listed_note(section, base, want, &listed));
        }
        if let Some(v) = want {
            source_id_ok(section, name)?;
            version_at(&format!("{section}:{name}"), v)?;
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
                search::add_keyed_to_yaml(&text, "appimage", &key, name, want)?
            }
            false if section == "flathub" => {
                let taken = |k: &str| env_pkgs.contains_key(k) || plain.contains_key(k);
                let last = name.rsplit('.').next().unwrap_or(name).to_lowercase();
                let key = [last, name.to_lowercase().replace('.', "-")].into_iter().find(|k| !taken(k)).ok_or(format!("both names for {name} are taken in packages.yaml; add it by hand"))?;
                search::add_keyed_to_yaml(&text, "flathub", &key, name, None)?
            }
            false => search::add_to_yaml(&text, section, name, want, is_env)?,
        };
        let said = if is_env { format!("{section}:{name}") } else { spec.clone() };
        return save_added(&paths, &said, &new, guard, |p| {
            p.len() > pkgs_count(&env_pkgs, &plain)
        });
    }
    if cmd == Some("remove") {
        return remove(&paths, &args[1], &plain, &env_pkgs, guard);
    }
    let mut lock: BTreeMap<String, Lock> = match fs::read_to_string(&paths.lock) {
        Ok(s) => toml::from_str(&s).map_err(|e| format!("{}: {e}", paths.lock.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(format!("{}: {e}", paths.lock.display())),
    };
    for (name, entry) in &lock {
        if !lock_entry_ok(entry) {
            return Err(format!("{}: invalid artifact or version for {name}", paths.lock.display()));
        }
    }
    // Environments with no packages are left alone (and keep their generations).
    let used: Vec<&str> = envs.keys().map(String::as_str).filter(|e| env_pkgs.values().any(|p| p.kind().0 == *e)).collect();
    if cmd == Some("history") {
        return history::list(&paths, &lock);
    }
    if cmd == Some("versions") {
        let spec = args[1..].iter().find(|a| *a != "--all").expect("checked above");
        return print_versions(spec, &plain, &envs, &lock, versions_all);
    }
    if dry_run || matches!(cmd, Some("doctor" | "why" | "list" | "info")) {
        let contexts = env_names.iter().map(|name| context(name, paths.store.join(".grabbit-run"))).collect::<Res<Vec<_>>>()?;
        return match cmd {
            Some("doctor") => doctor::run(&paths, &plain, &contexts, &lock),
            Some("why") => why::run(&paths, &plain, &contexts, &lock, &args[1]),
            Some("list") => list::list(&plain, &contexts, &env_pkgs, &lock),
            Some("info") => list::info(&paths, &plain, &contexts, &env_pkgs, &lock, &args[1]),
            _ => {
                let mut environment_changes = Vec::new();
                let mut exports = Vec::new();
                let mut blocked = Vec::new();
                for env in &contexts {
                    let bin = if used.contains(&env.name.as_str()) {
                        match env.preview_sync() {
                            Ok((lines, bin)) => {
                                environment_changes.extend(lines.into_iter().map(|line| format!("env {}: {line}", env.name)));
                                bin
                            }
                            Err(error) => {
                                blocked.push(format!("env {}: {error}", env.name));
                                None
                            }
                        }
                    } else {
                        let (line, bin) = env.preview_empty();
                        environment_changes.extend(line.map(|l| format!("env {}: {l}", env.name)));
                        bin
                    };
                    exports.push((env, bin));
                }
                let changes = preview::packages(&paths, &plain, &lock, &exports)?;
                if changes.is_empty() && environment_changes.is_empty() && blocked.is_empty() {
                    println!("Nothing to do");
                } else {
                    for line in changes.into_iter().chain(environment_changes) {
                        println!("{line}");
                    }
                }
                if blocked.is_empty() { Ok(()) } else { Err(blocked.join("\n")) }
            }
        };
    }
    let mut failed = Vec::new();
    match cmd {
        Some("sync") => {
            if let Err(e) = sync(&paths, &plain, &mut lock, &[], &env_names, None) {
                failed.push(e);
            }
            for e in &env_names {
                // a section with no packages is bootstrapped: searchable, nothing exported
                let r = match used.contains(e) {
                    true => ctx(e).and_then(|c| c.report(|| c.sync())),
                    false => ctx(e).and_then(|c| c.sync_empty()),
                };
                if let Err(err) = r {
                    failed.push(format!("env {e}: {err}"));
                }
            }
        }
        Some("update") => {
            let (mut names, mut update_envs) = (Vec::new(), Vec::new());
            for n in &args[1..] {
                let in_env = env_pkgs.get(n).or_else(|| env_pkgs.iter().find(|(k, _)| k.split_once('/').is_some_and(|(_, p)| p == n || env_pkg::unpinned(p) == n)).map(|(_, p)| p));
                match (plain.contains_key(n), in_env, envs.contains_key(n)) {
                    (true, _, _) => names.push(n.as_str()),
                    (_, Some(p), _) => update_envs.push(p.kind().0),
                    (_, _, true) => update_envs.push(n.as_str()),
                    // a source (`feed`, `github:`): every package from it
                    _ if n.trim_end_matches(':') == tools::SECTION || SOURCES.contains(&n.trim_end_matches(':')) => {
                        let src = n.trim_end_matches(':');
                        let from: Vec<&str> = plain.iter().filter(|(_, p)| p.kind().0 == src).map(|(k, _)| k.as_str()).collect();
                        if from.is_empty() {
                            return Err(format!("no packages from {src} in packages.yaml"));
                        }
                        names.extend(from);
                    }
                    _ => return Err(format!("unknown package, environment or source {n}")),
                }
            }
            if args.len() == 1 {
                names = plain.keys().map(String::as_str).collect();
                update_envs = used.clone();
            }
            names.sort();
            names.dedup();
            update_envs.sort();
            update_envs.dedup();
            if let Err(e) = sync(&paths, &plain, &mut lock, &names, &env_names, None) {
                failed.push(e);
            }
            for e in update_envs {
                if let Err(err) = ctx(e).and_then(|c| c.report(|| c.update(false))) {
                    failed.push(format!("env {e}: {err}"));
                }
            }
        }
        Some("rollback") => {
            let (g, generation) = history::target(&paths, rollback_to)?;
            eprintln!("{}", ui::step(format!("rolling back to generation {g}")));
            for (name, entry) in &generation {
                let edited = plain.get(name).is_some_and(|p| install_spec(p).is_ok_and(|s| entry.spec.as_ref().is_some_and(|old| *old != s)));
                let outside = plain.get(name).is_some_and(|p| matches!(&p.hold, Some(Hold::Prefix(x)) if !hold_matches(x, &entry.version)));
                if edited {
                    eprintln!("{} {name}: its packages.yaml entry changed since generation {g}, so it resolves again", ui::yellow("warning:"));
                } else if outside {
                    eprintln!("{} {name}: {} is outside its hold in packages.yaml, so it resolves again", ui::yellow("warning:"), entry.version);
                }
            }
            let back = history::merge(&lock, generation, |n| plain.contains_key(n));
            if let Err(e) = sync(&paths, &plain, &mut lock, &[], &env_names, Some(&back)) {
                failed.push(e);
            }
        }
        Some("check") => {
            let notify = args.iter().any(|a| a == "--notify");
            let env_news: Vec<String> = used.iter().filter_map(|e| ctx(e).and_then(|c| c.check()).unwrap_or_else(|err| Some(format!("env {e}: {err}")))).collect();
            return check(&plain, &lock, notify, env_news);
        }
        // `env void bootstrap` for a module packages.yaml doesn't list yet: add its section, then
        // run again on the new manifest
        _ if args.get(2).is_some_and(|c| c == "bootstrap") && args.get(1).is_some_and(|n| !envs.contains_key(n) && env_pkg::module(n).is_some()) => {
            let name = &args[1];
            let text = fs::read_to_string(&paths.config).unwrap_or_default();
            let sep = if text.is_empty() || text.ends_with("\n\n") { "" } else if text.ends_with('\n') { "\n" } else { "\n\n" };
            let new = format!("{text}{sep}{name}:                     # the {name} module; add packages here, then grabbit sync\n  packages:\n");
            let tmp = paths.config.with_extension("yaml.new");
            fs::write(&tmp, &new).map_err(|e| e.to_string())?;
            if let Err(e) = load_manifest(&tmp).and_then(|(_, envs)| envs.contains_key(name).then_some(()).ok_or(format!("{name} did not load as an environment"))) {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
            fs::rename(&tmp, &paths.config).map_err(|e| e.to_string())?;
            eprintln!("{}", ui::step(format!("added {name}: to {}", paths.config.display())));
            drop(guard); // the new process takes the store lock and reads the new manifest
            let me = env::current_exe().map_err(|e| e.to_string())?;
            return Err(format!("{}", Command::new(me).args(&args).exec()));
        }
        _ => {
            let r = env_cmd(&args[1..], &ctx, &envs);
            if r.is_ok() {
                refresh_profile_after_commit(&paths, &env_names, &ctx);
            }
            return r;
        }
    }
    refresh_profile_after_commit(&paths, &env_names, &ctx);
    match failed.is_empty() {
        true => Ok(()),
        false => Err(failed.join("\ngrabbit: ")),
    }
}

fn refresh_profile_after_commit<'a, F>(paths: &Paths, envs: &[&str], ctx: &F)
where
    F: Fn(&str) -> Res<env_pkg::Ctx<'a>>,
{
    if let Err(e) = refresh_profile(paths, envs, ctx) {
        eprintln!("{} could not refresh profile: {e}", ui::yellow("warning:"));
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
    let _ = fs::remove_dir_all(&new);
    fs::create_dir_all(&new).map_err(|e| format!("{}: {e}", new.display()))?;
    for (n, (t, _)) in &want {
        symlink(t, new.join(n)).map_err(|e| format!("{n}: {e}"))?;
    }
    if paths.bin.is_dir() {
        env_pkg::exchange_paths(&new, &paths.bin).map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&new);
    } else {
        fs::rename(&new, &paths.bin).map_err(|e| e.to_string())?;
    }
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
        let id = if SOURCES.contains(&k) { id } else { env_pkg::unpinned(id) };
        out.insert(format!("{k}:{}", id.to_lowercase()));
        for lib in p.libs.iter().flatten() {
            let n = search::py_norm(lib);
            out.extend([format!("pypi:{n}"), format!("lib:{n}")]);
        }
    }
    out
}

/// The version `SOURCE:NAME@WANT` installs, so `add` fails before it writes one nobody published.
fn version_at(src: &str, want: &str) -> Res<String> {
    let list = versions(&Pkg { src: src.into(), ..Default::default() })?;
    newest_held(want, list.iter().map(String::as_str)).map(String::from).ok_or(format!("{src} has no version {want} (grabbit versions {src} lists them)"))
}

/// `grabbit add lib:NAME[@VERSION]`: into the shared venv's libs list (pinned, `NAME==1.2.3`),
/// then sync (which re-resolves it).
fn add_lib(paths: &Paths, name: &str, want: Option<&str>, pkgs: &[&Pkg], guard: Option<fs::File>) -> Res<()> {
    let usage = "grabbit add lib:<NAME>";
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)) {
        return Err(help::usage_error(&format!("'{name}' is not a Python package name"), usage));
    }
    let normalized = search::py_norm(name);
    if pkgs.iter().flat_map(|p| p.libs.iter().flatten()).any(|l| search::py_norm(l) == normalized) {
        return Err(format!("{name} is already in the libs list"));
    }
    let text = fs::read_to_string(&paths.config).map_err(|e| format!("{}: {e}", paths.config.display()))?;
    let item = match want {
        Some(v) => format!("{name}=={}", version_at(&format!("pypi:{name}"), v)?),
        None => name.to_string(),
    };
    let new = search::add_lib_to_yaml(&text, &item)?;
    save_added(paths, name, &new, guard, |p| {
        p.values().flat_map(|p| p.libs.iter().flatten()).any(|lib| search::py_norm(lib) == normalized)
    })
}

fn save_added(paths: &Paths, name: &str, text: &str, guard: Option<fs::File>, check: impl FnOnce(&BTreeMap<String, Pkg>) -> bool) -> Res<()> {
    save_edit(paths, (&format!("added {name} to"), &format!("adding {name} didn't land in packages.yaml")), text, guard, check)
}

/// Check the edited packages.yaml (it loads, and `check` holds), rename it over the file,
/// then run sync. `said`: what was done, and the error when the check fails.
fn save_edit(paths: &Paths, said: (&str, &str), text: &str, guard: Option<fs::File>, check: impl FnOnce(&BTreeMap<String, Pkg>) -> bool) -> Res<()> {
    let tmp = paths.config.with_extension("yaml.new");
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    let check = load_manifest(&tmp).and_then(|(p, _)| match check(&p) {
        true => Ok(()),
        false => Err(said.1.to_string()),
    });
    if let Err(e) = check {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, &paths.config).map_err(|e| e.to_string())?;
    eprintln!("{}", ui::step(format!("{} {}", said.0, paths.config.display())));
    drop(guard); // The child acquires the store lock and reads the committed manifest.
    let me = env::current_exe().map_err(|e| e.to_string())?;
    let ok = Command::new(me).arg("sync").status().is_ok_and(|s| s.success());
    if ok { Ok(()) } else { Err("sync failed; the edit stays in packages.yaml".into()) }
}

/// `grabbit remove SOURCE:NAME` (or the packages.yaml key, or `lib:NAME`): out of
/// packages.yaml, keeping its comments, then sync (which uninstalls it).
fn remove(paths: &Paths, spec: &str, plain: &BTreeMap<String, Pkg>, env_pkgs: &BTreeMap<String, Pkg>, guard: Option<fs::File>) -> Res<()> {
    let text = fs::read_to_string(&paths.config).map_err(|e| format!("{}: {e}", paths.config.display()))?;
    if let Some(lib) = spec.strip_prefix("lib:") {
        let new = search::remove_lib_from_yaml(&text, lib)?;
        // a name can be there more than once (x and x[extra], or one per python_version)
        let libs = |p: &BTreeMap<String, Pkg>| p.values().flat_map(|p| p.libs.iter().flatten()).count();
        let before = libs(plain);
        let msg = format!("removed {lib} from the libs list in");
        let fail = format!("removing {lib} didn't take in packages.yaml");
        return save_edit(paths, (&msg, &fail), &new, guard, |p| libs(p) + 1 == before);
    }
    let q = spec.to_lowercase();
    let hits: Vec<(&String, &Pkg, bool)> = plain
        .iter()
        .map(|(n, p)| (n, p, false))
        .chain(env_pkgs.iter().map(|(n, p)| (n, p, true)))
        .filter(|(n, p, env)| {
            let key = if *env { n.split_once('/').map_or(n.as_str(), |(_, k)| k) } else { n.as_str() };
            p.src.to_lowercase() == q || n.as_str() == spec || key == spec || spec.split_once(':').is_some_and(|(s, k)| p.kind().0 == s && key == k)
        })
        .collect();
    // else a pinned entry by its name: kali:nmap or nmap for nmap=7.95-1
    let bare = |(n, p): &(&String, &Pkg)| n.split_once('/').is_some_and(|(_, k)| env_pkg::unpinned(k) == spec) || env_pkg::unpinned(&p.src).to_lowercase() == q;
    let hits = if hits.is_empty() { env_pkgs.iter().filter(bare).map(|(n, p)| (n, p, true)).collect() } else { hits };
    let (name, pkg, is_env) = match hits[..] {
        [one] => one,
        [] => return Err(format!("{spec} is not in packages.yaml (grabbit list shows what is)")),
        _ => return Err(format!("{spec} names several entries: {}; give SOURCE:NAME", hits.iter().map(|(n, _, _)| n.as_str()).collect::<Vec<_>>().join(", "))),
    };
    let section = pkg.kind().0;
    if section == tools::SECTION {
        return Err(tools::by_hand(Some(pkg)));
    }
    let key = if is_env { name.split_once('/').map_or(name.as_str(), |(_, k)| k) } else { name.as_str() };
    let new = search::remove_from_yaml(&text, section, key, is_env).map_err(|e| {
        match is_env && env_pkg::MODULES.iter().any(|m| m.packages.contains(&key)) {
            true => format!("{key} comes from a module, not your packages.yaml; module: none in {section}: drops the module's packages"),
            false => e,
        }
    })?;
    // a toolchain nothing listed goes with the last entry that needs it
    let listed = |p: &BTreeMap<String, Pkg>| p.values().filter(|p| p.kind().0 != tools::SECTION).count();
    let count = listed(plain) + env_pkgs.len();
    let msg = format!("removed {name} from");
    let fail = format!("removing {name} didn't take in packages.yaml (does a module list it too?)");
    // without its pin, a module's package is back as the module lists it
    let unpinned = format!("{section}/{}", env_pkg::unpinned(key));
    let back = |p: &BTreeMap<String, Pkg>| usize::from(is_env && p.contains_key(&unpinned) && !env_pkgs.contains_key(&unpinned));
    save_edit(paths, (&msg, &fail), &new, guard, |p| !p.contains_key(name) && listed(p) + 1 == count + back(p))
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
        let modules: Vec<&str> = env_pkg::MODULES.iter().map(|m| m.name).filter(|m| !envs.contains_key(*m)).collect();
        let msg = format!("unrecognized environment '{name}' [possible values: {}] (or bootstrap a new one: grabbit env {{{}}} bootstrap)", names.join(", "), modules.join(","));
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
const SOURCES: &[&str] = &["github", "gitlab", "codeberg", "forgejo", "appimage", "flathub", "npm", "pypi", "cargo", "go", "gem", "feed"];

/// Sources that publish releases with downloadable assets.
const FORGES: &[&str] = &["github", "gitlab", "codeberg", "forgejo"];

/// The id a source section accepts. Ids reach URLs and argument lists, never a shell.
fn source_id_ok(section: &str, id: &str) -> Result<(), String> {
    let chars = |extra: &str| id.chars().all(|c| c.is_ascii_alphanumeric() || c == '/' || extra.contains(c));
    let parts: Vec<&str> = id.split('/').collect();
    let clean = !id.starts_with(['-', '.']) && parts.iter().all(|p| !p.is_empty() && !matches!(*p, "." | ".."));
    let host = |p: &str| p.contains('.');
    let ok = clean && match section {
        "github" | "codeberg" | "appimage" => parts.len() == 2 && chars("._-"),
        // group/.../project on gitlab.com. Group names may have dots, so a first part is never
        // read as another host (a release from a domain you didn't name would go on PATH)
        "gitlab" => parts.len() >= 2 && chars("._-"),
        "forgejo" => parts.len() == 3 && host(parts[0]) && chars("._-"),
        // a package path in a module (golang.org/x/tools/cmd/goimports)
        "go" => parts.len() >= 2 && host(parts[0]) && chars("._~-"),
        "gem" => parts.len() == 1 && chars("._-"),
        _ => return Ok(()),
    };
    match (ok, section) {
        (true, _) => Ok(()),
        (_, "gitlab") => Err(format!("{id:?} is not GROUP/PROJECT (gitlab.com)")),
        (_, "forgejo") => Err(format!("{id:?} is not HOST/OWNER/REPO")),
        (_, "go") => Err(format!("{id:?} is not a Go package path (like golang.org/x/tools/cmd/goimports)")),
        (_, "gem") => Err(format!("{id:?} is not a gem name")),
        _ => Err(format!("{id:?} is not OWNER/REPO")),
    }
}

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
    let mut destinations = BTreeMap::new();
    let mut raw = raw;
    // `defaults:` settings every environment gets unless it writes them (before its module's)
    let defaults = section_map("defaults", raw.remove("defaults").unwrap_or(Value::Null))?;
    if let Some(k) = defaults.keys().find(|k| ["packages", "module"].contains(&k.as_str())) {
        return Err(file(format!("defaults: {k} belongs in an environment section")));
    }
    if let Some(o) = raw.remove("options").filter(|o| !o.is_null()) {
        serde_norway::from_value::<Options>(o).map_err(|e| file(format!("options: {e}")))?;
    }
    if let Some(t) = raw.remove(tools::SECTION) {
        pkgs = tools::listed(section_map(tools::SECTION, t)?).map_err(file)?;
    }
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
                if p.python.is_some() && section != "pypi" {
                    return Err(at("python is only for pypi entries"));
                }
                let forge = FORGES.contains(&section.as_str());
                if p.asset.is_some() && !forge && !["appimage", "feed"].contains(&section.as_str()) {
                    return Err(at("asset is only for github, gitlab, codeberg, forgejo, appimage and feed entries"));
                }
                if p.build.is_some() && !forge {
                    return Err(at("build is only for github, gitlab, codeberg and forgejo entries"));
                }
                if let Some(r) = &p.r#ref {
                    if !forge || p.build.is_none() {
                        return Err(at("ref builds a branch, tag or commit: it is for github, gitlab, codeberg and forgejo entries with build"));
                    }
                    if !git_ref_ok(r) {
                        return Err(at("ref is a branch, tag or commit name (letters, digits, . _ / -)"));
                    }
                    if matches!(p.hold, Some(Hold::Prefix(_))) {
                        return Err(at("a version prefix hold doesn't go with ref (hold: true keeps the locked commit)"));
                    }
                }
                if p.dest.is_some() && !forge && section != "feed" {
                    return Err(at("dest is only for github, gitlab, codeberg, forgejo and feed entries"));
                }
                if let Some(v) = &p.verify {
                    if !forge && !["appimage", "feed"].contains(&section.as_str()) {
                        return Err(at("verify is only for github, gitlab, codeberg, forgejo, appimage and feed entries"));
                    }
                    verify_spec_ok(&section, v, p.build.is_some()).map_err(|e| at(&e))?;
                }
                if matches!(p.hold, Some(Hold::Prefix(_))) && (["feed", "flathub"].contains(&section.as_str()) || p.libs.is_some()) {
                    return Err(at("a version prefix hold is not for feed, flathub or libs entries (hold: true keeps the locked version)"));
                }
                if let Some(d) = &p.dest {
                    let dest = expand_dest(d).map_err(|e| at(&e))?;
                    if let Some(other) = destinations.insert(dest_key(&dest), name.clone()) {
                        return Err(at(&format!("{} is also the destination of {other}", dest.display())));
                    }
                }
                if section == "feed" {
                    if !p.src.starts_with("https://") {
                        return Err(at("a feed needs src: https://..."));
                    }
                    if p.asset.is_some() && p.version.is_none() {
                        return Err(at("a feed with asset needs version (a JSON pointer, like /tag_name)"));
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
                    source_id_ok(&section, &id).map_err(|e| at(&e))?;
                    p.src = format!("{section}:{id}");
                }
                if let Some((_, short)) = name.rsplit_once('/') {
                    return Err(at(&format!("a name can't have a / in it; write {short}: \"{name}\"")));
                }
                if name.starts_with('.') || ["bin", "bin.new", "bin.old", "share"].contains(&name.as_str()) || tools::is_key(&name) {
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
        for (k, v) in &defaults {
            entries.entry(k.clone()).or_insert_with(|| v.clone());
        }
        // the module's defaults fill in whatever the section and defaults: don't say
        if let Some(m) = module {
            let defaults: BTreeMap<String, Value> = serde_norway::from_str(m.settings).map_err(|e| at(&format!("module {}: {e}", m.name)))?;
            for (k, v) in defaults {
                entries.entry(k).or_insert(v);
            }
            for p in m.packages {
                if !packages.keys().any(|k| env_pkg::unpinned(k) == *p) {
                    packages.insert(p.to_string(), Value::Null);
                }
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
            if !p.src.is_empty() || p.libs.is_some() || p.python.is_some() || p.dest.is_some() || p.asset.is_some() || p.version.is_some() || p.url.is_some() || p.hash.is_some() || p.build.is_some() || p.hold.is_some() || p.verify.is_some() || p.r#ref.is_some() {
                return Err(at("an environment package takes bin and testcmd only"));
            }
            pkgs.insert(format!("{section}/{pkg}"), Pkg { src: format!("{section}:{pkg}"), ..p });
        }
        envs.insert(section, env);
    }
    tools::fill_in(&mut pkgs);
    Ok((pkgs, envs))
}

/// `envs`: environment names, whose store dirs prune must leave alone.
/// `pins`: the versions to install instead of the lock's (a rollback); output and the lock
/// still compare against `lock`.
fn sync(paths: &Paths, pkgs: &BTreeMap<String, Pkg>, lock: &mut BTreeMap<String, Lock>, refresh: &[&str], envs: &[&str], pins: Option<&BTreeMap<String, Lock>>) -> Res<()> {
    let mut failed: Vec<&str> = Vec::new();
    // packages by the toolchain they wait for, when it failed; and how many in all
    let (mut waiting, mut blocked): (BTreeMap<&str, Vec<&str>>, usize) = Default::default();
    let mut linked = Vec::new();
    // the first sync with history: save the lock as it was, so this sync can be rolled back
    let keep = history_keep(paths);
    if let Err(e) = history::seed(paths, lock, keep) {
        eprintln!("{} history not saved: {e}", ui::yellow("warning:"));
    }
    let mut owner: BTreeMap<String, &str> = BTreeMap::new();
    let mut clashes = Vec::new();
    // Grouped by source, so the output reads as one list per package manager.
    let mut groups: BTreeMap<&str, Vec<(&String, &Pkg)>> = BTreeMap::new();
    for (name, pkg) in pkgs {
        groups.entry(pkg.kind().0).or_default().push((name, pkg));
    }
    // packages gone from packages.yaml, shown in the section they were in (a lock from before
    // sections were recorded leaves them to prune's "removed" list)
    let mut gone: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, l) in lock.iter().filter(|(n, _)| !pkgs.contains_key(*n)) {
        if let Some(src) = &l.source {
            gone.entry(src.clone()).or_default().push(name.clone());
        }
    }
    for kind in gone.keys() {
        groups.entry(kind.as_str()).or_default();
    }
    let reported: Vec<&str> = gone.values().flatten().map(String::as_str).collect();
    let width = pkgs.keys().map(|n| n.chars().count()).max().unwrap_or(0);
    // toolchains first, uv before the rest: what follows installs with them
    let mut groups: Vec<_> = groups.into_iter().collect();
    groups.sort_by_key(|(kind, _)| *kind != tools::SECTION);
    let mut order: Vec<(&String, &Pkg)> = groups.iter().flat_map(|(_, g)| g).copied().collect();
    order.sort_by_key(|(_, p)| tools::stage(p));
    let mut prepared = BTreeMap::new();
    let mut stages = order.chunk_by(|a, b| tools::stage(a.1) == tools::stage(b.1));
    for (kind, mut group) in groups {
        let mut out = ui::Group::new(kind, format!("({})", group.len()), width);
        group.sort_by_key(|(_, p)| tools::stage(p));
        for (name, pkg) in group {
            // Resolve, download and unpack a stage in parallel (each package into its own store
            // dir); link and write the lock one package at a time, in order.
            if !prepared.contains_key(name.as_str()) && let Some(stage) = stages.next() {
                prepared.extend(prepare_all(paths, stage, pins.unwrap_or(lock), refresh));
            }
            let prep = prepared.remove(name.as_str()).unwrap_or_else(|| Err("not prepared".into()));
            match prep.and_then(|prep| commit_one(paths, name, pkg, prep, lock, &mut out)) {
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
                    // one line for all that wait for a toolchain which just failed
                    match failed.iter().find(|t| e == tools::not_installed(t)) {
                        Some(t) => waiting.entry(t).or_default().push(name.as_str()),
                        None => {
                            out.line(ui::pkg_line(name, width, ui::Change::Failed(&e)), true);
                            failed.push(name.as_str());
                        }
                    }
                    // keep whatever the old version still links
                    if let Some(l) = lock.get(name.as_str()) {
                        let old = paths.installed_dir(name, l);
                        linked.extend(read_dir(&paths.bin).into_iter()
                            .filter(|link| fs::read_link(link).is_ok_and(|target| target.starts_with(&old)))
                            .filter_map(|link| Some(link.file_name()?.to_str()?.to_string())));
                    }
                }
            }
        }
        for (tool, names) in std::mem::take(&mut waiting) {
            blocked += names.len();
            let who = match names.len() {
                n if n > 4 => format!("{} and {} more", names[..3].join(", "), n - 3),
                _ => names.join(", "),
            };
            out.line(format!("  {} {who} {}", ui::red("✗"), ui::red(format!("need{} {tool}, which failed", if names.len() == 1 { "s" } else { "" }))), true);
        }
        for name in gone.get(kind).into_iter().flatten() {
            out.line(ui::pkg_line(name, width, ui::Change::Gone), true);
        }
        out.finish();
    }
    for c in clashes {
        eprintln!("{} {c}", ui::yellow("warning:"));
    }
    let removed: Vec<_> = lock.iter().filter(|(name, _)| !pkgs.contains_key(*name))
        .filter_map(|(name, l)| Some((PathBuf::from(l.dest.as_ref()?), paths.installed_dir(name, l))))
        .collect();
    lock.retain(|name, _| pkgs.contains_key(name));
    save_lock(paths, lock)?;
    // before prune, which keeps the store dirs of every saved generation
    if let Err(e) = history::record(paths, lock, keep) {
        eprintln!("{} history not saved: {e}", ui::yellow("warning:"));
    }
    for (dest, dir) in removed {
        unlink_dest(&dest, &dir);
    }
    // x first: the links it drops are what keeps some of the store's toolchains
    x::prune(paths);
    tools::prune(paths, pkgs, lock);
    prune(paths, pkgs, lock, &linked, envs, &reported);
    if let Err(e) = read_options(&paths.config).and_then(|o| refresh_share(paths, pkgs, lock, &o)) {
        eprintln!("{} completions and man pages not updated: {e}", ui::yellow("warning:"));
    }
    match failed.is_empty() {
        true => Ok(()),
        false if blocked > 0 => Err(format!("failed: {}, and {blocked} that need what failed", failed.join(", "))),
        false => Err(format!("failed: {}", failed.join(", "))),
    }
}

/// A package resolved and installed into its store dir, not yet linked or locked.
struct Prepared {
    want: Lock,
    dir: PathBuf,
    replacement: bool,
    held: bool,
    /// what a part of it misses on this machine
    notes: Vec<String>,
}

/// Kinds whose installs must not overlap each other: flatpak's one installation, and cargo
/// builds that each take every core.
const SERIAL_KINDS: &[&str] = &["flathub", "cargo"];
static QUIET_DOWNLOADS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `prepare_one` for every package on a few worker threads. Nothing here touches the lock,
/// the profile or another package's store dir.
fn prepare_all<'a>(paths: &Paths, order: &[(&'a String, &Pkg)], lock: &BTreeMap<String, Lock>, refresh: &[&str]) -> BTreeMap<&'a str, Res<Prepared>> {
    use std::sync::{Mutex, atomic::{AtomicUsize, Ordering}};
    let next = AtomicUsize::new(0);
    let results = Mutex::new(BTreeMap::new());
    // the serial kinds go one by one on a worker of their own, so they never hold up the rest
    let (serial, parallel): (Vec<_>, Vec<_>) = order.iter().partition(|(_, p)| SERIAL_KINDS.contains(&p.kind().0));
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(1, 8).min(parallel.len());
    // several curl progress bars on one terminal are noise
    QUIET_DOWNLOADS.store(workers + usize::from(!serial.is_empty()) > 1, Ordering::Relaxed);
    let prepare = |(name, pkg): &(&'a String, &Pkg)| {
        let r = prepare_one(paths, name, pkg, lock.get(name.as_str()), refresh.contains(&name.as_str()));
        results.lock().unwrap_or_else(|e| e.into_inner()).insert(name.as_str(), r);
    };
    std::thread::scope(|s| {
        s.spawn(|| serial.iter().for_each(&prepare));
        for _ in 0..workers {
            s.spawn(|| {
                while let Some(job) = parallel.get(next.fetch_add(1, Ordering::Relaxed)) {
                    prepare(job);
                }
            });
        }
    });
    results.into_inner().unwrap_or_else(|e| e.into_inner())
}

/// Resolve one package and install it into its store dir if it isn't there yet.
fn prepare_one(paths: &Paths, name: &str, pkg: &Pkg, old: Option<&Lock>, refresh: bool) -> Res<Prepared> {
    let spec = install_spec(pkg)?;
    let spec_changed = old.is_some_and(|o| o.spec.as_ref().is_some_and(|s| s != &spec));
    // hold: true keeps what is locked; a prefix hold re-resolves a lock outside it
    let held = refresh && pkg.hold == Some(Hold::Keep) && old.is_some();
    let refresh = refresh && !held;
    let outside_hold = |o: &Lock| matches!(&pkg.hold, Some(Hold::Prefix(p)) if !hold_matches(p, &o.version));
    // a libs list's pins are for one Python: another one resolves them again
    let other_python = |o: &Lock| pkg.libs.is_some() && tools::moved(&paths.store, pkg, &paths.installed_dir(name, o));
    // the musl build this machine needed last time (see `install_working`) is the one to look for
    let sticky = !musl_system() && !spec_changed && old.and_then(|o| o.url.as_deref()).is_some_and(|u| file_part(u).contains("musl"));
    // (while there is one)
    let newest = || resolve_for(pkg, sticky || musl_system()).or_else(|e| if sticky { resolve(pkg) } else { Err(e) });
    let mut want = match old {
        Some(o) if !refresh && !spec_changed && !outside_hold(o) && !legacy_inputs_changed(pkg, o)? && !other_python(o) => o.clone(),
        _ => match (newest()?, old) {
            (new, Some(o)) if !spec_changed && same_resolution(o, &new) => o.clone(),
            (new, _) => new,
        },
    };
    if !paths.installed_dir(name, &want).join(OK_MARK).exists() && let Some(here) = tools::for_here(pkg, &want)? {
        want = here;
    }
    let v = &want.version;
    if !valid_version(v) {
        return Err(format!("refusing odd version {v:?}"));
    }
    let same_path = old.is_some_and(|o| paths.dir(name, &o.version) == paths.dir(name, v));
    let changed = same_path && old.is_some_and(|o| spec_changed || o.url != want.url || o.version != *v);
    // what is there (the locked version, or one history kept) runs on another toolchain
    let moved = tools::moved(&paths.store, pkg, &paths.installed_dir(name, &want));
    let replacement = changed || moved;
    if replacement {
        let on = tools::runs_on(&paths.store, pkg);
        let identity = serde_json::to_string(&(&spec, v, &want.url, on)).map_err(|e| e.to_string())?;
        want.artifact = Some(format!(".artifact-{}", sha256(&identity)?));
    }
    want.spec = Some(spec);
    let dir = paths.installed_dir(name, &want);
    let mut notes = Vec::new();
    if changed || !tools::ready(&paths.store, pkg, &dir) {
        // what a build's header line says: which package, and why it is being built
        let why = match old {
            Some(o) if o.version != *v => format!("{} → {v}", o.version),
            Some(_) => format!("{v} (reinstall)"),
            None => format!("{v} (new)"),
        };
        notes = install_working(name, pkg, &mut want, &dir, &format!("{name} {why}"))?;
    }
    Ok(Prepared { want, dir, replacement, held, notes })
}

/// `install`, then ask whether the result can start on this machine. If not, the release's build
/// for the other libc gets a try: a musl one is usually self-contained, so it runs where the
/// loader is missing (NixOS) or glibc is too old. An install that can't start is an error, and
/// goes: an update leaves the version that works. Returns what to tell about one that can.
fn install_working(name: &str, pkg: &Pkg, want: &mut Lock, dir: &Path, label: &str) -> Res<Vec<String>> {
    // the marker comes last: an install nobody looked at is not finished
    let version = want.version.clone();
    let finish = |found: needs::Needs| -> Res<Vec<String>> {
        let store = dir.parent().and_then(Path::parent).ok_or("store dir has no parent")?;
        fs::write(dir.join(OK_MARK), tools::marker(store, pkg, &version)).map_err(|e| e.to_string())?;
        Ok(found.notes())
    };
    install(pkg, want, dir, label)?;
    let first = look(name, pkg, dir);
    let Some(why) = first.unusable() else { return finish(first) };
    if let Some(mut other) = other_build(pkg, want) && install(pkg, &mut other, dir, label).is_ok() {
        let second = look(name, pkg, dir);
        if second.unusable().is_none() {
            let notes = finish(second)?;
            (want.url, want.hash) = (other.url, other.hash);
            return Ok(notes);
        }
    }
    let _ = fs::remove_dir_all(dir);
    Err(why)
}

/// What the install in `dir` misses on this machine. A flatpak brings its own system.
fn look(name: &str, pkg: &Pkg, dir: &Path) -> needs::Needs {
    match pkg.kind().0 {
        "flathub" => needs::Needs::default(),
        // a toolchain nobody listed has no commands, but it has to start all the same
        tools::SECTION => needs::look(dir, &tools::programs(pkg, dir)),
        _ => needs::look(dir, &bins(name, pkg, dir).unwrap_or_default()),
    }
}

/// The asset for the other libc in the release `lock` came from, if grabbit picked that one itself.
fn other_build(pkg: &Pkg, lock: &Lock) -> Option<Lock> {
    let picked = pkg.asset.is_none() && pkg.build.is_none() && pkg.r#ref.is_none();
    // (uv only with a published hash, as in tools::resolve)
    let (src, hashed) = match pkg.kind() {
        (tools::SECTION, id) if id.starts_with("uv@") => (tools::UV, true),
        (k, _) if FORGES.contains(&k) && picked => (pkg.src.as_str(), false),
        _ => return None,
    };
    let pkg = Pkg { src: src.into(), ..Default::default() };
    let (kind, id) = pkg.kind();
    // zq: a release older than the forge's newest 100 isn't found, and gets no second try
    let release = releases(kind, id).ok()?.0.into_iter().find(|r| r["tag_name"] == lock.version.as_str())?;
    let other = release_lock(&pkg, &release, !file_part(lock.url.as_deref()?).contains("musl")).ok()?;
    (other.url != lock.url && (other.hash.is_some() || !hashed)).then_some(other)
}

/// The file name in a URL.
fn file_part(url: &str) -> &str {
    url.split(['?', '#']).next().and_then(|p| p.rsplit('/').next()).unwrap_or(url)
}

/// Upstream has nothing newer than `old`. A libs entry compares its pins by name and version:
/// pip and uv spell some names differently (PyYAML, pyyaml).
fn same_resolution(old: &Lock, new: &Lock) -> bool {
    let list = |l: &Lock| l.version.split('-').next().map(String::from);
    let pins = |l: &Lock| -> Option<std::collections::BTreeSet<String>> {
        Some(l.pins.as_ref()?.iter().map(|p| p.split_once("==").map_or(p.clone(), |(n, v)| format!("{}=={v}", search::py_norm(n)))).collect())
    };
    (new.version == old.version && new.url == old.url) || (new.pins.is_some() && list(old) == list(new) && pins(old) == pins(new))
}

/// Link one prepared package and lock it; return the command names it links.
/// The lock entry only changes once the new version is in place,
/// so a failed update leaves the old version installed and linked.
fn commit_one(paths: &Paths, name: &str, pkg: &Pkg, prep: Prepared, lock: &mut BTreeMap<String, Lock>, out: &mut ui::Group) -> Res<Vec<String>> {
    let Prepared { mut want, dir, replacement, held, notes } = prep;
    let old = lock.get(name);
    let v = &want.version;
    let (change, changed) = match old.map(|o| o.version.as_str()) {
        None => (ui::Change::New(v), true),
        Some(o) if o != v => (ui::Change::Up(o, v), true),
        Some(_) if replacement => (ui::Change::New(v), true),
        Some(_) if held => (ui::Change::Held(v), true),
        Some(_) => (ui::Change::Same(v), false),
    };
    out.line(ui::pkg_line(name, out.width, change), changed);
    for n in notes {
        out.line(format!("    {} {n}", ui::yellow("!")), true);
    }
    let bins = bins(name, pkg, &dir)?;
    let previous_dir = old.map(|o| paths.installed_dir(name, o));
    let destination = pkg.dest.as_deref().map(expand_dest).transpose()?;
    let mut links = LinkChanges::default();
    if let Some(d) = &destination {
        link_dest(d, &dir, previous_dir.as_deref(), &mut links)?;
    }
    link(paths, &bins, &mut links)?;
    if let (tools::SECTION, key) = pkg.kind() {
        for at in tools::links(&paths.store, key, v) {
            fs::create_dir_all(at.parent().unwrap_or(&paths.store)).map_err(|e| e.to_string())?;
            links.set(at.clone(), &dir, fs::read_link(&at).ok())?;
        }
    }
    let mut flatpak = match pkg.kind() {
        ("flathub", id) => Some(FlatpakChange::pin(id, want.hash.as_deref().ok_or("lock entry has no commit")?)?),
        _ => None,
    };
    want.dest = destination.map(|d| d.display().to_string());
    want.source = Some(pkg.kind().0.to_string());
    let previous = lock.insert(name.to_string(), want);
    if let Err(e) = save_lock(paths, lock) {
        match previous {
            Some(old) => { lock.insert(name.to_string(), old); }
            None => { lock.remove(name); }
        }
        return Err(e);
    }
    links.commit();
    if let Some(change) = &mut flatpak {
        change.changed = false;
    }
    if let (Some(dir), Some(old)) = (previous_dir, previous.and_then(|o| o.dest)) {
        let old = Path::new(&old);
        let current = lock[name].dest.as_deref().map(|d| dest_key(Path::new(d)));
        if current.as_ref() != Some(&dest_key(old)) {
            unlink_dest(old, &dir);
        }
    }
    let desktop = if dir.join(APPIMAGE_RUN).exists() {
        match bins.iter().find(|(_, target)| *target == dir.join(APPIMAGE_RUN)) {
            Some((cmd, _)) => export_appimage_desktop(paths, name, cmd, &dir),
            None => Ok(()),
        }
    } else if let Ok(id) = fs::read_to_string(dir.join(FLATPAK_ID)) {
        export_flatpak_desktop(paths, name, &id)
    } else if let (Some(app), Some((cmd, _))) = (electron_app(&dir), bins.iter().find(|(c, _)| c == name).or(bins.first())) {
        write_electron_desktop(paths, name, cmd, &app)
    } else {
        Ok(())
    };
    if let Err(e) = desktop {
        eprintln!("{} {name}: menu entry not updated: {e}", ui::yellow("warning:"));
    }
    Ok(bins.into_iter().map(|(b, _)| b).collect())
}

/// A lock entry's version and artifact name a store dir safely (both become a path part).
fn lock_entry_ok(entry: &Lock) -> bool {
    let artifact_ok = entry.artifact.as_deref().is_none_or(|a| {
        a.strip_prefix(".artifact-").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    artifact_ok && valid_version(&entry.version)
}

fn valid_version(v: &str) -> bool {
    !matches!(v, "" | "." | "..") && v.len() <= 100 && !v.contains(char::is_whitespace)
}

fn install_spec(pkg: &Pkg) -> Res<String> {
    let inputs = serde_json::to_string(&(&pkg.src, &pkg.asset, &pkg.version, &pkg.url, &pkg.hash, &pkg.build, &pkg.libs)).map_err(|e| e.to_string())?;
    // `verify` and `ref` join only when set, so existing specs stay the same; adding verify
    // re-downloads (and so checks) what is installed
    let mut extra = String::new();
    if let Some(v) = &pkg.verify {
        extra += &format!("\nverify={v}");
    }
    if let Some(r) = &pkg.r#ref {
        extra += &format!("\nref={r}");
    }
    sha256(&format!("{inputs}{extra}"))
}

/// A git branch, tag or commit name safe in a URL path or query: no leading `-` or `/`, no
/// `..`, no `//`, nothing outside letters, digits and `. _ / -`.
fn git_ref_ok(r: &str) -> bool {
    !r.is_empty()
        && r.len() <= 200
        && !r.starts_with(['-', '/', '.'])
        && !r.ends_with(['/', '.'])
        && !r.contains("..")
        && !r.contains("//")
        && r.chars().all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
}

/// `ref`'s current commit on the forge and that commit's source tarball.
fn ref_commit(kind: &str, repo: &str, r: &str) -> Res<(String, String)> {
    let hex = |s: &str| s.len() >= 12 && s.chars().all(|c| c.is_ascii_hexdigit());
    let (sha, url) = match kind {
        "github" => {
            let c = json(&format!("https://api.github.com/repos/{repo}/commits/{r}"))?;
            let sha = text(&c["sha"], "commit sha")?;
            let url = format!("https://github.com/{repo}/archive/{sha}.tar.gz");
            (sha, url)
        }
        "gitlab" => {
            let project = repo.replace('/', "%2F");
            let c = json(&format!("https://gitlab.com/api/v4/projects/{project}/repository/commits/{}", r.replace('/', "%2F")))?;
            let sha = text(&c["id"], "commit id")?;
            let url = format!("https://gitlab.com/api/v4/projects/{project}/repository/archive.tar.gz?sha={sha}");
            (sha, url)
        }
        "codeberg" | "forgejo" => {
            let (host, repo) = match kind {
                "codeberg" => ("codeberg.org", repo),
                _ => repo.split_once('/').ok_or("forgejo needs HOST/OWNER/REPO")?,
            };
            let list = json(&format!("https://{host}/api/v1/repos/{repo}/commits?sha={r}&limit=1&stat=false&verification=false&files=false"))?;
            let sha = text(&list[0]["sha"], "commit sha")?;
            let url = format!("https://{host}/{repo}/archive/{sha}.tar.gz");
            (sha, url)
        }
        _ => return Err(format!("{kind} has no git refs")),
    };
    if !hex(&sha) {
        return Err(format!("{repo}: {r} resolved to {sha:?}, not a commit"));
    }
    Ok((sha, url))
}

/// `verify:` values: `attestation` (github and appimage), `attestation:OWNER/REPO` (feed),
/// `minisign:KEY` (any download source). Not with `build`: that downloads the source tarball.
fn verify_spec_ok(section: &str, v: &str, build: bool) -> Result<(), String> {
    if build {
        return Err("verify checks a release asset; it doesn't go with build".into());
    }
    let repo_ok = |r: &str| r.split('/').count() == 2 && r.split('/').all(|x| !x.is_empty() && !x.starts_with('-') && x.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c)));
    match v.split_once(':') {
        None if v == "attestation" && ["github", "appimage"].contains(&section) => Ok(()),
        None if v == "attestation" => Err(format!("a {section} entry names the repo: verify: attestation:OWNER/REPO (feed only; attestations are GitHub's)")),
        Some(("attestation", r)) if section == "feed" && repo_ok(r) => Ok(()),
        Some(("attestation", _)) if section == "feed" => Err("verify: attestation:OWNER/REPO".into()),
        Some(("attestation", _)) => Err("attestation:OWNER/REPO is for feed entries; github and appimage use verify: attestation".into()),
        Some(("minisign", k)) if (40..=120).contains(&k.len()) && k.chars().all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c)) => Ok(()),
        Some(("minisign", _)) => Err("verify: minisign:KEY takes the base64 public key (the line after the comment in its .pub file)".into()),
        _ => Err("verify is attestation, attestation:OWNER/REPO (feed) or minisign:PUBLIC_KEY".into()),
    }
}

/// Check `file` (downloaded from `url`) against the package's `verify:`; nothing without one.
fn verify_signature(p: &Pkg, url: &str, file: &Path) -> Res<()> {
    let Some(v) = &p.verify else { return Ok(()) };
    let fail = |what: &str, e: String| format!("{what} check failed: {e}");
    match v.split_once(':') {
        Some(("minisign", key)) => {
            let sig = file.with_extension("dl-minisig");
            let got = run(Command::new("curl").args(["-q", "-fsSLg", "--proto", "=https", "--proto-redir", "=https", "-A", "grabbit", "-o"]).arg(&sig).arg("--url").arg(match url.split_once('?') {
                Some((path, query)) => format!("{path}.minisig?{query}"),
                None => format!("{url}.minisig"),
            }));
            let r = got.and_then(|_| run(Command::new("minisign").args(["-V", "-q", "-P", key, "-m"]).arg(file).arg("-x").arg(&sig)));
            let _ = fs::remove_file(&sig);
            r.map(drop).map_err(|e| fail("minisign", e))
        }
        _ => {
            let repo = match (v.split_once(':'), p.kind()) {
                (Some((_, r)), _) => r,
                (None, (_, r)) => r,
            };
            run(Command::new("gh").args(["attestation", "verify"]).arg(file).args(["--repo", repo])).map(drop).map_err(|e| fail("attestation", e))
        }
    }
}

/// Install-input changes detectable from the version or URL, even without a spec hash.
fn legacy_inputs_changed(pkg: &Pkg, old: &Lock) -> Res<bool> {
    if old.spec.is_some() {
        return Ok(false);
    }
    if pkg.verify.is_some() || pkg.r#ref.is_some() {
        return Ok(true); // can't tell whether the install was checked: download it again
    }
    let libs = libs_hash(pkg)?.is_some_and(|h| !old.version.starts_with(&h));
    let flathub = matches!(pkg.kind(), ("flathub", id) if old.url.as_deref() != Some(id));
    let asset = pkg.build.is_none() && pkg.asset.as_ref().is_some_and(|a| !old.url.as_deref().is_some_and(|u| u.ends_with(a.as_str())));
    Ok(libs || flathub || asset)
}

fn check(pkgs: &BTreeMap<String, Pkg>, lock: &BTreeMap<String, Lock>, notify: bool, env_news: Vec<String>) -> Res<()> {
    let env_count = env_news.len();
    let mut updates = env_news;
    let width = pkgs.keys().map(|n| n.chars().count()).max().unwrap_or(0);
    // grabbit's own toolchains move with `update`; only the ones you list are news
    for (name, pkg) in pkgs.iter().filter(|(_, p)| p.kind().0 != tools::SECTION || p.names != tools::Names::Hidden) {
        match resolve(pkg) {
            Ok(new) => {
                let cur = lock.get(name).map_or("not installed", |l| l.version.as_str());
                if lock.get(name).is_some_and(|l| l.version == new.version || same_resolution(l, &new)) {
                    continue;
                }
                // shown, but not an update: grabbit update leaves it alone
                if pkg.hold == Some(Hold::Keep) && lock.contains_key(name) {
                    println!("{}", ui::pkg_line(name, width, ui::Change::Held(&format!("{cur}, newest {}", new.version))));
                    continue;
                }
                updates.push(format!("{name}: {cur} -> {}", new.version));
                println!("{}", ui::pkg_line(name, width, ui::Change::Up(cur, &new.version)));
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
    resolve_for(p, musl_system())
}

/// What `p` installs from a forge's release.
fn release_lock(p: &Pkg, rel: &Value, musl: bool) -> Res<Lock> {
    let (kind, repo) = p.kind();
    let lock = |version, url, hash| Ok(Lock { version, url, hash, ..Default::default() });
    let tag = text(&rel["tag_name"], "release tag")?;
    if p.build.is_some() {
        let url = match kind {
            "github" => format!("https://github.com/{repo}/archive/refs/tags/{tag}.tar.gz"),
            _ => text(&rel["tarball_url"], "source tarball")?,
        };
        return lock(tag, Some(url), None);
    }
    let assets = rel["assets"].as_array().map_or(&[][..], Vec::as_slice);
    let asset = match &p.asset {
        Some(want) => assets.iter().find(|a| a["name"].as_str().is_some_and(|n| n.ends_with(want.as_str()))),
        None if kind == "appimage" => pick_appimage(assets),
        None => pick_asset(assets, repo.rsplit('/').next().unwrap_or(repo), musl),
    };
    let asset = asset.ok_or(format!("{tag} has no linux {} asset; set `asset`", env::consts::ARCH))?;
    let url = text(&asset["browser_download_url"], "asset url")?;
    lock(tag, Some(url), asset_hash(assets, asset)?)
}

/// `musl`: take a release's musl build over its glibc one.
fn resolve_for(p: &Pkg, musl: bool) -> Res<Lock> {
    let lock = |version, url, hash| Ok(Lock { version, url, hash, ..Default::default() });
    if let (Some(libs), Some(h)) = (&p.libs, libs_hash(p)?) {
        let pins = tools::resolve_libs(p, libs)?;
        let version = format!("{h}-{}", &sha256(&pins.join("\n"))?[..8]);
        return Ok(Lock { version, pins: Some(pins), ..Default::default() });
    }
    let prefix = match &p.hold {
        Some(Hold::Prefix(x)) => Some(x.as_str()),
        _ => None,
    };
    let pick = |versions: Vec<String>, what: &str| -> Res<String> {
        let x = prefix.unwrap_or_default();
        newest_held(x, versions.iter().map(String::as_str)).map(String::from).ok_or(format!("no {what} version matches hold \"{x}\""))
    };
    match p.kind() {
        (tools::SECTION, key) => tools::resolve(key, musl),
        // appimage: a GitHub release's AppImage
        (kind, repo) if FORGES.contains(&kind) && p.r#ref.is_some() => {
            let r = p.r#ref.as_deref().unwrap_or_default();
            let (sha, url) = ref_commit(kind, repo, r)?;
            // a commit given as the ref is its own version; a branch or tag shows its name too
            let is_sha = r.len() >= 7 && r.chars().all(|c| c.is_ascii_hexdigit()) && sha.starts_with(r);
            let version = match is_sha {
                true => sha[..12].to_string(),
                false => format!("{}-{}", r.replace('/', "-"), &sha[..7]),
            };
            lock(version, Some(url), None)
        }
        (kind, _) if FORGES.contains(&kind) || kind == "appimage" => release_lock(p, &release(p, prefix)?, musl),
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
        ("npm", name) if prefix.is_some() => lock(pick(npm_versions(name)?, "npm")?, None, None),
        ("npm", name) => {
            let v = json(&format!("https://registry.npmjs.org/{name}/latest"))?;
            lock(text(&v["version"], "npm version")?, None, None)
        }
        ("pypi", name) => {
            let v = json(&format!("https://pypi.org/pypi/{name}/json"))?;
            match prefix {
                Some(_) => lock(pick(pypi_versions(&v), "pypi")?, None, None),
                None => lock(text(&v["info"]["version"], "pypi version")?, None, None),
            }
        }
        ("cargo", name) => {
            let v = json(&format!("https://crates.io/api/v1/crates/{name}"))?;
            if prefix.is_some() {
                return lock(pick(cargo_versions(&v), "crate")?, None, None);
            }
            let c = &v["crate"];
            let version = text(&c["max_stable_version"], "crate version").or_else(|_| text(&c["max_version"], "crate version"))?;
            lock(version, None, None)
        }
        // the module that holds the package: the longest prefix of its path the proxy knows
        // the module that holds the package: the longest prefix of its path the go tool finds,
        // through your GOPROXY / GOPRIVATE like the install
        ("go", path) => {
            let (module, latest) = go_module(path)?;
            match prefix {
                Some(_) => lock(pick(go_versions(module)?, "go")?, None, None),
                None => lock(text(&latest["Version"], "go version")?, None, None),
            }
        }
        ("gem", name) if prefix.is_some() => lock(pick(gem_versions(name)?, "gem")?, None, None),
        ("gem", name) => {
            let v = json(&format!("https://rubygems.org/api/v1/gems/{name}.json"))?;
            lock(text(&v["version"], "gem version")?, None, None)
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
            // asset: a GitHub-style release's file by name, so a reordered assets list can't move it
            if let Some(want) = &p.asset {
                let assets = doc.as_ref().and_then(|d| d["assets"].as_array()).ok_or(format!("{url} has no assets list for `asset`"))?;
                let a = assets.iter().find(|a| a["name"].as_str().is_some_and(|n| n.ends_with(want.as_str()))).ok_or(format!("{version} has no asset ending in {want}"))?;
                return lock(version, Some(text(&a["browser_download_url"], "asset url")?), asset_hash(assets, a)?);
            }
            let url = match p.url.as_deref().ok_or("feed source needs `url` or `asset`")? {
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
        _ => Err(format!("unknown src {:?}; use a {} section or an https:// feed", p.src, SOURCES.join(", "))),
    }
}

fn npm_versions(name: &str) -> Res<Vec<String>> {
    // the install metadata: the same versions without readmes, a fraction of the size
    let url = format!("https://registry.npmjs.org/{name}");
    let v: Value = serde_json::from_str(&curl_with(&url, &["-H", "Accept: application/vnd.npm.install-v1+json"])?).map_err(|e| format!("{url}: {e}"))?;
    Ok(v["versions"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default())
}

/// The versions with files, not all of them yanked.
fn pypi_versions(v: &Value) -> Vec<String> {
    let ok = |f: &Value| f.as_array().is_some_and(|f| f.iter().any(|x| x["yanked"] != true));
    v["releases"].as_object().map(|m| m.iter().filter(|(_, f)| ok(f)).map(|(k, _)| k.clone()).collect()).unwrap_or_default()
}

fn cargo_versions(v: &Value) -> Vec<String> {
    v["versions"].as_array().into_iter().flatten().filter(|x| x["yanked"] != true).filter_map(|x| x["num"].as_str().map(String::from)).collect()
}

/// A crate's unyanked versions from the index cargo itself reads, for search: a CDN without the
/// API's one request a second. Unlike the API it needs the crate's own - and _, which hits have.
fn crate_index(name: &str) -> Res<Vec<String>> {
    let n = name.to_lowercase();
    if n.is_empty() || !n.chars().all(|c| c.is_ascii_alphanumeric() || "_-".contains(c)) {
        return Err(format!("{name:?} is not a crate name"));
    }
    let dir = match n.len() {
        1 | 2 => n.len().to_string(),
        3 => format!("3/{}", &n[..1]),
        _ => format!("{}/{}", &n[..2], &n[2..4]),
    };
    let lines = curl(&format!("https://index.crates.io/{dir}/{n}"))?;
    let all: Vec<Value> = lines.lines().map(serde_json::from_str).collect::<Result<_, _>>().map_err(|e| format!("crates.io index: {e}"))?;
    Ok(all.iter().filter(|v| v["yanked"] != true).filter_map(|v| v["vers"].as_str().map(String::from)).collect())
}

fn gem_versions(name: &str) -> Res<Vec<String>> {
    let v = json(&format!("https://rubygems.org/api/v1/versions/{name}.json"))?;
    Ok(v.as_array().into_iter().flatten().filter_map(|x| x["number"].as_str().map(String::from)).collect())
}

/// `go list -m -json ARGS` with grabbit's module cache; None when the go tool says there is no
/// such module (so the caller can try the parent path), an error for anything else (network).
fn go_query(args: &[&str]) -> Res<Option<Value>> {
    let paths = Paths::new()?;
    let out = go_cmd(&tools::go_for_queries(&paths)?, &paths.store.join(".go"))?.args(["list", "-m", "-json"]).args(args).stdin(Stdio::null()).output().map_err(|e| format!("go: {e}"))?;
    let err = String::from_utf8_lossy(&out.stderr);
    match out.status.success() && err.trim().is_empty() {
        true => serde_json::from_slice(&out.stdout).map(Some).map_err(|e| format!("go list: {e}")),
        false if no_such_module(&err) => Ok(None),
        false => Err(err.trim().to_string()),
    }
}

/// The proxy has none, or a site that hosts its own import paths answers 404 for one.
fn no_such_module(err: &str) -> bool {
    ["no matching versions", "not found", "404 Not Found", "410 Gone"].iter().any(|w| err.contains(w))
}

/// The module that holds a package path (the longest prefix the go tool finds) and its latest.
fn go_module(path: &str) -> Res<(&str, Value)> {
    let mut module = path;
    loop {
        if let Some(v) = go_query(&[&format!("{module}@latest")])? {
            return Ok((module, v));
        }
        module = module.rsplit_once('/').map(|(m, _)| m).filter(|m| m.contains('/')).ok_or(format!("no Go module holds {path}"))?;
    }
}

fn go_versions(module: &str) -> Res<Vec<String>> {
    let v = go_query(&["-versions", module])?.unwrap_or_default();
    Ok(v["Versions"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect())
}

/// Every upstream version `grabbit versions` lists, newest first: the same lists a hold prefix
/// picks from (releases that are out, unyanked registry versions).
fn versions(p: &Pkg) -> Res<Vec<String>> {
    let mut all = match p.kind() {
        _ if p.libs.is_some() => return Err("a libs entry is versioned by its list; pin versions inside it".into()),
        // already newest first, by date: tags (rust-v1.2, GE-Proton10-3) needn't sort as versions
        (kind, id) if FORGES.contains(&kind) || kind == "appimage" => {
            let (mut list, pre) = releases(kind, id)?;
            list.retain(|r| installable(p, r));
            return Ok(release_tags(&list, pre));
        }
        ("npm", name) => npm_versions(name)?,
        ("pypi", name) => pypi_versions(&json(&format!("https://pypi.org/pypi/{name}/json"))?),
        ("cargo", name) if SEARCHING.load(std::sync::atomic::Ordering::Relaxed) => crate_index(name)?,
        ("cargo", name) => cargo_versions(&json(&format!("https://crates.io/api/v1/crates/{name}"))?),
        ("go", path) => go_versions(go_module(path)?.0)?,
        ("gem", name) => gem_versions(name)?,
        (tools::SECTION, key) => tools::versions(key)?,
        ("flathub", _) => return Err("Flathub keeps only the current build; see `flatpak remote-info --log --user flathub ID`".into()),
        ("feed", _) => return Err("a feed names only its current version".into()),
        (kind, _) => return Err(format!("{kind} has no version list")),
    };
    all.sort_by_key(|v| std::cmp::Reverse(version_key(v)));
    all.dedup();
    Ok(all)
}

/// `grabbit versions SPEC`: a packages.yaml key, or SOURCE:ID (listed or not). Marks the
/// locked version and, under a prefix hold, the versions the hold takes.
fn print_versions(spec: &str, plain: &BTreeMap<String, Pkg>, envs: &BTreeMap<String, env_pkg::Env>, lock: &BTreeMap<String, Lock>, all: bool) -> Res<()> {
    const SHOWN: usize = 20;
    let adhoc;
    let (key, pkg) = match plain.get_key_value(spec) {
        Some((k, p)) => (Some(k.as_str()), p),
        None => {
            let (section, id) = spec.split_once(':').ok_or(format!("{spec} is neither a packages.yaml key nor SOURCE:NAME"))?;
            if envs.contains_key(section) {
                return Err(format!("environment packages come from the distro's repos; try grabbit env {section} plan {id}"));
            }
            if !SOURCES.contains(&section) && section != tools::SECTION {
                return Err(format!("unknown source '{section}' [possible values: {}, {}]", SOURCES.join(", "), tools::SECTION));
            }
            let src = match section {
                "feed" => id.to_string(),
                _ => {
                    source_id_ok(section, id)?;
                    format!("{section}:{id}")
                }
            };
            match plain.iter().find(|(_, p)| p.src == src) {
                Some((k, p)) => (Some(k.as_str()), p),
                None => {
                    adhoc = Pkg { src, ..Default::default() };
                    (None, &adhoc)
                }
            }
        }
    };
    let mut list = versions(pkg)?;
    let locked = key.and_then(|k| lock.get(k)).map(|l| l.version.as_str());
    // registries: pre-releases (a version with letters, the rule hold prefixes use) only with
    // --all or when locked; forge lists already leave out releases flagged as pre-releases
    let registry = !FORGES.contains(&pkg.kind().0) && pkg.kind().0 != "appimage";
    let mut hidden = 0;
    if registry && !all {
        let before = list.len();
        list.retain(|v| Some(v.as_str()) == locked || !v.trim_start_matches('v').contains(|c: char| c.is_ascii_alphabetic()));
        hidden = before - list.len();
    }
    if hidden > 0 {
        eprintln!("{}", ui::dim(format!("{hidden} pre-releases left out (--all lists them)")));
    }
    if list.is_empty() {
        println!("No published versions");
        return Ok(());
    }
    let prefix = match &pkg.hold {
        Some(Hold::Prefix(p)) => Some(p.as_str()),
        _ => None,
    };
    let shown = if all { list.len() } else { list.len().min(SHOWN) };
    for v in &list[..shown] {
        let mut notes = Vec::new();
        if Some(v.as_str()) == locked {
            notes.push("locked");
        }
        if prefix.is_some_and(|p| hold_matches(p, v)) {
            notes.push("in hold");
        }
        match notes.is_empty() {
            true => println!("{v}"),
            false => println!("{v}  {}", ui::dim(format!("({})", notes.join(", ")))),
        }
    }
    if shown < list.len() {
        eprintln!("{}", ui::dim(format!("… {} older (--all lists them)", list.len() - shown)));
    }
    if let Some(l) = locked.filter(|l| !list[..shown].iter().any(|v| v == l)) {
        eprintln!("{}", ui::dim(format!("locked: {l}")));
    }
    Ok(())
}

/// The hash the release vouches for: the forge's own `digest` (GitHub), else the asset's line in
/// a checksum file published beside it (`checksums.txt`, `SHA256SUMS`, `<asset>.sha256`). None
/// when there's neither, and the first download gets pinned as it is.
fn asset_hash(assets: &[Value], asset: &Value) -> Res<Option<String>> {
    if let Some(d) = asset["digest"].as_str() {
        return Ok(Some(d.to_string()));
    }
    let Some(name) = asset["name"].as_str() else { return Ok(None) };
    for sums in assets.iter().filter(|a| a["name"].as_str().is_some_and(|n| is_checksum_file(n, name))) {
        // unreachable or odd: as if there were none (the download then pins its own hash)
        let Some(url) = sums["browser_download_url"].as_str().filter(|u| download_url_ok(u)) else { continue };
        let Ok(body) = run(Command::new("curl").args(["-q", "-fsSLg", "--max-time", "60", "--proto", "=https", "--proto-redir", "=https", "-A", "grabbit", "--url", url])) else { continue };
        if let Some(h) = checksum_for(&body, name) {
            return Ok(Some(h));
        }
    }
    Ok(None)
}

/// `file` is a checksum list (or `asset`'s own checksum file), not a signature or another asset's.
fn is_checksum_file(file: &str, asset: &str) -> bool {
    let f = file.to_lowercase();
    if let Some(ext) = file.strip_prefix(asset) {
        return [".sha256", ".sha256sum", ".sha512", ".sha512sum"].contains(&ext.to_lowercase().as_str());
    }
    let list = f.contains("checksum") || f.contains("sha256sum") || f.contains("sha512sum");
    let ext_ok = f.ends_with(".txt") || f.ends_with(".sha256") || f.ends_with(".sha512") || !f.contains('.');
    list && ext_ok && f.len() <= 100
}

/// `asset`'s hash from a checksum list: `HEX  name`, `HEX *name`, BSD `SHA256 (name) = HEX`,
/// or a lone `HEX` (a single-asset file).
fn checksum_for(body: &str, asset: &str) -> Option<String> {
    let tag = |hex: &str| {
        let algo = match hex.len() {
            64 => "sha256",
            128 => "sha512",
            _ => return None,
        };
        hex.chars().all(|c| c.is_ascii_hexdigit()).then(|| format!("{algo}:{}", hex.to_lowercase()))
    };
    let lines: Vec<&str> = body.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let mut by_base = Vec::new();
    for l in &lines {
        if let Some((head, hex)) = l.split_once(") = ") {
            if head.split_once(" (").is_some_and(|(_, n)| n.trim_start_matches("./") == asset) {
                return tag(hex.trim());
            }
            continue;
        }
        let mut parts = l.split_whitespace();
        let (Some(hex), Some(file)) = (parts.next(), parts.next()) else { continue };
        let file = file.trim_start_matches('*').trim_start_matches("./");
        if file == asset {
            return tag(hex);
        }
        if file.rsplit('/').next() == Some(asset) {
            by_base.push(hex);
        }
    }
    // only under a directory (dist/x.tgz): fine when one line has it, ambiguous when several do
    match by_base.as_slice() {
        [hex] => return tag(hex),
        [_, _, ..] => return None,
        [] => {}
    }
    match lines.as_slice() {
        [only] if !only.contains(char::is_whitespace) => tag(only),
        _ => None,
    }
}

/// A forge release in GitHub's shape (`tag_name`, `assets[].name`, `.browser_download_url`,
/// `.digest`, plus `tarball_url`): the latest, or with a hold prefix the newest it takes.
fn release(p: &Pkg, prefix: Option<&str>) -> Res<Value> {
    let (kind, id) = p.kind();
    let newest = |(mut list, pre): (Vec<Value>, &str)| -> Res<Value> {
        list.retain(|r| installable(p, r));
        let x = prefix.unwrap_or_default();
        let tags = release_tags(&list, pre);
        let tag = newest_held(x, tags.iter().map(String::as_str)).ok_or(format!("no release of {id} matches hold \"{x}\""))?;
        Ok(list.into_iter().find(|r| r["tag_name"] == tag).unwrap_or_default())
    };
    match (kind, prefix) {
        ("github" | "appimage", None) => json(&format!("https://api.github.com/repos/{id}/releases/latest")),
        ("codeberg" | "forgejo", None) => {
            let (host, repo) = forgejo_host(kind, id)?;
            json(&format!("https://{host}/api/v1/repos/{repo}/releases/latest"))
        }
        ("gitlab", None) => releases(kind, id)?.0.into_iter().find(|r| r["upcoming"] != true).ok_or(format!("{id} has no releases")),
        _ => newest(releases(kind, id)?),
    }
}

/// Whether an appimage: release has the file its entry would install (some publish only an
/// update package). Other kinds say so when they resolve.
fn installable(p: &Pkg, release: &Value) -> bool {
    let assets = release["assets"].as_array().map_or(&[][..], Vec::as_slice);
    match &p.asset {
        _ if p.kind().0 != "appimage" => true,
        Some(want) => assets.iter().any(|a| a["name"].as_str().is_some_and(|n| n.ends_with(want.as_str()))),
        None => pick_appimage(assets).is_some(),
    }
}

/// The tags of the published releases in `list` (no drafts, nothing flagged `pre`).
fn release_tags(list: &[Value], pre: &str) -> Vec<String> {
    list.iter().filter(|r| r[pre] != true && r["draft"] != true).filter_map(|r| r["tag_name"].as_str().map(String::from)).collect()
}

fn forgejo_host<'a>(kind: &str, id: &'a str) -> Res<(&'a str, &'a str)> {
    match kind {
        "codeberg" => Ok(("codeberg.org", id)),
        _ => id.split_once('/').ok_or("forgejo needs HOST/OWNER/REPO".into()),
    }
}

/// A forge's recent releases, newest first, in GitHub's shape, and the field that flags a
/// release as not out yet (`prerelease`, GitLab's `upcoming`).
fn releases(kind: &str, id: &str) -> Res<(Vec<Value>, &'static str)> {
    let array = |v: Res<Value>| v?.as_array().cloned().ok_or(format!("{id}: the releases list is not a list"));
    match kind {
        // zq: one page of 100; a prefix older than the last 100 releases is not found
        "github" | "appimage" => Ok((array(json(&format!("https://api.github.com/repos/{id}/releases?per_page=100")))?, "prerelease")),
        "codeberg" | "forgejo" => {
            let (host, repo) = forgejo_host(kind, id)?;
            Ok((array(json(&format!("https://{host}/api/v1/repos/{repo}/releases?limit=50")))?, "prerelease"))
        }
        "gitlab" => {
            let (host, project) = ("gitlab.com", id);
            // newest first; GitLab has no draft flag, an upcoming release isn't out yet
            let list: Vec<Value> = array(json(&format!("https://{host}/api/v4/projects/{}/releases?per_page=100", project.replace('/', "%2F"))))?
                .into_iter()
                .map(|r| {
                    let links = r["assets"]["links"].as_array().cloned().unwrap_or_default();
                    let assets: Vec<Value> = links.iter().map(|l| serde_json::json!({
                        "name": l["name"],
                        "browser_download_url": l["direct_asset_url"].as_str().or(l["url"].as_str()),
                    })).collect();
                    let tarball = r["assets"]["sources"].as_array().into_iter().flatten().find(|s| s["format"] == "tar.gz").map(|s| s["url"].clone());
                    serde_json::json!({ "tag_name": r["tag_name"], "assets": assets, "tarball_url": tarball, "upcoming": r["upcoming_release"] })
                })
                .collect();
            Ok((list, "upcoming"))
        }
        _ => Err(format!("{kind} has no releases")),
    }
}

/// `go` with grabbit's module cache (`<store>/.go`, shared by every go package; prune skips
/// dot-entries), run outside any module. -modcacherw: deletable like any directory.
fn go_cmd(go: &Path, cache: &Path) -> Res<Command> {
    fs::create_dir_all(cache).map_err(|e| format!("{}: {e}", cache.display()))?;
    let mut c = Command::new(go);
    // your GOROOT names another Go
    c.env_remove("GOROOT").env("GOPATH", cache).env("GOMODCACHE", cache.join("mod")).env("GOFLAGS", "-modcacherw").env("GO111MODULE", "on").current_dir(cache);
    Ok(c)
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
    ".rpm", ".apk", ".whl", ".msi", ".exe", ".dmg", ".pkg", ".zst", ".gz", ".xz", ".bz2", ".7z",
];
const NOISE: &[&str] = &["linux", "unknown", "gnu", "musl", "static", "pc", "tar", "tgz", "zip", "gz", "xz", "zst", "bz2"];

/// Pick the release asset for this OS/arch/libc: fewest unexplained name tokens wins,
/// so `codex-x86_64-unknown-linux-musl.tar.gz` beats `codex-npm-linux-x64-0.1.tgz`.
fn pick_asset<'a>(assets: &'a [Value], repo: &str, musl: bool) -> Option<&'a Value> {
    let mine = match env::consts::ARCH {
        "x86_64" => ARCHES[0],
        "aarch64" => ARCHES[1],
        _ => &[],
    };
    pick_asset_for(assets, repo, mine, musl)
}

/// x86-64 microarchitecture level (`amd64-v3`, `x64_v3`, `amd64v3`): 2..=4, else 0 (plain build).
fn microarch_level(toks: &[&str], mine: &[&str]) -> u8 {
    let level = |t: &str| t.strip_prefix('v').and_then(|n| n.parse().ok()).filter(|n| (2..=4).contains(n));
    if mine != ARCHES[0] {
        return 0;
    }
    toks.iter()
        .enumerate()
        .find_map(|(i, t)| {
            let fused = mine.iter().find_map(|a| t.strip_prefix(a)).and_then(level);
            // amd64-v3, but not amd64-v2.3.0 (a version)
            let version_next = toks.get(i + 1).is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()));
            let after = (i > 0 && mine.contains(&toks[i - 1]) && !version_next).then(|| level(t)).flatten();
            fused.or(after)
        })
        .unwrap_or(0)
}

fn pick_asset_for<'a>(assets: &'a [Value], repo: &str, mine: &[&str], musl_system: bool) -> Option<&'a Value> {
    let is_version = |t: &str| t.trim_start_matches('v').starts_with(|c: char| c.is_ascii_digit());
    let tar_ext = |n: &str| ARCHIVES.iter().filter(|e| **e != ".zip").find(|e| n.ends_with(**e)).map(|e| n.len() - e.len());
    let names: Vec<String> = assets.iter().filter_map(|a| Some(a["name"].as_str()?.to_lowercase())).collect();
    // a zip next to a tarball of the same build: take the tarball (zips often drop the executable bit)
    let tar_stems: HashSet<&str> = names.iter().filter_map(|n| Some(&n[..tar_ext(n)?])).collect();
    assets
        .iter()
        .filter_map(|a| {
            let name = a["name"].as_str()?.to_lowercase();
            if !ARCHIVES.iter().any(|e| name.ends_with(e)) && SKIP_EXT.iter().any(|e| name.ends_with(e)) {
                return None;
            }
            if name.strip_suffix(".zip").is_some_and(|stem| tar_stems.contains(stem)) {
                return None;
            }
            let norm = name.replace("x86_64", "x64").replace("x86-64", "x64");
            let toks: Vec<&str> = norm.split(['-', '_', '.']).filter(|t| !t.is_empty()).collect();
            let has = |set: &[&str]| toks.iter().any(|t| set.contains(t));
            let musl = toks.contains(&"musl");
            let glibc = has(&["gnu", "glibc"]);
            let foreign_arch = ARCHES.iter().any(|set| *set != mine && has(set));
            if !toks.contains(&"linux") || has(OTHER_OS) || foreign_arch || (musl_system && glibc) {
                return None;
            }
            let level = microarch_level(&toks, mine);
            let named_arch = has(mine) || level > 0;
            let unexplained = toks
                .iter()
                .filter(|t| !NOISE.contains(t) && !mine.contains(t) && **t != repo && !is_version(t))
                .filter(|t| level == 0 || microarch_level(&[**t], mine) == 0)
                .count();
            // musl system: a musl build first, an unlabelled one only when there is none.
            // glibc system: prefer glibc builds (musl ones may be dynamically linked to musl).
            // A plain build beats a microarch level (v3 needs AVX2); among levels the lowest wins.
            Some(((musl_system && !musl, unexplained, level, !named_arch, musl != musl_system, name.len()), a))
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
        // an npm package's own command, renamed: through its launcher (see tools::npm_shims)
        let launcher = |f: &PathBuf| (p.kind().0 == "npm").then(|| f.strip_prefix(dir.join("bin")).ok()).flatten().map(|n| dir.join("shims").join(n)).filter(|s| s.exists());
        let file = |rel: &str| Some(glob_path(dir, rel)).map(|f| launcher(&f).unwrap_or(f)).unwrap_or_default();
        return Ok(b.iter().map(|(cmd, rel)| (cmd.clone(), file(rel))).collect());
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
    if kind == tools::SECTION {
        return Ok(tools::bins(p, dir));
    }
    if let Some(libs) = &p.libs {
        // the interpreter (through shims: a symlinked venv python doesn't find its venv), pip, and the libs' own scripts
        let mut out: Vec<_> = ["python", "python3"].iter().map(|c| (c.to_string(), dir.join("shims").join(c))).collect();
        out.extend(["pip", "pip3"].iter().map(|c| (c.to_string(), dir.join("bin").join(c))));
        for lib in libs {
            out.extend(pypi_scripts(lib, dir).into_iter().map(|s| (s.clone(), dir.join("bin").join(s))));
        }
        return Ok(out);
    }
    if kind == "gem" {
        let found: Vec<_> = read_dir(&dir.join("shims")).into_iter().filter_map(|f| Some((f.file_name()?.to_str()?.to_string(), f))).collect();
        return match found.is_empty() {
            true => Err(format!("gem {pkg} lists no executables; it is a library (set bin: to link one by hand)")),
            false => Ok(found),
        };
    }
    if matches!(kind, "npm" | "pypi" | "cargo" | "go") {
        // a venv's bin/ also holds every dependency's scripts; keep only the package's own
        let own = (kind == "pypi").then(|| pypi_scripts(pkg, dir));
        // npm's launchers; an install from before grabbit fetched Node has none
        let from = Some(dir.join("shims")).filter(|d| kind == "npm" && d.is_dir()).unwrap_or(dir.join("bin"));
        let found: Vec<_> = read_dir(&from)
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

/// `dir/rel`, where a `*` in a component matches any name (lib/python*/site-packages/...):
/// the newest match (numbers compare as numbers: python3.14 after python3.9) under which the
/// rest of the path exists. No match gives the literal path, for the caller's "not found".
fn glob_path(dir: &Path, rel: &str) -> PathBuf {
    fn walk(cur: &Path, parts: &[&str]) -> Option<PathBuf> {
        let Some((part, rest)) = parts.split_first() else {
            return fs::symlink_metadata(cur).is_ok().then(|| cur.to_path_buf());
        };
        let Some((pre, post)) = part.split_once('*') else {
            return walk(&cur.join(part), rest);
        };
        let key = |p: &PathBuf| {
            let n = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let nums: Vec<u64> = n.split(|c: char| !c.is_ascii_digit()).filter_map(|d| d.parse().ok()).collect();
            (nums, n)
        };
        let mut hits: Vec<PathBuf> = read_dir(cur)
            .into_iter()
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.len() >= pre.len() + post.len() && n.starts_with(pre) && n.ends_with(post)))
            .collect();
        hits.sort_by_key(key);
        hits.iter().rev().find_map(|h| walk(h, rest))
    }
    let parts: Vec<&str> = rel.split('/').collect();
    match rel.contains('*') {
        true => walk(dir, &parts).unwrap_or_else(|| dir.join(rel)),
        false => dir.join(rel),
    }
}

/// Script names a pip package installed into bin/, from its dist-info RECORD.
fn pypi_scripts(pkg: &str, venv: &Path) -> Vec<String> {
    let package = search::py_norm(pkg);
    let site_dirs = read_dir(&venv.join("lib")).into_iter().map(|py| py.join("site-packages"));
    let dist_info = site_dirs.flat_map(|d| read_dir(&d)).find(|d| {
        let n = d.file_name().unwrap_or_default().to_string_lossy();
        n.ends_with(".dist-info") && n.split_once('-').is_some_and(|(project, _)| search::py_norm(project) == package)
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
/// `label` ("name old → new") heads the output of the installs that compile (`build`, cargo).
fn install(p: &Pkg, lock: &mut Lock, dir: &Path, label: &str) -> Res<()> {
    if p.kind().0 != "flathub" {
        let _ = fs::remove_dir_all(dir);
    }
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let v = lock.version.clone();
    let store = dir.parent().and_then(Path::parent).ok_or("store dir has no parent")?;
    match p.kind() {
        (tools::SECTION, key) if key.starts_with("python@") => tools::install_python(store, p, &v, dir)?,
        ("npm", name) => {
            let args = ["install", "-g", "--no-fund", "--no-audit", "--loglevel=error", "--prefix"];
            run(tools::npm_for(store, p)?.args(args).arg(dir).arg(format!("{name}@{v}")))?;
            tools::npm_shims(store, p, dir)?;
        }
        ("pypi", name) => {
            tools::install_venv(store, p, lock.pins.as_deref(), &format!("{name}=={v}"), dir)?;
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
            fs::write(dir.join(FLATPAK_ID), id).map_err(|e| e.to_string())?;
            let f = dir.join(FLATPAK_RUN);
            let body = format!("#!/bin/sh\nexec flatpak run {id} \"$@\"\n");
            fs::write(&f, body).and_then(|_| fs::set_permissions(&f, fs::Permissions::from_mode(0o755))).map_err(|e| e.to_string())?;
        }
        ("cargo", name) => {
            let mut c = Command::new("cargo");
            c.args(["install", "--locked", "--version", &v, "--root"]).arg(dir).arg(name);
            build_logged(c, label, &format!("cargo install {name}"), &build_log(dir)?)?;
        }
        ("go", path) => {
            run(go_cmd(&tools::go_for(store, p)?, &store.join(".go"))?.args(["install", &format!("{path}@{v}")]).env("GOBIN", dir.join("bin")))?;
        }
        ("gem", name) => {
            // zq: native extensions are built for today's ruby; after a ruby slot change, delete the store dir and re-sync.
            let gems = dir.join("gem");
            run(Command::new("gem")
                .env_remove("GEM_HOME")
                .env_remove("GEM_PATH")
                .args(["install", "--no-document", "--no-user-install", "--install-dir"])
                .arg(&gems)
                .arg("--bindir")
                .arg(dir.join("bin"))
                // no `--`: gem takes it as the end of the gem names (source_id_ok bars a leading -)
                .args(["--version", &v, name]))?;
            // the gem's own commands (its deps' land in bin/ too), through shims: a binstub
            // finds its gem only with GEM_HOME set, and keeps the system gems on the path
            let shims = dir.join("shims");
            fs::create_dir_all(&shims).map_err(|e| e.to_string())?;
            for exe in gem_executables(name, &v, &gems) {
                let f = shims.join(&exe);
                let body = format!("#!/bin/sh\nexport GEM_HOME='{}'\nunset GEM_PATH\nexec '{}' \"$@\"\n", gems.display(), dir.join("bin").join(&exe).display());
                fs::write(&f, body).and_then(|_| fs::set_permissions(&f, fs::Permissions::from_mode(0o755))).map_err(|e| e.to_string())?;
            }
        }
        _ => {
            let url = lock.url.clone().ok_or("lock entry has no url")?;
            if !download_url_ok(&url) {
                return Err("download URL must be HTTPS with a host and no embedded credentials".into());
            }
            let path = url.split(['?', '#']).next().unwrap_or(&url);
            let file_name = path.rsplit('/').next().filter(|s| !matches!(*s, "" | "." | "..")).unwrap_or("download");
            let parent = dir.parent().unwrap();
            let file = parent.join(format!(".dl-{file_name}"));
            let progress = match QUIET_DOWNLOADS.load(std::sync::atomic::Ordering::Relaxed) {
                true => "-sS",
                false => "--progress-bar",
            };
            run(Command::new("curl").args(["-q", "-fLg", "--proto", "=https", "--proto-redir", "=https", progress, "-A", "grabbit", "-o"]).arg(&file).arg("--url").arg(&url))?;
            let got = verify(&file, lock.hash.as_deref())?;
            verify_signature(p, &url, &file).inspect_err(|_| { let _ = fs::remove_file(&file); })?;
            lock.hash.get_or_insert(got);
            match &p.build {
                Some(build) => {
                    let src = parent.join(".src");
                    let _ = fs::remove_dir_all(&src);
                    extract(&file, &src, file_name, true)?;
                    let mut c = Command::new("sh");
                    c.args(["-c", build]).current_dir(&src).env("OUT", dir);
                    build_logged(c, label, &format!("{} build: {build}", p.src), &build_log(dir)?)?;
                    let _ = fs::remove_dir_all(&src);
                }
                None => extract(&file, dir, file_name, p.kind().0 == tools::SECTION)?,
            }
            let _ = fs::remove_file(&file);
            if p.src.starts_with("toolchains:node@") {
                tools::finish_node(dir)?;
            }
        }
    }
    Ok(())
}

/// `<store>/.logs/build-NAME.log` for the install into `<store>/NAME/VERSION` (prune skips dot dirs).
fn build_log(dir: &Path) -> Res<PathBuf> {
    let pkg = dir.parent().ok_or("store dir has no parent")?;
    let store = pkg.parent().ok_or("store dir has no parent")?;
    let name = pkg.file_name().ok_or("store dir has no name")?.to_string_lossy();
    let logs = store.join(".logs");
    fs::create_dir_all(&logs).map_err(|e| format!("{}: {e}", logs.display()))?;
    Ok(logs.join(format!("build-{name}.log")))
}

/// Builds running now: the in-place line shows only while one is, so parallel builds don't fight.
static ACTIVE_BUILDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Run a compile with its output in `log`. The terminal gets a header naming the package and
/// the command, one in-place line with the latest output (a terminal, the only build running),
/// the time it took, and on failure the log's last lines.
fn build_logged(mut cmd: Command, label: &str, what: &str, log: &Path) -> Res<()> {
    use std::io::{BufRead, IsTerminal};
    use std::sync::atomic::Ordering;
    let es = |e: std::io::Error| e.to_string();
    // one line: a multi-line build command collapses, a long one is cut
    let what = what.split_whitespace().collect::<Vec<_>>().join(" ");
    let what = match what.char_indices().nth(100) {
        Some((i, _)) => format!("{}…", &what[..i]),
        None => what,
    };
    // clear another build's in-place line first, so the header gets a line of its own
    let clear = if std::io::stderr().is_terminal() { "\r\x1b[2K" } else { "" };
    eprintln!("{clear}{} {}", ui::step(format!("building {label}")), ui::dim(what));
    let start = std::time::Instant::now();
    let (r, w) = std::io::pipe().map_err(es)?;
    let mut child = cmd.stdin(Stdio::null()).stdout(w.try_clone().map_err(es)?).stderr(w).spawn().map_err(|e| format!("{}: {e}", cmd.get_program().to_string_lossy()))?;
    drop(cmd); // closes our copies of the write end, so the read below sees EOF
    ACTIVE_BUILDS.fetch_add(1, Ordering::Relaxed);
    let name = label.split(' ').next().unwrap_or(label);
    let live = std::io::stderr().is_terminal();
    let room = ui::width().saturating_sub(name.chars().count() + 6).max(20);
    let mut lf = fs::File::create(log).map_err(|e| format!("{}: {e}", log.display()));
    let mut tail: std::collections::VecDeque<String> = Default::default();
    let mut shown = false;
    for line in std::io::BufReader::new(r).split(b'\n') {
        let Ok(line) = line else { break };
        let line = String::from_utf8_lossy(&line).into_owned();
        if let Ok(f) = &mut lf {
            let _ = writeln!(f, "{line}");
        }
        let l = line.trim();
        if live && !l.is_empty() && ACTIVE_BUILDS.load(Ordering::Relaxed) == 1 {
            let l: String = l.chars().take(room).collect();
            eprint!("\r\x1b[2K  {}", ui::dim(format!("{name}: {l}")));
            shown = true;
        }
        if tail.len() == 20 {
            tail.pop_front();
        }
        tail.push_back(line);
    }
    ACTIVE_BUILDS.fetch_sub(1, Ordering::Relaxed);
    if shown {
        eprint!("\r\x1b[2K");
    }
    let st = child.wait().map_err(es)?;
    let secs = start.elapsed().as_secs();
    let took = if secs >= 60 { format!("{}m{:02}s", secs / 60, secs % 60) } else { format!("{secs}s") };
    let log_note = match &lf {
        Ok(_) => format!("log: {}", log.display()),
        Err(e) => format!("no log: {e}"),
    };
    if st.success() {
        eprintln!("  {}", ui::dim(format!("built {label} in {took}")));
        return Ok(());
    }
    eprintln!("  {}", ui::red(format!("{name}: build failed after {took}; last lines:")));
    for l in &tail {
        eprintln!("  {} {l}", ui::red("|"));
    }
    Err(format!("build failed ({st}); {log_note}"))
}

/// HTTPS with a host, no embedded credentials, nothing curl could take another way.
fn download_url_ok(url: &str) -> bool {
    let authority = url.strip_prefix("https://").and_then(|u| u.split(['/', '?', '#']).next()).unwrap_or_default();
    !authority.is_empty() && !authority.contains('@') && !url.contains(['\\', '\r', '\n', '\t', ' '])
}

/// The commands a gem's own gemspec lists (`s.executables = ["a".freeze, "b".freeze]`).
fn gem_executables(name: &str, version: &str, gems: &Path) -> Vec<String> {
    // name-version.gemspec, or name-version-PLATFORM.gemspec for a binary gem
    let spec = read_dir(&gems.join("specifications")).into_iter().find(|f| {
        let n = f.file_name().unwrap_or_default().to_string_lossy();
        n.strip_prefix(&format!("{name}-{version}")).is_some_and(|rest| rest == ".gemspec" || (rest.starts_with('-') && rest.ends_with(".gemspec")))
    });
    let text = spec.and_then(|f| fs::read_to_string(f).ok()).unwrap_or_default();
    let Some(list) = text.lines().find_map(|l| l.trim().strip_prefix("s.executables = [")) else { return vec![] };
    list.split('"').skip(1).step_by(2).filter(|e| !e.is_empty() && !e.contains(['/', '\'', '\\'])).map(String::from).collect()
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

struct FlatpakChange<'a> {
    id: &'a str,
    previous: Option<String>,
    changed: bool,
}

impl<'a> FlatpakChange<'a> {
    fn pin(id: &'a str, commit: &str) -> Res<Self> {
        flathub_remote()?;
        let previous = flatpak_commit(id).ok();
        let mut change = Self { id, previous, changed: false };
        let current = if let Some(have) = &change.previous {
            have.clone()
        } else {
            run(Command::new("flatpak").args(["install", "--user", "-y", "--noninteractive", "flathub", id]))?;
            change.changed = true;
            flatpak_commit(id)?
        };
        if current != commit {
            change.changed = true;
            flatpak_update(id, commit)?;
        }
        Ok(change)
    }
}

impl Drop for FlatpakChange<'_> {
    fn drop(&mut self) {
        if !self.changed {
            return;
        }
        let current = flatpak_commit(self.id).ok();
        let result = match &self.previous {
            previous if *previous == current => Ok(()),
            Some(old) => flatpak_update(self.id, old),
            None => run(Command::new("flatpak").args(["uninstall", "--user", "-y", "--noninteractive", self.id])).map(drop),
        };
        if let Err(e) = result {
            eprintln!("{} restoring Flatpak {}: {e}", ui::yellow("warning:"), self.id);
        }
    }
}

fn flatpak_commit(id: &str) -> Res<String> {
    run(Command::new("flatpak").args(["info", "--user", "--show-commit", id]))
}

fn flatpak_update(id: &str, commit: &str) -> Res<()> {
    run(Command::new("flatpak").args(["update", "--user", "-y", "--noninteractive", &format!("--commit={commit}"), id]))
        .map(drop)
        .map_err(|e| format!("{e} (moving to commit {commit}; Flathub may not keep it)"))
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
        // -o: yours, also when root unpacks it, not the archive's user 1001
        tar.arg("-oxf").arg(file).arg("-C").arg(into);
        if strip {
            tar.arg("--strip-components=1");
        }
        run(&mut tar)?;
    } else if name.to_lowercase().ends_with(".appimage") {
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        // the AppImage's own runtime unpacks it, without mounting, so no FUSE is needed
        if let Some(why) = needs::why_not(file) {
            return Err(format!("its AppImage {why}"));
        }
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
fn link(paths: &Paths, bins: &[(String, PathBuf)], links: &mut LinkChanges) -> Res<()> {
    fs::create_dir_all(&paths.bin).map_err(|e| e.to_string())?;
    for (cmd, target) in bins {
        if cmd.contains('/') || matches!(cmd.as_str(), "" | "." | "..") {
            return Err(format!("bad bin name {cmd}"));
        }
        if !target.exists() {
            return Err(format!("{} not found", target.display()));
        }
        let lp = paths.bin.join(cmd);
        let previous = match fs::read_link(&lp) {
            Ok(cur) if cur == *target => continue,
            Ok(cur) if cur.starts_with(&paths.store) => Some(cur),
            Err(_) if fs::symlink_metadata(&lp).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) => None,
            _ => {
                eprintln!("{} skipping {}: exists and is not managed by grabbit", ui::yellow("warning:"), lp.display());
                continue;
            }
        };
        links.set(lp, target, previous)?;
    }
    Ok(())
}

#[derive(Default)]
struct LinkChanges {
    applied: Vec<(PathBuf, Option<PathBuf>)>,
}

impl LinkChanges {
    fn set(&mut self, path: PathBuf, target: &Path, previous: Option<PathBuf>) -> Res<()> {
        publish_link(target, &path, previous.is_some()).map_err(|e| format!("{}: {e}", path.display()))?;
        self.applied.push((path, previous));
        Ok(())
    }

    fn commit(&mut self) {
        self.applied.clear();
    }
}

impl Drop for LinkChanges {
    fn drop(&mut self) {
        for (path, previous) in self.applied.drain(..).rev() {
            let restored = match previous {
                Some(target) => publish_link(&target, &path, true),
                None => fs::remove_file(&path),
            };
            if let Err(e) = restored {
                eprintln!("{} restoring {}: {e}", ui::yellow("warning:"), path.display());
            }
        }
    }
}

fn publish_link(target: &Path, path: &Path, replace: bool) -> std::io::Result<()> {
    if !replace {
        return symlink(target, path);
    }
    let parent = path.parent().unwrap();
    for attempt in 0..100 {
        let tmp = parent.join(format!(".grabbit-link-{}-{attempt}", std::process::id()));
        match symlink(target, &tmp) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            result => result?,
        }
        let result = fs::rename(&tmp, path);
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        return result;
    }
    Err(std::io::Error::other("could not reserve a temporary link"))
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

/// Resolve existing parent directories while leaving the destination symlink itself alone.
fn dest_key(dest: &Path) -> PathBuf {
    dest.ancestors().skip(1).find_map(|parent| {
        let tail = dest.strip_prefix(parent).ok()?;
        Some(fs::canonicalize(parent).ok()?.join(tail))
    }).unwrap_or_else(|| dest.to_path_buf())
}

/// Point `dest` at the install: at its one top-level directory when it has exactly one (how
/// most tarballs unpack), else at the install dir. Never replaces anything grabbit didn't make.
fn link_dest(dest: &Path, dir: &Path, previous_dir: Option<&Path>, links: &mut LinkChanges) -> Res<()> {
    let target = dest_target(dir);
    let Some(previous) = dest_link_change(dest, Some(&target), previous_dir)? else { return Ok(()) };
    let parent = dest.parent().ok_or("dest has no parent")?;
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    links.set(dest.to_path_buf(), &target, previous)
}

fn dest_target(dir: &Path) -> PathBuf {
    let entries: Vec<_> = read_dir(dir).into_iter().filter(|e| !e.file_name().is_some_and(|n| n == OK_MARK)).collect();
    match entries.as_slice() {
        [one] if one.is_dir() => one.clone(),
        _ => dir.to_path_buf(),
    }
}

/// A missing outer option means the destination already points to the desired target.
fn dest_link_change(dest: &Path, target: Option<&Path>, previous_dir: Option<&Path>) -> Res<Option<Option<PathBuf>>> {
    match fs::read_link(dest) {
        Ok(cur) if Some(cur.as_path()) == target => Ok(None),
        Ok(cur) if previous_dir.is_some_and(|d| is_dest_target(&cur, d)) => Ok(Some(Some(cur))),
        Err(_) if fs::symlink_metadata(dest).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) => Ok(Some(None)),
        _ => Err(format!("dest {} exists and is not grabbit's link; move it away", dest.display())),
    }
}

fn is_dest_target(target: &Path, dir: &Path) -> bool {
    target == dir || target.parent() == Some(dir)
}

fn unlink_dest(dest: &Path, dir: &Path) {
    if fs::read_link(dest).is_ok_and(|t| is_dest_target(&t, dir)) {
        let _ = fs::remove_file(dest);
        eprintln!("{}", ui::pkg_line(&dest.display().to_string(), 0, ui::Change::Gone));
    }
}

/// Delete store entries that aren't the locked version, and grabbit links nothing wants.
/// `reported`: removed packages sync already listed in their section.
fn prune(paths: &Paths, pkgs: &BTreeMap<String, Pkg>, lock: &BTreeMap<String, Lock>, linked: &[String], envs: &[&str], reported: &[&str]) {
    let mut header = false;
    // old versions a saved generation still names: `grabbit rollback` relinks them
    let mut history = history::kept_dirs(paths, history_keep(paths));
    // and toolchains an install still runs on
    let running = tools::linked(&paths.store);
    let in_use = |dir: &Path| running.iter().any(|t| t.starts_with(dir));
    history.extend(running.iter().cloned());
    for pkg_dir in read_dir(&paths.store) {
        let name = pkg_dir.file_name().unwrap().to_string_lossy().into_owned();
        if envs.contains(&name.as_str()) || name.starts_with('.') || ["bin", "bin.new", "bin.old", "share"].contains(&name.as_str()) {
            continue; // an environment's generations, the profile, the runner, completions and man pages
        }
        if !pkgs.contains_key(&name) && !in_use(&pkg_dir) {
            if !reported.contains(&name.as_str()) {
                if !std::mem::replace(&mut header, true) {
                    eprintln!("{}", ui::section("removed", "(no longer in packages.yaml)"));
                }
                eprintln!("{}", ui::pkg_line(&name, 0, ui::Change::Gone));
            }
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
        let keep = lock.get(&name).map(|l| paths.installed_dir(&name, l));
        for entry in read_dir(&pkg_dir).into_iter().filter(|e| Some(e) != keep.as_ref() && !history.contains(e)) {
            if !forget_flatpak(&entry, pkgs) {
                continue; // an entry whose app id changed: the old app's uninstall failed
            }
            let _ = fs::remove_dir_all(&entry).or_else(|_| fs::remove_file(&entry));
        }
    }
    // AppImage, Flathub and Electron menu entries whose package is gone or is something else now
    for f in read_dir(&applications(paths)) {
        let n = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let Some(pkg) = n.strip_prefix("grabbit-app-").and_then(|r| r.strip_suffix(".desktop")) else { continue };
        let keep = lock.get(pkg).map(|l| paths.installed_dir(pkg, l)).is_some_and(|d| [APPIMAGE_RUN, FLATPAK_RUN].iter().any(|f| d.join(f).exists()) || electron_app(&d).is_some());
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
fn export_appimage_desktop(paths: &Paths, name: &str, cmd: &str, dir: &Path) -> Res<()> {
    let root = dir.join(APPIMAGE_ROOT);
    let Some(src) = read_dir(&root).into_iter().find(|f| f.extension().is_some_and(|e| e == "desktop")) else { return Ok(()) };
    let text = fs::read_to_string(&src).map_err(|e| e.to_string())?;
    let icon = |n: &str| {
        let n = n.trim();
        ["png", "svg", "xpm"].iter().map(|e| root.join(format!("{n}.{e}"))).chain([root.join(".DirIcon")]).find(|f| f.exists())
    };
    let bin = env_pkg::desktop_exec_path(&paths.bin.join(cmd));
    let out: Vec<String> = text
        .lines()
        .filter(|l| !l.starts_with("TryExec="))
        .map(|l| match l.split_once('=') {
            Some(("Exec", v)) => {
                let args = v.trim().split_once(' ').map_or("", |(_, a)| a);
                format!("Exec={bin} {args}").trim_end().to_string()
            }
            Some(("Icon", v)) => icon(v).map_or(l.to_string(), |f| format!("Icon={}", f.display())),
            _ => l.to_string(),
        })
        .collect();
    write_app_desktop(paths, name, &out)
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
    write_app_desktop(paths, name, &out)
}

/// The top of an unpacked Electron app: the install dir, or up to two levels down.
fn electron_app(dir: &Path) -> Option<PathBuf> {
    let is = |d: &PathBuf| d.join("chrome_100_percent.pak").exists() && ["app", "app.asar"].iter().any(|a| d.join("resources").join(a).exists());
    let below = |d: &PathBuf| read_dir(d).into_iter().filter(|p| p.is_dir() && !p.is_symlink()).collect::<Vec<_>>();
    let mut level = vec![dir.to_path_buf()];
    for _ in 0..3 {
        if let Some(app) = level.iter().find(|d| is(d)) {
            return Some(app.clone());
        }
        level = level.iter().flat_map(below).collect();
    }
    None
}

/// Electron archives (Kiro and other VS Code relatives) ship no .desktop: one made from what the
/// app says about itself. An app packed as app.asar gets the entry's name and a theme's icon.
fn write_electron_desktop(paths: &Paths, name: &str, cmd: &str, app: &Path) -> Res<()> {
    let inner = app.join("resources/app");
    let about = |file: &str| fs::read_to_string(inner.join(file)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or_default();
    let (product, package) = (about("product.json"), about("package.json"));
    // one line each, whatever the app put there
    let field = |v: &Value| v.as_str().map(|s| s.replace(char::is_control, " ").replace('\\', "\\\\")).filter(|s| !s.trim().is_empty());
    let title = field(&product["nameLong"]).or(field(&package["productName"])).unwrap_or(name.to_string());
    let icon = [inner.join("resources/linux/code.png"), app.join("resources/icon.png"), app.join("icon.png"), app.join(format!("{name}.png"))];
    let icon = icon.iter().find(|f| f.exists()).map_or(name.to_string(), |f| f.display().to_string());
    let mut out = vec![
        "[Desktop Entry]".into(),
        "Type=Application".into(),
        format!("Name={title}"),
        format!("Exec={} %U", env_pkg::desktop_exec_path(&paths.bin.join(cmd))),
        format!("Icon={icon}"),
        "StartupNotify=true".into(),
    ];
    out.extend(field(&product["nameShort"]).map(|c| format!("StartupWMClass={c}")));
    write_app_desktop(paths, name, &out)
}

fn write_app_desktop(paths: &Paths, name: &str, lines: &[String]) -> Res<()> {
    let apps = applications(paths);
    fs::create_dir_all(&apps).map_err(|e| e.to_string())?;
    let dest = apps.join(format!("grabbit-app-{name}.desktop"));
    let tmp = dest.with_extension("desktop.new");
    fs::write(&tmp, lines.join("\n") + "\n").and_then(|_| fs::rename(&tmp, &dest)).map_err(|e| e.to_string())
}

/// Rebuild `<store>/share` (swapped in whole, like the profile) from the release archives'
/// completions and man pages, as `options:` asks; with both off it is removed. Everything stays
/// in the store: man-db finds `share/man` beside the profile's bin on PATH, and the shells get
/// one line each (Configuration.md).
fn refresh_share(paths: &Paths, pkgs: &BTreeMap<String, Pkg>, lock: &BTreeMap<String, Lock>, o: &Options) -> Res<()> {
    let share = paths.store.join("share");
    // an environment called share, from before the name was reserved: never touch it
    if share.join("gens").exists() || share.join("live.conf").exists() {
        return Err(format!("{} holds an environment; rename that environment", share.display()));
    }
    if !o.completions && !o.manpages {
        return match share.exists() {
            true => fs::remove_dir_all(&share).map_err(|e| format!("{}: {e}", share.display())),
            false => Ok(()),
        };
    }
    let mut want: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for (name, pkg) in pkgs {
        let kind = pkg.kind().0;
        let Some(l) = lock.get(name).filter(|_| FORGES.contains(&kind) || kind == "feed") else { continue };
        let mut files = Vec::new();
        share_files(&paths.installed_dir(name, l), 0, &mut files);
        for f in files {
            if let Some(rel) = share_place(&f, o) {
                want.entry(rel).or_insert(f); // first package by name wins a clash
            }
        }
    }
    let new = paths.store.join(".share.new");
    let _ = fs::remove_dir_all(&new);
    for (rel, target) in &want {
        let link = new.join(rel);
        fs::create_dir_all(link.parent().unwrap()).map_err(|e| e.to_string())?;
        symlink(target, &link).map_err(|e| format!("{}: {e}", link.display()))?;
    }
    fs::create_dir_all(&new).map_err(|e| e.to_string())?;
    match share.is_dir() {
        true => env_pkg::exchange_paths(&new, &share).map_err(|e| e.to_string())?,
        false => fs::rename(&new, &share).map_err(|e| e.to_string())?,
    }
    let _ = fs::remove_dir_all(&new);
    Ok(())
}

/// Regular files of an install, a few levels deep, minus bundled node_modules and dot-dirs.
fn share_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    for p in read_dir(dir) {
        let Ok(m) = fs::symlink_metadata(&p) else { continue };
        let n = p.file_name().unwrap_or_default().to_string_lossy();
        if m.is_dir() && depth < 4 && !n.starts_with('.') && n != "node_modules" {
            share_files(&p, depth + 1, out);
        } else if m.is_file() && m.len() < 1 << 20 {
            out.push(p);
        }
    }
}

/// Where `f` goes under share/, if it is a completion or man page `o` asks for.
fn share_place(f: &Path, o: &Options) -> Option<PathBuf> {
    let n = f.file_name()?.to_str()?;
    let head = || {
        let mut buf = [0u8; 16];
        let k = fs::File::open(f).and_then(|mut h| std::io::Read::read(&mut h, &mut buf)).unwrap_or(0);
        buf[..k].to_vec()
    };
    let exec = fs::metadata(f).is_ok_and(|m| m.permissions().mode() & 0o111 != 0);
    if o.manpages && !exec {
        // name.1 or name.1.gz, roff (or gzip) inside; not libfoo.so.1
        let base = n.strip_suffix(".gz").unwrap_or(n);
        if let Some((stem, sec)) = base.rsplit_once('.')
            && !stem.is_empty() && !stem.contains(".so") && sec.len() == 1 && ('1'..='9').contains(&sec.chars().next()?)
        {
            let h = head();
            if h.starts_with(&[0x1f, 0x8b]) || h.starts_with(b".") || h.starts_with(b"'") {
                return Some(PathBuf::from(format!("man/man{sec}/{n}")));
            }
        }
    }
    if !o.completions {
        return None;
    }
    if n.starts_with('_') && !n.contains('.') && head().starts_with(b"#compdef") {
        return Some(PathBuf::from(format!("zsh/site-functions/{n}")));
    }
    if let Some(stem) = n.strip_suffix(".fish").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(format!("fish/vendor_completions.d/{stem}.fish")));
    }
    let in_bash_dir = f.parent().and_then(|d| d.file_name()).is_some_and(|d| d.to_string_lossy().contains("bash"));
    let stem = n.strip_suffix(".bash-completion").or_else(|| n.strip_suffix(".bash"))
        .or_else(|| (in_bash_dir && !n.contains('.')).then_some(n))?;
    // bash sources it on tab: only a real completion script (a .bash library or a script named
    // bashtop isn't one)
    let mut text = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::Read::take(fs::File::open(f).ok()?, 64 << 10), &mut text);
    let completion = ["complete -", "complete ", "COMPREPLY", "_init_completion", "_comp_initialize"].iter().any(|m| text.contains(m));
    (completion && !stem.is_empty() && !stem.starts_with('.')).then(|| PathBuf::from(format!("bash-completion/completions/{stem}")))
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

/// Set by `grabbit search`: its curls give up after 10 s and print no errors (the picker has
/// the screen; a failure comes back as a warning).
static SEARCHING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn curl(url: &str) -> Res<String> {
    curl_with(url, &[])
}

fn curl_with(url: &str, extra: &[&str]) -> Res<String> {
    let mut cmd = Command::new("curl");
    match SEARCHING.load(std::sync::atomic::Ordering::Relaxed) {
        true => cmd.args(["-fsL", "--max-time", "10"]),
        false => cmd.arg("-fsSL"),
    };
    cmd.args(["-A", "grabbit"]).args(extra).arg(url);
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
    fn git_refs() {
        for ok in ["main", "v1.2.3", "release/2.x", "feature_x-y", "0123abcd"] {
            assert!(git_ref_ok(ok), "{ok}");
        }
        for bad in ["", "-x", "/main", ".hidden", "a..b", "a//b", "main/", "a b", "a?b", "a#b", "a%2F", "x\n"] {
            assert!(!git_ref_ok(bad), "{bad:?}");
        }
    }

    #[test]
    fn verify_specs() {
        let key = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        assert!(verify_spec_ok("github", "attestation", false).is_ok());
        assert!(verify_spec_ok("feed", "attestation:helm/helm", false).is_ok());
        assert!(verify_spec_ok("gitlab", &format!("minisign:{key}"), false).is_ok());
        assert!(verify_spec_ok("feed", "attestation", false).is_err());
        assert!(verify_spec_ok("github", "attestation:a/b", false).is_err());
        assert!(verify_spec_ok("feed", "attestation:-a/b", false).is_err());
        assert!(verify_spec_ok("github", "attestation", true).is_err());
        assert!(verify_spec_ok("github", "minisign:x y", false).is_err());
        assert!(verify_spec_ok("github", "cosign", false).is_err());
    }

    #[test]
    fn checksum_files() {
        let h = "a".repeat(64);
        assert_eq!(checksum_for(&format!("{}  other.tgz\n{h}  tool-linux.tgz\n", "b".repeat(64)), "tool-linux.tgz"), Some(format!("sha256:{h}")));
        assert_eq!(checksum_for(&format!("{h} *./dist/tool-linux.tgz"), "tool-linux.tgz"), Some(format!("sha256:{h}")));
        assert_eq!(checksum_for(&format!("SHA512 (tool-linux.tgz) = {}", "C".repeat(128)), "tool-linux.tgz"), Some(format!("sha512:{}", "c".repeat(128))));
        assert_eq!(checksum_for(&format!("{h}\n"), "tool-linux.tgz"), Some(format!("sha256:{h}")));
        assert_eq!(checksum_for(&format!("{h}  tool-linux.tgz.sig"), "tool-linux.tgz"), None);
        assert_eq!(checksum_for("xyz  tool-linux.tgz", "tool-linux.tgz"), None);
        let b = "b".repeat(64);
        assert_eq!(checksum_for(&format!("{h}  linux/t.tgz\n{b}  darwin/t.tgz\n"), "t.tgz"), None);
        assert_eq!(checksum_for(&format!("{h}  linux/t.tgz\n{b}  t.tgz\n"), "t.tgz"), Some(format!("sha256:{b}")));
        assert_eq!(checksum_for(&format!("{h}  dist/t.tgz\n"), "t.tgz"), Some(format!("sha256:{h}")));
        assert!(is_checksum_file("checksums.txt", "t.tgz") && is_checksum_file("SHA256SUMS", "t.tgz") && is_checksum_file("t.tgz.sha256", "t.tgz"));
        assert!(!is_checksum_file("checksums.txt.sig", "t.tgz") && !is_checksum_file("other.tgz.sha256", "t.tgz") && !is_checksum_file("SHA256SUMS.asc", "t.tgz"));
    }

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
        // defaults: beat the module's, lose to the section's own
        fs::write(&f, "defaults:\n  image: d/e\narch:\n  packages:\n    jq:\nkali:\n  image: x/y\n  packages:\n    a:\n").unwrap();
        let (_, envs) = load_manifest(&f).unwrap();
        assert_eq!(envs["arch"].backend_image(), ("pacman", "d/e"));
        assert_eq!(envs["kali"].backend_image(), ("apt", "x/y"));
        fs::write(&f, "defaults:\n  packages:\n    jq:\n").unwrap();
        assert!(load_manifest(&f).is_err_and(|e| e.contains("defaults: packages")));
        fs::write(&f, "defaults:\n  keep: 2\n").unwrap();
        assert!(load_manifest(&f).unwrap().1.is_empty(), "defaults is no environment");
        let _ = fs::remove_file(&f);
    }

    #[test]
    fn bin_globs() {
        let d = env::temp_dir().join(format!("grabbit-glob-{}", std::process::id()));
        for py in ["python3.9", "python3.14"] {
            fs::create_dir_all(d.join("lib").join(py).join("site-packages/X")).unwrap();
        }
        for py in ["python3.9", "python3.14"] {
            fs::write(d.join("lib").join(py).join("site-packages/X/q"), "").unwrap();
        }
        assert_eq!(glob_path(&d, "lib/python*/site-packages/X/q"), d.join("lib/python3.14/site-packages/X/q"));
        assert_eq!(glob_path(&d, "lib/py*3.9/site-packages"), d.join("lib/python3.9/site-packages"));
        assert_eq!(glob_path(&d, "nope*/q"), d.join("nope*/q"));
        fs::write(d.join("lib/python3.9/site-packages/X/only-old"), "").unwrap();
        assert_eq!(glob_path(&d, "lib/python*/site-packages/X/only-old"), d.join("lib/python3.9/site-packages/X/only-old"));
        let _ = fs::remove_dir_all(&d);
    }

    proptest::proptest! {
        /// glob_path returns an existing match when there is one, otherwise the literal path, and
        /// a path with no `*` is always the literal join.
        #[test]
        fn glob_path_picks_an_existing_match_or_the_literal(
            versions in proptest::collection::btree_set("[0-9]{1,2}\\.[0-9]{1,2}", 1..5),
            pick in "[a-z]{1,5}",
        ) {
            static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let d = env::temp_dir().join(format!("grabbit-globprop-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
            for v in &versions {
                fs::create_dir_all(d.join(format!("lib/python{v}/site"))).unwrap();
            }
            proptest::prop_assume!(!"python".starts_with(pick.as_str()));
            let found = glob_path(&d, "lib/python*/site");
            proptest::prop_assert!(found.is_dir(), "{} does not exist", found.display());
            proptest::prop_assert_eq!(glob_path(&d, &format!("lib/{pick}*/site")), d.join(format!("lib/{pick}*/site")));
            proptest::prop_assert_eq!(glob_path(&d, "lib/plain/site"), d.join("lib/plain/site"));
            let _ = fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn appimage_releases_need_an_appimage() {
        let r = |names: &[&str]| serde_json::json!({ "assets": names.iter().map(|n| serde_json::json!({ "name": n })).collect::<Vec<_>>() });
        let p = Pkg { src: "appimage:a/b".into(), ..Default::default() };
        assert!(installable(&p, &r(&["b.asar.gz", "B-1.13.7.AppImage"])));
        assert!(!installable(&p, &r(&["b.asar.gz"])));
        assert!(!installable(&Pkg { asset: Some("x86.AppImage".into()), ..p }, &r(&["B-1.13.7.AppImage"])));
        assert!(installable(&Pkg { src: "github:a/b".into(), ..Default::default() }, &r(&["b.asar.gz"])));
    }

    #[test]
    fn holds() {
        assert!(hold_matches("1.2", "1.2") && hold_matches("1.2", "v1.2.7") && hold_matches("1.2", "1.2-rc1"));
        assert!(!hold_matches("1.2", "1.20.0") && !hold_matches("1.2", "1.3.0") && !hold_matches("1", "10.0"));
        let vs = ["1.2.9", "1.2.10", "1.2.11-beta", "1.3.0", "v1.2.3"];
        assert_eq!(newest_held("1.2", vs), Some("1.2.10"));
        assert_eq!(newest_held("1.2.11-beta", vs), Some("1.2.11-beta"));
        assert_eq!(newest_held("2", vs), None);
        assert!(version_key("3.4-r10") > version_key("3.4-r9") && version_key("1.0-rc10") > version_key("1.0-rc9") && version_key("1.10") > version_key("1.9"));
        let f = env::temp_dir().join(format!("grabbit-holds-{}.yaml", std::process::id()));
        let load = |y: &str| {
            fs::write(&f, y).unwrap();
            load_manifest(&f).map(|(p, _)| p)
        };
        let p = load("npm:\n  a: { hold: true }\n  b: { src: x, hold: \"1.2\" }\n  c: { hold: false }\n").unwrap();
        assert_eq!((p["a"].hold.clone(), p["b"].hold.clone(), p["c"].hold.clone()), (Some(Hold::Keep), Some(Hold::Prefix("1.2".into())), None));
        assert!(load("npm:\n  a: { hold: 1.10 }\n").is_err_and(|e| e.contains("quote")));
        assert!(load("npm:\n  a: { hold: \"v\" }\n").is_err());
        assert!(load("feed:\n  a: { src: https://x, url: /u, hold: \"1\" }\n").is_err_and(|e| e.contains("prefix hold")));
        assert!(load("kali:\n  packages:\n    nmap: { hold: true }\n").is_err());
        // a hold is not an install input: editing it never reinstalls
        let plain = load("npm:\n  a:\n").unwrap();
        assert_eq!(install_spec(&p["a"]).unwrap(), install_spec(&plain["a"]).unwrap());
        let _ = fs::remove_file(&f);
    }

    #[test]
    fn source_ids() {
        for (s, id) in [("github", "o/r"), ("gitlab", "group/sub/proj"), ("gitlab", "my.group/x"), ("codeberg", "o/r"), ("forgejo", "git.example.org/o/r"), ("go", "golang.org/x/tools/cmd/goimports"), ("gem", "rubocop")] {
            assert!(source_id_ok(s, id).is_ok(), "{s}:{id}");
        }
        for (s, id) in [("github", "o/r/x"), ("gitlab", "x"), ("forgejo", "o/r"), ("go", "tools"), ("go", "x.org/../y"), ("gem", "a/b"), ("github", "-o/r")] {
            assert!(source_id_ok(s, id).is_err(), "{s}:{id}");
        }
    }

    #[test]
    fn gem_executables_from_spec() {
        let d = env::temp_dir().join(format!("grabbit-gem-{}", std::process::id()));
        fs::create_dir_all(d.join("specifications")).unwrap();
        fs::write(d.join("specifications/rubocop-1.2.0.gemspec"), "  s.bindir = \"exe\".freeze\n  s.executables = [\"rubocop\".freeze, \"rubocop-x\".freeze]\n").unwrap();
        fs::write(d.join("specifications/rubocop-ast-1.0.gemspec"), "  s.executables = [\"nope\".freeze]\n").unwrap();
        assert_eq!(gem_executables("rubocop", "1.2.0", &d), ["rubocop", "rubocop-x"]);
        assert!(gem_executables("rubocop", "9", &d).is_empty());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn flathub_ids() {
        assert!(flathub_id_ok("com.usebottles.bottles") && flathub_id_ok("app.zen_browser.zen"));
        assert!(!flathub_id_ok("bottles") && !flathub_id_ok("a..b") && !flathub_id_ok("a.b/c.d") && !flathub_id_ok("a.b.c;rm") && !flathub_id_ok("-a.b.c"));
    }

    #[test]
    fn go_looks_further_up_only_when_there_is_no_module() {
        for e in ["go: module mvdan.cc/sh/v3/cmd: no matching versions for query \"latest\"", "go: mvdan.cc/sh/v3/cmd@latest: unrecognized import path \"mvdan.cc/sh/v3/cmd\": reading https://mvdan.cc/sh/v3/cmd?go-get=1: 404 Not Found", "reading https://proxy.golang.org/x/@latest: 404 Not Found\n\tserver response: not found: x"] {
            assert!(no_such_module(e), "{e}");
        }
        assert!(!no_such_module("Get \"https://proxy.golang.org/x/@latest\": dial tcp: lookup proxy.golang.org: no such host"));
    }

    #[test]
    fn picks_plain_linux_asset() {
        let assets = |names: &[&str]| names.iter().map(|n| serde_json::json!({ "name": n })).collect::<Vec<_>>();
        let pick = |names: &[&str], repo| pick_asset(&assets(names), repo, musl_system()).map(|a| a["name"].as_str().unwrap().to_string());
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

    #[test]
    fn microarch_levels_and_versions() {
        let level = |n: &str| microarch_level(&n.split(['-', '_', '.']).collect::<Vec<_>>(), ARCHES[0]);
        assert_eq!(level("tool-linux-x64-v3"), 3);
        assert_eq!(level("tool-linux-amd64v2"), 2);
        assert_eq!(level("tool-linux-amd64-v2.3.0"), 0); // a version, not a level
        assert_eq!(level("tool-v3-linux-amd64"), 0);
        assert_eq!(microarch_level(&["amd64", "v3"], ARCHES[1]), 0);
    }

    /// Asset lists from ubi's picker tests (github.com/houseabsolute/ubi, MIT/Apache-2.0), with
    /// grabbit's answers: ubi prefers AppImages, grabbit leaves them to the `appimage:` section.
    #[test]
    fn picker_regressions_from_ubi() {
        #[rustfmt::skip]
        let cases: &[(bool, &[&str], &str)] = &[
            // (musl host, assets, expected pick)
            (false, &["project-Linux-x86_64.tar.gz"], "project-Linux-x86_64.tar.gz"),
            (false, &["nvim-linux-arm64.appimage", "nvim-linux-arm64.tar.gz", "nvim-linux-x86_64.appimage", "nvim-linux-x86_64.appimage.zsync", "nvim-linux-x86_64.tar.gz", "nvim-macos-x86_64.tar.gz", "nvim-win64.msi", "nvim-win64.zip", "shasum.txt"], "nvim-linux-x86_64.tar.gz"),
            (false, &["project-Linux-x86_64.AppImage", "project-Linux-x86_64.tar.gz"], "project-Linux-x86_64.tar.gz"),
            (false, &["project-Linux-i686.tar.gz", "project-Linux-x86_64.tar.gz"], "project-Linux-x86_64.tar.gz"),
            (false, &["project-a-Linux.tar.gz", "project-b-Linux-1.64.0.tar.gz"], "project-a-Linux.tar.gz"),
            (false, &["project-1.64.5-linux-386.tar.gz", "project-1.64.5-linux-amd64.tar.gz"], "project-1.64.5-linux-amd64.tar.gz"),
            // .7z: tar can't unpack it, and it must never be installed as the binary
            (false, &["tool-linux-x86_64.7z", "tool-linux-x86_64.tar.gz"], "tool-linux-x86_64.tar.gz"),
            (false, &["a-Linux-x86_64.7z", "b-Linux-x86_64.7z", "b-Linux-x86_64.tar.gz"], "b-Linux-x86_64.tar.gz"),
            (false, &["project-a-Linux-x86_64.7z", "project-b-Linux-x86_64", "project-c-Linux-x86_64.tar.gz"], "project-b-Linux-x86_64"),
            // a zip loses to a tarball of the same build, not to a different tarball
            (false, &["project-Linux-x86_64.zip", "project-Linux-x86_64.tar.gz"], "project-Linux-x86_64.tar.gz"),
            (false, &["project-Linux-x86_64.tar.gz", "project-Linux-x86_64.zip"], "project-Linux-x86_64.tar.gz"),
            (false, &["project-Linux-x86_64.7z", "project-Linux-x86_64.zip", "project-Linux-x86_64.tar.xz"], "project-Linux-x86_64.tar.xz"),
            (false, &["project-Linux-x86_64.zip", "project-Linux-x86_64.TAR.GZ"], "project-Linux-x86_64.TAR.GZ"),
            (false, &["project-linux-x64.zip", "project-debug-linux-x64.tar.gz"], "project-linux-x64.zip"),
            (false, &["project-Linux-x86_64.gz", "project-Linux-x86_64.tar.gz"], "project-Linux-x86_64.tar.gz"),
            // x86-64 microarch levels: plain first, else the lowest level
            (false, &["project-linux-386.tar.gz", "project-linux-amd64v3.tar.gz"], "project-linux-amd64v3.tar.gz"),
            (false, &["project-amd64_v3-linux.tar.gz", "project-x86_64-linux.tar.gz"], "project-x86_64-linux.tar.gz"),
            (false, &["project-amd64v3-linux.tar.gz", "project-x86_64-linux.tar.gz"], "project-x86_64-linux.tar.gz"),
            (false, &["project-linux-amd64-v3.7z", "project-linux-amd64.tar.gz"], "project-linux-amd64.tar.gz"),
            (false, &["project-linux-amd64-v3.tar.gz", "project-linux-amd64.tar.gz"], "project-linux-amd64.tar.gz"),
            (false, &["project-linux-amd64-v3.tar.gz", "project-linux-amd64-v2.tar.gz"], "project-linux-amd64-v2.tar.gz"),
            (false, &["tool-v3-linux-amd64.tar.gz"], "tool-v3-linux-amd64.tar.gz"),
            // musl host: musl first, an unlabelled build when there is none, never glibc
            (true, &["project-Linux-x86_64.tar.gz"], "project-Linux-x86_64.tar.gz"),
            (true, &["project-Linux-x86_64-gnu.tar.gz", "project-Linux-x86_64-musl.tar.gz"], "project-Linux-x86_64-musl.tar.gz"),
            (true, &["project-Linux-x86_64_gnu.tar.gz", "project-Linux-x86_64_musl.tar.gz"], "project-Linux-x86_64_musl.tar.gz"),
            (true, &["project-Linux-x86_64-glibc.tar.gz", "project-Linux-x86_64-musl.tar.gz"], "project-Linux-x86_64-musl.tar.gz"),
            (true, &["project-Linux-x86_64.tar.gz", "project-Linux-x86_64-musl.tar.gz"], "project-Linux-x86_64-musl.tar.gz"),
            (true, &["project-x86_64-unknown-linux-gnu.tar.gz"], ""),
        ];
        for (musl, names, want) in cases {
            let assets: Vec<_> = names.iter().map(|n| serde_json::json!({ "name": n })).collect();
            let got = pick_asset_for(&assets, "project", ARCHES[0], *musl).map(|a| a["name"].as_str().unwrap()).unwrap_or("");
            assert_eq!(got, *want, "musl={musl} {names:?}");
        }
    }
}
