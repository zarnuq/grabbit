//! `grabbit search`: one query across npm, PyPI, crates.io and every environment's repos
//! (plus the AUR for pacman ones), ranked and grouped by name; `grabbit add` writes a pick
//! into packages.yaml; `tui.rs` is the interactive picker. GitHub is left out: its search is rate-limited and release assets
//! need picking by hand.

use crate::{Res, env_pkg, ui};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs};

/// Hits kept per source, after ranking.
pub const PER_SOURCE: usize = 15;
const CACHE_TTL: Duration = Duration::from_secs(3600);

#[derive(Serialize, Deserialize, Clone)]
pub struct Hit {
    /// the packages.yaml section it would go in: npm, pypi, cargo or an environment
    pub source: String,
    /// the name to add (aur/NAME for the AUR)
    pub name: String,
    pub version: String,
    pub desc: String,
    /// 0..1 on a log scale, where the index reports one (npm, crates.io, the AUR)
    #[serde(default)]
    pub pop: Option<f32>,
    /// where adding it can keep it at the version asked for (NAME@VERSION): the hold prefix as
    /// typed, or for an environment the exact version to pin
    #[serde(skip)]
    pub at: Option<String>,
}

impl Hit {
    /// what `grabbit add` takes
    pub fn spec(&self) -> String {
        let sep = if self.is_env() { '=' } else { '@' };
        format!("{}:{}{}", self.source, self.name, self.at.as_ref().map(|v| format!("{sep}{v}")).unwrap_or_default())
    }
    pub fn is_env(&self) -> bool {
        !crate::SOURCES.contains(&self.source.as_str())
    }
    /// as packages.yaml's listed set has it (the name lowercased; Flathub ids aren't)
    pub fn key(&self) -> String {
        format!("{}:{}", self.source, self.name.to_lowercase())
    }
    /// the name to match and group on: without aur/, and a Flathub id's last part
    pub fn bare(&self) -> &str {
        if self.source == "flathub" {
            return self.name.rsplit('.').next().unwrap_or(&self.name);
        }
        self.name.strip_prefix("aur/").unwrap_or(&self.name)
    }
    /// where it comes from, as shown: `arch aur` for the AUR
    pub fn label(&self) -> String {
        match self.name.starts_with("aur/") {
            true => format!("{} aur", self.source),
            false => self.source.clone(),
        }
    }
    /// Popularity for ranking. Without a number (PyPI, AppImageHub, Alpine, a package
    /// popcon doesn't know) repo packages count as fairly popular (curated) and the rest as middling.
    pub fn rank_pop(&self) -> f32 {
        self.pop.unwrap_or(if matches!(self.source.as_str(), "pypi" | "appimage") { 0.5 } else { 0.8 })
    }
}

/// log10 of a weekly count, 10M a week = 1.
fn weekly(n: f64) -> Option<f32> {
    Some(((n + 1.0).log10() / 7.0).clamp(0.0, 1.0) as f32)
}

/// A share of systems in percent, on the same 0..1 log scale: 100% = 1, 1% = 0.5.
fn share(pct: f64) -> f32 {
    ((pct * 100.0 + 1.0).log10() / 4.0).clamp(0.0, 1.0) as f32
}

/// Package -> percent of systems that have it, for a backend, refreshed daily: Arch's
/// pkgstats (its top 10,000; anything else is under 1%) or Debian's popcon (installs, as a
/// share of the most installed package). Kali and other apt distros use popcon too.
fn distro_pop(backend: &str) -> Option<BTreeMap<String, f32>> {
    let path = cache_dir()?.join(format!("popularity-{backend}.json"));
    let day = Duration::from_secs(86400);
    let fresh = fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or(day) < day);
    if !fresh {
        let fetch = || -> Option<BTreeMap<String, f32>> {
            match backend {
                "pacman" => {
                    let v = curl_json("https://pkgstats.archlinux.de/api/packages?limit=10000").ok()?;
                    Some(v["packagePopularities"].as_array()?.iter().filter_map(|p| Some((s(&p["name"]), p["popularity"].as_f64()? as f32))).collect())
                }
                "apt" => {
                    let out = Command::new("sh")
                        .args(["-c", "curl -fsSL --max-time 30 -A grabbit https://popcon.debian.org/by_inst.gz | gzip -dc"])
                        .output()
                        .ok()
                        .filter(|o| o.status.success())?;
                    let rows: Vec<(String, f64)> = String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .filter(|l| !l.starts_with('#') && l.split_whitespace().nth(1) != Some("Total"))
                        .filter_map(|l| {
                            let f: Vec<&str> = l.split_whitespace().collect();
                            Some((f.get(1)?.to_string(), f.get(2)?.parse().ok()?))
                        })
                        .collect();
                    let max = rows.iter().map(|r| r.1).fold(1.0, f64::max);
                    Some(rows.into_iter().map(|(n, i)| (n, (i / max * 100.0) as f32)).collect())
                }
                _ => None,
            }
        };
        match fetch().filter(|m| !m.is_empty()) {
            Some(m) => {
                let _ = fs::create_dir_all(path.parent()?);
                let _ = fs::write(&path, serde_json::to_vec(&m).ok()?);
            }
            None if !path.exists() => return None,
            None => {} // stale beats nothing
        }
    }
    serde_json::from_slice(&fs::read(&path).ok()?).ok()
}

/// 0 exact name, 1 name prefix, 2 name contains, 3 description only.
pub fn score(q: &str, name: &str, desc: &str) -> u8 {
    let (q, n) = (q.to_lowercase(), name.to_lowercase());
    // the part after aur/ or an npm @scope/
    let n = n.rsplit('/').next().unwrap_or(&n);
    match () {
        _ if n == q => 0,
        _ if n.starts_with(&q) => 1,
        _ if n.contains(&q) => 2,
        _ if desc.to_lowercase().contains(&q) => 3,
        _ => 4,
    }
}

/// Sources a query can be limited to, in the picker's ^s order.
pub fn sources(envs: &[env_pkg::Ctx]) -> Vec<String> {
    let mut v: Vec<String> = ["npm", "cargo", "pypi", "appimage", "flathub"].map(String::from).to_vec();
    if envs.iter().any(|c| c.is_pacman()) {
        v.push("aur".into());
    }
    v.extend(envs.iter().map(|c| c.name.clone()));
    v
}

/// A query's parts: the one source to ask, the name, the version.
type Query<'a> = (Option<&'a str>, &'a str, Option<&'a str>);

/// `SOURCE:REST` -> (source, rest). A colon after the @ is a version's epoch (vim@2:9.1).
pub fn split_source(input: &str) -> (Option<&str>, &str) {
    match input.split_once(':').filter(|(o, _)| !o.contains('@')) {
        Some((o, q)) => (Some(o), q),
        None => (None, input),
    }
}

