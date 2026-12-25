//! What an install needs from this machine and doesn't find: shared libraries, a newer libc, the
//! loader itself, a script's interpreter. No list of libraries or packages here: the program's
//! own loader says what it can't find (ldd's way, which doesn't run the program), and the
//! distro's package manager says who provides it.
//!
//! What this can't see: libraries a program opens only while it runs, and other programs it starts.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::Duration;

use crate::{APPIMAGE_ROOT, APPIMAGE_RUN, read_dir, version_key};

/// How the reason starts when a program can't run on this machine.
pub const CANT: &str = "can't start here";

#[derive(Default, Debug)]
pub struct Needs {
    /// commands the loader refuses, with what it says is missing
    pub dead: Vec<(String, Vec<String>)>,
    /// how many commands were looked at
    commands: usize,
    /// commands that are scripts, for a program of the same name in the package that the loader
    /// refuses. Only a warning: what the script does first is unknown.
    wrapped: Vec<(String, Vec<String>)>,
    /// missing for a part of the package (a Python extension, a helper): what, and one such file
    pub parts: BTreeMap<String, String>,
}

impl Needs {
    /// Why the package is no use here: none of its commands starts.
    pub fn unusable(&self) -> Option<String> {
        (self.commands > 0 && self.dead.len() == self.commands).then(|| {
            let all: BTreeSet<&String> = self.dead.iter().flat_map(|(_, m)| m).collect();
            format!("{CANT}: {}", explain(all.into_iter()))
        })
    }

    /// What to say about a package that is of use, a line each.
    pub fn notes(&self) -> Vec<String> {
        let mut out: Vec<String> = self.dead.iter().chain(&self.wrapped).map(|(cmd, m)| format!("{cmd} {CANT}: {}", explain(m.iter()))).collect();
        if !self.parts.is_empty() {
            let files: Vec<&str> = self.parts.values().map(String::as_str).collect::<BTreeSet<_>>().into_iter().collect();
            let more = if files.len() > 3 { format!(" and {} more", files.len() - 3) } else { String::new() };
            out.push(format!("a part of it ({}{more}) won't work: {}", files[..files.len().min(3)].join(", "), explain(self.parts.keys())));
        }
        out
    }
}

