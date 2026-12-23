//! grabbit-raw: the root helper for grabbit raw mode. Installed either setuid root
//! (`install -o root -g <authorized group> -m 4750`: the caller is the
//! real uid) or plain root-owned and run through doas or sudo.
//!
//!   [doas|sudo] grabbit-raw [--env NAME=VALUE]... [--terminfo DIR] --box ENV <generation|current> <cwd> -- <cmd> [args...]
//!
//! Runs <cmd> inside a grabbit generation as the calling user (DOAS_USER or SUDO_USER, and
//! the kernel's login uid when set), with only
//! CAP_NET_RAW, CAP_NET_ADMIN and CAP_NET_BIND_SERVICE.
//!
//! Invariant: the generation is writable by the user, so nothing from it is executed,
//! loaded or parsed while this process has more than those three capabilities. Everything
//! privileged (user lookup, mounts, pivot_root) uses host files only. A dynamic build uses
//! the host loader, and user lookup finishes before the pivot. Privileges are dropped before
//! the single execve into the rootfs. The generation is chosen by
//! number under the caller's own ~/.local/share/grabbit/<ENV> (a grabbit environment), never by
//! path. ENV is a plain name; the caller owns that directory either way.

use std::ffi::{CStr, CString, OsStr};
use std::io::Error;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};

const CAP_NET_BIND_SERVICE: u32 = 10;
const CAP_NET_ADMIN: u32 = 12;
const CAP_NET_RAW: u32 = 13;
const NET_CAPS: [u32; 3] = [CAP_NET_BIND_SERVICE, CAP_NET_ADMIN, CAP_NET_RAW];

const MOUNT_ATTR_RDONLY: u64 = 0x1;
const MOUNT_ATTR_NOSUID: u64 = 0x2;
const MOUNT_ATTR_NODEV: u64 = 0x4;
const MOUNT_ATTR_NOEXEC: u64 = 0x8;

/// Names the runner may pass with --env; everything else is a fixed value.
const ENV_ALLOW: [&str; 7] = [
    "TERM", "COLORTERM", "DISPLAY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR", "XDG_SESSION_TYPE",
    "QT_QPA_PLATFORM",
];

