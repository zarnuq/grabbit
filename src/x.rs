//! `grabbit x SOURCE:ID [ARG]...`: run a package's command without listing it. It installs
//! into `<store>/.x/<key>/<version>` (prune skips dot entries) with its own lock, `.x/x.lock`,
//! and never touches packages.yaml, grabbit.lock or the profile. A run re-resolves at most once
//! a day; `sync` deletes what no run used for 30 days.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::{FORGES, Lock, Paths, Pkg, Res, help, prepare_one, read_dir, source_id_ok, ui};

/// zq: fixed ages; an `options:` setting is the upgrade path if they ever need tuning.
const RESOLVE_EVERY: Duration = Duration::from_secs(24 * 3600);
const UNUSED_FOR: Duration = Duration::from_secs(30 * 24 * 3600);
/// In `.x/<key>`: written on every run (its mtime is the last use), holding the version run.
const USED: &str = ".used";
/// A version no run has used for this long goes (a command started from it is long done).
const OLD_VERSION_AFTER: Duration = Duration::from_secs(24 * 3600);
const USAGE: &str = "grabbit x [OPTIONS] <SOURCE:NAME> [ARG]...";
/// Sources that install into a dir of their own. Not flathub (flatpak's own installation),
/// feed (needs more than an id) or environments (`grabbit env NAME run`).
const RUNNABLE: &[&str] = &["appimage", "npm", "pypi", "cargo", "go", "gem"];

#[derive(Serialize, Deserialize)]
struct Entry {
    /// when it was last resolved, in seconds since the epoch
    resolved: u64,
    #[serde(flatten)]
    lock: Lock,
}

fn root(paths: &Paths) -> PathBuf {
    paths.store.join(".x")
}