/// A version after an @, without its leading v: what `hold:` takes, and a distro's `2:1.0~rc1`.
fn typed_version(v: &str) -> Option<&str> {
    let v = v.trim_start_matches('v');
    (!v.is_empty() && v.len() <= 64 && v.chars().all(|c| c.is_ascii_alphanumeric() || "._-+~:".contains(c))).then_some(v)
}

/// `[SOURCE:]NAME[@VERSION]` -> (source, name, version), all checked.
pub fn parse_query<'a>(input: &'a str, sources: &[String]) -> Res<Query<'a>> {
    let (only, q) = split_source(input);
    if let Some(o) = only.filter(|o| !sources.iter().any(|s| s == o)) {
        return Err(format!("unknown source '{o}' [possible values: {}]", sources.join(", ")));
    }
    let (q, want) = match q.split_once('@') {
        Some(("", _)) => return Err("search for a name before the version: NAME@VERSION".into()),
        // still typing the version
        Some((q, "" | "v")) => (q, None),
        Some((q, v)) => (q, Some(typed_version(v).ok_or(format!("search for NAME@VERSION: {v:?} is not a version"))?)),
        None => (q, None),
    };
    valid_query(q)?;
    Ok((only, q, want))
}

/// `NAME[@VERSION]`, as `grabbit add` takes it. An npm scope's leading @ is part of the name.
pub fn split_version(name: &str) -> Res<(&str, Option<&str>)> {
    match name.rsplit_once('@').filter(|(n, _)| !n.is_empty()) {
        Some((n, v)) => Ok((n, Some(typed_version(v).ok_or(format!("{v:?} is not a version"))?))),
        None => Ok((name, None)),
    }
}

/// Whether `want` takes a distro's version, as a hold prefix would: without the epoch (`1:`)
/// unless `want` has one, and with what follows a `~` or xbps's `_` as a part of its own.
pub fn repo_has(want: &str, version: &str) -> bool {
    let v = version.split_once(':').filter(|_| !want.contains(':')).map_or(version, |(_, v)| v);
    crate::hold_matches(&want.replace(['_', '~'], "-"), &v.replace(['_', '~'], "-"))
}

pub fn valid_query(q: &str) -> Res<()> {
    match !q.is_empty() && q.len() <= 64 && q.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c)) {
        true => Ok(()),
        false => Err(format!("search for a name: letters, digits and . _ + - (not {q:?})")),
    }
}

fn curl_json(url: &str) -> Res<Value> {
    let out = Command::new("curl").args(["-fsSL", "--max-time", "10", "-A", "grabbit", url]).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("{url}: HTTP error"));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("{url}: {e}"))
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

fn hit(source: &str, name: String, version: String, desc: String) -> Hit {
    Hit { source: source.into(), name, version, desc: desc.split_whitespace().collect::<Vec<_>>().join(" "), pop: None, at: None }
}

/// Best first: name match, then popularity, then shorter names.
fn rank_key(q: &str, h: &Hit, pop: f32) -> (u8, i32, usize) {
    (score(q, h.bare(), &h.desc).min(score(q, &h.name, &h.desc)), -(pop * 1000.0) as i32, h.bare().len())
}

/// What `fetch` returns, kept in the cache dir for an hour. The picker's searches overlap as
/// you type: the same file is fetched once and the others wait for it, and share its failure
/// too (each waiter trying again would add up the timeouts).
fn cached<T: Serialize + DeserializeOwned>(file: &str, fetch: impl FnOnce() -> Res<T>) -> Res<T> {
    type Failed = Option<(Instant, String)>;
    static BUSY: Mutex<BTreeMap<String, Arc<Mutex<Failed>>>> = Mutex::new(BTreeMap::new());
    let asked = Instant::now();
    let one = BUSY.lock().unwrap_or_else(|e| e.into_inner()).entry(file.to_string()).or_default().clone();
    let mut failed = one.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, e)) = failed.as_ref().filter(|(at, _)| *at >= asked) {
        return Err(e.clone());
    }
    let cache = cache_dir().map(|d| d.join(file));
    if let Some(c) = &cache {
        let fresh = fs::metadata(c).and_then(|m| m.modified()).is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or(CACHE_TTL) < CACHE_TTL);
        if let Some(v) = fresh.then(|| fs::read(c).ok()).flatten().and_then(|b| serde_json::from_slice(&b).ok()) {
            return Ok(v);
        }
    }
    let v = fetch().inspect_err(|e| *failed = Some((Instant::now(), e.clone())))?;
    if let Some(c) = &cache {
        let _ = fs::create_dir_all(c.parent().unwrap());
        let _ = fs::write(c, serde_json::to_vec(&v).unwrap_or_default());
    }
    Ok(v)
}

/// The hits with a version `want` takes, each at the newest such version: the one a
/// `hold: "WANT"` entry installs. Names only: a description match isn't the package you mean.
fn at_version(source: &str, q: &str, want: &str, mut hits: Vec<Hit>) -> (Vec<Hit>, Option<String>) {
    // an AppImage whose repo is named otherwise has its app's name before the description; other
    // descriptions may have a colon too, so it has to start with the query
    let app = |h: &Hit| source == "appimage" && h.desc.split_once(": ").is_some_and(|(app, _)| score(q, app, "") < 2);
    hits.retain(|h| score(q, h.bare(), "") < 3 || app(h));
    // the AUR has only its current version
    if source.starts_with("aur@") {
        hits.retain(|h| repo_has(want, &h.version));
        hits.truncate(PER_SOURCE);
        return (hits, None);
    }
    // zq: GitHub allows 60 lookups an hour without a GITHUB_TOKEN, so only the best 5 AppImages
    // are checked; an older version of the sixth needs a longer name
    hits.truncate(if source == "appimage" { 5 } else { PER_SOURCE });
    let list = |name: &str| {
        let src = format!("{source}:{name}");
        cached(&format!("versions-{source}-{}.json", name.replace('/', "%")), || crate::versions(&crate::Pkg { src, ..Default::default() }))
    };
    let lists: Vec<Res<Vec<String>>> = std::thread::scope(|sc| {
        let list = &list;
        let t: Vec<_> = hits.iter().map(|h| sc.spawn(move || list(&h.name))).collect();
        t.into_iter().map(|t| t.join().unwrap_or_else(|_| Err("panicked".into()))).collect()
    });
    let mut out = Vec::new();
    let mut failed = Vec::new();
    for (h, l) in hits.into_iter().zip(lists) {
        match l {
            Ok(l) => out.extend(crate::newest_held(want, l.iter().map(String::as_str)).map(|v| Hit { version: v.into(), at: Some(want.into()), ..h })),
            Err(_) => failed.push(h.name),
        }
    }
    let why = if source == "appimage" { " (GitHub's hourly limit? GITHUB_TOKEN raises it)" } else { "" };
    (out, (!failed.is_empty()).then(|| format!("no version list for {}{why}", failed.join(", "))))
}

