//! `grabbit list` and `grabbit info`: what packages.yaml lists and what the lock and the
//! store hold for it. Read-only, no write guard.

use crate::{Hold, Lock, OK_MARK, Paths, Pkg, Res, env_pkg, read_dir, tools, ui};
use std::collections::BTreeMap;
use std::fs;

/// What packages.yaml asks for: `latest`, or the hold (an environment entry's pin is in `list`).
fn requested(p: &Pkg) -> String {
    if let (tools::SECTION, key) = p.kind() {
        return match p.names {
            tools::Names::Hidden => "automatic".into(),
            _ => key.split_once('@').map_or(key, |(_, want)| want).into(),
        };
    }
    match &p.hold {
        Some(Hold::Keep) => "held".into(),
        Some(Hold::Prefix(x)) => x.clone(),
        None => "latest".into(),
    }
}

/// One table, mise-style: Package, Version (the locked one, or the environment's current
/// generation's), Source, Requested. Plain packages by source then name, then each environment.
pub(super) fn list(plain: &BTreeMap<String, Pkg>, envs: &[env_pkg::Ctx], env_pkgs: &BTreeMap<String, Pkg>, lock: &BTreeMap<String, Lock>) -> Res<()> {
    // (package, version or None when missing, source, requested)
    let mut rows: Vec<(String, Option<String>, String, String)> = Vec::new();
    let mut by_kind: Vec<(&String, &Pkg)> = plain.iter().collect();
    by_kind.sort_by_key(|(name, p)| (p.kind().0, name.as_str()));
    for (name, p) in by_kind {
        let (kind, id) = p.kind();
        // a feed's whole URL would set the column's width; its host says where it comes from
        let id = match kind {
            "feed" => id.strip_prefix("https://").and_then(|u| u.split('/').next()).unwrap_or(id),
            _ => id,
        };
        let source = if kind == tools::SECTION { kind.to_string() } else { format!("{kind}:{id}") };
        rows.push((name.clone(), lock.get(name).map(|l| l.version.clone()), source, requested(p)));
    }
    for env in envs {
        let mine: Vec<&Pkg> = env_pkgs.values().filter(|p| p.kind().0 == env.name).collect();
        let current = env.current_versions();
        let source = match &current {
            Some((g, _)) => format!("{} (generation {g})", env.name),
            None => format!("{} (not built)", env.name),
        };
        for p in mine {
            let spec = p.kind().1;
            let v = current.as_ref().and_then(|(_, vs)| vs.get(env.installed_name(spec))).cloned();
            let (name, pin) = spec.split_at(env_pkg::unpinned(spec).len());
            let asked = if pin.is_empty() { "latest" } else { pin.trim_start_matches('=') };
            rows.push((name.to_string(), v, source.clone(), asked.into()));
        }
    }
    const MISSING: &str = "missing";
    let w = |i: usize, head: &str| {
        rows.iter().map(|r| match i {
            0 => r.0.chars().count(),
            1 => r.1.as_deref().unwrap_or(MISSING).chars().count(),
            _ => r.2.chars().count(),
        }).chain([head.len()]).max().unwrap_or(0)
    };
    let (w0, w1, w2) = (w(0, "Package"), w(1, "Version"), w(2, "Source"));
    let head = |s: &str, w: usize| ui::paint("3;35", format!("{s:<w$}"));
    println!("{}  {}  {}  {}", head("Package", w0), head("Version", w1), head("Source", w2), ui::paint("3;35", "Requested"));
    for (name, v, source, req) in &rows {
        let version = match v {
            Some(v) => ui::green(format!("{v:<w1$}")),
            None => ui::red(format!("{MISSING:<w1$}")),
        };
        println!("{}  {version}  {source:<w2$}  {req}", ui::paint("34", format!("{name:<w0$}")));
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
        if let Some(on) = tools::built_on(p, &dir) {
            println!("  runs on:  {on}");
        }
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
    // else a pinned one by its name
    let bare = |(n, p): &(&String, &Pkg)| {
        let n = env_pkg::unpinned(n);
        env_pkg::unpinned(&p.src).to_lowercase() == q || n == query || n.split_once('/').is_some_and(|(_, spec)| spec == query)
    };
    let found = if found.is_empty() { env_pkgs.iter().filter(bare).collect() } else { found };
    let (name, p) = match found[..] {
        [one] => one,
        [] => return Err(format!("{query} is not in packages.yaml (grabbit list shows what is)")),
        _ => return Err(format!("{query} is in several environments: {}", found.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "))),
    };
    let (env_name, spec) = p.kind();
    let env = envs.iter().find(|c| c.name == env_name).ok_or(format!("no environment {env_name}"))?;
    println!("{name}");
    println!("  source:   environment {env_name} ({} backend)", env.backend());
    if let Some(pin) = Some(&spec[env_pkg::unpinned(spec).len()..]).filter(|p| !p.is_empty()) {
        println!("  pinned:   {}", pin.trim_start_matches('='));
    }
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
