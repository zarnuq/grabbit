//! Host package history: after each sync that changes the lock, a numbered copy of it in
//! `<store>/.history/N.lock` (prune skips dot entries). `prune` keeps the store dirs those copies
//! name for packages still listed, so `grabbit rollback` relinks their old versions without
//! downloading them again (a package removed and added back downloads again).
//! Environments keep their own generations; this covers the plain packages only.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Lock, Paths, Res, ui};

/// How many copies to keep, the current one included, unless `options: keep:` says otherwise.
/// Every copy keeps its packages' store dirs, so a big package (a Proton build) costs one
/// install per kept version. 1 keeps only what is installed: nothing to roll back to.
pub const KEEP: std::num::NonZeroUsize = std::num::NonZeroUsize::MIN;

fn dir(paths: &Paths) -> PathBuf {
    paths.store.join(".history")
}

/// The saved copies, oldest first.
fn generations(paths: &Paths) -> Vec<(u64, PathBuf)> {
    let mut out: Vec<(u64, PathBuf)> = crate::read_dir(&dir(paths))
        .into_iter()
        .filter_map(|p| Some((p.file_name()?.to_str()?.strip_suffix(".lock")?.parse().ok()?, p)))
        .collect();
    out.sort();
    out
}

/// A saved copy, checked like grabbit.lock: its versions and artifacts become store paths.
fn read(path: &Path) -> Res<BTreeMap<String, Lock>> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let lock: BTreeMap<String, Lock> = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    match lock.iter().find(|(_, e)| !crate::lock_entry_ok(e)) {
        Some((name, _)) => Err(format!("{}: invalid artifact or version for {name}", path.display())),
        None => Ok(lock),
    }
}

/// The date line a copy starts with (`# 2026-12-22 14:03`), or "".
fn date(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    text.lines().next().and_then(|l| l.strip_prefix("# ")).unwrap_or_default().to_string()
}

fn body(lock: &BTreeMap<String, Lock>) -> Res<String> {
    toml::to_string(lock).map_err(|e| e.to_string())
}

/// Before the first saved generation: save `lock` (the state a sync starts from).
pub fn seed(paths: &Paths, lock: &BTreeMap<String, Lock>, keep: usize) -> Res<()> {
    match generations(paths).is_empty() {
        true => record(paths, lock, keep),
        false => Ok(()),
    }
}

/// Save `lock` as the next generation unless it equals the newest; drop all but the last `keep`.
pub fn record(paths: &Paths, lock: &BTreeMap<String, Lock>, keep: usize) -> Res<()> {
    save(paths, lock)?;
    let gens = generations(paths);
    for (_, old) in &gens[..gens.len().saturating_sub(keep)] {
        let _ = fs::remove_file(old);
    }
    Ok(())
}

fn save(paths: &Paths, lock: &BTreeMap<String, Lock>) -> Res<()> {
    let gens = generations(paths);
    if gens.is_empty() && lock.is_empty() {
        return Ok(()); // nothing installed yet: nothing to go back to
    }
    let now = body(lock)?;
    if let Some((_, last)) = gens.last()
        && read(last).and_then(|l| body(&l)).is_ok_and(|b| b == now)
    {
        return Ok(());
    }
    let n = gens.last().map_or(1, |(n, _)| n + 1);
    let d = dir(paths);
    fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    let stamp = Command::new("date").arg("+%Y-%m-%d %H:%M").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let tmp = d.join(format!(".{n}.lock.tmp"));
    fs::write(&tmp, format!("# {stamp}\n\n{now}"))
        .and_then(|_| fs::rename(&tmp, d.join(format!("{n}.lock"))))
        .map_err(|e| format!("{}: {e}", d.display()))
}

/// Store dirs the newest `keep` saved generations name, for prune to keep.
pub fn kept_dirs(paths: &Paths, keep: usize) -> HashSet<PathBuf> {
    generations(paths)
        .iter()
        .rev()
        .take(keep)
        .filter_map(|(_, p)| read(p).ok())
        .flat_map(|l| l.into_iter().map(|(name, entry)| paths.installed_dir(&name, &entry)).collect::<Vec<_>>())
        .collect()
}

/// What changed from `old` to `new`, one item per package: `+ a 1.0`, `- b`, `↑ c 1 → 2`.
fn changes(old: &BTreeMap<String, Lock>, new: &BTreeMap<String, Lock>) -> Vec<String> {
    let mut out = Vec::new();
    for (name, l) in new {
        match old.get(name) {
            None => out.push(format!("+ {name} {}", l.version)),
            Some(o) if o.version != l.version => out.push(format!("↑ {name} {} → {}", o.version, l.version)),
            Some(o) if o.url != l.url || o.artifact != l.artifact => out.push(format!("~ {name} {}", l.version)),
            Some(_) => {}
        }
    }
    out.extend(old.keys().filter(|n| !new.contains_key(*n)).map(|n| format!("- {n}")));
    out
}