/// A remote index's hits, best first, cached for an hour per query.
fn remote(source: &str, q: &str) -> Res<Vec<Hit>> {
    cached(&format!("{source}-{q}.v4.json"), || fetch_remote(source, q))
}

fn fetch_remote(source: &str, q: &str) -> Res<Vec<Hit>> {
    let mut hits = match source {
        "npm" => {
            let v = curl_json(&format!("https://registry.npmjs.org/-/v1/search?text={q}&size={PER_SOURCE}"))?;
            let one = |o: &Value| {
                let p = &o["package"];
                Hit { pop: o["downloads"]["weekly"].as_f64().and_then(weekly), ..hit("npm", s(&p["name"]), s(&p["version"]), s(&p["description"])) }
            };
            v["objects"].as_array().into_iter().flatten().map(one).collect()
        }
        "cargo" => {
            let v = curl_json(&format!("https://crates.io/api/v1/crates?q={q}&per_page={PER_SOURCE}"))?;
            let ver = |c: &Value| c["max_stable_version"].as_str().or(c["newest_version"].as_str()).unwrap_or_default().to_string();
            // recent_downloads covers 90 days
            let one = |c: &Value| Hit { pop: c["recent_downloads"].as_f64().and_then(|n| weekly(n / 13.0)), ..hit("cargo", s(&c["name"]), ver(c), s(&c["description"])) };
            v["crates"].as_array().into_iter().flatten().map(one).collect()
        }
        // PyPI has no search API (its XML-RPC search is gone): an exact name lookup only.
        "pypi" => match curl_json(&format!("https://pypi.org/pypi/{q}/json")) {
            Ok(v) => vec![hit("pypi", s(&v["info"]["name"]).to_lowercase(), s(&v["info"]["version"]), s(&v["info"]["summary"]))],
            Err(_) => vec![],
        },
        // AppImageHub's catalogue, apps with a GitHub repo: name is owner/repo (an appimage: entry)
        "appimage" => {
            let feed = appimage_feed()?;
            let ql = q.to_lowercase();
            let one = |i: &Value| {
                let repo = i["links"].as_array()?.iter().find(|l| l["type"] == "GitHub")?["url"].as_str()?.trim_matches('/').to_string();
                // descriptions are often HTML: drop the tags
                let raw = s(&i["description"]);
                let mut desc = String::new();
                let mut in_tag = false;
                for c in raw.chars() {
                    match c {
                        '<' => in_tag = true,
                        '>' if in_tag => {
                            in_tag = false;
                            desc.push(' ');
                        }
                        _ if !in_tag => desc.push(c),
                        _ => {}
                    }
                }
                let desc = desc.replace("&quot;", "\"").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&");
                let app = s(&i["name"]);
                let ok = repo.split('/').count() == 2 && repo.chars().all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c));
                let found = app.to_lowercase().contains(&ql) || repo.to_lowercase().contains(&ql) || desc.to_lowercase().contains(&ql);
                // the app's name leads the description when the repo is named otherwise
                let desc = match repo.to_lowercase().ends_with(&format!("/{}", app.to_lowercase())) {
                    true => desc,
                    false => format!("{app}: {desc}"),
                };
                (ok && found).then(|| hit("appimage", repo.to_lowercase(), String::new(), desc))
            };
            feed["items"].as_array().into_iter().flatten().filter_map(one).collect()
        }
        // Flathub's search: name is the app id (a flathub: entry)
        "flathub" => {
            let body = format!("{{\"query\":{}}}", serde_json::to_string(q).unwrap_or_default());
            let out = Command::new("curl")
                .args(["-fsSL", "--max-time", "10", "-A", "grabbit", "-H", "Content-Type: application/json", "--data-binary", &body, "https://flathub.org/api/v2/search"])
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err("Flathub search: HTTP error".into());
            }
            let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("Flathub search: {e}"))?;
            let one = |h: &Value| {
                let id = s(&h["app_id"]);
                // the id leads (it's what `grabbit add flathub:ID` takes), then the app's name where the id doesn't say it
                let name = s(&h["name"]);
                let desc = match id.rsplit('.').next().is_some_and(|l| l.eq_ignore_ascii_case(&name)) {
                    true => format!("{id}: {}", s(&h["summary"])),
                    false => format!("{id} {name}: {}", s(&h["summary"])),
                };
                (!id.is_empty()).then(|| Hit { pop: h["installs_last_month"].as_f64().and_then(|n| weekly(n / 4.3)), ..hit("flathub", id, String::new(), desc) })
            };
            v["hits"].as_array().into_iter().flatten().filter_map(one).collect()
        }
        // the AUR, for a pacman environment: source is that environment
        aur => {
            let env = aur.strip_prefix("aur@").ok_or("unknown source")?;
            let mut v = curl_json(&format!("https://aur.archlinux.org/rpc/v5/search/{q}?by=name-desc"))?;
            // a broad query (python, git) is refused; look the best names up instead
            if v["error"].as_str().is_some_and(|e| e.starts_with("Too many")) {
                v = aur_by_name(q)?;
            }
            if let Some(e) = v["error"].as_str() {
                return Err(format!("AUR: {e}"));
            }
            // Popularity: votes decayed by age, about 100 for the most used packages
            let one = |r: &Value| Hit {
                pop: r["Popularity"].as_f64().map(|p| ((p * 10000.0 + 1.0).log10() / 6.0).clamp(0.0, 1.0) as f32),
                ..hit(env, format!("aur/{}", s(&r["Name"])), s(&r["Version"]), s(&r["Description"]))
            };
            v["results"].as_array().into_iter().flatten().map(one).collect()
        }
    };
    hits.sort_by_key(|h: &Hit| rank_key(q, h, h.rank_pop()));
    Ok(hits)
}

/// The AUR's details for the packages whose names match `q` best, from its list of all names.
fn aur_by_name(q: &str) -> Res<Value> {
    let names: Vec<String> = cached("aur-names.json", || {
        let out = Command::new("sh")
            .args(["-c", "curl -fsSL --max-time 30 -A grabbit https://aur.archlinux.org/packages.gz | gzip -dc"])
            .output()
            .map_err(|e| e.to_string())?;
        let names: Vec<String> = String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.starts_with('#')).map(String::from).collect();
        if names.is_empty() || !out.status.success() { Err("the AUR's name list didn't download".into()) } else { Ok(names) }
    })?;
    // zq: one request's worth, the closest and shortest names; a longer name needs more typed
    const LOOKUP: usize = 250;
    let mut best: Vec<&String> = names.iter().filter(|n| score(q, n, "") < 3).collect();
    best.sort_by_key(|n| (score(q, n, ""), n.len(), *n));
    let args = best.iter().take(LOOKUP).flat_map(|n| ["--data-urlencode".to_string(), format!("arg[]={n}")]);
    let out = Command::new("curl")
        .args(["-fsSL", "--max-time", "10", "-A", "grabbit"])
        .args(args)
        .arg("https://aur.archlinux.org/rpc/v5/info")
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err("AUR: HTTP error".into());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("AUR: {e}"))
}

