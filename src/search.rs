//! `grabbit search`: one query across npm, PyPI, crates.io and every environment's repos
//! (plus the AUR for pacman ones), ranked and grouped by name; `grabbit add` writes a pick
//! into packages.yaml; `tui.rs` is the interactive picker. GitHub is left out: its search is rate-limited and release assets
//! need picking by hand.

use crate::{Res, env_pkg, ui};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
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
}

impl Hit {
    pub fn spec(&self) -> String {
        format!("{}:{}", self.source, self.name)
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

/// `SOURCE:QUERY` or `QUERY` -> (source, query), both checked.
pub fn parse_query<'a>(input: &'a str, sources: &[String]) -> Res<(Option<&'a str>, &'a str)> {
    let (only, q) = match input.split_once(':') {
        Some((o, q)) => (Some(o), q),
        None => (None, input),
    };
    if let Some(o) = only.filter(|o| !sources.iter().any(|s| s == o)) {
        return Err(format!("unknown source '{o}' [possible values: {}]", sources.join(", ")));
    }
    valid_query(q)?;
    Ok((only, q))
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
    Hit { source: source.into(), name, version, desc: desc.split_whitespace().collect::<Vec<_>>().join(" "), pop: None }
}

/// Best first: name match, then popularity, then shorter names.
fn rank_key(q: &str, h: &Hit, pop: f32) -> (u8, i32, usize) {
    (score(q, h.bare(), &h.desc).min(score(q, &h.name, &h.desc)), -(pop * 1000.0) as i32, h.bare().len())
}

/// A remote index, cached for an hour per query.
fn remote(source: &str, q: &str) -> Res<Vec<Hit>> {
    let cache = cache_dir().map(|d| d.join(format!("{source}-{q}.v2.json")));
    if let Some(c) = &cache {
        let fresh = fs::metadata(c).and_then(|m| m.modified()).is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or(CACHE_TTL) < CACHE_TTL);
        if let Some(hits) = fresh.then(|| fs::read(c).ok()).flatten().and_then(|b| serde_json::from_slice(&b).ok()) {
            return Ok(hits);
        }
    }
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
            let v = curl_json(&format!("https://aur.archlinux.org/rpc/v5/search/{q}?by=name-desc"))?;
            // Popularity: votes decayed by age, about 100 for the most used packages
            let one = |r: &Value| Hit {
                pop: r["Popularity"].as_f64().map(|p| ((p * 10000.0 + 1.0).log10() / 6.0).clamp(0.0, 1.0) as f32),
                ..hit(env, format!("aur/{}", s(&r["Name"])), s(&r["Version"]), s(&r["Description"]))
            };
            v["results"].as_array().into_iter().flatten().map(one).collect()
        }
    };
    hits.sort_by_key(|h: &Hit| rank_key(q, h, h.rank_pop()));
    hits.truncate(PER_SOURCE);
    if let Some(c) = &cache {
        let _ = fs::create_dir_all(c.parent().unwrap());
        let _ = fs::write(c, serde_json::to_vec(&hits).unwrap_or_default());
    }
    Ok(hits)
}

