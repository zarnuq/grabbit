//! Status output: colour on stderr when it is a terminal (NO_COLOR turns it off), and the
//! per-package lines sync and update print.

use std::fmt::Display;
use std::io::IsTerminal;
use std::sync::OnceLock;

fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    // Both streams: status goes to stderr, but check and list print to stdout.
    *ON.get_or_init(|| std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal() && std::io::stdout().is_terminal())
}

pub fn paint(code: &str, s: impl Display) -> String {
    match on() {
        true => format!("\x1b[{code}m{s}\x1b[0m"),
        false => s.to_string(),
    }
}

pub fn dim(s: impl Display) -> String {
    paint("2", s)
}
pub fn green(s: impl Display) -> String {
    paint("32", s)
}
pub fn yellow(s: impl Display) -> String {
    paint("33", s)
}
pub fn red(s: impl Display) -> String {
    paint("31", s)
}

/// `==> text`: a step.
pub fn step(s: impl Display) -> String {
    format!("{} {}", paint("1;34", "==>"), paint("1", s))
}

/// A group heading: a source kind or an environment, with a dim note after it.
pub fn section(name: &str, note: impl Display) -> String {
    format!("{} {} {}", paint("1;35", "::"), paint("1;35", name), dim(note))
}

/// What happened to one package. `Same` lines are dim, so changes stand out.
pub enum Change<'a> {
    Same(&'a str),
    New(&'a str),
    Up(&'a str, &'a str),
    Gone,
    Failed(&'a str),
    /// `hold: true` kept this version
    Held(&'a str),
}

pub fn pkg_line(name: &str, width: usize, c: Change) -> String {
    match c {
        Change::Same(v) => dim(format!("  ✓ {name:<width$} {v}")),
        Change::New(v) => format!("  {} {name:<width$} {}", green("+"), green(v)),
        Change::Up(a, b) => format!("  {} {name:<width$} {} → {}", yellow("↑"), dim(a), yellow(b)),
        Change::Gone => format!("  {} {}", red("-"), red(name)),
        Change::Failed(e) => format!("  {} {name:<width$} {}", red("✗"), red(e)),
        Change::Held(v) => format!("  {} {name:<width$} {v} {}", yellow("="), dim("(held)")),
    }
}

/// One source's or environment's lines. Unchanged ones are held back and shown only once
/// something in the group changes; a group with no changes ends as one `up to date` line.
pub struct Group {
    name: String,
    note: String,
    pub width: usize,
    held: Vec<String>,
    open: bool,
}

impl Group {
    pub fn new(name: &str, note: String, width: usize) -> Self {
        Group { name: name.into(), note, width, held: Vec::new(), open: false }
    }

    pub fn line(&mut self, line: String, changed: bool) {
        if !changed && !self.open {
            return self.held.push(line);
        }
        if !self.open {
            self.open = true;
            eprintln!("{}", section(&self.name, &self.note));
            self.held.drain(..).for_each(|l| eprintln!("{l}"));
        }
        eprintln!("{line}");
    }

    pub fn finish(self) {
        if !self.open {
            eprintln!("{} {}", section(&self.name, &self.note), green("✓ up to date"));
        }
    }
}

/// Terminal width for grids; 100 when there is no terminal to ask.
pub fn width() -> usize {
    std::fs::File::open("/dev/tty")
        .ok()
        .and_then(|tty| std::process::Command::new("stty").arg("size").stdin(tty).stderr(std::process::Stdio::null()).output().ok())
        .and_then(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().nth(1)?.parse().ok())
        .unwrap_or(100)
}

/// `name version` cells in as many dim columns as fit.
pub fn grid(cells: &[(String, String)]) -> Vec<String> {
    let (nw, vw) = cells.iter().fold((0, 0), |(n, v), (a, b)| (n.max(a.chars().count()), v.max(b.chars().count())));
    let cols = ((width().saturating_sub(2) + 4) / (nw + vw + 1 + 4)).max(1); // 4: the gap
    cells
        .chunks(cols)
        .map(|row| {
            let line: Vec<String> = row.iter().map(|(n, v)| format!("{n:<nw$} {}", dim(format!("{v:<vw$}")))).collect();
            format!("  {}", line.join("    "))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_fits_width_and_pads() {
        let cells: Vec<(String, String)> = (0..5).map(|i| (format!("p{i}"), "1.0".to_string())).collect();
        let rows = grid(&cells);
        assert!(!rows.is_empty() && rows.iter().all(|r| r.contains("p")));
        assert_eq!(rows.iter().map(|r| r.matches(" 1.0").count()).sum::<usize>(), 5);
    }
}