/// AppImageHub's whole catalogue (about 3.5 MB), refreshed daily.
fn appimage_feed() -> Res<Value> {
    let path = cache_dir().ok_or("no cache dir")?.join("appimagehub-feed.json");
    let day = Duration::from_secs(86400);
    let fresh = fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or(day) < day);
    if !fresh {
        let _ = fs::create_dir_all(path.parent().unwrap());
        let tmp = path.with_extension("json.part");
        // no -S: the picker has the screen
        let ok = Command::new("curl").args(["-fsL", "--max-time", "30", "-A", "grabbit", "-o"]).arg(&tmp).arg("https://appimage.github.io/feed.json").status().is_ok_and(|s| s.success());
        match ok {
            true => fs::rename(&tmp, &path).map_err(|e| e.to_string())?,
            false if path.exists() => {} // stale beats nothing
            false => return Err("AppImageHub feed: download failed".into()),
        }
    }
    serde_json::from_slice(&fs::read(&path).map_err(|e| e.to_string())?).map_err(|e| format!("AppImageHub feed: {e}"))
}

fn cache_dir() -> Option<PathBuf> {
    let base = env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or_else(|| env::var_os("HOME").map(|h| Path::new(&h).join(".cache")))?;
    Some(base.join("grabbit/search"))
}

/// Every source at once; a failing source is a warning, returned with the hits.
/// `want`: only packages that have this version (a prefix, as `hold:` takes it).
pub fn search(q: &str, want: Option<&str>, only: Option<&str>, envs: &[env_pkg::Ctx]) -> (Vec<Hit>, Vec<String>) {
    let mut remotes: Vec<String> = ["npm", "pypi", "cargo", "appimage", "flathub"].map(String::from).to_vec();
    remotes.extend(envs.iter().filter(|c| c.is_pacman()).map(|c| format!("aur@{}", c.name)));
    // a SOURCE: prefix asks only that source: aur is every pacman environment's AUR, an
    // environment's name is its own repos
    remotes.retain(|r| only.is_none_or(|o| r == o || (o == "aur" && r.starts_with("aur@"))));
    let envs: Vec<&env_pkg::Ctx> = envs.iter().filter(|c| only.is_none_or(|o| o == c.name)).collect();
    let mut hits = Vec::new();
    let mut warn = Vec::new();
    if want.is_some() {
        remotes.retain(|r| r != "flathub");
        if only == Some("flathub") {
            warn.push("flathub: keeps only the current build, so there is no @VERSION to look for".into());
        }
    }
    std::thread::scope(|sc| {
        let one = move |src: &str| {
            let mut v = remote(src, q)?;
            Ok::<_, String>(match want {
                Some(w) => at_version(src, q, w, v),
                None => {
                    v.truncate(PER_SOURCE);
                    (v, None)
                }
            })
        };
        let r: Vec<_> = remotes.iter().map(|src| (src.clone(), sc.spawn(move || one(src)))).collect();
        // each environment's repos, with its distro's popularity numbers where there are any
        let l: Vec<_> = envs
            .iter()
            .map(|c| (c, sc.spawn(move || c.search_pkgs(q, want).map(|v| (v, distro_pop(c.backend()).map(|t| (t, c.is_pacman())))))))
            .collect();
        for (src, h) in r {
            match h.join().unwrap_or_else(|_| Err("panicked".into())) {
                Ok((v, w)) => {
                    hits.extend(v);
                    warn.extend(w.map(|w| format!("{src}: {w}")));
                }
                Err(e) => warn.push(format!("{src}: {e}")),
            }
        }
        for (env, h) in l {
            match h.join().unwrap_or_else(|_| Err("panicked".into())) {
                Ok((v, pop)) => hits.extend(v.into_iter().map(|(n, ver, d)| {
                    let p = match &pop {
                        Some((table, pacman)) => table.get(&n).map(|p| share(*p as f64)).or(pacman.then(|| share(0.3))),
                        None => None,
                    };
                    Hit { pop: p, at: want.filter(|_| env.pins()).map(|_| ver.clone()), ..hit(&env.name, n, ver, d) }
                })),
                Err(e) => warn.push(format!("{}: {e}", env.name)),
            }
        }
    });
    hits.retain(|h| score(q, &h.name, &h.desc) < 4);
    // best match first; the same name from several sources stays together, ranked by its
    // most popular source
    let mut group: BTreeMap<String, f32> = BTreeMap::new();
    for h in &hits {
        let p = group.entry(h.bare().to_lowercase()).or_default();
        *p = p.max(h.rank_pop());
    }
    hits.sort_by(|a, b| {
        let key = |h: &Hit| (rank_key(q, h, group[&h.bare().to_lowercase()]), h.bare().to_lowercase());
        key(a).cmp(&key(b)).then_with(|| a.source.cmp(&b.source))
    });
    (hits, warn)
}

/// Five cells of popularity, or a dash where the index has no numbers.
pub fn bar(pop: Option<f32>) -> String {
    match pop {
        Some(p) => {
            let n = (p * 5.0).round() as usize;
            "■".repeat(n) + &"·".repeat(5 - n)
        }
        None => "  -  ".into(),
    }
}

/// `grabbit search Q`: grouped rows; `--plain`: tab-separated `source:name  version  desc`
/// lines, the picker's input.
pub fn print(hits: &[Hit], listed: &BTreeSet<String>, plain: bool) {
    if plain {
        for h in hits {
            let mark = if listed.contains(&h.key()) { " (listed)" } else { "" };
            println!("{}\t{}\t{}{mark}", h.spec(), h.version, h.desc);
        }
        return;
    }
    if hits.is_empty() {
        println!("no matches");
        return;
    }
    let w = hits.iter().map(|h| h.label().len()).max().unwrap_or(0);
    let vw = hits.iter().map(|h| h.version.chars().count()).max().unwrap_or(0).min(24);
    let mut last = "";
    for h in hits {
        if !h.bare().eq_ignore_ascii_case(last) {
            last = h.bare();
            println!("{}", ui::paint("1", last));
        }
        let mark = if listed.contains(&h.key()) { ui::green(" ✓ listed") } else { String::new() };
        let desc: String = h.desc.chars().take(70).collect();
        let ver: String = h.version.chars().take(vw).collect();
        println!("  {:w$}  {}  {}  {desc}{mark}", h.label(), ui::dim(format!("{ver:vw$}")), ui::dim(bar(h.pop)));
    }
    println!("{}", ui::dim(match hits.iter().find(|h| h.at.is_some()) {
        Some(h) => format!("add one and keep it at that version: grabbit add {}", h.spec()),
        None => "add one: grabbit add SOURCE:NAME (e.g. grabbit add npm:prettier)".into(),
    }));
}

