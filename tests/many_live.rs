//! Installs the ~150 packages of `many.yaml` in bare images of several distros and starts every
//! command, to compare what happens with what grabbit said about it:
//! - a command that can't start for want of a library, and grabbit said nothing: a miss
//! - grabbit says one can't start, and it does: a false alarm
//! - the distro packages grabbit names are installed, and then everything has to start
//!
//! Skipped by default: it downloads several GB and takes about 25 minutes for all five.
//!   cargo manytest            all of them, three at a time
//!   cargo manytest ubuntu     one
//! Full logs stay in target/tmp/many/DISTRO. Downloads are cached a day in target/tmp/many/cache,
//! which also keeps the distros within one hour's GitHub API requests.

mod common;

use common::Fixture;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PACKAGES: &str = include_str!("many.yaml");

/// Runs in the image as its root, with /rt (grabbit, read-only), /share (the cache), /out (logs).
const INSIDE: &str = r##"#!/bin/sh
export HOME=/root USER=root LANG=C.UTF-8 NO_COLOR=1 CI=1 DEBIAN_FRONTEND=noninteractive
export PATH=/rt/bin:/root/.local/share/grabbit/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export npm_config_cache=/share/npm UV_CACHE_DIR=/share/uv UV_LINK_MODE=copy DAY=$1
export GOCACHE=/share/go GOMAXPROCS=2 # three distros at once, eight installs in each
owner=$2 prepare=$3 get=$4
cd /root
# as on a real system: some tools check who can write above their cache
chown root:root / && chmod 755 /
mkdir -p /tmp && chmod 1777 /tmp
{ eval "$prepare"; } >/out/prepare.log 2>&1 || { echo "can't prepare the image"; exit 1; }
mkdir -p .config/grabbit /share/curl
cp /rt/packages.yaml .config/grabbit/
probe() {
  mkdir -p "/out/$1"
  ls .local/share/grabbit/bin | xargs -P 8 -I '{}' sh -c 'timeout -k 2 30 "$2" --version </dev/null >"/out/$1/$2.txt" 2>&1; echo "exit $?" >>"/out/$1/$2.txt"' sh "$1" '{}'
}
: >/out/named
for round in 1 2 3; do
  echo "$(date +%T) round $round" >>/out/times
  grabbit sync >/out/sync-$round.log 2>&1
  echo "$(date +%T) starting every command" >>/out/times
  probe start-$round
  # install what grabbit names, which may let more packages install, until it names nothing new
  grep -o '(install [^()]* with [a-z]*)' /out/sync-$round.log | sed 's/^(install //; s/ with [a-z]*)$//' | tr ' ' '\n' | sort -u >/out/now
  while read -r p; do grep -qxF -e "$p" /out/named || echo "$p"; done </out/now >/out/new
  [ -s /out/new ] || break
  cat /out/new >>/out/named
  echo "$(date +%T) installing what it named" >>/out/times
  $get $(cat /out/new) >/out/get-$round.log 2>&1 || echo "round $round: the packages grabbit named don't install"
done
find .local/share/grabbit ! -user root | sed 's/^/not owned by root: /' | head -n 3
grabbit doctor >/out/doctor.log 2>&1
chown -R "$owner" /share /out
"##;

/// One day's answers per URL, shared by the distros.
const CURL: &str = r##"#!/bin/sh
out= url= prev= n=$#
while [ $n -gt 0 ]; do
  a=$1 n=$((n - 1)); shift
  case $prev:$a in
    -o:*) out=$a ;;
    *:-o) ;;
    *:https://*) url=$a; set -- "$@" "$a" ;;
    *) set -- "$@" "$a" ;;
  esac
  prev=$a
done
f=/share/curl/$DAY-$(printf %s "$url" | sha256sum | cut -c1-40)
# one distro asks, the others wait for its answer
exec 9>"$f.lock"
flock 9
if [ ! -f "$f" ]; then
  tmp=$f.$$
  /usr/bin/curl "$@" --retry 3 -o "$tmp" || { e=$?; rm -f "$tmp"; exit $e; }
  mv "$tmp" "$f"
fi
if [ -n "$out" ]; then cp "$f" "$out"; else cat "$f"; fi
"##;

/// eatmydata: dpkg waits for the disk after every file, which takes minutes for a hundred packages.
const APT_PREPARE: &str = "apt-get update && apt-get install -y --no-install-recommends eatmydata && eatmydata apt-get install -y --no-install-recommends curl ca-certificates unzip xz-utils bzip2";

struct Distro {
    name: &'static str,
    /// its section in packages.yaml: grabbit fetches the image
    image: &'static str,
    /// what grabbit's docs ask for, and the package lists the hints come from
    prepare: &'static str,
    /// installs the packages a hint names
    get: &'static str,
    /// packages known not to install there for a reason that isn't grabbit's
    refuses: &'static [&'static str],
}