/// Look at the install in `dir`: its commands, then every other program and library in it.
pub fn look(dir: &Path, commands: &[(String, PathBuf)]) -> Needs {
    let mut needs = Needs { commands: commands.len(), ..Default::default() };
    // installed for its `dest`: something else runs it, on libraries of its own (Proton in Steam's)
    if commands.is_empty() {
        return needs;
    }
    let store = store_of(dir);
    let (mut files, mut names) = (Vec::new(), HashSet::new());
    walk(&fs::canonicalize(dir).unwrap_or(dir.to_path_buf()), &mut files, &mut names);
    // what the package has itself, its script or an earlier library finds for the rest of it
    let brought = |m: &String| names.contains(m.rsplit('@').next().unwrap_or(m));
    let (mut seen, mut scripts) = (HashSet::new(), Vec::new());
    for (cmd, target) in commands {
        // a launcher of ours: the program it starts
        let appimage = target.ends_with(APPIMAGE_RUN);
        let started = match target.parent() {
            Some(d) if appimage => Some(d.join(APPIMAGE_ROOT).join("AppRun")),
            Some(d) if d.ends_with("shims") => d.parent().zip(target.file_name()).map(|(d, f)| d.join("bin").join(f)),
            _ => None,
        }.filter(|f| f.exists());
        let Ok(file) = fs::canonicalize(started.as_ref().unwrap_or(target)) else { continue };
        match elf(&file) {
            Some(e) => {
                let mut missing = program(&file, &e, &store);
                if appimage {
                    missing.retain(|m| !brought(m));
                    scripts.push(cmd);
                }
                if !missing.is_empty() {
                    needs.dead.push((cmd.clone(), missing));
                }
            }
            // only a warning: another package of the same sync may bring the interpreter
            None => {
                if let Some(i) = interpreter(&file, dir).filter(|i| started.is_none() && !commands.iter().any(|(c, _)| c == i)) {
                    needs.parts.insert(i, cmd.clone());
                }
                scripts.push(cmd);
            }
        }
        seen.insert(file);
    }
    let Some((own, loader)) = system() else { return needs };
    // per script command: whether one of its programs starts, and what the others miss
    let mut wrapped: BTreeMap<&String, (bool, BTreeSet<String>)> = BTreeMap::new();
    for file in files.into_iter().filter(|f| !seen.contains(f)) {
        let Some(e) = elf(&file).filter(|e| e.machine == *own && e.dynamic) else { continue };
        let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // a libNAME.so nothing here links to is a plugin (Qt has dozens), and often never loaded
        if name.starts_with("lib") && name.contains(".so") {
            continue;
        }
        let missing = match &e.interp {
            Some(_) => program(&file, &e, &store),
            // NixOS's own loader doesn't look where other systems' libraries would be
            None if loader.starts_with("/nix/") => continue,
            None => said(&ask(loader, &file)).into_iter().filter(|m| !m.starts_with(SYMBOL)).collect(),
        };
        // built for the other libc: packages carry such files side by side and use the one that fits
        if missing.iter().any(|m| m.starts_with("libc.") || m.starts_with("ld-") || m.starts_with('/')) || (!missing.is_empty() && musl_system() && for_glibc(&file)) {
            continue;
        }
        let missing: Vec<String> = missing.into_iter().filter(|m| !brought(m)).collect();
        if let Some(cmd) = scripts.iter().find(|c| ***c == name && e.interp.is_some()) {
            let (starts, all) = wrapped.entry(cmd).or_default();
            *starts |= missing.is_empty();
            all.extend(missing);
            continue;
        }
        for m in missing {
            needs.parts.entry(m).or_insert_with(|| name.clone());
        }
    }
    needs.wrapped = wrapped.into_iter().filter(|(cmd, (starts, _))| !starts && !needs.dead.iter().any(|(c, _)| c == *cmd)).map(|(cmd, (_, m))| (cmd.clone(), m.into_iter().collect())).collect();
    // said once is enough
    needs.parts.retain(|m, _| !needs.wrapped.iter().any(|(_, w)| w.contains(m)));
    needs
}

/// The CPU and the loader of this system's own programs.
fn system() -> Option<&'static ((u16, u8), String)> {
    static SYSTEM: OnceLock<Option<((u16, u8), String)>> = OnceLock::new();
    SYSTEM.get_or_init(|| ["/bin/sh", "/usr/bin/env"].iter().find_map(|f| elf(Path::new(f)).and_then(|e| Some((e.machine, e.interp?))))).as_ref()
}

/// Whether this system's own programs run on musl. (Its loader alone says nothing: Debian and
/// Arch have a musl package.)
pub fn musl_system() -> bool {
    match system() {
        Some((_, loader)) => file_name(loader).starts_with("ld-musl-"),
        None => read_dir(Path::new("/lib")).iter().any(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("ld-musl-"))),
    }
}

/// Whether a library was linked against glibc: musl takes its libc.so.6 for its own.
fn for_glibc(file: &Path) -> bool {
    let version = b"GLIBC_2.";
    fs::read(file).is_ok_and(|b| b.windows(version.len()).any(|w| w == version))
}

/// Programs and libraries under `dir`, and the name of every file there.
fn walk(dir: &Path, files: &mut Vec<PathBuf>, names: &mut HashSet<String>) {
    for p in read_dir(dir) {
        let Ok(m) = fs::symlink_metadata(&p) else { continue };
        if m.is_dir() {
            walk(&p, files, names);
            continue;
        }
        let Some(name) = p.file_name().and_then(OsStr::to_str) else { continue };
        let library = name.ends_with(".so") || name.contains(".so.") || name.ends_with(".node");
        if m.is_file() && (library || m.permissions().mode() & 0o111 != 0) {
            files.push(p.clone());
        }
        if library {
            names.insert(name.to_string());
        }
    }
}

#[derive(Debug, PartialEq)]
struct Elf {
    /// CPU and word size
    machine: (u16, u8),
    /// the loader it asks for; none for a static program or a library
    interp: Option<String>,
    dynamic: bool,
}

