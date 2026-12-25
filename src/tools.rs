//! Toolchains grabbit fetches itself: uv for `pypi:` entries, Node for `npm:`, Go for `go:`,
//! and whatever `toolchains:` lists. Each is an ordinary package (key `node@24`, src
//! `toolchains:node@24`), so the lock, update, history, list and why treat it like the others;
//! one no section lists (`Names::Hidden`) puts nothing on PATH.
//!
//! `<store>/.tools/KEY` links to KEY's installed version. What outlives an install (a venv's
//! python, an npm command's node) goes through `.tools/KEY-LINE`, LINE being Node's major or
//! Python's minor version: a patch release moves that link and needs no rebuild. A new line gets
//! a link of its own, and the old one stays, with its toolchain, until nothing installed runs on
//! it. An install's marker file (OK_MARK) says which one that is.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use serde_norway::Value as Yaml;

use crate::needs::CANT;
use crate::{Hold, Lock, OK_MARK, PYTHON, Paths, Pkg, Res, checksum_for, curl, json, newest_held, read_dir, run, text, version_key, x};

pub const SECTION: &str = "toolchains";
const TOOLS: &[&str] = &["node", "go", "python", "uv"];
const LINKS: &str = ".tools";

/// The commands a toolchain puts on PATH.
#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub enum Names {
    /// none: grabbit fetched it for its own installs
    #[default]
    Hidden,
    /// `node`, `npm`: the first one listed
    Plain,
    /// `node20`, `npm20`: the others
    Versioned,
}

/// What a tool listed without a version means.
fn newest_word(tool: &str) -> &'static str {
    if tool == "node" { "lts" } else { "latest" }
}

fn tool_of(key: &str) -> &str {
    key.split('@').next().unwrap_or(key)
}

/// `TOOL@...`: a name no other section's entry may take.
pub fn is_key(name: &str) -> bool {
    name.split_once('@').is_some_and(|(t, _)| TOOLS.contains(&t))
}

fn package(key: &str, names: Names) -> Pkg {
    Pkg { src: format!("{SECTION}:{key}"), names, ..Default::default() }
}

