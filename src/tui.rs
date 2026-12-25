//! `grabbit search` with no query: a picker that searches every source as you type.
//! Enter leaves it and runs `grabbit add` on the row.

use crate::search::{self, Hit};
use crate::{Res, env_pkg, ui};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Alignment, Constraint, Layout, Position};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Cell, HighlightSpacing, Paragraph, Row, Table, TableState};
use ratatui::{DefaultTerminal, Frame};
use std::collections::BTreeSet;
use std::io::IsTerminal;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(200);
const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// Catppuccin Mocha
const TEXT: Color = Color::Rgb(0xcd, 0xd6, 0xf4);
const SUB: Color = Color::Rgb(0xa6, 0xad, 0xc8);
const OVERLAY0: Color = Color::Rgb(0x6c, 0x70, 0x86);
const OVERLAY1: Color = Color::Rgb(0x7f, 0x84, 0x9c);
const SURFACE0: Color = Color::Rgb(0x31, 0x32, 0x44);
const SURFACE1: Color = Color::Rgb(0x45, 0x47, 0x5a);
const MAUVE: Color = Color::Rgb(0xcb, 0xa6, 0xf7);
const RED: Color = Color::Rgb(0xf3, 0x8b, 0xa8);
const PEACH: Color = Color::Rgb(0xfa, 0xb3, 0x87);
const YELLOW: Color = Color::Rgb(0xf9, 0xe2, 0xaf);
const GREEN: Color = Color::Rgb(0xa6, 0xe3, 0xa1);
const TEAL: Color = Color::Rgb(0x94, 0xe2, 0xd5);
const BLUE: Color = Color::Rgb(0x89, 0xb4, 0xfa);
const SKY: Color = Color::Rgb(0x89, 0xdc, 0xeb);
const LAVENDER: Color = Color::Rgb(0xb4, 0xbe, 0xfe);
const PINK: Color = Color::Rgb(0xf5, 0xc2, 0xe7);

fn fg(c: Color) -> Style {
    Style::new().fg(c)
}

fn source_color(h: &Hit) -> Color {
    match h.source.as_str() {
        _ if h.name.starts_with("aur/") => YELLOW,
        "npm" => RED,
        "cargo" => PEACH,
        "pypi" => BLUE,
        "appimage" => SKY,
        "flathub" => PINK,
        // environments: a fixed colour per name
        env => [MAUVE, TEAL, LAVENDER, GREEN][env.bytes().map(usize::from).sum::<usize>() % 4],
    }
}

/// Cut to `w` columns with an ellipsis.
fn fit(s: &str, w: usize) -> String {
    match s.chars().count() > w {
        true => s.chars().take(w.saturating_sub(1)).collect::<String>() + "…",
        false => s.to_string(),
    }
}

/// The name with the query's first match picked out.
fn name_line(name: &str, q: &str) -> Line<'static> {
    let at = name.to_lowercase().find(&q.to_lowercase()).filter(|&i| name.is_char_boundary(i) && name.is_char_boundary(i + q.len()));
    match at {
        Some(i) if !q.is_empty() => Line::from(vec![
            Span::styled(name[..i].to_string(), fg(TEXT)),
            Span::styled(name[i..i + q.len()].to_string(), fg(MAUVE).add_modifier(Modifier::BOLD)),
            Span::styled(name[i + q.len()..].to_string(), fg(TEXT)),
        ]),
        _ => Line::styled(name.to_string(), fg(TEXT)),
    }
}

enum Act {
    Stay,
    Quit,
    Add(String),
}

struct State<'l> {
    query: String,
    /// where in it you type: a byte offset (every character it takes is ASCII)
    cur: usize,
    /// the query the hits on screen answer
    shown_q: String,
    hits: Vec<Hit>,
    warn: Vec<String>,
    table: TableState,
    /// the last search started, and the one on screen
    seq: u64,
    shown: u64,
    /// an edit not yet searched
    edited: Option<Instant>,
    note: String,
    listed: &'l BTreeSet<String>,
    started: Instant,
    sources: Vec<String>,
}