/// Why a listed package isn't added again, and with a version where to set it.
pub fn listed_note(source: &str, name: &str, want: Option<&str>, listed: &BTreeSet<String>) -> String {
    let how = match want {
        Some(v) if source == "pypi" && listed.contains(&format!("lib:{}", py_norm(name))) => format!("; pin it in the libs list: {name}=={v}"),
        Some(v) if !crate::SOURCES.contains(&source) => format!("; to pin it, write it as {name}={v}"),
        Some(v) => format!("; to change its version, set hold: \"{v}\" there"),
        None => String::new(),
    };
    format!("{source}:{name} is already in packages.yaml{how}")
}

/// Insert `name` into `section` of packages.yaml's text, keeping comments and layout.
/// Sources get `  key: id` (or `  key:`), with `hold` a `{ src: id, hold: "1.2" }`;
/// environments get `    name:` under `packages:`.
pub fn add_to_yaml(text: &str, section: &str, name: &str, hold: Option<&str>, is_env: bool) -> Res<String> {
    let entry = match is_env {
        true => format!("    {name}:"),
        false => {
            let key = name.rsplit('/').next().unwrap_or(name).to_lowercase();
            match (key == name, hold) {
                (true, None) => format!("  {key}:"),
                (true, Some(v)) => format!("  {key}: {{ hold: \"{v}\" }}"),
                (false, None) => format!("  {key}: \"{name}\""),
                (false, Some(v)) => format!("  {key}: {{ src: \"{name}\", hold: \"{v}\" }}"),
            }
        }
    };
    insert_entry(text, section, &entry, is_env)
}

/// Insert one entry line at the end of `section` (or its `packages:` list).
fn insert_entry(text: &str, section: &str, entry: &str, is_env: bool) -> Res<String> {
    let lines: Vec<&str> = text.lines().collect();
    let head = lines.iter().position(|l| l.strip_prefix(section).and_then(|r| r.strip_prefix(':')).is_some_and(|r| r.trim().is_empty() || r.trim_start().starts_with('#')));
    let Some(head) = head else {
        if is_env {
            return Err(format!("no {section}: section in packages.yaml"));
        }
        return Ok(format!("{}\n\n{section}:\n{entry}\n", text.trim_end()));
    };
    // the block that holds the entries: the section, or its packages: list
    let start = match is_env {
        true => (head + 1..lines.len())
            .take_while(|&i| lines[i].is_empty() || lines[i].starts_with([' ', '#']))
            .find(|&i| lines[i].trim_end() == "  packages:" || lines[i].starts_with("  packages: "))
            .ok_or(format!("{section}: has no packages: list"))?,
        false => head,
    };
    let inner = if is_env { "    " } else { "  " };
    let mut at = start + 1;
    for (i, l) in lines.iter().enumerate().skip(start + 1) {
        if l.trim().is_empty() || (l.starts_with('#') && !is_env) {
            continue;
        }
        if !l.starts_with(inner) && !(is_env && l.trim_start().starts_with('#') && l.starts_with("  ")) {
            break;
        }
        at = i + 1;
    }
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    out.insert(at, entry.to_string());
    Ok(out.join("\n") + "\n")
}

/// The key a YAML block-mapping line starts, unquoted: `  name:`, `  "a/b": x` -> `a/b`.
fn line_key(l: &str) -> Option<&str> {
    let t = l.trim_start();
    for q in ['"', '\''] {
        if let Some(r) = t.strip_prefix(q) {
            let (k, rest) = r.split_once(q)?;
            return rest.starts_with(':').then_some(k);
        }
    }
    // the first colon a space or the line's end follows: `jq=1:1.6-1:` and `libc6:i386:` are keys
    let i = t.match_indices(':').map(|(i, _)| i).find(|&i| t[i + 1..].is_empty() || t[i + 1..].starts_with([' ', '\t', '\r', '\n']))?;
    Some(t[..i].trim_end())
}

/// Remove `key` from `section` (or from its `packages:` for an environment), with every line
/// more indented than it, so `name:\n    src: x\n    bin: [y]` goes whole. Comments and
/// layout elsewhere stay. Only block style: an inline section is left for editing by hand.
pub fn remove_from_yaml(text: &str, section: &str, key: &str, is_env: bool) -> Res<String> {
    let (bom, text) = match text.strip_prefix('\u{feff}') {
        Some(t) => ("\u{feff}", t),
        None => ("", text),
    };
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let indent = |l: &str| l.len() - l.trim_start_matches(' ').len();
    let blank = |l: &str| l.trim().is_empty() || l.trim_start().starts_with('#');
    // the end of the block a line at `ind` opens: the next line at `ind` or less
    let block_end = |start: usize, ind: usize| (start + 1..lines.len()).find(|&i| !blank(lines[i]) && indent(lines[i]) <= ind).unwrap_or(lines.len());
    let block_head = |i: usize, what: &str| -> Res<()> {
        let rest = lines[i].trim_start().split_once(':').map_or("", |(_, r)| r).trim();
        match rest.is_empty() || rest.starts_with('#') {
            true => Ok(()),
            false => Err(format!("{what} is written inline; remove {key} from it by hand")),
        }
    };
    let head = lines.iter().position(|l| indent(l) == 0 && !blank(l) && line_key(l) == Some(section)).ok_or(format!("no {section}: section in packages.yaml"))?;
    block_head(head, &format!("{section}:"))?;
    let (from, to) = match is_env {
        true => {
            let end = block_end(head, 0);
            // at the section's own indent, not a `packages:` inside a hooks: script
            let settings = (head + 1..end).find(|&i| !blank(lines[i])).map(|i| indent(lines[i]));
            let pk = (head + 1..end)
                .find(|&i| !blank(lines[i]) && Some(indent(lines[i])) == settings && line_key(lines[i]) == Some("packages"))
                .ok_or(format!("{section}: has no packages: list"))?;
            block_head(pk, &format!("{section}.packages"))?;
            (pk, block_end(pk, indent(lines[pk])))
        }
        false => (head, block_end(head, 0)),
    };
    let child = (from + 1..to).find(|&i| !blank(lines[i])).map(|i| indent(lines[i]));
    let at = (from + 1..to)
        .find(|&i| !blank(lines[i]) && Some(indent(lines[i])) == child && line_key(lines[i]) == Some(key))
        .ok_or(format!("{key} is not written under {section}:{} in packages.yaml", if is_env { " packages:" } else { "" }))?;
    let child = child.unwrap_or(0);
    let mut end = (at + 1..to).find(|&i| !blank(lines[i]) && indent(lines[i]) <= child).unwrap_or(to);
    // blank lines and comments before the next entry or section stay with it
    while end > at + 1 && blank(lines[end - 1]) {
        end -= 1;
    }
    let mut out = bom.to_string() + &lines[..at].concat();
    out.push_str(&lines[end..].concat());
    Ok(out)
}