/// Keep the PID namespace alive, and the caller waiting, while background children of the
/// command still run (launchers that fork and exit). The unprivileged runner returns at once
/// and leaves them running; here nothing with network capabilities outlives the call. It ignores TERM/HUP itself (the
/// command gets them from init and exits; bash then reports its status).
const LINGER: &str = r#"trap : TERM HUP; "$@"; rc=$?
  while :; do
    n=0; for p in /proc/[0-9]*; do case ${p#/proc/} in 1|$$) ;; *) n=$((n+1)) ;; esac; done
    [ "$n" -gt 0 ] || exit "$rc"; sleep 1
  done"#;

const USAGE: &str =
    "usage: grabbit-raw [--env NAME=VALUE]... [--terminfo DIR] --box ENV <generation|current> <cwd> -- <cmd> [args...]";

static FORWARD_TO: AtomicI32 = AtomicI32::new(0);

fn die(msg: impl std::fmt::Display) -> ! {
    eprintln!("grabbit-raw: {msg}");
    // _exit: also used in forked children, where atexit handlers must not run twice.
    unsafe { libc::_exit(126) }
}

fn check(ret: libc::c_long, what: impl std::fmt::Display) {
    if ret < 0 {
        die(format_args!("{what}: {}", Error::last_os_error()));
    }
}

fn cstr(b: &[u8]) -> CString {
    CString::new(b).unwrap_or_else(|_| die("argument contains a NUL byte"))
}

fn cpath(p: &Path) -> CString {
    cstr(p.as_os_str().as_bytes())
}

struct User {
    name: String,
    uid: libc::uid_t,
    gid: libc::gid_t,
    home: PathBuf,
    groups: Vec<libc::gid_t>,
}

enum Who<'a> {
    Name(&'a str),
    Uid(libc::uid_t),
}

/// Reads the host /etc/passwd and /etc/group directly (no NSS).
fn lookup_user(who: Who) -> User {
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_else(|e| die(format_args!("/etc/passwd: {e}")));
    let f: Vec<&str> = passwd
        .lines()
        .map(|l| l.split(':').collect::<Vec<_>>())
        .find(|f| f.len() == 7 && match who {
            Who::Name(n) => f[0] == n,
            Who::Uid(u) => f[2] == u.to_string(),
        })
        .unwrap_or_else(|| die("caller not in /etc/passwd"));
    let name = f[0];
    let uid: libc::uid_t = f[2].parse().unwrap_or_else(|_| die("bad uid in /etc/passwd"));
    let gid: libc::gid_t = f[3].parse().unwrap_or_else(|_| die("bad gid in /etc/passwd"));
    let home = PathBuf::from(f[5]);
    if uid == 0 || gid == 0 {
        die("refusing to run for root");
    }
    if !home.is_absolute() {
        die("home directory is not absolute");
    }
    let group = std::fs::read_to_string("/etc/group").unwrap_or_else(|e| die(format_args!("/etc/group: {e}")));
    let mut groups = vec![gid];
    for l in group.lines() {
        let g: Vec<&str> = l.split(':').collect();
        if g.len() == 4 && g[3].split(',').any(|m| m == name) {
            if let Ok(n) = g[2].parse::<libc::gid_t>() {
                if n != 0 && !groups.contains(&n) {
                    groups.push(n);
                }
            }
        }
    }
    User { name: name.to_string(), uid, gid, home, groups }
}

/// The caller. Setuid: the real uid, which the kernel sets and nothing can fake; the
/// environment is ignored. Through doas or sudo: doas sets DOAS_USER and sudo sets SUDO_USER/SUDO_UID
/// themselves, after any variables from the caller (unless the rule has keepenv/setenv or
/// SETENV, which it must not). As an independent check, the audit login uid, which no
/// unprivileged process can change, must match when the kernel has one for this session.
fn caller() -> User {
    let ruid = unsafe { libc::getuid() };
    if ruid != 0 {
        // Groups and gid from the kernel, not /etc/group: a caller started with fewer groups
        // (setpriv --clear-groups, a launcher shedding docker or disk) must not get them back.
        let mut u = lookup_user(Who::Uid(ruid));
        u.gid = unsafe { libc::getgid() };
        if u.gid == 0 {
            die("refusing to run with gid 0");
        }
        let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        check(n as _, "getgroups");
        let mut g = vec![0 as libc::gid_t; n as usize];
        let n = unsafe { libc::getgroups(n, g.as_mut_ptr()) };
        check(n as _, "getgroups");
        g.truncate(n as usize);
        u.groups = std::iter::once(u.gid).chain(g.into_iter().filter(|&x| x != 0 && x != u.gid)).collect();
        return u;
    }
    let (name, claimed_uid) = if let Ok(n) = std::env::var("DOAS_USER") {
        (n, None)
    } else if let Ok(n) = std::env::var("SUDO_USER") {
        let uid = std::env::var("SUDO_UID").ok().and_then(|u| u.parse::<libc::uid_t>().ok())
            .unwrap_or_else(|| die("SUDO_UID missing or invalid"));
        (n, Some(uid))
    } else {
        die("neither DOAS_USER nor SUDO_USER is set; run through doas or sudo");
    };
    let user = lookup_user(Who::Name(&name));
    if claimed_uid.is_some_and(|u| u != user.uid) {
        die("SUDO_UID does not match SUDO_USER");
    }
    let login = std::fs::read_to_string("/proc/self/loginuid").ok().and_then(|s| s.trim().parse::<u32>().ok());
    if let Some(l) = login {
        if l != u32::MAX && l != user.uid {
            die(format_args!("caller {name} does not match this session's login uid {l}"));
        }
    }
    user
}

/// An environment name as grabbit allows it: one plain path component.
fn is_box_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && !s.starts_with('-') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_gen_number(s: &str) -> bool {
    !s.is_empty() && s.len() < 10 && s.bytes().all(|b| b.is_ascii_digit())
}

// Everything inside the generation is reached through file descriptors opened once, never
// through symlinks: the caller owns those paths and could otherwise swap one for a symlink
// between a check and its use (rename-exchange races). Mounts are made with the new mount
// API (open_tree / fsmount / move_mount) on those descriptors.
const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
const RESOLVE_NO_SYMLINKS: u64 = 0x04;
const RESOLVE_BENEATH: u64 = 0x08;
const OPEN_TREE_CLONE: libc::c_uint = 1;
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x04;
const MOVE_MOUNT_T_EMPTY_PATH: libc::c_uint = 0x40;
const FSOPEN_CLOEXEC: libc::c_uint = 1;
const FSCONFIG_CMD_CREATE: libc::c_uint = 6;
const FSMOUNT_CLOEXEC: libc::c_uint = 1;

#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// openat2 as an O_PATH handle with no symlink in any component; with a directory handle,
/// the result also stays beneath it.
fn open_nofollow(dir: libc::c_int, rel: &[u8], directory: bool) -> Result<libc::c_int, Error> {
    let how = OpenHow {
        flags: (libc::O_PATH | libc::O_CLOEXEC | if directory { libc::O_DIRECTORY } else { 0 }) as u64,
        mode: 0,
        resolve: RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS | if dir == libc::AT_FDCWD { 0 } else { RESOLVE_BENEATH },
    };
    let r = unsafe {
        libc::syscall(libc::SYS_openat2, dir, cstr(rel).as_ptr(), &how as *const OpenHow, std::mem::size_of::<OpenHow>())
    };
    if r < 0 { Err(Error::last_os_error()) } else { Ok(r as libc::c_int) }
}

fn fd_stat(fd: libc::c_int) -> libc::stat {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    check(unsafe { libc::fstat(fd, &mut st) } as _, "fstat");
    st
}

fn is_dir(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// What open_generation found: the generation's root directory, and, for a home outside
/// /home (which the /home bind does not cover), a handle to the home and its path.
struct Generation {
    root: libc::c_int,
    home: Option<(libc::c_int, PathBuf)>,
}

/// The generation's root directory, opened without following any symlink below the
/// caller's home (canonicalized once; its parents are root's, not the caller's).
fn open_generation(user: &User, boxname: &str, gen: &str) -> Generation {
    let home = std::fs::canonicalize(&user.home).unwrap_or_else(|e| die(format_args!("home: {e}")));
    let home_fd = open_nofollow(libc::AT_FDCWD, home.as_os_str().as_bytes(), true)
        .unwrap_or_else(|e| die(format_args!("home: {e}")));
    let owned = |dir: libc::c_int, rel: &str| {
        let fd = open_nofollow(dir, rel.as_bytes(), true)
            .unwrap_or_else(|e| die(format_args!("{rel}: {e} (must be a real directory, no symlinks)")));
        let st = fd_stat(fd);
        if !is_dir(&st) || st.st_uid != user.uid {
            die(format_args!("{rel} is not a directory owned by the caller"));
        }
        fd
    };
    let store = owned(home_fd, ".local/share/grabbit");
    // `owned` names what it opens relative to its directory handle: say where `boxname` is.
    let base = {
        let fd = open_nofollow(store, boxname.as_bytes(), true).unwrap_or_else(|e| {
            die(format_args!("~/.local/share/grabbit/{boxname}: {e} (must be a real directory, no symlinks)"))
        });
        let st = fd_stat(fd);
        if !is_dir(&st) || st.st_uid != user.uid {
            die(format_args!("~/.local/share/grabbit/{boxname} is not a directory owned by the caller"));
        }
        fd
    };
    let gens = owned(base, "gens");
    let n = if gen == "current" {
        let mut buf = [0u8; 64];
        let len = unsafe { libc::readlinkat(base, c"current".as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        check(len as _, "readlink current");
        let t = std::str::from_utf8(&buf[..len as usize]).unwrap_or("").strip_prefix("gens/").unwrap_or("").to_string();
        if !is_gen_number(&t) {
            die("current does not point at gens/<N>");
        }
        t
    } else if is_gen_number(gen) {
        gen.to_string()
    } else {
        die(format_args!("generation must be a number or 'current', got {gen:?}"));
    };
    let root = open_nofollow(gens, n.as_bytes(), true).unwrap_or_else(|e| die(format_args!("generation {n}: {e}")));
    unsafe {
        libc::close(store);
        libc::close(base);
        libc::close(gens);
    }
    // Silverblue and friends: /home is a symlink to /var/home, so compare canonical paths.
    let outside = std::fs::canonicalize("/home").map_or(true, |h| !home.starts_with(h));
    if outside {
        Generation { root, home: Some((home_fd, home)) }
    } else {
        unsafe { libc::close(home_fd) };
        Generation { root, home: None }
    }
}

#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

/// A detached copy of a mount tree: `path` under `dir`, or `dir` itself when `path` is empty.
fn clone_tree(dir: libc::c_int, path: &CStr, recursive: bool) -> libc::c_int {
    let mut flags = OPEN_TREE_CLONE | libc::O_CLOEXEC as libc::c_uint;
    if recursive {
        flags |= libc::AT_RECURSIVE as libc::c_uint;
    }
    if path.is_empty() {
        flags |= libc::AT_EMPTY_PATH as libc::c_uint;
    }
    let r = unsafe { libc::syscall(libc::SYS_open_tree, dir, path.as_ptr(), flags) };
    check(r, format_args!("open_tree {path:?}"));
    r as libc::c_int
}

fn set_attr(fd: libc::c_int, set: u64, recursive: bool) {
    let a = MountAttr { attr_set: set, attr_clr: 0, propagation: 0, userns_fd: 0 };
    let flags = (libc::AT_EMPTY_PATH | if recursive { libc::AT_RECURSIVE } else { 0 }) as libc::c_uint;
    let r = unsafe {
        libc::syscall(libc::SYS_mount_setattr, fd, c"".as_ptr(), flags, &a as *const MountAttr,
                      std::mem::size_of::<MountAttr>())
    };
    check(r, "mount_setattr");
}

fn attach(mount: libc::c_int, onto: libc::c_int, what: &str) {
    let r = unsafe {
        libc::syscall(libc::SYS_move_mount, mount, c"".as_ptr(), onto, c"".as_ptr(),
                      MOVE_MOUNT_F_EMPTY_PATH | MOVE_MOUNT_T_EMPTY_PATH)
    };
    check(r, format_args!("mount {what}"));
    unsafe { libc::close(mount) };
}

/// Builds the sandbox view inside the private mount namespace and pivots into it.
/// `gen`: the generation handles; `terminfo`: a host directory handle.
fn setup_mounts(gen: &Generation, terminfo: Option<libc::c_int>) {
    // Host trees are cloned first, before anything is attached: a recursive clone of /home
    // (or a home outside it) taken later would also copy the sandbox's own mounts, which sit
    // on the generation inside that home.
    enum Need { Required, Optional, Warn }
    struct Pending { m: libc::c_int, rel: Vec<u8>, dir: bool, need: Need, what: String }
    let mut pending: Vec<Pending> = Vec::new();
    let mut host = |m: libc::c_int, attrs: u64, recursive: bool, rel: &[u8], dir: bool, need: Need, what: &str| {
        set_attr(m, attrs, recursive);
        pending.push(Pending { m, rel: rel.to_vec(), dir, need, what: what.to_string() });
    };
    let clone_path = |p: &CStr, recursive: bool| clone_tree(libc::AT_FDCWD, p, recursive);
    let exists = |p: &CStr| Path::new(OsStr::from_bytes(p.to_bytes())).exists();
    const RW: u64 = MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV;
    const RO: u64 = MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV;

    host(clone_path(c"/dev", true), MOUNT_ATTR_NOSUID | MOUNT_ATTR_NOEXEC, true, b"dev", true, Need::Required, "/dev");
    host(clone_path(c"/sys", true), RO | MOUNT_ATTR_NOEXEC, true, b"sys", true, Need::Required, "/sys");
    if exists(c"/home") {
        host(clone_path(c"/home", true), RW, true, b"home", true, Need::Required, "/home");
        // Silverblue: /home is a symlink to /var/home and passwd homes use the real path, so
        // /home's tree also goes at that path (grabbit creates the mount point).
        if let Ok(h) = std::fs::canonicalize("/home") {
            if h != Path::new("/home") {
                let rel = h.as_os_str().as_bytes().strip_prefix(b"/").unwrap_or(b"").to_vec();
                host(clone_path(c"/home", true), RW, true, &rel, true, Need::Warn, &h.display().to_string());
            }
        }
    }
    host(clone_path(c"/tmp", true), RW, true, b"tmp", true, Need::Required, "/tmp");
    host(clone_path(c"/run", true), RW, true, b"run", true, Need::Required, "/run");
    // A home outside /home, from the handle open_generation checked, at its own path. grabbit
    // creates the mount point at build time; this never creates anything in the generation.
    if let Some((home_fd, home)) = &gen.home {
        let rel = home.as_os_str().as_bytes().strip_prefix(b"/").unwrap_or(b"");
        host(clone_tree(*home_fd, c"", true), RW, true, rel, true, Need::Warn, &home.display().to_string());
    }
    for (src, rel) in [(c"/etc/resolv.conf", "etc/resolv.conf"), (c"/etc/hosts", "etc/hosts")] {
        if exists(src) {
            host(clone_path(src, false), RO, false, rel.as_bytes(), false, Need::Optional, rel);
        }
    }
    if let Some(src) = terminfo {
        // Recursive: a non-recursive clone would drop submounts and show what they cover.
        host(clone_tree(src, c"", true), RO | MOUNT_ATTR_NOEXEC, true, b"usr/lib/kbinbox/terminfo", true,
             Need::Optional, "terminfo");
    }

    // The generation, read-only, mounted over itself; `tree` is the handle to that mount.
    let root = gen.root;
    let tree = clone_tree(root, c"", false);
    set_attr(tree, MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV, false);
    let tree2 = unsafe { libc::fcntl(tree, libc::F_DUPFD_CLOEXEC, 3) };
    check(tree2 as _, "dup");
    attach(tree2, root, "generation");
    let need = |rel: &str| open_nofollow(tree, rel.as_bytes(), true)
        .unwrap_or_else(|_| die(format_args!("generation has no /{rel}")));

    for p in pending {
        match open_nofollow(tree, &p.rel, p.dir) {
            Ok(t) => attach(p.m, t, &p.what),
            Err(_) => {
                match p.need {
                    Need::Required => die(format_args!("generation has no mount point for {}", p.what)),
                    Need::Warn => eprintln!("grabbit-raw: this generation has no mount point for {} (run: grabbit env NAME switch)", p.what),
                    Need::Optional => {}
                }
                unsafe { libc::close(p.m) };
            }
        }
    }

    // A new proc for this PID namespace.
    unsafe {
        let fs = libc::syscall(libc::SYS_fsopen, c"proc".as_ptr(), FSOPEN_CLOEXEC);
        check(fs, "fsopen proc");
        check(libc::syscall(libc::SYS_fsconfig, fs, FSCONFIG_CMD_CREATE, std::ptr::null::<libc::c_char>(),
                            std::ptr::null::<libc::c_void>(), 0), "fsconfig proc");
        let m = libc::syscall(libc::SYS_fsmount, fs, FSMOUNT_CLOEXEC,
                              MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV | MOUNT_ATTR_NOEXEC);
        check(m, "fsmount proc");
        libc::close(fs as libc::c_int);
        attach(m as libc::c_int, need("proc"), "proc");
    }

    check(unsafe { libc::fchdir(tree) } as _, "chdir generation");
    check(unsafe { libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) }, "pivot_root");
    check(unsafe { libc::umount2(c".".as_ptr(), libc::MNT_DETACH) } as _, "detach old root");
    check(unsafe { libc::chdir(c"/".as_ptr()) } as _, "chdir /");
}

fn last_cap() -> u32 {
    std::fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(|| die("cannot read /proc/sys/kernel/cap_last_cap"))
}

/// Removes every capability but the network ones from the bounding set (needs CAP_SETPCAP,
/// so it runs while still root).
fn drop_bounding(last: u32) {
    for cap in 0..=last {
        if !NET_CAPS.contains(&cap) {
            check(unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) } as _,
                  format_args!("drop bounding cap {cap}"));
        }
    }
}

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}
const CAP_V3: u32 = 0x2008_0522;

