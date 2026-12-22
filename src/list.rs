//! `grabbit list` and `grabbit info`: what packages.yaml lists and what the lock and the
//! store hold for it. Read-only, no write guard.

use crate::{Hold, Lock, OK_MARK, Paths, Pkg, Res, env_pkg, read_dir};
use std::collections::BTreeMap;
use std::fs;

fn hold_note(p: &Pkg) -> String {
    match &p.hold {
        Some(Hold::Keep) => " (held)".into(),
        Some(Hold::Prefix(x)) => format!(" (held to {x})"),
        None => String::new(),
    }
}

/// One line per package: name, source, locked version; then each environment's packages
/// with the version its current generation has.
pub(super) fn list(plain: &BTreeMap<String, Pkg>, envs: &[env_pkg::Ctx], env_pkgs: &BTreeMap<String, Pkg>, lock: &BTreeMap<String, Lock>) -> Res<()> {
    let w = plain.keys().chain(env_pkgs.keys()).map(|n| n.chars().count()).max().unwrap_or(0);
    let version = |name: &str| lock.get(name).map_or("not installed", |l| l.version.as_str());
    let vw = plain.keys().map(|n| version(n).chars().count()).max().unwrap_or(0);
    let mut by_kind: BTreeMap<&str, Vec<(&String, &Pkg)>> = BTreeMap::new();
    for (name, p) in plain {
        by_kind.entry(p.kind().0).or_default().push((name, p));
    }
    for (kind, group) in by_kind {
        println!("{kind}:");
        for (name, p) in group {
            println!("  {name:<w$}  {:<vw$}  {}{}", version(name), p.kind().1, hold_note(p));
        }
    }
    for env in envs {
        let mine: Vec<&Pkg> = env_pkgs.values().filter(|p| p.kind().0 == env.name).collect();
        if mine.is_empty() {
            continue;
        }
        let current = env.current_versions();
        match &current {
            Some((g, _)) => println!("{} (environment, generation {g}):", env.name),
            None => println!("{} (environment, not built):", env.name),
        }
        for p in mine {
            let spec = p.kind().1;
            let v = current.as_ref().and_then(|(_, vs)| vs.get(env.installed_name(spec))).map_or("not installed", String::as_str);
            println!("  {spec:<w$}  {v}");
        }
    }
    Ok(())
}

/// Everything about one package: a packages.yaml key, `SOURCE:ID`, or an environment
/// package (`env/pkg`, or just `pkg` when one environment lists it).
pub(super) fn info(paths: &Paths, plain: &BTreeMap<String, Pkg>, envs: &[env_pkg::Ctx], env_pkgs: &BTreeMap<String, Pkg>, lock: &BTreeMap<String, Lock>, query: &str) -> Res<()> {
    let q = query.to_lowercase();
    let matches = |name: &String, p: &Pkg| *name == query || p.src.to_lowercase() == q;
    if let Some((name, p)) = plain.iter().find(|(n, p)| matches(n, p)) {
        let (kind, id) = p.kind();
        println!("{name}");
        println!("  source:   {kind} {id}");
        if let Some(h) = &p.hold {
            println!("  hold:     {}", match h { Hold::Keep => "true (update leaves it alone)".into(), Hold::Prefix(x) => format!("{x} (newest {x}.x)") });
        }
        let Some(l) = lock.get(name) else {
            println!("  version:  not installed (grabbit sync installs it)");
            return Ok(());
        };
        println!("  version:  {}", l.version);
        if let Some(u) = &l.url {
            println!("  url:      {u}");
        }
        if let Some(h) = &l.hash {
            println!("  hash:     {h}");
        }
        for pin in l.pins.iter().flatten() {
            println!("  pin:      {pin}");
        }
        let dir = paths.installed_dir(name, l);
        let ok = dir.join(OK_MARK).exists();
        println!("  store:    {}{}", dir.display(), if ok { "" } else { " (missing or incomplete: grabbit sync reinstalls it)" });
        let mut cmds: Vec<String> = read_dir(&paths.bin)
            .into_iter()
            .filter(|lp| fs::read_link(lp).is_ok_and(|t| t.starts_with(&dir)))
            .filter_map(|lp| Some(lp.file_name()?.to_str()?.to_string()))
            .collect();
        cmds.sort();
        println!("  commands: {}", if cmds.is_empty() { "none on PATH".into() } else { cmds.join(" ") });
        if let Some(d) = &l.dest {
            println!("  dest:     {d}");
        }
        return Ok(());
    }
    // an environment package: env/pkg, env:pkg, or a bare name one environment lists
    let found: Vec<(&String, &Pkg)> = env_pkgs
        .iter()
        .filter(|(n, p)| matches(n, p) || n.split_once('/').is_some_and(|(_, spec)| spec == query))
        .collect();
    let (name, p) = match found[..] {
        [one] => one,
        [] => return Err(format!("{query} is not in packages.yaml (grabbit list shows what is)")),
        _ => return Err(format!("{query} is in several environments: {}", found.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "))),
    };
    let (env_name, spec) = p.kind();
    let env = envs.iter().find(|c| c.name == env_name).ok_or(format!("no environment {env_name}"))?;
    println!("{name}");
    println!("  source:   environment {env_name} ({} backend)", env.backend());
    match env.current_versions() {
        Some((g, vs)) => match vs.get(env.installed_name(spec)) {
            Some(v) => println!("  version:  {v} (generation {g})"),
            None => println!("  version:  not in generation {g} (grabbit sync builds a new one)"),
        },
        None => println!("  version:  not built (grabbit sync builds it)"),
    }
    for (cmd, inner) in p.bin.iter().flatten() {
        println!("  bin:      {cmd}{}", if cmd == inner { String::new() } else { format!(" -> {inner}") });
    }
    if let Some(t) = &p.testcmd {
        println!("  testcmd:  {t}");
    }
    println!("  commands: grabbit why CMD, or grabbit env {env_name} search CMD");
    Ok(())
}