/// AppImageHub's whole catalogue (about 3.5 MB), refreshed daily.
fn appimage_feed() -> Res<Value> {
    let path = cache_dir().ok_or("no cache dir")?.join("appimagehub-feed.json");
    let day = Duration::from_secs(86400);
    let fresh = fs::metadata(&path).and_then(|m| m.modified()).is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or(day) < day);
    if !fresh {
        let _ = fs::create_dir_all(path.parent().unwrap());
        let tmp = path.with_extension("json.part");
        let ok = Command::new("curl").args(["-fsSL", "--max-time", "30", "-A", "grabbit", "-o"]).arg(&tmp).arg("https://appimage.github.io/feed.json").status().is_ok_and(|s| s.success());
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
pub fn search(q: &str, only: Option<&str>, envs: &[env_pkg::Ctx]) -> (Vec<Hit>, Vec<String>) {
    let mut remotes: Vec<String> = ["npm", "pypi", "cargo", "appimage", "flathub"].map(String::from).to_vec();
    remotes.extend(envs.iter().filter(|c| c.is_pacman()).map(|c| format!("aur@{}", c.name)));
    // a SOURCE: prefix asks only that source: aur is every pacman environment's AUR, an
    // environment's name is its own repos
    remotes.retain(|r| only.is_none_or(|o| r == o || (o == "aur" && r.starts_with("aur@"))));
    let envs: Vec<&env_pkg::Ctx> = envs.iter().filter(|c| only.is_none_or(|o| o == c.name)).collect();
    let mut hits = Vec::new();
    let mut warn = Vec::new();
    std::thread::scope(|sc| {
        let r: Vec<_> = remotes.iter().map(|src| (src.clone(), sc.spawn(move || remote(src, q)))).collect();
        // each environment's repos, with its distro's popularity numbers where there are any
        let l: Vec<_> = envs
            .iter()
            .map(|c| (c.name.clone(), sc.spawn(move || c.search_pkgs(q).map(|v| (v, distro_pop(c.backend()).map(|t| (t, c.is_pacman())))))))
            .collect();
        for (src, h) in r {
            match h.join().unwrap_or_else(|_| Err("panicked".into())) {
                Ok(v) => hits.extend(v),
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
                    Hit { pop: p, ..hit(&env, n, ver, d) }
                })),
                Err(e) => warn.push(format!("{env}: {e}")),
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
    println!("{}", ui::dim("add one: grabbit add SOURCE:NAME (e.g. grabbit add npm:prettier)"));
}

/// Insert `name` into `section` of packages.yaml's text, keeping comments and layout.
/// Sources get `  key: id` (or `  key:`); environments get `    name:` under `packages:`.
pub fn add_to_yaml(text: &str, section: &str, name: &str, is_env: bool) -> Res<String> {
    let entry = match is_env {
        true => format!("    {name}:"),
        false => {
            let key = name.rsplit('/').next().unwrap_or(name).to_lowercase();
            if key == name { format!("  {key}:") } else { format!("  {key}: \"{name}\"") }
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
pub fn add_keyed_to_yaml(text: &str, section: &str, key: &str, id: &str) -> Res<String> {
    insert_entry(text, section, &format!("  {key}: {id}"), false)
}

/// PEP 503: case and runs of `-_.` don't matter in a Python package name.
pub fn py_norm(n: &str) -> String {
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

/// Append `name` to the first `libs:` list under `pypi:`, as text, keeping comments: before
/// the `]` of a `[...]` list (which may span lines), or as a `- name` line in a block list.
pub fn add_lib_to_yaml(text: &str, name: &str) -> Res<String> {
    let none = || "no libs: list under pypi: (add one first, e.g. python: { libs: [requests] })".to_string();
    let lines: Vec<&str> = text.lines().collect();
    let head = lines.iter().position(|l| l.trim_end() == "pypi:" || l.starts_with("pypi: ") || l.starts_with("pypi:#")).ok_or_else(none)?;
    let end = (head + 1..lines.len()).find(|&i| !lines[i].is_empty() && !lines[i].starts_with([' ', '#'])).unwrap_or(lines.len());
    let at = (head + 1..end).find(|&i| lines[i].trim_start().starts_with("libs:")).ok_or_else(none)?;
    // the code part of a line: up to a comment
    let code = |l: &str| l.find(" #").or(l.trim_start().starts_with('#').then_some(0)).map_or(l.to_string(), |c| l[..c].to_string());
    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    let after = code(lines[at]).split_once("libs:").map(|(_, r)| r.trim().to_string()).unwrap_or_default();
    if after.starts_with('[') || (after.is_empty() && (at + 1..end).find(|&i| !code(lines[i]).trim().is_empty()).is_some_and(|i| code(lines[i]).trim().starts_with('['))) {
        let close = (at..end).find(|&i| code(lines[i]).contains(']')).ok_or("libs: list has no closing ]")?;
        let c = code(lines[close]).rfind(']').unwrap();
        let before = code(lines[close])[..c].trim_end().to_string();
        let sep = if before.trim_end().ends_with('[') { "" } else { ", " };
        out[close] = format!("{before}{sep}{name}{}", &lines[close][c..]);
        return Ok(out.join("\n") + "\n");
    }
    if !after.is_empty() {
        return Err("libs: is not a list".into());
    }
    // block list: after its last `- ` line, at the same indent
    let items: Vec<usize> = (at + 1..end).filter(|&i| code(lines[i]).trim_start().starts_with("- ")).collect();
    let last = *items.last().ok_or("libs: list is empty")?;
    let indent = &lines[last][..lines[last].len() - lines[last].trim_start().len()];
    out.insert(last + 1, format!("{indent}- {name}"));
    Ok(out.join("\n") + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_names_before_descriptions() {
        assert_eq!(score("nmap", "nmap", ""), 0);
        assert_eq!(score("nmap", "aur/nmap-git", ""), 1);
        assert_eq!(score("map", "nmap", ""), 2);
        assert_eq!(score("claude", "@anthropic-ai/claude-code", ""), 1);
        assert_eq!(score("scanner", "nmap", "Network scanner"), 3);
        assert!(valid_query("nmap").is_ok() && valid_query("a b").is_err() && valid_query("$(x)").is_err());
        let src = ["npm".to_string(), "aur".into(), "kali".into()];
        assert_eq!(parse_query("aur:claude", &src), Ok((Some("aur"), "claude")));
        assert_eq!(parse_query("nmap", &src), Ok((None, "nmap")));
        assert!(parse_query("foo:x", &src).is_err() && parse_query("npm:", &src).is_err());
    }

    #[test]
    fn adds_into_sections() {
        let y = "pypi:\n  vibe: mistral-vibe\n  # tools\n  qmlls:\n    src: x\n\nfeed:\n  k: x\n\narch:\n  image: a\n  packages:\n    jq:\n    # gui\n    firefox:\n  keep: 3\n";
        let a = add_to_yaml(y, "pypi", "rich", false).unwrap();
        assert!(a.contains("    src: x\n  rich:\n\nfeed:"), "{a}");
        let b = add_to_yaml(y, "arch", "aur/termius", true).unwrap();
        assert!(b.contains("    firefox:\n    aur/termius:\n  keep: 3"), "{b}");
        let c = add_to_yaml(y, "npm", "@google/gemini-cli", false).unwrap();
        assert!(c.ends_with("npm:\n  gemini-cli: \"@google/gemini-cli\"\n"), "{c}");
        let d = add_keyed_to_yaml("github:\n  codex: openai/codex\n\nappimage:\n  x: a/x\n", "appimage", "qownnotes", "pbek/QOwnNotes").unwrap();
        assert!(d.ends_with("appimage:\n  x: a/x\n  qownnotes: pbek/QOwnNotes\n"), "{d}");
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
        assert!(add_lib_to_yaml("pypi:\n  vibe: x\nfeed:\n  libs: [a]\n", "b").is_err());
        assert_eq!(py_norm("Py_YAML..x"), "py-yaml-x");
    }
}