/// Becomes the user. With `net`, keeps exactly the network capabilities (also ambient, so
/// they survive execve of an unprivileged binary); without, keeps none.
fn become_user(u: &User, net: bool) {
    unsafe {
        if net {
            check(libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0) as _, "PR_SET_KEEPCAPS");
        }
        check(libc::setgroups(u.groups.len(), u.groups.as_ptr()) as _, "setgroups");
        check(libc::setresgid(u.gid, u.gid, u.gid) as _, "setresgid");
        check(libc::setresuid(u.uid, u.uid, u.uid) as _, "setresuid");
        let mask: u32 = if net { NET_CAPS.iter().map(|c| 1u32 << c).sum() } else { 0 };
        let hdr = CapHeader { version: CAP_V3, pid: 0 };
        let mut data = [CapData::default(); 2];
        data[0] = CapData { effective: mask, permitted: mask, inheritable: mask };
        check(libc::syscall(libc::SYS_capset, &hdr as *const CapHeader, data.as_ptr()), "capset");
        check(libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong, 0, 0, 0) as _,
              "clear ambient caps");
        if net {
            for c in NET_CAPS {
                check(libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_RAISE as libc::c_ulong,
                                  c as libc::c_ulong, 0, 0) as _, "raise ambient cap");
            }
        }
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) as _, "PR_SET_NO_NEW_PRIVS");

        // Verify instead of trusting the sequence above.
        let (mut r, mut e, mut s) = (0, 0, 0);
        libc::getresuid(&mut r, &mut e, &mut s);
        let mut got = [CapData::default(); 2];
        let hdr = CapHeader { version: CAP_V3, pid: 0 };
        check(libc::syscall(libc::SYS_capget, &hdr as *const CapHeader, got.as_mut_ptr()), "capget");
        if r != u.uid || e != u.uid || s != u.uid
            || got[0].permitted != mask || got[0].effective != mask || got[1].permitted != 0 {
            die("privilege drop did not take effect");
        }
    }
}