/// The entry name for an AppImageHub app: its name there (`Obsidian` -> `obsidian`), else
/// the repo's name.
pub fn appimage_key(repo: &str) -> String {
    let app = appimage_feed().ok().and_then(|f| {
        let items = f["items"].as_array()?.clone();
        items.into_iter().find(|i| {
            i["links"].as_array().is_some_and(|ls| ls.iter().any(|l| l["type"] == "GitHub" && l["url"].as_str().is_some_and(|u| u.trim_matches('/').eq_ignore_ascii_case(repo))))
        })
    });
    let name = app.as_ref().and_then(|i| i["name"].as_str()).unwrap_or_else(|| repo.rsplit('/').next().unwrap_or(repo));
    let key: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).collect();
    let key = key.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    if key.is_empty() { repo.rsplit('/').next().unwrap_or(repo).to_lowercase() } else { key }
}

/// A `  key: id` entry: an appimage: owner/repo or a flathub: app id.
pub fn add_keyed_to_yaml(text: &str, section: &str, key: &str, id: &str, hold: Option<&str>) -> Res<String> {
    let entry = match hold {
        Some(v) => format!("  {key}: {{ src: {id}, hold: \"{v}\" }}"),
        None => format!("  {key}: {id}"),
    };
    insert_entry(text, section, &entry, false)
}

/// PEP 503: case and runs of `-_.` don't matter in a Python package name. A requirement's
/// version part (`rich==13.0`, `rich[jupyter]>=13`) isn't part of the name.
pub fn py_norm(n: &str) -> String {
    let n = n.split(|c: char| "=<>!~[;@ ".contains(c)).next().unwrap_or(n);
    let mut out = String::new();
    for c in n.to_lowercase().chars() {
        match "-_.".contains(c) {
            true if out.ends_with('-') => {}
            true => out.push('-'),
            false => out.push(c),
        }
    }
    out
}

/// The parser's byte marks let us edit one list without reserializing comments or other entries.
struct LibsSpan {
    flow: bool,
    close: usize,
    items: Option<(usize, usize)>,
    /// every item's byte span
    each: Vec<(usize, usize)>,
}

fn libs_span(text: &str) -> Res<LibsSpan> {
    use std::{mem::MaybeUninit, slice};
    use unsafe_libyaml_norway as unsafe_yaml;

    let mut parser = MaybeUninit::uninit();
    let mut doc = MaybeUninit::uninit();
    let parser = parser.as_mut_ptr();
    let doc = doc.as_mut_ptr();
    // The parser borrows text only until deletion. The document outlives all its node
    // references, and each stack and scalar comes from an initialized node of the right kind.
    unsafe {
        if unsafe_yaml::yaml_parser_initialize(parser).fail {
            return Err("could not initialize the YAML parser".into());
        }
        unsafe_yaml::yaml_parser_set_input_string(parser, text.as_ptr(), text.len() as u64);
        let loaded = unsafe_yaml::yaml_parser_load(parser, doc);
        unsafe_yaml::yaml_parser_delete(parser);
        if loaded.fail {
            return Err("could not parse packages.yaml".into());
        }
        let span = (|| {
            let pairs = |node: &unsafe_yaml::yaml_node_t| {
                if node.type_ != unsafe_yaml::YAML_MAPPING_NODE {
                    return &[][..];
                }
                let p = node.data.mapping.pairs;
                slice::from_raw_parts(p.start, p.top.offset_from(p.start) as usize)
            };
            let node = |id| unsafe_yaml::yaml_document_get_node(doc, id).as_ref();
            let field = |map: &unsafe_yaml::yaml_node_t, name: &[u8]| {
                for pair in pairs(map) {
                    let key = node(pair.key)?;
                    if key.type_ == unsafe_yaml::YAML_SCALAR_NODE {
                        let s = key.data.scalar;
                        if slice::from_raw_parts(s.value, s.length as usize) == name {
                            return Some((key, node(pair.value)?));
                        }
                    }
                }
                None
            };
            let root = unsafe_yaml::yaml_document_get_root_node(doc).as_ref()?;
            let (pypi_key, pypi) = field(root, b"pypi")?;
            if pypi.start_mark.index < pypi_key.end_mark.index {
                return None; // alias to a different part of the document
            }
            for pair in pairs(pypi) {
                let entry_key = node(pair.key)?;
                let entry = node(pair.value)?;
                let Some((libs_key, libs)) = field(entry, b"libs") else { continue };
                if libs.type_ != unsafe_yaml::YAML_SEQUENCE_NODE {
                    continue;
                }
                let start = libs.start_mark.index;
                if entry.start_mark.index < entry_key.end_mark.index || start < libs_key.end_mark.index {
                    return None;
                }
                let seq = libs.data.sequence;
                let ids = slice::from_raw_parts(seq.items.start, seq.items.top.offset_from(seq.items.start) as usize);
                let mut each = Vec::new();
                for id in ids {
                    let n = node(*id)?;
                    each.push((n.start_mark.index as usize, n.end_mark.index as usize));
                }
                let items = if let Some((first, last)) = ids.first().zip(ids.last()) {
                    let first = node(*first)?.start_mark.index;
                    let last = node(*last)?.end_mark.index;
                    if first < start || last < first || last > libs.end_mark.index {
                        return None;
                    }
                    Some((first as usize, last as usize))
                } else {
                    None
                };
                return Some(LibsSpan { flow: seq.style == unsafe_yaml::YAML_FLOW_SEQUENCE_STYLE, close: libs.end_mark.index as usize, items, each });
            }
            None
        })();
        unsafe_yaml::yaml_document_delete(doc);
        span.ok_or_else(|| "no editable libs: list under pypi: (add one first, e.g. python: { libs: [requests] })".into())
    }
}

pub fn add_lib_to_yaml(text: &str, name: &str) -> Res<String> {
    let yaml = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bom = text.len() - yaml.len();
    let span = libs_span(yaml)?;
    let name = match serde_norway::from_str::<serde_norway::Value>(name) {
        Ok(v) if v.as_str() == Some(name) => name.to_string(),
        _ => serde_json::to_string(name).map_err(|e| e.to_string())?,
    };
    let (at, insertion) = if span.flow {
        match span.items {
            Some((_, last)) => (last + bom, format!(", {name}")),
            None => (span.close + bom - 1, name),
        }
    } else {
        let (first, last) = span.items.ok_or("libs: list is empty")?;
        let before_first = yaml.get(..first).ok_or("invalid YAML list position")?;
        let indent = before_first.rsplit('\n').next().unwrap_or("").chars().take_while(|&c| c == ' ').count();
        let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
        if yaml.get(..last).ok_or("invalid YAML list position")?.ends_with('\n') {
            (last + bom, format!("{:indent$}- {name}{newline}", ""))
        } else {
            let at = yaml[last..].find(['\r', '\n']).map_or(text.len(), |i| last + bom + i);
            (at, format!("{newline}{:indent$}- {name}", ""))
        }
    };
    let mut out = text.to_string();
    if !text.is_char_boundary(at) {
        return Err("invalid YAML list position".into());
    }
    out.insert_str(at, &insertion);
    Ok(out)
}