impl State<'_> {
    fn busy(&self) -> bool {
        self.edited.is_some() || self.shown != self.seq
    }

    fn edit(&mut self) {
        self.edited = Some(Instant::now());
        self.note.clear();
    }

    fn step(&mut self, by: isize) {
        if self.hits.is_empty() {
            return;
        }
        let i = self.table.selected().unwrap_or(0) as isize + by;
        self.table.select(Some(i.clamp(0, self.hits.len() as isize - 1) as usize));
    }

    fn key(&mut self, k: KeyEvent) -> Act {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc => return Act::Quit,
            KeyCode::Char('c') if ctrl => return Act::Quit,
            KeyCode::Enter if self.busy() => {}
            KeyCode::Char('l') if ctrl && self.busy() => {}
            KeyCode::Enter => match self.table.selected().and_then(|i| self.hits.get(i)) {
                Some(h) if self.listed.contains(&h.key()) => self.note = search::listed_note(&h.source, &h.name, h.at.as_deref(), self.listed),
                Some(h) => return Act::Add(h.spec()),
                None => {}
            },
            KeyCode::Char('l') if ctrl => match self.table.selected().and_then(|i| self.hits.get(i)) {
                Some(h) if h.source != "pypi" => self.note = "^l adds PyPI rows only (as a lib)".into(),
                Some(h) if self.listed.contains(&h.key()) => self.note = format!("{} is already in packages.yaml", h.name),
                // a lib is pinned to the one version on the row
                Some(h) if h.at.is_some() => return Act::Add(format!("lib:{}@{}", h.name, h.version)),
                Some(h) => return Act::Add(format!("lib:{}", h.name)),
                None => {}
            },
            KeyCode::Up | KeyCode::BackTab => self.step(-1),
            KeyCode::Down | KeyCode::Tab => self.step(1),
            KeyCode::Char('p' | 'k') if ctrl => self.step(-1),
            KeyCode::Char('n' | 'j') if ctrl => self.step(1),
            KeyCode::PageUp => self.step(-10),
            KeyCode::PageDown => self.step(10),
            KeyCode::Char('u') if ctrl => {
                self.query.clear();
                self.cur = 0;
                self.edit();
            }
            KeyCode::Char('w') if ctrl => {
                let keep = self.query[..self.cur].trim_end_matches(|c: char| !"._+-@".contains(c)).trim_end_matches(|c: char| "._+-@".contains(c)).len();
                self.query.replace_range(keep..self.cur, "");
                self.cur = keep;
                self.edit();
            }
            KeyCode::Left => self.cur = self.cur.saturating_sub(1),
            KeyCode::Right => self.cur = (self.cur + 1).min(self.query.len()),
            KeyCode::Home => self.cur = 0,
            KeyCode::End => self.cur = self.query.len(),
            KeyCode::Char('a') if ctrl => self.cur = 0,
            KeyCode::Char('e') if ctrl => self.cur = self.query.len(),
            KeyCode::Backspace if self.cur > 0 => {
                self.cur -= 1;
                self.query.remove(self.cur);
                self.edit();
            }
            KeyCode::Delete if self.cur < self.query.len() => {
                self.query.remove(self.cur);
                self.edit();
            }
            // ^s: the next source filter, as a SOURCE: prefix
            KeyCode::Char('s') if ctrl => {
                let (cur, rest) = search::split_source(&self.query);
                // the cursor stays where it is in the name
                let right = rest.len().min(self.query.len() - self.cur);
                let at = cur.and_then(|c| self.sources.iter().position(|s| s == c));
                self.query = match at.map_or(0, |i| i + 1) {
                    i if i < self.sources.len() => format!("{}:{rest}", self.sources[i]),
                    _ => rest.to_string(),
                };
                self.cur = self.query.len() - right;
                self.edit();
            }
            KeyCode::Char(c) if !ctrl && self.query.len() < 128 && (c.is_ascii_alphanumeric() || "._+-:@~".contains(c)) => {
                self.query.insert(self.cur, c);
                self.cur += 1;
                self.edit();
            }
            _ => {}
        }
        Act::Stay
    }

    fn draw(&mut self, f: &mut Frame) {
        let [top, rule, body, foot] = Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Fill(1), Constraint::Length(1)]).areas(f.area());

        let prompt = Line::from(vec![Span::styled(" grabbit ", fg(MAUVE).add_modifier(Modifier::BOLD)), Span::styled("❯ ", fg(OVERLAY1)), Span::styled(self.query.clone(), fg(TEXT).add_modifier(Modifier::BOLD))]);
        f.render_widget(Paragraph::new(prompt), top);
        f.set_cursor_position(Position::new(top.x + 11 + self.cur as u16, top.y));
        let state = match self.busy() && !self.query.is_empty() {
            true => Span::styled(format!("{} searching ", SPIN[(self.started.elapsed().as_millis() / 80) as usize % SPIN.len()]), fg(PEACH)),
            false if self.query.is_empty() => Span::raw(""),
            false => Span::styled(format!("{} hits ", self.hits.len()), fg(OVERLAY1)),
        };
        f.render_widget(Paragraph::new(Line::from(state)).alignment(Alignment::Right), top);
        f.render_widget(Paragraph::new("─".repeat(rule.width as usize)).style(fg(SURFACE1)), rule);

        let row = self.table.selected().and_then(|i| self.hits.get(i));
        let pypi = row.is_some_and(|h| h.source == "pypi");
        let add = match row {
            Some(h @ Hit { at: Some(v), .. }) => format!("add, {} at {v}  ", if h.is_env() { "pinned" } else { "held" }),
            Some(_) if search::parse_query(&self.query, &self.sources).is_ok_and(|(_, _, want)| want.is_some()) => "add (can't be pinned: follows its repo)  ".into(),
            _ => "add  ".into(),
        };
        let keys = Line::from(vec![
            Span::styled(" ↑↓ ", fg(MAUVE)),
            Span::styled("move  ", fg(OVERLAY0)),
            Span::styled("⏎ ", fg(MAUVE)),
            Span::styled(add, fg(OVERLAY0)),
            Span::styled(if pypi { "^l " } else { "" }, fg(MAUVE)),
            Span::styled(if pypi { "add as lib  " } else { "" }, fg(OVERLAY0)),
            Span::styled("^s ", fg(MAUVE)),
            Span::styled("source  ", fg(OVERLAY0)),
            Span::styled("^u ", fg(MAUVE)),
            Span::styled("clear  ", fg(OVERLAY0)),
            Span::styled("esc ", fg(MAUVE)),
            Span::styled("quit", fg(OVERLAY0)),
        ]);
        f.render_widget(Paragraph::new(keys), foot);
        let note = match (self.note.is_empty(), self.warn.is_empty()) {
            (false, _) => Span::styled(format!("{} ", self.note), fg(YELLOW)),
            (true, false) => Span::styled(format!("⚠ {} ", self.warn.join(" · ")), fg(PEACH)),
            (true, true) => Span::raw(""),
        };
        f.render_widget(Paragraph::new(Line::from(note)).alignment(Alignment::Right), foot);

        if self.query.is_empty() || (self.hits.is_empty() && !self.busy()) {
            // a bad query (unknown SOURCE:) says why, not just "no matches"
            let (msg, color) = match (self.query.is_empty(), self.warn.first()) {
                (true, _) => ("type a package name (npm, crates.io, PyPI exact name, AppImageHub, the AUR, every environment); SOURCE:name or ^s for one source".to_string(), OVERLAY0),
                (false, Some(w)) if w.starts_with("unknown source") || w.starts_with("search for") => (w.clone(), PEACH),
                _ => ("no matches".to_string(), OVERLAY0),
            };
            let mut lines = vec![Line::styled(msg, fg(color))];
            if self.query.is_empty() {
                lines.push(Line::styled("name@1.1.1 looks only for that version (name@1.1: the newest 1.1.x)", fg(OVERLAY0)));
            }
            f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), body.inner(ratatui::layout::Margin::new(0, 1)));
            return;
        }

        let w_src = self.hits.iter().map(|h| h.label().len()).max().unwrap_or(0).max(6);
        let w_name = self.hits.iter().map(|h| h.bare().chars().count()).max().unwrap_or(0).clamp(4, 34);
        let w_ver = self.hits.iter().map(|h| h.version.chars().count()).max().unwrap_or(0).clamp(7, 16);
        let head = Row::new(["", "SOURCE", "NAME", "VERSION", "POP", "DESCRIPTION"]).style(fg(OVERLAY1).add_modifier(Modifier::BOLD));
        let rows = self.hits.iter().map(|h| {
            let listed = self.listed.contains(&h.key());
            let pop = match h.pop {
                Some(_) => Span::styled(search::bar(h.pop), fg(TEAL)),
                None => Span::styled(search::bar(None), fg(SURFACE1)),
            };
            Row::new([
                Cell::from(Span::styled(if listed { "✓" } else { "" }, fg(GREEN))),
                Cell::from(Span::styled(h.label(), fg(source_color(h)))),
                Cell::from(name_line(&fit(h.bare(), w_name), &self.shown_q)),
                Cell::from(Span::styled(fit(&h.version, w_ver), fg(SUB))),
                Cell::from(pop),
                Cell::from(Span::styled(h.desc.clone(), fg(if listed { GREEN } else { OVERLAY1 }))),
            ])
        });
        let widths = [Constraint::Length(1), Constraint::Length(w_src as u16), Constraint::Length(w_name as u16), Constraint::Length(w_ver as u16), Constraint::Length(5), Constraint::Fill(1)];
        let table = Table::new(rows, widths)
            .header(head)
            .column_spacing(2)
            .row_highlight_style(Style::new().bg(SURFACE0))
            .highlight_symbol(Span::styled("▌", fg(MAUVE)))
            .highlight_spacing(HighlightSpacing::Always);
        f.render_stateful_widget(table, body, &mut self.table);
    }
}