/// grabbit's own layout under .x: <key>/<version>, like the store's <name>/<version>.
fn xpaths(paths: &Paths) -> Paths {
    let root = root(paths);
    Paths { config: paths.config.clone(), lock: root.join("x.lock"), store: root.clone(), bin: root.join(".bin"), legacy_bin: root.join(".bin") }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A store dir name for SOURCE:ID that two ids can't share (`/` and `%` escaped).
fn key(section: &str, id: &str) -> String {
    format!("{section}-{}", id.replace('%', "%25").replace('/', "%2F"))
}

/// The command a package is guessed to provide: the repo's or package's last path part.
fn command_name(section: &str, id: &str) -> String {
    let last = id.rsplit('/').next().unwrap_or(id);
    match section {
        // go: example.com/cmd/tool/v2 installs `tool`
        "go" if last.starts_with('v') && last[1..].chars().all(|c| c.is_ascii_digit()) && !last[1..].is_empty() => {
            id.rsplit('/').nth(1).unwrap_or(last).to_string()
        }
        _ => last.to_string(),
    }
}

/// `args`: everything after `x`, as given (arguments for the command needn't be UTF-8).
pub fn cli(args: &[OsString]) -> Res<()> {
    let text = |a: &OsString| a.to_str().map(String::from).ok_or_else(|| help::usage_error("options must be UTF-8", USAGE));
    let mut rest = args;
    let mut cmd = None;
    let spec = loop {
        let Some(first) = rest.first() else {
            return Err(help::usage_error("give a SOURCE:NAME", USAGE));
        };
        let first = text(first)?;
        match first.as_str() {
            "--cmd" => {
                cmd = Some(rest.get(1).map(text).transpose()?.filter(|c| !c.is_empty() && !c.contains('/')).ok_or_else(|| help::usage_error("--cmd takes a command name", USAGE))?);
                rest = &rest[2..];
            }
            f if f.starts_with('-') => return Err(help::usage_error(&format!("unexpected argument '{f}'"), USAGE)),
            _ => {
                rest = &rest[1..];
                break first;
            }
        }
    };
    let rest = match rest.first() {
        Some(a) if a == "--" => &rest[1..],
        _ => rest,
    };
    let (section, id) = spec.split_once(':').ok_or_else(|| help::usage_error(&format!("'{spec}' is not SOURCE:NAME"), USAGE))?;
    if !FORGES.contains(&section) && !RUNNABLE.contains(&section) {
        let all: Vec<&str> = FORGES.iter().chain(RUNNABLE).copied().collect();
        return Err(format!("grabbit x runs packages from {}", all.join(", ")));
    }
    source_id_ok(section, id)?;
    // the rule `grabbit add` applies to names, for the registries source_id_ok leaves open
    if id.is_empty() || id.chars().any(|c| c.is_whitespace() || c.is_control() || "\"'#:{}[],&*!|>%`\\;$<?=".contains(c)) {
        return Err(format!("'{id}' is not a package name"));
    }
    let paths = Paths::new()?;
    let (file, _guard) = install(&paths, section, id, cmd.as_deref())?;
    // the guard's descriptor is close-on-exec: the lock goes with this process image
    Err(format!("{}: {}", file.display(), Command::new(&file).args(rest).exec()))
}

/// Install SOURCE:ID under `.x` if needed; the file to run, and the held `.x` lock.
fn install(paths: &Paths, section: &str, id: &str, cmd: Option<&str>) -> Res<(PathBuf, fs::File)> {
    let root = root(paths);
    fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    let guard_path = root.join(".lock");
    let guard = fs::OpenOptions::new().create(true).write(true).truncate(false).open(&guard_path).map_err(|e| format!("{}: {e}", guard_path.display()))?;
    guard.lock().map_err(|e| format!("{}: {e}", guard_path.display()))?;
    let lock_path = root.join("x.lock");
    let mut entries: BTreeMap<String, Entry> = match fs::read_to_string(&lock_path) {
        Ok(s) => toml::from_str(&s).unwrap_or_default(), // a damaged cache only costs a resolve
        Err(_) => BTreeMap::new(),
    };
    let key = key(section, id);
    let xpaths = xpaths(paths);
    let pkg = Pkg { src: format!("{section}:{id}"), ..Default::default() };
    let old = entries.get(&key);
    let stale = old.is_none_or(|e| now().saturating_sub(e.resolved) >= RESOLVE_EVERY.as_secs());
    let (prepared, resolved) = match prepare_one(&xpaths, &key, &pkg, old.map(|e| &e.lock), stale) {
        // offline: what an earlier run installed still runs, and the next run tries again
        Err(e) if stale && let Some(o) = old => {
            eprintln!("{} {section}:{id}: {e}; running the copy from an earlier run", ui::yellow("warning:"));
            (prepare_one(&xpaths, &key, &pkg, Some(&o.lock), false)?, o.resolved)
        }
        r => (r?, if stale { now() } else { old.map_or(now(), |e| e.resolved) }),
    };
    let changed = old.is_none_or(|o| o.lock.version != prepared.want.version);
    if changed {
        eprintln!("{}", ui::step(format!("{section}:{id} {}", prepared.want.version)));
    }
    let version = prepared.want.version.clone();
    entries.insert(key.clone(), Entry { resolved, lock: prepared.want });
    let body = toml::to_string(&entries).map_err(|e| e.to_string())?;
    let tmp = root.join("x.lock.tmp");
    fs::write(&tmp, body).and_then(|_| fs::rename(&tmp, &lock_path)).map_err(|e| format!("{}: {e}", lock_path.display()))?;
    // last used, for prune; older versions go in prune, not here: a command an earlier run
    // started may still be reading its files
    let pkg_dir = root.join(&key);
    fs::write(pkg_dir.join(USED), version.as_bytes()).map_err(|e| format!("{}: {e}", pkg_dir.display()))?;
    let wanted = cmd.map_or_else(|| command_name(section, id), String::from);
    let bins = crate::bins(&wanted, &pkg, &prepared.dir)?;
    let file = match bins.iter().find(|(name, _)| *name == wanted) {
        Some((_, f)) => f.clone(),
        None if bins.len() == 1 && cmd.is_none() => bins[0].1.clone(),
        None => {
            let names: Vec<&str> = bins.iter().map(|(n, _)| n.as_str()).collect();
            return Err(format!("{section}:{id} has no command {wanted}; pick one with --cmd: {}", names.join(", ")));
        }
    };
    Ok((file, guard))
}

/// Delete what no `grabbit x` run used for UNUSED_FOR, and its cache entry (called by sync).
pub fn prune(paths: &Paths) {
    let root = root(paths);
    let Ok(guard) = fs::OpenOptions::new().create(true).write(true).truncate(false).open(root.join(".lock")) else { return };
    if guard.try_lock().is_err() {
        return; // a run is installing: next sync
    }
    let cutoff = SystemTime::now() - UNUSED_FOR;
    let lock_path = root.join("x.lock");
    let mut entries: BTreeMap<String, Entry> = fs::read_to_string(&lock_path).ok().and_then(|s| toml::from_str(&s).ok()).unwrap_or_default();
    let before = entries.len();
    let xp = xpaths(paths);
    let modified = |p: &std::path::Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    for dir in read_dir(&root) {
        let Some(name) = dir.file_name().and_then(|n| n.to_str()).map(String::from) else { continue };
        if name.starts_with('.') || !dir.is_dir() {
            continue;
        }
        // last use: the marker a run writes (an install that never ran: the dir itself)
        if modified(&dir.join(USED)).or(modified(&dir)).is_some_and(|t| t < cutoff) {
            let _ = fs::remove_dir_all(&dir);
            entries.remove(&name);
            continue;
        }
        // versions an older run used, once the current one has been in place for a day
        let Some(current) = entries.get(&name).map(|e| xp.installed_dir(&name, &e.lock)) else { continue };
        if modified(&current).is_some_and(|t| t < SystemTime::now() - OLD_VERSION_AFTER) {
            for old in read_dir(&dir).into_iter().filter(|d| *d != current && d.file_name().is_some_and(|n| !n.to_string_lossy().starts_with('.'))) {
                let _ = fs::remove_dir_all(&old);
            }
        }
    }
    entries.retain(|k, _| root.join(k).is_dir());
    // go installs share .x/.go: it goes with the last of them
    if !entries.keys().any(|k| k.starts_with("go-")) {
        let _ = fs::remove_dir_all(root.join(".go"));
    }
    if entries.len() != before
        && let Ok(body) = toml::to_string(&entries)
    {
        let tmp = root.join("x.lock.tmp");
        let _ = fs::write(&tmp, body).and_then(|_| fs::rename(&tmp, &lock_path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_command_names() {
        assert_eq!(key("github", "sharkdp/fd"), "github-sharkdp%2Ffd");
        assert_ne!(key("go", "a/b_c"), key("go", "a_b/c"));
        assert_eq!(command_name("github", "sharkdp/fd"), "fd");
        assert_eq!(command_name("npm", "@biomejs/biome"), "biome");
        assert_eq!(command_name("go", "golang.org/x/tools/cmd/goimports"), "goimports");
        assert_eq!(command_name("go", "github.com/foo/bar/v2"), "bar");
        assert_eq!(command_name("go", "github.com/foo/v"), "v");
    }
}