fn many(d: &Distro) {
    let base = Path::new(env!("CARGO_TARGET_TMPDIR")).join("many");
    let (cache, out) = (base.join("cache"), base.join(d.name));
    // judge the logs of the last run again, after a change to `judge`
    if std::env::var_os("REJUDGE").is_some() {
        return judge(d, &out, "");
    }
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&out).unwrap();
    // the image, and the packages: a few GB, so not in a /tmp that is memory
    let f = Fixture::under(&base);
    fs::remove_file(f.path("commands/curl")).unwrap();
    f.manifest(d.image);
    assert!(f.run(&["sync"]).status.success(), "no image");
    let root = f.path(&format!("data/grabbit/{}/gens/0", d.image.split(':').next().unwrap()));
    // grabbit as tested here, with the libraries it was linked to
    let me = env!("CARGO_BIN_EXE_grabbit");
    let libs = String::from_utf8(Command::new(me).env("LD_TRACE_LOADED_OBJECTS", "1").output().unwrap().stdout).unwrap();
    f.write("rt/packages.yaml", PACKAGES);
    f.executable("rt/bin/curl", CURL);
    fs::copy(me, f.path("rt/grabbit")).unwrap();
    let mut loader = String::new();
    for file in libs.split_whitespace().filter(|w| w.starts_with('/')) {
        let name = file.rsplit('/').next().unwrap();
        fs::copy(file, f.path(&format!("rt/{name}"))).unwrap();
        if name.starts_with("ld-") {
            loader = format!("/rt/{name} --library-path /rt ");
        }
    }
    f.executable("rt/bin/grabbit", &format!("#!/bin/sh\nexec {loader}/rt/grabbit \"$@\"\n"));
    f.executable("rt/inside", INSIDE);

    let day = String::from_utf8(Command::new("date").arg("+%F").output().unwrap().stdout).unwrap();
    for old in fs::read_dir(cache.join("curl")).into_iter().flatten().flatten().filter(|e| !e.file_name().to_string_lossy().starts_with(day.trim())) {
        let _ = fs::remove_file(old.path());
    }
    let id = |flag| String::from_utf8(Command::new("id").arg(flag).output().unwrap().stdout).unwrap().trim().to_string();
    let (uid, gid) = (id("-u"), id("-g"));
    let mut c = Command::new("nice");
    c.args(["-n", "15", "unshare", "--user", "--setuid", "0", "--setgid", "0"]).args(id_map("users", "/etc/subuid", &uid)).args(id_map("groups", "/etc/subgid", &gid));
    c.args(["bwrap", "--die-with-parent", "--unshare-pid", "--unshare-ipc", "--clearenv", "--bind"]).arg(&root).arg("/");
    c.args(["--dev", "/dev", "--proc", "/proc", "--ro-bind", "/etc/resolv.conf", "/etc/resolv.conf", "--ro-bind"]).arg(f.path("rt")).arg("/rt");
    c.arg("--bind").arg(&cache).arg("/share").arg("--bind").arg(&out).arg("/out");
    c.args(["--", "/bin/sh", "/rt/inside", day.trim(), &format!("{uid}:{gid}"), d.prepare, d.get]);
    let said = c.stdin(Stdio::null()).output().unwrap();
    let said = String::from_utf8_lossy(&[said.stdout, said.stderr].concat()).into_owned();
    judge(d, &out, said.trim());
}

/// grabbit's own map: ids below yours from the subordinate range, yours as itself, the rest after.
fn id_map(what: &str, file: &str, id: &str) -> Vec<String> {
    let user = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout).unwrap();
    let ids = fs::read_to_string(file).unwrap();
    let line = ids.lines().find(|l| l.split(':').next() == Some(user.trim())).expect("no subordinate ids");
    let range: Vec<u64> = line.split(':').skip(1).map(|n| n.parse().unwrap()).collect();
    let (id, first, count) = (id.parse::<u64>().unwrap(), range[0], range[1]);
    [(0, first, id), (id, id, 1), (id + 1, first + id + 1, count - id - 1)].iter().map(|(a, b, n)| format!("--map-{what}={a}:{b}:{n}")).collect()
}

/// What a command's output says about a library or loader it didn't get. (It runs without a `weak
/// version`, though glibc mentions it.)
fn complaint(text: &str) -> Option<String> {
    let line = text.lines().find(|l| {
        ["cannot open shared object file", "Error loading shared library", "Error relocating", "required file not found"].iter().any(|w| l.contains(w)) || (l.contains(": version `") && l.contains("' not found"))
    })?;
    let lib = line.split([' ', ':', '`', '\'', '"', ',']).find(|w| w.contains(".so") && !w.contains('/') || w.starts_with("GLIBC"));
    Some(lib.map_or(line.trim().to_string(), |l| l.replace("GLIBC_", "GLIBC ").replace("GLIBCXX_", "GLIBCXX ")))
}