/// Digits and dots, at most three parts; a Python needs its minor version (3 names no one venv).
pub fn version_ok(tool: &str, v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    let least = if tool == "python" { 2 } else { 1 };
    (least..=3).contains(&parts.len()) && parts.iter().all(|p| !p.is_empty() && p.len() < 10 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// The `toolchains:` section: `node: ["24", "20"]`, `go: "1.27"`, `uv:`.
pub fn listed(section: BTreeMap<String, Yaml>) -> Result<BTreeMap<String, Pkg>, String> {
    let mut out = BTreeMap::new();
    for (tool, v) in section {
        let at = |e: String| format!("{SECTION}.{tool}: {e}");
        if !TOOLS.contains(&tool.as_str()) {
            return Err(at(format!("grabbit fetches {}; install others with your distro", TOOLS.join(", "))));
        }
        let items = match v {
            Yaml::Sequence(l) => l,
            v => vec![v],
        };
        for (i, item) in items.into_iter().enumerate() {
            let want = match item {
                Yaml::Null => newest_word(&tool).to_string(),
                Yaml::String(s) => s,
                // a whole number reads the same either way; 1.20 would be the number 1.2
                Yaml::Number(n) if n.is_u64() => n.to_string(),
                Yaml::Number(n) => return Err(at(format!("put the version in quotes (YAML reads this one as the number {n})"))),
                _ => return Err(at("use a quoted version or a list of them".into())),
            };
            if want != "latest" && want != newest_word(&tool) && !version_ok(&tool, &want) {
                let example = match tool.as_str() {
                    "node" => "\"24\", \"24.1\", lts or latest",
                    "python" => "\"3.12\", \"3.12.4\" or latest",
                    _ => "\"1.27\", \"1.27.1\" or latest",
                };
                return Err(at(format!("{want:?} is not a version (like {example})")));
            }
            let key = format!("{tool}@{want}");
            let names = if i == 0 { Names::Plain } else { Names::Versioned };
            if out.insert(key, package(&format!("{tool}@{want}"), names)).is_some() {
                return Err(at(format!("{want} is listed twice")));
            }
        }
    }
    Ok(out)
}

/// Say which toolchain each npm, go and pypi entry runs on (`Pkg::runtime`) and add the ones
/// `toolchains:` doesn't list. The first listed Node and Go are the ones used.
pub fn fill_in(pkgs: &mut BTreeMap<String, Pkg>) {
    let first = |tool: &str| {
        let mine = |(k, p): &(&String, &Pkg)| p.names == Names::Plain && tool_of(k) == tool;
        pkgs.iter().find(mine).map_or_else(|| format!("{tool}@{}", newest_word(tool)), |(k, _)| k.clone())
    };
    let (node, go, uv) = (first("node"), first("go"), first("uv"));
    // the system's python3 is what a venv gets unless its entry says otherwise
    let system_python = Path::new(PYTHON).exists();
    let mut need = BTreeSet::new();
    for p in pkgs.values_mut() {
        let runtime = match p.kind() {
            ("npm", _) => Some(node.clone()),
            ("go", _) => Some(go.clone()),
            ("pypi", _) => {
                need.insert(uv.clone());
                p.uv = Some(uv.clone());
                match &p.python {
                    Some(v) => Some(format!("python@{v}")),
                    None => (!system_python).then(|| "python@latest".to_string()),
                }
            }
            // uv installs the Pythons
            (SECTION, key) if tool_of(key) == "python" => {
                need.insert(uv.clone());
                p.uv = Some(uv.clone());
                None
            }
            _ => None,
        };
        need.extend(runtime.clone());
        p.runtime = runtime;
    }
    for key in need {
        let hidden = Pkg { uv: (tool_of(&key) == "python").then(|| uv.clone()), ..package(&key, Names::Hidden) };
        pkgs.entry(key).or_insert(hidden);
    }
}

/// The order installs go in: uv, then the other toolchains (uv fetches the Pythons), then
/// everything that may run on them.
pub fn stage(p: &Pkg) -> u8 {
    match p.kind() {
        (SECTION, key) if tool_of(key) == "uv" => 0,
        (SECTION, _) => 1,
        _ => 2,
    }
}

/// `<store>/.tools/KEY`, installed or not.
pub fn link(store: &Path, key: &str) -> PathBuf {
    store.join(LINKS).join(key)
}

/// KEY's link, when there is a finished install behind it.
pub fn at(store: &Path, key: &str) -> Option<PathBuf> {
    Some(link(store, key)).filter(|l| l.join(OK_MARK).is_file())
}

pub fn not_installed(key: &str) -> String {
    format!("{key} is not installed (grabbit sync fetches it)")
}

fn need(store: &Path, key: Option<&str>) -> Res<PathBuf> {
    let key = key.ok_or("no toolchain chosen for this entry")?;
    at(store, key).ok_or_else(|| not_installed(key))
}

/// The version an install's marker names.
pub fn version(dir: &Path) -> String {
    fs::read_to_string(dir.join(OK_MARK)).unwrap_or_default().trim().to_string()
}

/// The newest TOOL installed in `store`, whichever key it has.
pub fn any(store: &Path, tool: &str) -> Option<PathBuf> {
    read_dir(&store.join(LINKS))
        .iter()
        .filter(|l| !is_line(l))
        .filter_map(|l| l.file_name()?.to_str())
        .filter(|k| tool_of(k) == tool)
        .filter_map(|k| at(store, k))
        .max_by_key(|l| version_key(&version(l)))
}

/// TOOL for a command that may run before any sync has fetched it (`check`, `versions`, `add`):
/// packages.yaml's, else the copy `grabbit x` keeps.
fn find(paths: &Paths, tool: &str) -> Res<PathBuf> {
    match any(&paths.store, tool) {
        Some(l) => Ok(l),
        None => x::toolchain(paths, &format!("{tool}@{}", newest_word(tool))),
    }
}

pub fn go_for_queries(paths: &Paths) -> Res<PathBuf> {
    Ok(find(paths, "go")?.join("bin/go"))
}

pub fn go_for(store: &Path, p: &Pkg) -> Res<PathBuf> {
    Ok(need(store, p.runtime.as_deref())?.join("bin/go"))
}

/// The link (`.tools/node@lts-24`) an entry's install names its toolchain by.
fn runtime(store: &Path, p: &Pkg) -> Res<PathBuf> {
    need(store, p.runtime.as_deref())?;
    runs_on(store, p).map(|l| link(store, &l)).ok_or("no toolchain chosen for this entry".into())
}

/// uv with your own settings (~/.config/uv, /etc/uv) and no project's: it would also read a
/// uv.toml or pyproject.toml in any directory above the one it runs in.
fn uv_at(dir: &Path, cwd: &Path) -> Command {
    let mut c = Command::new(dir.join("uv"));
    // manual: `uv python install` may download, making a venv never does
    c.current_dir(cwd).env_remove("VIRTUAL_ENV").env("UV_PYTHON_DOWNLOADS", "manual");
    if std::env::var_os("UV_CONFIG_FILE").is_none() {
        let home = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"));
        let user = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or(home).unwrap_or_default();
        match [user, "/etc".into()].into_iter().map(|d| d.join("uv/uv.toml")).find(|f| f.is_file()) {
            Some(f) => c.env("UV_CONFIG_FILE", f),
            None => c.env("UV_NO_CONFIG", "1"),
        };
    }
    c
}

/// The uv an entry installs with.
fn uv_for(store: &Path, key: Option<&str>) -> Res<Command> {
    Ok(uv_at(&need(store, key)?, store))
}

fn uv_for_queries(paths: &Paths) -> Res<Command> {
    Ok(uv_at(&find(paths, "uv")?, &paths.store))
}

/// The interpreter an entry's venv is made with: its toolchain's, else the system's by its
/// versioned name (python3.14), so a venv keeps its Python when python3 moves to the next one.
fn python_for(store: &Path, p: &Pkg) -> Res<PathBuf> {
    match p.runtime {
        Some(_) => Ok(runtime(store, p)?.join("python/bin/python3")),
        None => {
            // asked, not read from the link: Gentoo's python3 is a wrapper that picks one
            let v = run(Command::new(PYTHON).args(["-c", "import sys; print('%d.%d' % sys.version_info[:2])"]))?;
            let versioned = Path::new(PYTHON).with_file_name(format!("python{v}"));
            Ok(if versioned.exists() { versioned } else { PYTHON.into() })
        }
    }
}

/// Node's major version, Python's minor. None for the rest: a go binary runs alone.
fn line(key: &str, version: &str) -> Option<String> {
    let parts = match tool_of(key) {
        "node" => 1,
        "python" => 2,
        _ => return None,
    };
    Some(version.split('.').take(parts).collect::<Vec<_>>().join("."))
}

/// The links KEY at VERSION has: its own, and the one installs on it use.
pub fn links(store: &Path, key: &str, version: &str) -> Vec<PathBuf> {
    [Some(key.to_string()), line(key, version).map(|l| format!("{key}-{l}"))].into_iter().flatten().map(|n| link(store, &n)).collect()
}

/// A KEY-LINE link, not a toolchain's own (no key has a dash).
pub fn is_line(link: &Path) -> bool {
    link.file_name().is_some_and(|n| n.to_string_lossy().contains('-'))
}

/// The link an entry's install uses now, by name (`node@lts-24`). None when it needs none, or
/// its toolchain isn't installed.
pub fn runs_on(store: &Path, p: &Pkg) -> Option<String> {
    let key = p.runtime.as_deref()?;
    line(key, &version(&at(store, key)?)).map(|l| format!("{key}-{l}"))
}

/// What goes in an install's marker: a toolchain's version, or the link an install runs on.
pub fn marker(store: &Path, p: &Pkg, version: &str) -> String {
    match p.kind().0 {
        SECTION => version.to_string(),
        _ => runs_on(store, p).unwrap_or_default(),
    }
}

/// The link the install in `dir` runs on. None: the system's python or node, a go binary, or
/// anything that isn't npm or pypi.
pub fn built_on(p: &Pkg, dir: &Path) -> Option<String> {
    matches!(p.kind().0, "npm" | "pypi").then(|| version(dir)).filter(|m| !m.is_empty())
}

/// The install in `dir` runs on another toolchain than its entry asks for. An npm package
/// installed before grabbit had its own Node stays on yours until its next version.
fn differs(p: &Pkg, dir: &Path, now: Option<&str>) -> bool {
    let had = built_on(p, dir);
    dir.join(OK_MARK).exists() && had.as_deref() != now && (had.is_some() || p.kind().0 == "pypi")
}

/// `differs` from what is installed now. A toolchain that didn't install changes nothing.
pub fn moved(store: &Path, p: &Pkg, dir: &Path) -> bool {
    let now = runs_on(store, p);
    (now.is_some() || p.runtime.is_none()) && differs(p, dir, now.as_deref())
}

/// `moved`, for the dry run: from the versions the lock has.
pub fn will_move(p: &Pkg, dir: &Path, lock: &BTreeMap<String, Lock>) -> bool {
    match &p.runtime {
        None => differs(p, dir, None),
        Some(key) => match lock.get(key) {
            Some(l) => line(key, &l.version).is_some_and(|l| differs(p, dir, Some(&format!("{key}-{l}")))),
            // still to be resolved; another key is another toolchain
            None => dir.join(OK_MARK).exists() && built_on(p, dir).map_or(p.kind().0 == "pypi", |b| !b.starts_with(&format!("{key}-"))),
        },
    }
}

/// What the install in `dir` runs on is gone: your distro dropped python3.14, or its toolchain
/// was deleted.
pub fn broken(p: &Pkg, dir: &Path) -> bool {
    let store = dir.parent().and_then(Path::parent).unwrap_or(dir);
    (p.kind().0 == "pypi" && !dir.join("bin/python").exists()) || built_on(p, dir).is_some_and(|on| at(store, &on).is_none())
}

/// `dir` holds a finished install that runs, on the right toolchain.
pub fn ready(store: &Path, p: &Pkg, dir: &Path) -> bool {
    dir.join(OK_MARK).exists() && !broken(p, dir) && !moved(store, p, dir)
}

/// The newest version WANT takes: a prefix, or `lts`/`latest` (no pre-releases).
fn newest(want: &str, versions: &[String]) -> Option<String> {
    let all = versions.iter().map(String::as_str);
    let v = match want {
        "lts" | "latest" => all.filter(|v| !v.contains(|c: char| c.is_ascii_alphabetic())).max_by_key(|v| version_key(v)),
        _ => newest_held(want, all),
    };
    v.map(String::from)
}

fn arch(x86_64: &'static str, aarch64: &'static str) -> Res<&'static str> {
    match std::env::consts::ARCH {
        "x86_64" => Ok(x86_64),
        "aarch64" => Ok(aarch64),
        a => Err(format!("no toolchain builds for {a}")),
    }
}

/// Where Node's builds are and what this machine's are called. nodejs.org's need glibc; the
/// project's unofficial builds have the musl ones.
fn node_builds() -> Res<(&'static str, String)> {
    let cpu = arch("x64", "arm64")?;
    Ok(match crate::musl_system() {
        true => ("https://unofficial-builds.nodejs.org/download/release", format!("linux-{cpu}-musl")),
        false => ("https://nodejs.org/dist", format!("linux-{cpu}")),
    })
}

/// Node versions with a build for this machine, only the long-term ones for `lts`.
fn node_versions(want: &str) -> Res<Vec<String>> {
    let (base, platform) = node_builds()?;
    let index = json(&format!("{base}/index.json"))?;
    let has = |r: &&Value| r["files"].as_array().is_some_and(|f| f.iter().any(|f| *f == *platform)) && (want != "lts" || r["lts"].is_string());
    Ok(index.as_array().into_iter().flatten().filter(has).filter_map(|r| Some(r["version"].as_str()?.trim_start_matches('v').to_string())).collect())
}

/// go.dev's stable releases with a build for this machine: (version, its archive). It lists
/// only the two newest lines unless asked for all.
fn go_releases(all: bool) -> Res<Vec<(String, Value)>> {
    let cpu = arch("amd64", "arm64")?;
    let index = json(&format!("https://go.dev/dl/?mode=json{}", if all { "&include=all" } else { "" }))?;
    let archive = |r: &Value| r["files"].as_array()?.iter().find(|f| f["os"] == "linux" && f["arch"] == cpu && f["kind"] == "archive").cloned();
    Ok(index.as_array().into_iter().flatten()
        .filter(|r| r["stable"] == true)
        .filter_map(|r| Some((r["version"].as_str()?.strip_prefix("go")?.to_string(), archive(r)?)))
        .collect())
}

fn python_versions() -> Res<Vec<String>> {
    let out = run(uv_for_queries(&Paths::new()?)?.args(["python", "list", "--only-downloads", "--all-versions", "--output-format", "json"]))?;
    let list: Vec<Value> = serde_json::from_str(&out).map_err(|e| format!("uv python list: {e}"))?;
    Ok(list.iter().filter(|p| p["implementation"] == "cpython" && p["variant"] == "default").filter_map(|p| p["version"].as_str().map(String::from)).collect())
}

pub const UV: &str = "github:astral-sh/uv";

/// Every version `grabbit versions toolchains:TOOL` lists.
pub fn versions(key: &str) -> Res<Vec<String>> {
    match tool_of(key) {
        "node" => node_versions(""),
        "go" => Ok(go_releases(true)?.into_iter().map(|(v, _)| v).collect()),
        "python" => python_versions(),
        "uv" => crate::versions(&Pkg { src: UV.into(), ..Default::default() }),
        t => Err(format!("{t:?} is not a toolchain ({})", TOOLS.join(", "))),
    }
}

/// The newest version KEY takes, with its download and the hash its publisher lists.
pub fn resolve(key: &str, musl: bool) -> Res<Lock> {
    let (tool, want) = key.split_once('@').ok_or(format!("{key:?} is not a toolchain"))?;
    let none = || format!("no {tool} release for {want} (grabbit versions {SECTION}:{tool} lists them)");
    let lock = |version, url, hash| Lock { version, url, hash, ..Default::default() };
    match tool {
        "node" => {
            let (base, platform) = node_builds()?;
            let v = newest(want, &node_versions(want)?).ok_or_else(none)?;
            let file = format!("node-v{v}-{platform}.tar.gz");
            let sums = curl(&format!("{base}/v{v}/SHASUMS256.txt"))?;
            let hash = checksum_for(&sums, &file).ok_or(format!("{file} is not in its SHASUMS256.txt"))?;
            Ok(lock(v.clone(), Some(format!("{base}/v{v}/{file}")), Some(hash)))
        }
        "go" => {
            let releases = go_releases(want != "latest")?;
            let v = newest(want, &releases.iter().map(|(v, _)| v.clone()).collect::<Vec<_>>()).ok_or_else(none)?;
            let archive = releases.into_iter().find(|(r, _)| *r == v).map(|(_, a)| a).unwrap_or_default();
            let url = format!("https://go.dev/dl/{}", text(&archive["filename"], "go filename")?);
            Ok(lock(v, Some(url), Some(format!("sha256:{}", text(&archive["sha256"], "go checksum")?))))
        }
        // uv knows the builds and checks their hashes itself
        "python" => Ok(lock(newest(want, &python_versions()?).ok_or_else(none)?, None, None)),
        "uv" => {
            let hold = (want != "latest").then(|| Hold::Prefix(want.into()));
            let uv = crate::resolve_for(&Pkg { src: UV.into(), hold, ..Default::default() }, musl)?;
            match uv.hash {
                Some(_) => Ok(uv),
                None => Err(format!("uv {} has no published checksum", uv.version)),
            }
        }
        _ => Err(format!("{tool:?} is not a toolchain")),
    }
}

/// For a lock written on another kind of machine: the same version's download for this one.
/// None when the locked one fits.
pub fn for_here(p: &Pkg, lock: &Lock) -> Res<Option<Lock>> {
    let ((SECTION, key), Some(url)) = (p.kind(), &lock.url) else { return Ok(None) };
    let fits = match tool_of(key) {
        "node" => url.ends_with(&format!("-{}.tar.gz", node_builds()?.1)),
        "go" => url.ends_with(&format!(".linux-{}.tar.gz", arch("amd64", "arm64")?)),
        // uv's musl build is static: it fits everywhere
        _ => url.contains(std::env::consts::ARCH) && (url.contains("musl") || !crate::musl_system()),
    };
    if fits { Ok(None) } else { resolve(&format!("{}@{}", tool_of(key), lock.version), crate::musl_system()).map(Some) }
}

/// Install Python VERSION into `dir` with uv; `dir/python` is the installation.
pub fn install_python(store: &Path, p: &Pkg, version: &str, dir: &Path) -> Res<()> {
    run(uv_for(store, p.uv.as_deref())?.args(["python", "install", "-q", "--no-bin", "--install-dir"]).arg(dir).arg(version))?;
    let real = |p: &PathBuf| p.join("bin/python3").exists() && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let home = read_dir(dir).into_iter().find(real).ok_or("uv installed no python")?;
    symlink(home.file_name().unwrap_or_default(), dir.join("python")).map_err(|e| format!("{}: {e}", dir.display()))
}

/// Unpacked Node: `npm` and `npx` that always run on this Node (their own scripts take the
/// first `node` on PATH), and `npm install -g` into ~/.local instead of this directory, which
/// the next update deletes. npm reads that from its own npmrc last, so yours still wins.
pub fn finish_node(dir: &Path) -> Res<()> {
    let bin = dir.join("bin");
    for cmd in ["npm", "npx"] {
        let body = format!("PATH={}:\"$PATH\"\nexport PATH\nexec {} \"$@\"\n", quote(&bin), quote(&bin.join(cmd)));
        shim(&dir.join("shims").join(cmd), &body)?;
    }
    let rc = dir.join("lib/node_modules/npm/npmrc");
    fs::write(&rc, "prefix=${HOME}/.local\n").map_err(|e| format!("{}: {e}", rc.display()))
}

pub fn npm_for(store: &Path, p: &Pkg) -> Res<Command> {
    let mut c = Command::new(need(store, p.runtime.as_deref())?.join("shims/npm"));
    c.env("npm_config_update_notifier", "false"); // it would tell you to update grabbit's npm
    Ok(c)
}

/// Launchers for an npm package's commands. Their `#!/usr/bin/env node` would need a node on
/// PATH, so these name grabbit's. It goes last on PATH for what the command starts itself: a
/// node of yours still comes first there.
pub fn npm_shims(store: &Path, p: &Pkg, dir: &Path) -> Res<()> {
    let node = runtime(store, p)?.join("bin");
    for file in read_dir(&dir.join("bin")) {
        let Some(name) = file.file_name() else { continue };
        let run = match node_flags(&file) {
            Some(flags) => {
                let flags: String = flags.iter().map(|f| format!(" {}", quote(Path::new(f)))).collect();
                format!("{}{flags} {}", quote(&node.join("node")), quote(&file))
            }
            None => quote(&file),
        };
        let body = format!("PATH=\"${{PATH:+$PATH:}}\"{}\nexport PATH\nexec {run} \"$@\"\n", quote(&node));
        shim(&dir.join("shims").join(name), &body)?;
    }
    Ok(())
}

/// The flags a script's first line gives node (`#!/usr/bin/env -S node --no-warnings`); None
/// when it isn't node that runs it.
fn node_flags(file: &Path) -> Option<Vec<String>> {
    use std::io::Read;
    let mut head = Vec::new();
    fs::File::open(file).ok()?.take(512).read_to_end(&mut head).ok()?;
    let line = head.split(|b| *b == b'\n').next()?.strip_prefix(b"#!")?;
    let mut words = std::str::from_utf8(line).ok()?.split_whitespace();
    let mut first = words.next()?;
    if first.ends_with("/env") {
        first = words.next()?;
        if first == "-S" {
            first = words.next()?;
        }
    }
    (first.rsplit('/').next() == Some("node")).then(|| words.map(String::from).collect())
}

fn quote(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

fn shim(file: &Path, body: &str) -> Res<()> {
    let e = |e: std::io::Error| format!("{}: {e}", file.display());
    fs::create_dir_all(file.parent().unwrap_or(file)).map_err(e)?;
    fs::write(file, format!("#!/bin/sh\n{body}")).map_err(e)?;
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).map_err(e)
}

/// `uv venv` for an entry, then the exact pins, or the package and what it depends on.
/// --seed: a venv has pip, which some tools call. --compile-bytecode, as pip does: else a
/// command's first run is slow and prints its packages' syntax warnings.
pub fn install_venv(store: &Path, p: &Pkg, pins: Option<&[String]>, package: &str, dir: &Path) -> Res<()> {
    run(uv_for(store, p.uv.as_deref())?.args(["venv", "-q", "--seed", "--python"]).arg(python_for(store, p)?).arg(dir))?;
    let mut install = uv_for(store, p.uv.as_deref())?;
    install.args(["pip", "install", "-q", "--compile-bytecode", "--python"]).arg(dir.join("bin/python"));
    match pins {
        // exactly the resolved set, nothing re-resolved at install time
        Some(pins) => install.arg("--no-deps").args(pins),
        None => install.arg(package),
    };
    run(&mut install).map(drop)
}

/// A libs list resolved together: `name==version` for each distribution it needs.
pub fn resolve_libs(p: &Pkg, libs: &[String]) -> Res<Vec<String>> {
    let paths = Paths::new()?;
    // (a uv that can't start here is one error, the toolchain's own)
    let mut uv = uv_for(&paths.store, p.uv.as_deref()).or_else(|e| uv_for_queries(&paths).map_err(|q| if q.contains(CANT) { e } else { q }))?;
    uv.args(["pip", "compile", "-q", "--no-header", "--no-annotate", "--python"]).arg(python_for(&paths.store, p)?).arg("-");
    let out = crate::run_with_input(&mut uv, Some(&libs.join("\n")))?;
    let mut pins: Vec<String> = out.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect();
    pins.sort_by_key(|p| p.to_lowercase());
    Ok(pins)
}

/// A toolchain's own programs, listed or not.
pub fn programs(p: &Pkg, dir: &Path) -> Vec<(String, PathBuf)> {
    let mut all = bins(&package(p.kind().1, Names::Plain), dir);
    all.retain(|(_, f)| !f.parent().is_some_and(|d| d.ends_with("shims")));
    all
}

/// The commands a listed toolchain links.
pub fn bins(p: &Pkg, dir: &Path) -> Vec<(String, PathBuf)> {
    let key = p.kind().1;
    let (tool, want) = key.split_once('@').unwrap_or((key, ""));
    // lts and latest are named for the version they are now
    let v = version(dir);
    let suffix = match want {
        "lts" | "latest" => line(key, &v).unwrap_or_else(|| v.split('.').take(2).collect::<Vec<_>>().join(".")),
        _ => want.to_string(),
    };
    let files: &[(&str, &str)] = match tool {
        "node" => &[("node", "bin/node"), ("npm", "shims/npm"), ("npx", "shims/npx")],
        "go" => &[("go", "bin/go"), ("gofmt", "bin/gofmt")],
        "uv" => &[("uv", "uv"), ("uvx", "uvx")],
        // never plain `python`: that is the libs venv's, or your system's
        _ => &[("python", "python/bin/python3")],
    };
    let plain = p.names == Names::Plain && tool != "python";
    match p.names {
        Names::Hidden => vec![],
        _ => files.iter().map(|(cmd, f)| (if plain { cmd.to_string() } else { format!("{cmd}{suffix}") }, dir.join(f))).collect(),
    }
}

/// Drop the links nothing uses: not a listed or needed toolchain's own, nor one an installed
/// entry runs on.
pub fn prune(paths: &Paths, pkgs: &BTreeMap<String, Pkg>, lock: &BTreeMap<String, Lock>) {
    let mut keep: HashSet<PathBuf> = HashSet::new();
    for (name, l) in lock {
        match pkgs.get(name) {
            Some(p) if p.kind().0 == SECTION => keep.extend(links(&paths.store, name, &l.version)),
            Some(p) => keep.extend(built_on(p, &paths.installed_dir(name, l)).map(|on| link(&paths.store, &on))),
            None => {}
        }
    }
    // what `grabbit x` installed on one of these runs through its link
    keep.extend(read_dir(&x::links_dir(paths)).iter().filter(|l| is_line(l)).filter_map(|l| fs::read_link(l).ok()));
    for l in read_dir(&paths.store.join(LINKS)).into_iter().filter(|l| !keep.contains(l)) {
        let _ = fs::remove_file(&l);
    }
}

/// The toolchain installs some link in `store` points at.
pub fn linked(store: &Path) -> Vec<PathBuf> {
    read_dir(&store.join(LINKS)).iter().filter_map(|l| fs::read_link(l).ok()).collect()
}

/// Why `add` and `remove` leave a toolchain alone.
pub fn by_hand(p: Option<&Pkg>) -> String {
    match p.map(|p| p.names) {
        Some(Names::Hidden) => "grabbit fetched it for your npm, go or pypi entries; it goes when the last one does".into(),
        _ => format!("edit {SECTION}: in packages.yaml by hand, like {SECTION}: {{ node: [\"24\", \"20\"] }}, then run grabbit sync"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(yaml: &str) -> Result<BTreeMap<String, Pkg>, String> {
        listed(serde_norway::from_str(yaml).unwrap())
    }

    #[test]
    fn sections() {
        let p = load("node: [\"24\", \"20.11\", 18]\ngo: \"1.27\"\nuv:\npython: [\"3.14\", \"3.12.4\"]\n").unwrap();
        let names: Vec<(&str, Names)> = p.iter().map(|(k, p)| (k.as_str(), p.names)).collect();
        use Names::*;
        assert_eq!(names, [("go@1.27", Plain), ("node@18", Versioned), ("node@20.11", Versioned), ("node@24", Plain), ("python@3.12.4", Versioned), ("python@3.14", Plain), ("uv@latest", Plain)]);
        assert_eq!(p["node@24"].src, "toolchains:node@24");
        assert!(load("node:\n").unwrap().contains_key("node@lts"));
        assert!(load("node: []\n").unwrap().is_empty());
        for (bad, why) in [
            ("ruby: \"3.4\"", "grabbit fetches"),
            ("go: 1.20", "in quotes (YAML reads this one as the number 1.2)"),
            ("python: \"3\"", "not a version"),
            ("python: 3", "not a version"),
            ("go: lts", "not a version"),
            ("node: \"24/../x\"", "not a version"),
            ("node: \"24.\"", "not a version"),
            ("node: { a: b }", "quoted version"),
            ("node: [\"24\", 24]", "listed twice"),
        ] {
            assert!(load(bad).err().is_some_and(|e| e.contains(why)), "{bad}: {:?}", load(bad).err());
        }
    }

    #[test]
    fn entries_get_their_toolchain() {
        let pkg = |src: &str, python: Option<&str>| Pkg { src: src.into(), python: python.map(String::from), ..Default::default() };
        let mut p = load("node: [\"24\", \"20\"]\npython: [\"3.12\"]\n").unwrap();
        p.insert("prettier".into(), pkg("npm:prettier", None));
        p.insert("fmt".into(), pkg("go:mvdan.cc/gofumpt", None));
        p.insert("a".into(), pkg("pypi:a", Some("3.12")));
        p.insert("b".into(), pkg("pypi:b", Some("3.11")));
        p.insert("rg".into(), pkg("github:o/rg", None));
        fill_in(&mut p);
        let on = |k: &str| p[k].runtime.as_deref();
        // the first one listed, though node@20 sorts before it
        assert_eq!((on("prettier"), on("fmt"), on("a"), on("b"), on("rg")), (Some("node@24"), Some("go@latest"), Some("python@3.12"), Some("python@3.11"), None));
        let hidden: Vec<&str> = p.iter().filter(|(k, p)| is_key(k) && p.names == Names::Hidden).map(|(k, _)| k.as_str()).collect();
        assert_eq!(hidden, ["go@latest", "python@3.11", "uv@latest"]);
        assert_eq!([stage(&p["uv@latest"]), stage(&p["python@3.12"]), stage(&p["prettier"])], [0, 1, 2]);
        // nothing to fetch for a config without them
        let mut none = BTreeMap::from([("rg".to_string(), pkg("github:o/rg", None))]);
        fill_in(&mut none);
        assert_eq!(none.len(), 1);
    }

    #[test]
    fn newest_versions() {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let py = v(&["3.16.0a3", "3.15.3", "3.12.9", "3.12.16", "3.1.5"]);
        assert_eq!(newest("latest", &py).as_deref(), Some("3.15.3"));
        assert_eq!(newest("3.12", &py).as_deref(), Some("3.12.16"));
        assert_eq!(newest("3.12.9", &py).as_deref(), Some("3.12.9"));
        assert_eq!(newest("3.13", &py), None);
        assert_eq!(newest("1.20", &v(&["1.20", "1.20.14", "1.2.2"])).as_deref(), Some("1.20.14"));
    }

    #[test]
    fn what_an_install_runs_on() {
        let store = std::env::temp_dir().join(format!("grabbit-runs-on-{}", std::process::id()));
        let _ = fs::remove_dir_all(&store);
        let node = |v: &str| {
            let dir = store.join("node@lts").join(v);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(OK_MARK), v).unwrap();
            for l in links(&store, "node@lts", v) {
                fs::create_dir_all(l.parent().unwrap()).unwrap();
                let _ = fs::remove_file(&l);
                symlink(&dir, l).unwrap();
            }
        };
        let p = |src: &str, key: Option<&str>| Pkg { src: src.into(), runtime: key.map(String::from), ..Default::default() };
        let demo = store.join("demo/1");
        fs::create_dir_all(&demo).unwrap();
        let npm = p("npm:demo", Some("node@lts"));
        assert!(!moved(&store, &npm, &demo), "nothing is installed");
        fs::write(demo.join(OK_MARK), "").unwrap();
        node("24.1.0");
        assert!(!moved(&store, &npm, &demo), "installed before grabbit had its own node");
        assert_eq!(marker(&store, &npm, "1"), "node@lts-24");
        fs::write(demo.join(OK_MARK), "node@lts-24").unwrap();
        node("24.2.0");
        assert!(!moved(&store, &npm, &demo));
        node("26.0.0");
        assert!(moved(&store, &npm, &demo));
        assert_eq!(fs::read_link(link(&store, "node@lts-24")).unwrap(), store.join("node@lts/24.2.0"), "the old line's link stays");
        assert!(!moved(&store, &p("npm:demo", Some("node@24")), &demo), "node@24 didn't install");
        let lock = |v: &str| BTreeMap::from([("node@lts".to_string(), Lock { version: v.into(), ..Default::default() })]);
        assert!(!will_move(&npm, &demo, &lock("24.9.0")) && will_move(&npm, &demo, &lock("26.0.0")) && !will_move(&npm, &demo, &BTreeMap::new()));
        assert!(will_move(&p("npm:demo", Some("node@24")), &demo, &BTreeMap::new()));
        // a venv on the system's python has an empty marker, and python: moves it
        fs::write(demo.join(OK_MARK), "").unwrap();
        assert!(will_move(&p("pypi:demo", Some("python@3.12")), &demo, &BTreeMap::new()) && !will_move(&p("pypi:demo", None), &demo, &BTreeMap::new()));
        assert_eq!((marker(&store, &p("go:a.b/c", Some("node@lts")), "1").as_str(), line("go@latest", "1.27.5")), ("node@lts-26", None));
        let _ = fs::remove_dir_all(&store);
    }

    #[test]
    fn node_scripts() {
        let f = std::env::temp_dir().join(format!("grabbit-shebang-{}", std::process::id()));
        let flags = |head: &[u8]| {
            fs::write(&f, head).unwrap();
            node_flags(&f)
        };
        assert_eq!(flags(b"#!/usr/bin/env node\nx"), Some(vec![]));
        assert_eq!(flags(b"#!/usr/bin/env node\r\nx"), Some(vec![]));
        assert_eq!(flags(b"#! /usr/local/bin/node --flag\n"), Some(vec!["--flag".into()]));
        assert_eq!(flags(b"#!/usr/bin/env -S node --no-warnings=DEP0040\n"), Some(vec!["--no-warnings=DEP0040".into()]));
        for other in [&b"#!/bin/sh\nexec node x"[..], b"#!/usr/bin/env python3\n", b"\x7fELF\x02\xff\xfe", b"", b"#!", b"#!/usr/bin/env"] {
            assert_eq!(flags(other), None);
        }
        let _ = fs::remove_file(&f);
        assert_eq!(quote(Path::new("/it's")), r"'/it'\''s'");
    }

    #[test]
    fn command_names() {
        let dir = std::env::temp_dir().join(format!("grabbit-toolbins-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let names = |key: &str, version: &str, names| {
            fs::write(dir.join(OK_MARK), version).unwrap();
            bins(&package(key, names), &dir).into_iter().map(|(n, _)| n).collect::<Vec<_>>().join(" ")
        };
        assert_eq!(names("node@24", "24.1.0", Names::Plain), "node npm npx");
        assert_eq!(names("node@20", "20.9.1", Names::Versioned), "node20 npm20 npx20");
        assert_eq!(names("node@latest", "26.1.0", Names::Versioned), "node26 npm26 npx26");
        assert_eq!(names("go@1.21", "1.21.13", Names::Versioned), "go1.21 gofmt1.21");
        assert_eq!(names("python@3.14", "3.14.2", Names::Plain), "python3.14");
        assert_eq!(names("python@latest", "3.15.3", Names::Plain), "python3.15");
        assert_eq!(names("uv@latest", "0.14.0", Names::Plain), "uv uvx");
        assert_eq!(names("node@lts", "24.1.0", Names::Hidden), "");
        let _ = fs::remove_dir_all(&dir);
    }
}