/// The few header fields that say how a program starts. None for anything but a little-endian ELF.
fn elf(file: &Path) -> Option<Elf> {
    let mut f = fs::File::open(file).ok()?;
    let mut head = [0; 64];
    f.read_exact(&mut head).ok()?;
    if &head[..4] != b"\x7fELF" || head[5] != 1 {
        return None;
    }
    let num = |b: &[u8], at: usize, len: usize| b.get(at..at + len).map(|b| b.iter().rev().fold(0u64, |n, x| n << 8 | u64::from(*x)));
    let wide = head[4] == 2;
    let (table, size, count) = match wide {
        true => (num(&head, 32, 8)?, num(&head, 54, 2)?, num(&head, 56, 2)?),
        false => (num(&head, 28, 4)?, num(&head, 42, 2)?, num(&head, 44, 2)?),
    };
    let mut out = Elf { machine: (num(&head, 18, 2)? as u16, head[4]), interp: None, dynamic: false };
    if size != if wide { 56 } else { 32 } {
        return None;
    }
    let mut entries = vec![0; (size * count) as usize];
    f.seek(SeekFrom::Start(table)).ok()?;
    f.read_exact(&mut entries).ok()?;
    for e in entries.chunks_exact(size as usize) {
        match num(e, 0, 4)? {
            2 => out.dynamic = true,
            3 => {
                let (at, len) = if wide { (num(e, 8, 8)?, num(e, 32, 8)?) } else { (num(e, 4, 4)?, num(e, 16, 4)?) };
                let mut path = vec![0; len.min(4096) as usize];
                f.seek(SeekFrom::Start(at)).ok()?;
                f.read_exact(&mut path).ok()?;
                // (Python's wheel tools blank it in libraries)
                out.interp = Some(String::from_utf8_lossy(&path).trim_end_matches('\0').to_string()).filter(|p| !p.is_empty());
            }
            _ => {}
        }
    }
    Some(out)
}

/// Why this machine can't start `file`, a program about to be run.
pub fn why_not(file: &Path) -> Option<String> {
    let missing = program(file, &elf(file)?, &store_of(file));
    (!missing.is_empty()).then(|| format!("{CANT}: {}", explain(missing.iter())))
}

/// What stops a program from starting, as its loader says.
fn program(file: &Path, e: &Elf, store: &Path) -> Vec<String> {
    let Some(loader) = &e.interp else { return vec![] };
    if !Path::new(loader).exists() {
        return vec![loader.clone()];
    }
    // one a package brought is a program of its own, and could do anything
    if !loader.starts_with('/') || fs::canonicalize(loader).is_ok_and(|l| l.starts_with(store)) {
        return vec![];
    }
    // glibc's loader is started the way the kernel would start it, so what really is at that path
    // answers: NixOS has a stub there, or nix-ld, which hands over to a glibc of its own
    let out = match file_name(loader).starts_with("ld-linux") {
        // an imitation of glibc (gcompat) has no listing mode: it would run the program. musl's
        // own loader can say which libraries are missing; what else gcompat adds, it doesn't know
        true if musl_system() => {
            let own = system().and_then(|(_, musl)| ask(musl, file));
            return said(&own).into_iter().filter(|m| !m.starts_with(SYMBOL) && !m.starts_with("ld-")).collect();
        }
        true => trace(Command::new(file)),
        false => ask(loader, file),
    };
    let missing = said(&out);
    match out {
        // it refused without naming anything: its own words, without the file they are about
        Some((false, text)) if missing.is_empty() => {
            let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("its loader refuses it");
            vec![first.replace(&*file.to_string_lossy(), "").trim_matches([':', ' ']).to_string()]
        }
        _ => missing,
    }
}

/// The store that holds NAME/VERSION, or a download NAME/FILE.
fn store_of(p: &Path) -> PathBuf {
    let p = fs::canonicalize(p).unwrap_or(p.to_path_buf());
    p.ancestors().nth(2).unwrap_or(&p).to_path_buf()
}