/// `grabbit history`: every saved generation, newest last, with what it changed.
pub fn list(paths: &Paths, current: &BTreeMap<String, Lock>) -> Res<()> {
    let gens = generations(paths);
    if gens.is_empty() {
        println!("No history yet: a sync that changes grabbit.lock saves the first generation");
        return Ok(());
    }
    let now = body(current)?;
    let locks = gens.iter().map(|(_, p)| read(p)).collect::<Res<Vec<_>>>()?;
    // the newest copy that matches grabbit.lock (an older one may match too, after a rollback)
    let current_at = locks.iter().rposition(|l| body(l).is_ok_and(|b| b == now));
    let mut prev: Option<&BTreeMap<String, Lock>> = None;
    println!("{}", ui::paint("1", format!("{:<4}  {:<16}  {:>8}  Changes", "Gen", "Date", "Packages")));
    for (i, ((n, p), l)) in gens.iter().zip(&locks).enumerate() {
        let what = match prev {
            None => "first saved".to_string(),
            Some(o) => match changes(o, l) {
                c if c.is_empty() => "no version changes".to_string(),
                c => c.join(", "),
            },
        };
        let mark = if current_at == Some(i) { "  (current)" } else { "" };
        println!("{n:<4}  {:<16}  {:>8}  {what}{mark}", date(p), l.len());
        prev = Some(l);
    }
    Ok(())
}

/// The generation `rollback` goes to: `n`, or the one before the newest.
pub fn target(paths: &Paths, n: Option<u64>) -> Res<(u64, BTreeMap<String, Lock>)> {
    let gens = generations(paths);
    let have = || gens.iter().map(|(n, _)| n.to_string()).collect::<Vec<_>>().join(", ");
    let (g, p) = match n {
        Some(n) => gens.iter().find(|(g, _)| *g == n).ok_or_else(|| format!("no generation {n} (saved: {})", have()))?,
        None => gens.iter().rev().nth(1).ok_or("no earlier generation to roll back to; to keep some, set `options: { keep: 2 }` or more in packages.yaml")?,
    };
    Ok((*g, read(p)?))
}

/// The lock a rollback syncs to: the generation's entry for every package it has, the current
/// entry for packages added since (they stay as they are).
pub fn merge(current: &BTreeMap<String, Lock>, generation: BTreeMap<String, Lock>, listed: impl Fn(&str) -> bool) -> BTreeMap<String, Lock> {
    let mut out = current.clone();
    out.extend(generation.into_iter().filter(|(name, _)| listed(name)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(v: &str) -> Lock {
        Lock { version: v.into(), spec: None, artifact: None, url: None, hash: None, pins: None, dest: None, source: None }
    }

    #[test]
    fn record_keeps_changes_only_and_the_last_few() {
        let root = std::env::temp_dir().join(format!("grabbit-history-{}", std::process::id()));
        let paths = Paths { config: root.join("p.yaml"), lock: root.join("l"), store: root.clone(), bin: root.join("bin"), legacy_bin: root.join("lb") };
        let mut lock = BTreeMap::from([("fd".to_string(), entry("1"))]);
        seed(&paths, &lock, 5).unwrap();
        seed(&paths, &BTreeMap::from([("fd".to_string(), entry("0"))]), 5).unwrap(); // only before the first
        record(&paths, &lock, 5).unwrap();
        record(&paths, &lock, 5).unwrap(); // unchanged: no new generation
        assert_eq!(generations(&paths).len(), 1);
        for v in 2..=7 {
            lock.insert("fd".into(), entry(&v.to_string()));
            record(&paths, &lock, 5).unwrap();
        }
        let gens: Vec<u64> = generations(&paths).into_iter().map(|(n, _)| n).collect();
        assert_eq!(gens, vec![3, 4, 5, 6, 7]);
        let (g, l) = target(&paths, None).unwrap();
        assert_eq!((g, l["fd"].version.as_str()), (6, "6"));
        assert!(target(&paths, Some(1)).is_err());
        assert!(kept_dirs(&paths, 5).contains(&root.join("fd").join("3")));
        assert_eq!(kept_dirs(&paths, 1), HashSet::from([root.join("fd").join("7")]));
        // a lower count applies on the next sync, also one that changes nothing
        record(&paths, &lock, 1).unwrap();
        assert_eq!(generations(&paths).into_iter().map(|(n, _)| n).collect::<Vec<_>>(), vec![7]);
        assert!(target(&paths, None).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tampered_copy_is_refused() {
        let root = std::env::temp_dir().join(format!("grabbit-history-bad-{}", std::process::id()));
        fs::create_dir_all(root.join(".history")).unwrap();
        fs::write(root.join(".history/1.lock"), "[fd]\nversion = \"1\"\nartifact = \"..\"\n").unwrap();
        let paths = Paths { config: root.join("p.yaml"), lock: root.join("l"), store: root.clone(), bin: root.join("bin"), legacy_bin: root.join("lb") };
        assert!(target(&paths, Some(1)).is_err());
        assert!(kept_dirs(&paths, 5).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_keeps_packages_added_since() {
        let current = BTreeMap::from([("fd".to_string(), entry("2")), ("rg".to_string(), entry("14"))]);
        let generation = BTreeMap::from([("fd".to_string(), entry("1")), ("old".to_string(), entry("9"))]);
        let m = merge(&current, generation, |n| n != "old");
        assert_eq!(m["fd"].version, "1");
        assert_eq!(m["rg"].version, "14");
        assert!(!m.contains_key("old"));
    }

    #[test]
    fn changes_lists_each_kind() {
        let a = BTreeMap::from([("fd".to_string(), entry("1")), ("gone".to_string(), entry("1"))]);
        let b = BTreeMap::from([("fd".to_string(), entry("2")), ("new".to_string(), entry("3"))]);
        assert_eq!(changes(&a, &b), vec!["↑ fd 1 → 2", "+ new 3", "- gone"]);
    }
}