/// Remove one library from the first `libs:` under `pypi:`: the item as written, else the one
/// with that PEP 503 name.
pub fn remove_lib_from_yaml(text: &str, name: &str) -> Res<String> {
    let yaml = text.strip_prefix('\u{feff}').unwrap_or(text);
    let bom = text.len() - yaml.len();
    let span = libs_span(yaml)?;
    let want = py_norm(name);
    let value = |(s, e): (usize, usize)| -> Option<String> {
        let raw = yaml.get(s..e)?;
        serde_norway::from_str::<serde_norway::Value>(raw).ok()?.as_str().map(String::from)
    };
    let items: Vec<String> = span.each.iter().map(|&s| value(s).unwrap_or_default()).collect();
    let named: Vec<usize> = (0..items.len()).filter(|&i| py_norm(&items[i]) == want).collect();
    let k = match (items.iter().position(|v| v.eq_ignore_ascii_case(name)), &named[..]) {
        (Some(k), _) | (None, &[k]) => k,
        (None, []) => return Err(format!("{name} is not in the libs list")),
        _ => return Err(format!("{name} is several items in the libs list: {}; give one as written", named.iter().map(|&i| items[i].as_str()).collect::<Vec<_>>().join(", "))),
    };
    if span.each.len() == 1 {
        return Err(format!("{name} is the only library; remove the whole entry instead (grabbit remove pypi:KEY)"));
    }
    let (start, end) = match span.flow {
        // the item and the comma after it, or for the last item the comma before it
        true if k + 1 < span.each.len() => (span.each[k].0, span.each[k + 1].0),
        true => (span.each[k - 1].1, span.each[k].1),
        // the item's whole line
        false => {
            let (s, e) = span.each[k];
            let line = yaml[..s].rfind('\n').map_or(0, |i| i + 1);
            let next = yaml[e..].find('\n').map_or(yaml.len(), |i| e + i + 1);
            (line, next)
        }
    };
    if !text.is_char_boundary(start + bom) || !text.is_char_boundary(end + bom) {
        return Err("invalid YAML list position".into());
    }
    Ok(format!("{}{}", &text[..start + bom], &text[end + bom..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_entries() {
        let y = "github:\n  a: o/a\n  # b's note\n  b:\n    src: o/b\n    bin: [b]\n\n  c: o/c\n\nkali:\n  packages:\n    nmap:\n    sqlmap: { testcmd: x }\n  keep: 2\n";
        assert_eq!(remove_from_yaml(y, "github", "b", false).unwrap(), y.replace("  b:\n    src: o/b\n    bin: [b]\n", ""));
        assert_eq!(remove_from_yaml(y, "github", "c", false).unwrap(), y.replace("  c: o/c\n", ""));
        assert_eq!(remove_from_yaml(y, "kali", "sqlmap", true).unwrap(), y.replace("    sqlmap: { testcmd: x }\n", ""));
        assert!(remove_from_yaml(y, "kali", "kali-menu", true).is_err());
        assert!(remove_from_yaml(y, "github", "keep", false).is_err());
        assert!(remove_from_yaml("npm: { a: b }\n", "npm", "a", false).is_err_and(|e| e.contains("inline")));
        let apt = "\u{feff}deb:\n  hooks:\n    - |\n      packages:\n        jq:\n  packages:\n    jq=1:1.6-1:\n    libc6:i386:\n";
        assert_eq!(remove_from_yaml(apt, "deb", "jq=1:1.6-1", true).unwrap(), apt.replace("    jq=1:1.6-1:\n", ""));
        assert_eq!(remove_from_yaml(apt, "deb", "libc6:i386", true).unwrap(), apt.replace("    libc6:i386:\n", ""));
        let utf8 = "# café ☕\npypi:\n  python: { libs: [é-x, rich, httpx] }\n";
        assert_eq!(remove_lib_from_yaml(utf8, "rich").unwrap(), utf8.replace("rich, ", ""));
        let quoted = "npm:\n  \"gemini-cli\": \"@google/gemini-cli\"\n  x: y\n";
        assert_eq!(remove_from_yaml(quoted, "npm", "gemini-cli", false).unwrap(), "npm:\n  x: y\n");
        let flow = "pypi:\n  python:\n    libs: [requests, Rich, httpx]\n";
        assert_eq!(remove_lib_from_yaml(flow, "rich").unwrap(), "pypi:\n  python:\n    libs: [requests, httpx]\n");
        assert_eq!(remove_lib_from_yaml(flow, "httpx").unwrap(), "pypi:\n  python:\n    libs: [requests, Rich]\n");
        let block = "pypi:\n  python:\n    libs:\n      - a\n      - b # keep?\n      - c\nnpm:\n";
        assert_eq!(remove_lib_from_yaml(block, "b").unwrap(), "pypi:\n  python:\n    libs:\n      - a\n      - c\nnpm:\n");
        assert!(remove_lib_from_yaml("pypi:\n  python:\n    libs: [a]\n", "a").is_err());
        assert!(remove_lib_from_yaml(flow, "nope").is_err());
    }

    #[test]
    fn ranks_names_before_descriptions() {
        assert_eq!(score("nmap", "nmap", ""), 0);
        assert_eq!(score("nmap", "aur/nmap-git", ""), 1);
        assert_eq!(score("map", "nmap", ""), 2);
        assert_eq!(score("claude", "@anthropic-ai/claude-code", ""), 1);
        assert_eq!(score("scanner", "nmap", "Network scanner"), 3);
        assert!(valid_query("nmap").is_ok() && valid_query("a b").is_err() && valid_query("$(x)").is_err());
        let src = ["npm".to_string(), "aur".into(), "kali".into()];
        assert_eq!(parse_query("aur:claude", &src), Ok((Some("aur"), "claude", None)));
        assert_eq!(parse_query("nmap", &src), Ok((None, "nmap", None)));
        assert!(parse_query("foo:x", &src).is_err() && parse_query("npm:", &src).is_err());
    }

    #[test]
    fn versions_in_queries() {
        let src = ["npm".to_string()];
        assert_eq!(parse_query("npm:prettier@1.1.1", &src), Ok((Some("npm"), "prettier", Some("1.1.1"))));
        assert_eq!(parse_query("fd@v10.1", &src), Ok((None, "fd", Some("10.1"))));
        // halfway through typing it: a plain search
        assert_eq!(parse_query("fd@", &src), Ok((None, "fd", None)));
        assert_eq!(parse_query("fd@v", &src), Ok((None, "fd", None)));
        for bad in ["@1.1.1", "fd@1@2", "npm:@1"] {
            // the picker shows errors that start this way in place of "no matches"
            assert!(parse_query(bad, &src).is_err_and(|e| e.starts_with("search for")), "{bad}");
        }
        assert_eq!(split_version("@google/gemini-cli"), Ok(("@google/gemini-cli", None)));
        assert_eq!(split_version("@google/gemini-cli@v0.9"), Ok(("@google/gemini-cli", Some("0.9"))));
        assert_eq!(parse_query("vim@2:9.1", &src), Ok((None, "vim", Some("2:9.1"))));
        assert_eq!(parse_query("npm:x@1.0~rc1", &src), Ok((Some("npm"), "x", Some("1.0~rc1"))));
        assert!(repo_has("2:9.1.12-2+deb13u2", "2:9.1.12-2+deb13u2") && repo_has("2:9.1", "2:9.1.12-2") && !repo_has("1:9.1", "2:9.1.12-2"));
        assert!(repo_has("1.7.24", "1.7.24~ds1-6") && repo_has("2.4.72-1~deb13u1", "2.4.72-1~deb13u1"));
        assert!(split_version("prettier@").is_err() && split_version("prettier@1 }").is_err());
        assert!(repo_has("3.12", "3.12.16-2") && repo_has("7.95", "1:7.95+dfsg-3kali1") && repo_has("1.2", "1.2_1"));
        assert!(!repo_has("3.1", "3.12.16-2") && !repo_has("1", "1:7.95-1"));
        assert_eq!(py_norm("Rich[jupyter]>=13"), "rich");
    }

    #[test]
    fn adds_into_sections() {
        let y = "pypi:\n  vibe: mistral-vibe\n  # tools\n  qmlls:\n    src: x\n\nfeed:\n  k: x\n\narch:\n  image: a\n  packages:\n    jq:\n    # gui\n    firefox:\n  keep: 3\n";
        let a = add_to_yaml(y, "pypi", "rich", None, false).unwrap();
        assert!(a.contains("    src: x\n  rich:\n\nfeed:"), "{a}");
        let b = add_to_yaml(y, "arch", "aur/termius", None, true).unwrap();
        assert!(b.contains("    firefox:\n    aur/termius:\n  keep: 3"), "{b}");
        let c = add_to_yaml(y, "npm", "@google/gemini-cli", None, false).unwrap();
        assert!(c.ends_with("npm:\n  gemini-cli: \"@google/gemini-cli\"\n"), "{c}");
        let d = add_keyed_to_yaml("github:\n  codex: openai/codex\n\nappimage:\n  x: a/x\n", "appimage", "qownnotes", "pbek/QOwnNotes", None).unwrap();
        assert!(d.ends_with("appimage:\n  x: a/x\n  qownnotes: pbek/QOwnNotes\n"), "{d}");
        // NAME@VERSION: held there
        let e = add_to_yaml("npm:\n", "npm", "prettier", Some("3.9"), false).unwrap();
        assert_eq!(e, "npm:\n  prettier: { hold: \"3.9\" }\n");
        let f = add_to_yaml("npm:\n", "npm", "@google/gemini-cli", Some("0.9"), false).unwrap();
        assert_eq!(f, "npm:\n  gemini-cli: { src: \"@google/gemini-cli\", hold: \"0.9\" }\n");
        let g = add_keyed_to_yaml("appimage:\n", "appimage", "x", "a/x", Some("1.1.1")).unwrap();
        assert_eq!(g, "appimage:\n  x: { src: a/x, hold: \"1.1.1\" }\n");
    }

    #[test]
    fn adds_libs() {
        let flow = "pypi:\n  vibe: x\n  python:\n    libs:\n      # web\n      [requests, httpx,\n      # misc ] not this\n      rich]   # end\nfeed:\n  k: x\n";
        let a = add_lib_to_yaml(flow, "z3-solver").unwrap();
        assert!(a.contains("      rich, z3-solver]   # end\nfeed:"), "{a}");
        let one = add_lib_to_yaml("pypi:\n  python:\n    libs: [a]\n", "b").unwrap();
        assert_eq!(one, "pypi:\n  python:\n    libs: [a, b]\n");
        let block = add_lib_to_yaml("pypi:\n  python:\n    libs:\n      - a\n      # c\n      - b\nnpm:\n", "c").unwrap();
        assert!(block.contains("      - b\n      - c\nnpm:"), "{block}");
        let inline = "\u{feff}# café\r\n'pypi':\r\n  python: { libs: ['a # ]',], bin: ['b'] } # keep";
        assert_eq!(add_lib_to_yaml(inline, "c").unwrap(), inline.replace("'a # ]',", "'a # ]', c,"));
        let multiline = "pypi:\n  python:\n    libs: [\n      requests # keep\n    ]\n  other:\n    libs: [unchanged]\n";
        assert_eq!(add_lib_to_yaml(multiline, "b").unwrap(), multiline.replace("requests #", "requests, b #"));
        let block = "pypi:\n  python:\n    libs:\n    - a # keep\n    bin:\n    - python\n  other:\n    libs:\n    - c\n";
        assert_eq!(add_lib_to_yaml(block, "b").unwrap(), block.replace("- a # keep\n", "- a # keep\n    - b\n"));
        let pinned = add_lib_to_yaml("pypi:\n  python:\n    libs: [a]\n", "b==1.1.1").unwrap();
        assert_eq!(pinned, "pypi:\n  python:\n    libs: [a, b==1.1.1]\n");
        assert_eq!(remove_lib_from_yaml(&pinned, "b").unwrap(), "pypi:\n  python:\n    libs: [a]\n");
        let twice = "pypi:\n  python:\n    libs: [a, \"a[x]\", \"a>=2\", b]\n";
        assert_eq!(remove_lib_from_yaml(twice, "a").unwrap(), twice.replace("a, ", ""));
        assert_eq!(remove_lib_from_yaml(twice, "a[x]").unwrap(), twice.replace("\"a[x]\", ", ""));
        assert!(remove_lib_from_yaml(&twice.replace("a, ", ""), "a").is_err_and(|e| e.contains("a[x], a>=2")));
        let empty = "pypi: { python: { libs: [] } }";
        assert_eq!(add_lib_to_yaml(empty, "123").unwrap(), empty.replace("[]", "[\"123\"]"));
        let anchored = "pypi:\n  python:\n    libs: &libs\n      - a\n";
        assert_eq!(add_lib_to_yaml(anchored, "b").unwrap(), format!("{anchored}      - b\n"));
        assert!(add_lib_to_yaml("other: &libs [a]\npypi: { python: { libs: *libs } }", "b").is_err());
        assert!(add_lib_to_yaml("pypi:\n  vibe: x\nfeed:\n  libs: [a]\n", "b").is_err());
        assert_eq!(py_norm("Py_YAML..x"), "py-yaml-x");
    }
}