fn file_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// `loader` asked for what `file` loads. musl's only lists with --list; without it, and for any
/// loader not known to have a listing mode, the program would run.
fn ask(loader: &str, file: &Path) -> Option<(bool, String)> {
    let mut c = Command::new(loader);
    match file_name(loader) {
        n if n.starts_with("ld-linux") => trace({ c.arg(file); c }),
        n if n.starts_with("ld-musl-") => output({ c.arg("--list").arg(file); c }),
        _ => None,
    }
}

fn trace(mut c: Command) -> Option<(bool, String)> {
    c.env("LD_TRACE_LOADED_OBJECTS", "1");
    output(c)
}

/// Whether it succeeded, and all it printed. None when it couldn't be started for a reason that
/// says nothing about the program.
fn output(mut c: Command) -> Option<(bool, String)> {
    const EXEC_FORMAT: i32 = 8;
    c.stdin(Stdio::null());
    for _ in 0..50 {
        return match c.output() {
            Ok(o) => Some((o.status.success(), String::from_utf8_lossy(&[o.stderr, o.stdout].concat()).into_owned())),
            // another install's child, not yet at its exec, still holds the file open for writing
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(e) if e.raw_os_error() == Some(EXEC_FORMAT) => Some((false, "it is built for another kind of CPU".into())),
            Err(_) => None,
        };
    }
    None
}

/// Starts the name of a missing symbol in what `said` returns.
const SYMBOL: &str = "symbol ";

/// The libraries (`libz.so.1`), versions (`GLIBC_2.38@libc.so.6`) and symbols a loader's listing
/// misses. (A `weak version` may be missing.)
fn said(out: &Option<(bool, String)>) -> Vec<String> {
    let Some((_, text)) = out else { return vec![] };
    let one = |l: &str| -> Option<String> {
        let l = l.trim();
        if let Some(lib) = l.strip_suffix("=> not found") {
            return Some(lib.trim().to_string());
        }
        if let Some((lib, rest)) = l.split_once(": version `") {
            return rest.split_once("' not found").map(|(v, _)| format!("{v}@{}", file_name(lib.rsplit(' ').next().unwrap_or(lib))));
        }
        if let Some(rest) = l.strip_prefix("Error loading shared library ") {
            return rest.split_once(':').map(|(lib, _)| lib.to_string());
        }
        let symbol = l.strip_prefix("Error relocating ")?.strip_suffix(": symbol not found")?;
        Some(format!("{SYMBOL}{}", symbol.rsplit(' ').next()?))
    };
    text.lines().filter_map(one).collect::<BTreeSet<_>>().into_iter().collect()
}

/// The interpreter a script's first line names, when this machine has none.
fn interpreter(file: &Path, dir: &Path) -> Option<String> {
    let mut head = Vec::new();
    fs::File::open(file).ok()?.take(512).read_to_end(&mut head).ok()?;
    let line = std::str::from_utf8(head.strip_prefix(b"#!")?.split(|b| *b == b'\n').next()?).ok()?;
    let mut words = line.split_whitespace();
    let first = words.next()?;
    if file_name(first) != "env" {
        return (!Path::new(first).exists()).then(|| first.to_string());
    }
    let cmd = words.find(|w| !w.starts_with('-') && !w.contains('='))?;
    // the profile too: it may not be on PATH yet
    let profile = dir.parent().and_then(Path::parent).map(|s| s.join("bin"));
    let mut path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
    path.extend(profile);
    (!path.iter().any(|d| d.join(cmd).exists())).then(|| cmd.to_string())
}