pub fn run(envs: &[env_pkg::Ctx], listed: &BTreeSet<String>) -> Res<()> {
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        return Err("the picker needs a terminal; give a query: grabbit search QUERY".into());
    }
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    std::thread::scope(|sc| {
        let mut term = ratatui::init();
        let picked = ui_loop(&mut term, listed, search::sources(envs), |q, seq, tx: mpsc::Sender<_>| {
            sc.spawn(move || {
                let found = match search::parse_query(&q, &search::sources(envs)) {
                    Ok((only, q, want)) => {
                        let (hits, warn) = search::search(q, want, only, envs);
                        (seq, q.to_string(), hits, warn)
                    }
                    Err(e) => (seq, String::new(), vec![], vec![e]),
                };
                let _ = tx.send(found);
            });
        });
        ratatui::restore();
        // exit here, so a search still running (curl, up to 10 s) isn't waited for
        let code = match picked {
            Ok(None) => 0,
            Ok(Some(spec)) => Command::new(&me).args(["add", &spec]).status().map_or(1, |s| s.code().unwrap_or(1)),
            Err(e) => {
                eprintln!("{} {e}", ui::paint("1;31", "error:"));
                1
            }
        };
        std::process::exit(code)
    })
}

type Found = (u64, String, Vec<Hit>, Vec<String>);