fn exit_code(status: libc::c_int) -> libc::c_int {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

extern "C" fn forward(sig: libc::c_int) {
    let p = FORWARD_TO.load(Ordering::SeqCst);
    if p != 0 {
        unsafe { libc::kill(p, sig) };
    }
}

/// Forward TERM/HUP to `pid` (-1: every process in the namespace); ignore terminal INT/QUIT
/// (the command gets those itself, being in the same foreground process group). TERM/HUP
/// are blocked from before the first fork until the handlers exist, so none is lost.
fn relay_signals(pid: libc::pid_t) {
    FORWARD_TO.store(pid, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGTERM, forward as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, forward as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    term_hup(libc::SIG_UNBLOCK);
}

fn term_hup(how: libc::c_int) {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGHUP);
        libc::sigprocmask(how, &set, std::ptr::null_mut());
    }
}

/// Init's parent-death signal, set and then checked against a pipe whose write end only the
/// outer process holds: if the outer died before the prctl, the pipe already reports HUP.
fn die_with_outer(alive_fd: libc::c_int) {
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0);
        let mut p = libc::pollfd { fd: alive_fd, events: 0, revents: 0 };
        if libc::poll(&mut p, 1, 0) != 0 {
            libc::_exit(1);
        }
    }
}

fn wait_for(pid: libc::pid_t) -> libc::c_int {
    loop {
        let mut st = 0;
        let r = unsafe { libc::waitpid(pid, &mut st, 0) };
        if r == pid {
            return exit_code(st);
        }
        if r < 0 && Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return 1;
        }
    }
}