/// One sentence for what is missing, and how to get it when the distro can say.
fn explain<'a>(missing: impl Iterator<Item = &'a String>) -> String {
    let (mut libs, mut versions, mut symbols, mut other) = (vec![], BTreeMap::new(), vec![], vec![]);
    for m in missing {
        match m.rsplit_once('_') {
            _ if let Some(s) = m.strip_prefix(SYMBOL) => symbols.push(s),
            _ if m.contains(".so") && !m.contains(['/', ' ', '@']) => libs.push(m.as_str()),
            // GLIBC_2.38 and GLIBC_2.34: the newest says it all
            Some((family, v)) if !m.contains([' ', '/']) && v.starts_with(|c: char| c.is_ascii_digit()) => {
                let v = v.split('@').next().unwrap_or(v);
                let newest: &mut &str = versions.entry(family).or_insert(v);
                if version_key(v) > version_key(newest) {
                    *newest = v;
                }
            }
            _ if m.starts_with('/') && m.contains(".so") => other.push(format!("it asks for the loader {m}, which this system doesn't have")),
            _ if m.contains(' ') => other.push(m.clone()),
            _ => other.push(format!("it needs {}, which isn't installed", m.split('@').next().unwrap_or(m))),
        }
    }
    let mut out = Vec::new();
    if !libs.is_empty() {
        let mut from: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        // the ones without a known package first: those are yours to look for, so all are shown
        let (mut shown, mut known) = (vec![], vec![]);
        for l in &libs {
            match provider(l) {
                Some((tool, package)) => {
                    from.entry(tool).or_default().insert(package);
                    known.push(*l);
                }
                None => shown.push(*l),
            }
        }
        let how: String = from.iter().map(|(tool, p)| format!(" (install {} with {tool})", p.iter().cloned().collect::<Vec<_>>().join(" "))).collect();
        let more = if known.len() > 5 { format!(" and {} more", known.len() - 4) } else { String::new() };
        shown.extend(&known[..if more.is_empty() { known.len() } else { 4 }]);
        out.push(format!("{}{more} {} missing{how}", shown.join(", "), if libs.len() == 1 { "is" } else { "are" }));
    }
    out.extend(versions.iter().map(|(family, v)| format!("it needs {family} {v}, newer than this system's")));
    // with a library missing, so are its symbols
    if let (Some(first), true) = (symbols.first(), libs.is_empty()) {
        out.push(format!("this system's libraries lack {first}{}", if symbols.len() > 1 { format!(" and {} more symbols", symbols.len() - 1) } else { String::new() }));
    }
    out.extend(other);
    if Path::new("/etc/NIXOS").exists() {
        out.push(match libs.is_empty() {
            true => "NixOS starts other systems' programs once programs.nix-ld.enable = true".into(),
            false => "on NixOS, add the packages that have them to programs.nix-ld.libraries".into(),
        });
    }
    out.join("; ")
}

/// The package that has library `lib`, from the package manager's local index: (manager, package).
fn provider(lib: &str) -> Option<(&'static str, String)> {
    let ask = |tool: &'static str, args: &[&str]| {
        let o = Command::new(tool).args(args).env("LC_ALL", "C").stdin(Stdio::null()).stderr(Stdio::null()).output().ok().filter(|o| o.status.success())?;
        let first = String::from_utf8_lossy(&o.stdout).lines().map(str::trim).find(|l| !l.is_empty())?.to_string();
        Some((tool, first))
    };
    let bits = if cfg!(target_pointer_width = "64") { "()(64bit)" } else { "" };
    ask("dnf", &["-q", "-C", "repoquery", "--whatprovides", &format!("{lib}{bits}"), "--qf", "%{name}\n"])
        .or_else(|| ask("apk", &["search", "-q", "-x", &format!("so:{lib}")]))
        .or_else(|| ask("pacman", &["-Fq", lib]))
        .or_else(|| debian_names(lib).into_iter().find_map(|n| ask("apt-cache", &["show", &n]).map(|(_, _)| ("apt", n))))
}