fn ui_loop(term: &mut DefaultTerminal, listed: &BTreeSet<String>, sources: Vec<String>, spawn: impl Fn(String, u64, mpsc::Sender<Found>)) -> Res<Option<String>> {
    let (tx, rx) = mpsc::channel::<Found>();
    let mut st = State { query: String::new(), cur: 0, shown_q: String::new(), hits: vec![], warn: vec![], table: TableState::default(), seq: 0, shown: 0, edited: None, note: String::new(), listed, started: Instant::now(), sources };
    loop {
        term.draw(|f| st.draw(f)).map_err(|e| e.to_string())?;
        if st.edited.is_some_and(|t| t.elapsed() >= DEBOUNCE) {
            st.edited = None;
            st.seq += 1;
            match st.query.is_empty() {
                true => (st.hits, st.warn, st.shown) = (vec![], vec![], st.seq),
                false => spawn(st.query.clone(), st.seq, tx.clone()),
            }
        }
        while let Ok((seq, q, hits, warn)) = rx.try_recv() {
            if seq == st.seq {
                (st.shown, st.shown_q, st.hits, st.warn) = (seq, q, hits, warn);
                st.table.select((!st.hits.is_empty()).then_some(0));
            }
        }
        if event::poll(Duration::from_millis(40)).map_err(|e| e.to_string())?
            && let Event::Key(k) = event::read().map_err(|e| e.to_string())?
            && k.kind == KeyEventKind::Press
        {
            match st.key(k) {
                Act::Stay => {}
                Act::Quit => return Ok(None),
                Act::Add(spec) => return Ok(Some(spec)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_only_after_the_current_search_finishes() {
        let listed = BTreeSet::new();
        let mut table = TableState::default();
        table.select(Some(0));
        let mut state = State {
            query: "new".into(),
            cur: 3,
            shown_q: "old".into(),
            hits: vec![Hit { source: "pypi".into(), name: "old".into(), version: "1".into(), desc: String::new(), pop: None, at: None }],
            warn: vec![],
            table,
            seq: 1,
            shown: 1,
            edited: Some(Instant::now()),
            note: String::new(),
            listed: &listed,
            started: Instant::now(),
            sources: vec![],
        };
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let lib = KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL);
        assert!(matches!(state.key(enter), Act::Stay));
        assert!(matches!(state.key(lib), Act::Stay));
        state.edited = None;
        state.seq += 1;
        assert!(matches!(state.key(enter), Act::Stay));
        assert!(matches!(state.key(lib), Act::Stay));
        state.shown = state.seq;
        state.hits[0].name = "new".into();
        assert!(matches!(state.key(enter), Act::Add(spec) if spec == "pypi:new"));
        assert!(matches!(state.key(lib), Act::Add(spec) if spec == "lib:new"));
        // NAME@VERSION: held at what was typed; a lib pinned to the row's version
        (state.hits[0].version, state.hits[0].at) = ("1.1.4".into(), Some("1.1".into()));
        assert!(matches!(state.key(enter), Act::Add(spec) if spec == "pypi:new@1.1"));
        assert!(matches!(state.key(lib), Act::Add(spec) if spec == "lib:new@1.1.4"));
        // an environment's row: the exact version, as an entry names it
        (state.hits[0].source, state.hits[0].at) = ("kali".into(), Some("1:1.1.4-1".into()));
        assert!(matches!(state.key(enter), Act::Add(spec) if spec == "kali:new=1:1.1.4-1"));
        // the cursor: typing and deleting happen where it is, and moving it doesn't search
        let mut press = |k: KeyCode, m: KeyModifiers| {
            state.edited = None;
            state.key(KeyEvent::new(k, m));
            (state.query.clone(), state.cur, state.edited.is_some())
        };
        let (none, ctrl) = (KeyModifiers::NONE, KeyModifiers::CONTROL);
        assert_eq!(press(KeyCode::Left, none), ("new".into(), 2, false));
        assert_eq!(press(KeyCode::Char('x'), none), ("nexw".into(), 3, true));
        assert_eq!(press(KeyCode::Backspace, none), ("new".into(), 2, true));
        assert_eq!(press(KeyCode::Delete, none), ("ne".into(), 2, true));
        assert_eq!(press(KeyCode::Delete, none), ("ne".into(), 2, false));
        assert_eq!(press(KeyCode::Right, none), ("ne".into(), 2, false));
        assert_eq!(press(KeyCode::Home, none), ("ne".into(), 0, false));
        assert_eq!(press(KeyCode::Backspace, none), ("ne".into(), 0, false));
        assert_eq!(press(KeyCode::Left, none), ("ne".into(), 0, false));
        press(KeyCode::Char('a'), none);
        press(KeyCode::Char('-'), none);
        assert_eq!(press(KeyCode::Char('w'), ctrl), ("ane".into(), 1, true));
        assert_eq!(press(KeyCode::Char('e'), ctrl).1, 3);
    }
}