fn fork() -> libc::pid_t {
    let p = unsafe { libc::fork() };
    check(p as _, "fork");
    p
}

fn main() {
    // Signal state comes from the caller: dispositions (an ignored SIGCHLD would make waitpid
    // lose the command's status) and the mask. Start from defaults; Rust's own SIGPIPE
    // ignore stays until just before the command runs.
    unsafe {
        for sig in 1..=64 {
            if sig != libc::SIGKILL && sig != libc::SIGSTOP && sig != libc::SIGPIPE {
                libc::signal(sig, libc::SIG_DFL);
            }
        }
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
    }
    if unsafe { libc::geteuid() } != 0 {
        die("not installed setuid root and not started by doas or sudo (needs root to grant network capabilities)");
    }

    // --- arguments -------------------------------------------------------------------
    let args: Vec<Vec<u8>> = std::env::args_os().skip(1).map(|a| a.as_bytes().to_vec()).collect();
    let mut i = 0;
    let mut extra_env: Vec<(String, Vec<u8>)> = Vec::new();
    let mut terminfo_arg: Option<PathBuf> = None;
    let mut boxname = String::new(); // required: no environment is a default
    let arg = |i: usize| args.get(i).cloned().unwrap_or_else(|| die(USAGE));
    loop {
        match args.get(i).map(|a| a.as_slice()) {
            Some(b"--env") => {
                let kv = arg(i + 1);
                let eq = kv.iter().position(|&b| b == b'=').unwrap_or_else(|| die("--env needs NAME=VALUE"));
                let name = String::from_utf8_lossy(&kv[..eq]).into_owned();
                if !ENV_ALLOW.contains(&name.as_str()) {
                    die(format_args!("--env {name} is not allowed"));
                }
                extra_env.push((name, kv[eq + 1..].to_vec()));
                i += 2;
            }
            Some(b"--terminfo") => {
                terminfo_arg = Some(PathBuf::from(OsStr::from_bytes(&arg(i + 1))));
                i += 2;
            }
            Some(b"--box") => {
                boxname = String::from_utf8(arg(i + 1)).unwrap_or_default();
                if !is_box_name(&boxname) {
                    die("--box needs a plain environment name (letters, digits, - and _)");
                }
                i += 2;
            }
            _ => break,
        }
    }
    if boxname.is_empty() {
        die(USAGE);
    }
    let gen = String::from_utf8(arg(i)).unwrap_or_else(|_| die(USAGE));
    let cwd = PathBuf::from(OsStr::from_bytes(&arg(i + 1)));
    if arg(i + 2) != b"--" || args.len() <= i + 3 {
        die(USAGE);
    }
    let cmd = &args[i + 3..];

    // --- who and where (host files only) -------------------------------------------------
    let user = caller();
    // From here on, every path lookup and mount source/target check uses the caller's file
    // access (fsuid/fsgid and groups; this also clears CAP_DAC_* from the effective set):
    // a path the caller swaps for a symlink can never lead root into a directory the caller
    // cannot enter. CAP_SYS_ADMIN for the mounts is unaffected.
    unsafe {
        check(libc::setgroups(user.groups.len(), user.groups.as_ptr()) as _, "setgroups");
        libc::setfsgid(user.gid);
        libc::setfsuid(user.uid);
        if libc::setfsuid(u32::MAX) as libc::uid_t != user.uid || libc::setfsgid(u32::MAX) as libc::gid_t != user.gid {
            die("setfsuid/setfsgid did not take effect");
        }
    }
    let home_canon = std::fs::canonicalize(&user.home).ok();
    let homes_canon = std::fs::canonicalize("/home").ok();
    let cwd_ok = cwd.is_absolute()
        && (["/home", "/tmp", "/run"].iter().any(|p| cwd.starts_with(p))
            || cwd.starts_with(&user.home)
            || home_canon.as_ref().is_some_and(|h| cwd.starts_with(h))
            || homes_canon.as_ref().is_some_and(|h| cwd.starts_with(h)))
        && cwd.components().all(|c| !matches!(c, Component::ParentDir));
    let cwd = if cwd_ok { cwd } else { user.home.clone() };
    let last = last_cap();

    // Everything execve needs is built now, before any privilege change.
    let mut env: Vec<CString> = vec![
        cstr(b"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"),
        cstr(format!("HOME={}", user.home.display()).as_bytes()),
        cstr(format!("USER={}", user.name).as_bytes()),
        cstr(format!("LOGNAME={}", user.name).as_bytes()),
        cstr(b"SHELL=/bin/bash"),
        cstr(b"LC_ALL=C.UTF-8"),
        cstr(b"XDG_DATA_DIRS=/usr/local/share:/usr/share"),
        cstr(b"NMAP_PRIVILEGED=1"),
    ];
    if !extra_env.iter().any(|(n, _)| n == "TERM") {
        if let Some(t) = std::env::var_os("TERM") {
            env.push(cstr(&[b"TERM=".as_slice(), t.as_bytes()].concat()));
        }
    }
    for (n, v) in &extra_env {
        env.push(cstr(&[n.as_bytes(), b"=", v].concat()));
    }
    let mut argv: Vec<CString> = vec![cstr(b"bash"), cstr(b"-c"), cstr(LINGER.as_bytes()), cstr(b"grabbit-run")];
    argv.extend(cmd.iter().map(|a| cstr(a)));
    let argv_p: Vec<*const libc::c_char> = argv.iter().map(|c| c.as_ptr()).chain([std::ptr::null()]).collect();
    let cwd_c = cpath(&cwd);
    let home_c = cpath(&user.home);

    // --- namespaces ----------------------------------------------------------------------
    check(unsafe { libc::unshare(libc::CLONE_NEWNS | libc::CLONE_NEWPID) } as _, "unshare");
    // Before any other mount: nothing below may propagate back to the host.
    check(unsafe { libc::mount(std::ptr::null(), c"/".as_ptr(), std::ptr::null(), libc::MS_REC | libc::MS_PRIVATE,
                               std::ptr::null()) } as _, "make / private");
    // Opened only now: mount handles must belong to this (private) mount namespace.
    let generation = open_generation(&user, &boxname, &gen);
    // Host terminal descriptions only: a root-owned directory under /usr, reached without
    // symlinks or "..".
    let terminfo = terminfo_arg.and_then(|p| {
        // A directory below /usr (not /usr itself), plain components only.
        let plain = p.starts_with("/usr/") && p.components().count() >= 3
            && p.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
        let fd = if plain { open_nofollow(libc::AT_FDCWD, p.as_os_str().as_bytes(), true).ok()? } else { return None };
        let st = fd_stat(fd);
        if is_dir(&st) && st.st_uid == 0 { Some(fd) } else { unsafe { libc::close(fd) }; None }
    });
    if terminfo.is_some() {
        env.push(cstr(b"TERMINFO=/usr/lib/kbinbox/terminfo"));
    }
    let env_p: Vec<*const libc::c_char> = env.iter().map(|c| c.as_ptr()).chain([std::ptr::null()]).collect();

    let mut alive = [0 as libc::c_int; 2];
    check(unsafe { libc::pipe2(alive.as_mut_ptr(), libc::O_CLOEXEC) } as _, "pipe");
    term_hup(libc::SIG_BLOCK);
    let init = fork();
    if init != 0 {
        // Outer process: holds nothing, waits for the namespace's init. Its copy of the
        // pipe's write end tells init it is still alive.
        unsafe { libc::close(alive[0]) };
        become_user(&user, false);
        relay_signals(init);
        std::process::exit(wait_for(init));
    }

    // PID 1 of the new namespace, still root: build the view, then hand off.
    unsafe { libc::close(alive[1]) };
    die_with_outer(alive[0]);
    setup_mounts(&generation, terminfo);
    drop_bounding(last);

    let main_pid = fork();
    if main_pid == 0 {
        become_user(&user, true);
        unsafe {
            if libc::chdir(cwd_c.as_ptr()) != 0 && libc::chdir(home_c.as_ptr()) != 0 {
                libc::chdir(c"/".as_ptr());
            }
            libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, 0u32);
            // Rust starts with SIGPIPE ignored and the mask has TERM/HUP blocked; both would
            // be inherited by the command.
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            term_hup(libc::SIG_UNBLOCK);
            libc::execve(c"/bin/bash".as_ptr(), argv_p.as_ptr(), env_p.as_ptr());
        }
        die(format_args!("execve /bin/bash in the generation: {}", Error::last_os_error()));
    }

    become_user(&user, false);
    // Credential changes clear the parent-death signal; set it again.
    die_with_outer(alive[0]);
    relay_signals(-1);
    // Reap everything; leave (and so end the namespace) when the command's process exits.
    loop {
        let mut st = 0;
        let r = unsafe { libc::waitpid(-1, &mut st, 0) };
        if r == main_pid {
            unsafe { libc::_exit(exit_code(st)) };
        }
        if r < 0 && Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            unsafe { libc::_exit(1) };
        }
    }
}