/// What Debian's policy (8.1) calls the package of a library: libatomic.so.1 is libatomic1,
/// libX11.so.6 is libx11-6. Some gained a t64 suffix in the move to 64-bit time.
fn debian_names(lib: &str) -> Vec<String> {
    let (name, version) = lib.split_once(".so").unwrap_or((lib, ""));
    let version = version.trim_start_matches('.');
    let dash = if name.ends_with(|c: char| c.is_ascii_digit()) && !version.is_empty() { "-" } else { "" };
    let base = format!("{name}{dash}{version}").to_lowercase().replace('_', "-");
    vec![base.clone(), format!("{base}t64")]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_loaders_say() {
        let said = |t: &str| said(&Some((true, t.into())));
        let glibc = "./d: /lib64/libc.so.6: version `GLIBC_2.94' not found (required by ./d)\n./d: /lib64/libc.so.6: weak version `GLIBC_2.95' not found (required by ./d)\n\tlinux-vdso.so.1 (0x7f)\n\tlibnope.so.1 => not found\n\tlibc.so.6 => /lib64/libc.so.6 (0x7f)\n\tlibz.so.9 => not found\n";
        assert_eq!(said(glibc), ["GLIBC_2.94@libc.so.6", "libnope.so.1", "libz.so.9"]);
        let musl = "\t/lib/ld-musl-x86_64.so.1 (0x7f)\nError loading shared library libq.so.1: No such file or directory (needed by ./apk)\nError relocating ./apk: deflate: symbol not found\n";
        assert_eq!(said(musl), ["libq.so.1", "symbol deflate"]);
        assert!(said("\tlibc.so.6 => /lib64/libc.so.6 (0x7f)\n\tstatically linked\n").is_empty());
    }

    #[test]
    fn a_loader_from_a_package_is_not_asked() {
        // this test itself, needing a library nobody has
        let mut bytes = fs::read(std::env::current_exe().unwrap()).unwrap();
        let (old, new) = (b"libgcc_s.so.1", b"libnope_.so.1");
        let at: Vec<usize> = bytes.windows(old.len()).enumerate().filter(|(_, w)| w == old).map(|(i, _)| i).collect();
        let Some((_, system)) = system().filter(|_| !at.is_empty() && !musl_system()) else { return };
        at.into_iter().for_each(|i| bytes[i..i + new.len()].copy_from_slice(new));
        let store = std::env::temp_dir().join(format!("grabbit-loader-{}", std::process::id()));
        let file = store.join("tool/1/tool");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        let own = store.join("tool/1/ld-linux-own.so.2");
        fs::copy(system, &own).unwrap();
        let ask = |loader: &str| program(&file, &Elf { interp: Some(loader.into()), ..elf(&file).unwrap() }, &store_of(file.parent().unwrap()));
        assert_eq!(ask(system), ["libnope_.so.1"]);
        assert!(ask(own.to_str().unwrap()).is_empty());
        fs::remove_dir_all(&store).unwrap();
    }

    #[test]
    fn debian_package_names() {
        for (lib, name) in [("libatomic.so.1", "libatomic1"), ("libX11.so.6", "libx11-6"), ("libstdc++.so.6", "libstdc++6"), ("libGL.so.1", "libgl1"), ("libgtk-3.so.0", "libgtk-3-0"), ("libnss3.so", "libnss3"), ("libfoo_bar.so.2", "libfoo-bar2")] {
            assert_eq!(debian_names(lib)[0], name);
        }
    }

    #[test]
    fn the_newest_version_is_the_one_that_matters() {
        let m = ["GLIBC_2.9@libc.so.6", "GLIBC_2.38@libc.so.6", "GLIBC_2.34@libc.so.6"].map(String::from);
        assert_eq!(explain(m.iter()), "it needs GLIBC 2.38, newer than this system's");
    }

    #[test]
    fn headers() {
        let d = std::env::temp_dir().join(format!("grabbit-elf-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        for (name, bytes) in [("empty", &b""[..]), ("script", b"#!/bin/sh\n"), ("cut", b"\x7fELF\x02\x01"), ("zeros", &[0; 200])] {
            fs::write(d.join(name), bytes).unwrap();
            assert_eq!(elf(&d.join(name)), None, "{name}");
        }
        // a header that claims a table far past the end of the file
        let mut lies = [0u8; 64];
        lies[..6].copy_from_slice(b"\x7fELF\x02\x01");
        lies[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        lies[54..58].copy_from_slice(&[0xff; 4]);
        fs::write(d.join("lies"), lies).unwrap();
        assert_eq!(elf(&d.join("lies")), None);
        fs::remove_dir_all(&d).unwrap();
        let me = elf(&std::env::current_exe().unwrap()).unwrap();
        assert!(me.dynamic || me.interp.is_none(), "{me:?}");
    }
}
