//! Explain the installed profile using its links and the providers already on disk.

use crate::{Lock, OK_MARK, Paths, Pkg, Res, bins, env_pkg};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

struct Provider {
    owner: String,
    target: PathBuf,
}

pub(super) fn run(paths: &Paths, pkgs: &BTreeMap<String, Pkg>, envs: &[env_pkg::Ctx], lock: &BTreeMap<String, Lock>, cmd: &str) -> Res<()> {
    if Path::new(cmd).file_name() != Some(OsStr::new(cmd)) {
        return Err(format!("expected a command name, got {cmd:?}"));
    }
    let profile = paths.bin.join(cmd);
    let active = match fs::symlink_metadata(&profile) {
        Ok(meta) if meta.is_symlink() => {
            let link = fs::read_link(&profile).map_err(|e| format!("{}: {e}", profile.display()))?;
            Some(if link.is_absolute() { link } else { paths.bin.join(link) })
        }
        Ok(_) => Some(profile.clone()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", profile.display())),
    };

    let mut providers = Vec::new();
    for (name, pkg) in pkgs {
        let Some(entry) = lock.get(name) else { continue };
        let dir = paths.installed_dir(name, entry);
        if dir.join(OK_MARK).is_file() && let Ok(commands) = bins(name, pkg, &dir) {
            let targets: BTreeSet<_> = commands.into_iter().filter_map(|(name, target)| (name == cmd && executable(&target)).then_some(target)).collect();
            for target in targets {
                providers.push(Provider { owner: format!("package {name}"), target });
            }
        }
    }
    for env in envs {
        let target = env.bin_dir().join(cmd);
        if executable(&target) {
            providers.push(Provider { owner: format!("environment {}", env.name), target });
        }
    }

    if let Some(target) = &active {
        let owner = profile_owner(paths, envs, lock, &profile, target);
        println!("{cmd}: {owner}");
        if target == &profile {
            println!("  profile: {}", profile.display());
        } else {
            println!("  profile: {} -> {}", profile.display(), target.display());
        }
        match fs::canonicalize(&profile) {
            Ok(resolved) if &resolved != target => println!("  resolves to: {}", resolved.display()),
            Ok(_) => {}
            Err(e) => println!("  unresolved: {e}"),
        }
    } else {
        println!("{cmd}: no grabbit profile entry");
    }

    let alternatives: Vec<_> = providers.iter().filter(|p| Some(&p.target) != active.as_ref()).collect();
    if !alternatives.is_empty() {
        let heading = if active.is_some() { "Other providers" } else { "Providers without a profile link" };
        println!("{heading}:");
        for p in alternatives {
            println!("  {} -> {}", p.owner, p.target.display());
        }
        if active.is_some() {
            println!("  Profile priority: plain packages first (the later one in sync order wins), then environments (the first by name wins).");
        }
    }

    let on_path = path_command(cmd);
    if let Some(path) = &on_path {
        println!("  first executable on PATH: {}", path.display());
    }
    if active.is_none() && providers.is_empty() && on_path.is_none() {
        return Err(format!("{cmd}: no provider found"));
    }
    Ok(())
}

fn profile_owner(paths: &Paths, envs: &[env_pkg::Ctx], lock: &BTreeMap<String, Lock>, profile: &Path, target: &Path) -> String {
    if target == paths.store.join(".grabbit-run") {
        return "grabbit runner".into();
    }
    if let Some(env) = envs.iter().find(|env| target.starts_with(env.bin_dir())) {
        let current = env.bin_dir().with_file_name("current");
        let live = fs::read_link(current).ok();
        return match live.as_deref().and_then(Path::file_name) {
            Some(n) => format!("environment {} (generation {})", env.name, n.to_string_lossy()),
            None => format!("environment {}", env.name),
        };
    }
    if let Some((name, entry)) = lock.iter().find(|(name, entry)| target.starts_with(paths.installed_dir(name, entry))) {
        return format!("package {name} (locked {})", entry.version);
    }
    if target != profile
        && let Ok(tail) = target.strip_prefix(&paths.store)
        && let Some(name) = tail.components().next()
    {
        return format!("store entry {} (outside the current manifest or lock)", name.as_os_str().to_string_lossy());
    }
    "unmanaged profile entry".into()
}

fn path_command(cmd: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(cmd))
        .find(|file| executable(file))
}

fn executable(file: &Path) -> bool {
    fs::metadata(file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