fn judge(d: &Distro, out: &Path, said: &str) {
    let read = |p: PathBuf| fs::read_to_string(p).unwrap_or_default();
    let mut report = format!("===== {} =====\n", d.name);
    let mut wrong: Vec<String> = Vec::new();
    if !said.is_empty() {
        wrong.push(said.to_string());
    }
    // a note is said once, when the package goes in; doctor repeats them all
    let mut all_said = read(out.join("doctor.log"));
    let rounds = (1..=3).filter(|r| out.join(format!("sync-{r}.log")).exists()).count();
    for round in 1..=rounds {
        let last = round == rounds;
        let log = read(out.join(format!("sync-{round}.log")));
        all_said.push_str(&log);
        if log.is_empty() {
            continue;
        }
        let runs: BTreeMap<String, String> = fs::read_dir(out.join(format!("start-{round}"))).into_iter().flatten().flatten()
            .map(|e| (e.file_name().to_string_lossy().trim_end_matches(".txt").to_string(), read(e.path()))).collect();
        let clean = runs.values().filter(|t| t.trim_end().ends_with("exit 0")).count();
        writeln!(report, "\nround {round}: {} commands, {clean} answered --version", runs.len()).unwrap();
        for l in log.lines().map(str::trim).filter(|l| l.starts_with(['✗', '!'])) {
            writeln!(report, "  {l}").unwrap();
            let name = l.split_whitespace().nth(1).unwrap_or_default();
            if l.starts_with('!') && l.contains(&format!("! {name} can't start here")) && runs.get(name).is_some_and(|t| t.trim_end().ends_with("exit 0")) {
                wrong.push(format!("round {round}: false alarm: {l}"));
            }
            if l.starts_with('✗') && !d.refuses.contains(&name) && last {
                wrong.push(format!("round {round}: not installed: {l}"));
            }
            if last && l.contains("(install ") {
                wrong.push(format!("installing what grabbit named didn't help: {l}"));
            }
        }
        for (cmd, text) in &runs {
            // (a long list is cut short; what isn't in it is still missing in the last round)
            let known = |w: &String| all_said.contains(w.as_str()) || all_said.contains(&format!("{cmd} can't start here")) || (!last && log.contains(" more are missing"));
            if let Some(what) = complaint(text).filter(|w| !known(w)) {
                wrong.push(format!("round {round}: miss: {cmd} doesn't start ({what}) and grabbit didn't say"));
            }
        }
        let odd: Vec<String> = runs.iter().filter(|(_, t)| !t.trim_end().ends_with("exit 0")).map(|(c, t)| format!("{c} ({})", t.trim_end().rsplit(' ').next().unwrap_or(""))).collect();
        writeln!(report, "  other exit codes: {}", odd.join(", ")).unwrap();
    }
    writeln!(report, "distro packages named: {}", read(out.join("named")).split_whitespace().collect::<Vec<_>>().join(" ")).unwrap();
    eprintln!("{report}");
    assert!(wrong.is_empty(), "{}: {} wrong\n{}\nlogs: {}", d.name, wrong.len(), wrong.join("\n"), out.display());
}

#[test]
#[ignore = "installs 150 packages in an Ubuntu image"]
fn ubuntu() {
    many(&Distro { name: "ubuntu", image: "ubuntu:\n", prepare: APT_PREPARE, get: "eatmydata apt-get install -y --no-install-recommends", refuses: &[] });
}

/// glibc 2.36: what is built for newer ones has to say so, or fall back to a static build.
#[test]
#[ignore = "installs 150 packages in a Debian 12 image"]
fn debian_12() {
    let image = "debian:\n  image: debian:bookworm-slim\n  sources: ['deb http://deb.debian.org/debian bookworm main', 'deb http://deb.debian.org/debian-security bookworm-security main']\n";
    many(&Distro { name: "debian-12", image, prepare: APT_PREPARE, get: "eatmydata apt-get install -y --no-install-recommends", refuses: &[] });
}

#[test]
#[ignore = "installs 150 packages in a Fedora image"]
fn fedora() {
    many(&Distro { name: "fedora", image: "fedora:\n", prepare: "dnf install -y tar xz unzip bzip2 findutils && dnf makecache", get: "dnf install -y", refuses: &[] });
}

#[test]
#[ignore = "installs 150 packages in an Arch image"]
fn arch() {
    many(&Distro { name: "arch", image: "arch:\n", prepare: "sed -i 's/^#\\?DisableSandbox.*//; s/^DownloadUser.*//; s/^\\[options\\]/[options]\\nDisableSandbox/' /etc/pacman.conf && pacman -Syu --noconfirm unzip && pacman -Fy", get: "pacman -S --noconfirm --needed", refuses: &[] });
}

#[test]
#[ignore = "installs 150 packages in an Alpine image"]
fn alpine() {
    many(&Distro { name: "alpine", image: "alpine:\n", prepare: "apk add curl tar xz unzip", get: "apk add", refuses: &["obsidian", "deno", "hx", "lua-language-server", "nvim", "frida-tools", "mitmproxy", "py"] });
}
