use super::{
    Hold, Lock, OK_MARK, Paths, Pkg, Res, bins, dest_key, dest_link_change, dest_target, env_pkg,
    expand_dest, hold_matches, install_spec, is_dest_target, legacy_inputs_changed, read_dir, tools,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Preview local decisions only. Resolution and installation can discover more commands.
pub(super) fn packages(
    paths: &Paths,
    pkgs: &BTreeMap<String, Pkg>,
    lock: &BTreeMap<String, Lock>,
    envs: &[(&env_pkg::Ctx, Option<PathBuf>)],
) -> Res<Vec<String>> {
    let mut plan = Vec::new();
    // old versions a saved generation names stay for `grabbit rollback`, as prune keeps them
    let history = super::history::kept_dirs(paths, super::history_keep(paths));
    let mut commands = BTreeMap::new();
    let mut pending = BTreeSet::new();
    let mut ordered: Vec<_> = pkgs.iter().collect();
    ordered.sort_by_key(|(name, pkg)| (tools::stage(pkg), pkg.kind().0, name.as_str()));

    // This is the profile's precedence: the first environment wins among environments,
    // and plain packages override them in source/name order.
    for (env, bin) in envs {
        let Some(bin) = bin else { continue };
        for path in read_dir(bin) {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                commands.entry(name.to_string()).or_insert_with(|| env.bin_dir().join(name));
            }
        }
    }
    for (name, pkg) in ordered {
        let old = lock.get(name);
        let dir = old.map(|entry| paths.installed_dir(name, entry));
        let proposed = pkg.dest.as_deref().map(expand_dest).transpose()?;
        let mut awaiting_artifact = true;
        let mut wanted = None;
        match (old, dir.as_deref()) {
            (Some(entry), Some(dir)) => {
                let edited = match &entry.spec {
                    Some(prior) => *prior != install_spec(pkg)?,
                    None => false,
                };
                if edited || legacy_inputs_changed(pkg, entry)? {
                    plan.push(format!("resolve {name} again because its install inputs changed (locked {})", entry.version));
                } else if let Some(Hold::Prefix(p)) = &pkg.hold && !hold_matches(p, &entry.version) {
                    plan.push(format!("resolve {name} again: locked {} is outside hold \"{p}\"", entry.version));
                } else if !dir.join(OK_MARK).exists() || tools::broken(pkg, dir) {
                    plan.push(format!("install {name} at locked version {}", entry.version));
                } else if tools::will_move(pkg, dir, lock) {
                    plan.push(format!("install {name} {} again on {}", entry.version, pkg.runtime.as_deref().unwrap_or("the system's python")));
                } else {
                    awaiting_artifact = false;
                    match bins(name, pkg, dir) {
                        Ok(found) => {
                            if let Some((cmd, target)) = found.iter().find(|(cmd, target)| {
                                cmd.contains('/') || matches!(cmd.as_str(), "" | "." | "..") || !target.exists()
                            }) {
                                plan.push(format!("blocked link {cmd} for {name}: invalid name or unavailable target {}", target.display()));
                            } else {
                                wanted = Some(found);
                            }
                        }
                        Err(error) => plan.push(format!("blocked {name}: {error}")),
                    }
                }
                if pkg.kind().0 == "flathub" {
                    plan.push(format!("check Flatpak pin for {name} (locked {})", entry.version));
                }
            }
            _ => plan.push(format!("resolve and install {name} (version determined during sync)")),
        }
        if let Some(found) = wanted {
            if !preview_dest(&mut plan, proposed.as_deref(), dir.as_deref(), true) {
                pending.insert(name.as_str());
                continue;
            }
            commands.extend(found);
            if let Some(dir) = &dir {
                for unused in read_dir(&paths.store.join(name)).into_iter().filter(|path| path != dir && !history.contains(path)) {
                    plan.push(format!("prune {}", unused.display()));
                }
            }
        } else {
            pending.insert(name.as_str());
            if !awaiting_artifact {
                continue;
            }
            if preview_dest(&mut plan, proposed.as_deref(), dir.as_deref(), false) && let Some(explicit) = &pkg.bin {
                for cmd in explicit.keys() {
                    plan.push(format!("link {cmd} after {name} is installed"));
                }
            }
        }
        if let (Some(entry), Some(dir)) = (old, &dir)
            && let Some(previous) = entry.dest.as_deref().map(Path::new)
            && proposed.as_deref().is_none_or(|path| dest_key(path) != dest_key(previous))
            && fs::read_link(previous).is_ok_and(|target| is_dest_target(&target, dir))
        {
            plan.push(format!("unlink destination {} after publishing {name}", previous.display()));
        }
    }
    if !envs.is_empty() {
        commands.insert("grabbit-run".into(), paths.store.join(".grabbit-run"));
    }

    let mut removed: BTreeSet<_> = lock.keys().filter(|name| !pkgs.contains_key(*name)).cloned().collect();
    for dir in read_dir(&paths.store) {
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else { continue };
        if !name.starts_with('.') && !matches!(name, "bin" | "bin.new" | "bin.old")
            && !pkgs.contains_key(name) && !envs.iter().any(|(env, _)| env.name == name)
        {
            removed.insert(name.to_string());
        }
    }
    for name in removed {
        plan.push(format!("remove {name} (absent from packages.yaml)"));
        if let Some(entry) = lock.get(&name)
            && let Some(dest) = &entry.dest
            && fs::read_link(dest).is_ok_and(|target| is_dest_target(&target, &paths.installed_dir(&name, entry)))
        {
            plan.push(format!("unlink destination {dest}"));
        }
    }

    let pending_target = |target: &Path| {
        envs.iter().any(|(env, bin)| bin.is_none() && target.starts_with(env.bin_dir()))
        || target.strip_prefix(&paths.store).ok()
            .and_then(|p| p.components().next()?.as_os_str().to_str())
            .is_some_and(|name| pending.contains(name))
    };
    let managed = |target: &Path| {
        target.starts_with(&paths.store) || envs.iter().any(|(env, _)| target.starts_with(env.bin_dir()))
    };
    for (cmd, target) in &commands {
        let path = paths.bin.join(cmd);
        match fs::read_link(&path) {
            Ok(prior) if prior == *target || pending_target(&prior) => {}
            Ok(prior) if managed(&prior) => {
                plan.push(format!("relink {cmd} -> {}", target.display()));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                plan.push(format!("link {cmd} -> {}", target.display()));
            }
            _ => plan.push(format!("blocked link {cmd}: {} is not managed by grabbit", path.display())),
        }
    }
    for path in read_dir(&paths.bin) {
        if let Some(cmd) = path.file_name().and_then(|n| n.to_str())
            && !commands.contains_key(cmd)
            && fs::read_link(&path).is_ok_and(|target| managed(&target) && !pending_target(&target))
        {
            plan.push(format!("unlink {cmd}"));
        }
    }
    Ok(plan)
}

fn preview_dest(plan: &mut Vec<String>, dest: Option<&Path>, dir: Option<&Path>, known: bool) -> bool {
    let Some(dest) = dest else { return true };
    let target = dir.filter(|_| known).map(dest_target);
    match dest_link_change(dest, target.as_deref(), dir) {
        Ok(Some(_)) => {
            if let Some(target) = target {
                plan.push(format!("link destination {} -> {}", dest.display(), target.display()));
            } else {
                plan.push(format!("link destination {} after installation", dest.display()));
            }
            true
        }
        Ok(None) => true,
        Err(e) => {
            plan.push(format!("blocked destination: {e}"));
            false
        }
    }
}
