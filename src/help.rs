//! `--help` in clap's layout: about, Usage, Commands, Arguments, Options. Written by hand to
//! keep clap out of the dependencies; `help_texts_render` checks every page builds.

use std::io::IsTerminal;

pub struct Cmd {
    pub name: &'static str,
    /// What follows the command name in its Usage line.
    usage: &'static str,
    about: &'static str,
    args: &'static [(&'static str, &'static str)],
    opts: &'static [(&'static str, &'static str)],
}

const HELP: (&str, &str) = ("-h, --help", "Print help");

const fn cmd(name: &'static str, usage: &'static str, about: &'static str) -> Cmd {
    Cmd { name, usage, about, args: &[], opts: &[HELP] }
}

pub const TOP: &[Cmd] = &[
    Cmd { opts: &[("--dry-run", "Preview sync using local state without downloads or writes"), HELP], ..cmd("sync", "[OPTIONS]", "Install what packages.yaml lists at the locked versions and remove the rest") },
    Cmd {
        args: &[("[PACKAGE]...", "Packages, environments or sources (feed, github, npm, toolchains, ...) to update [default: all]; a package in an environment rebuilds that environment")],
        ..cmd("update", "[PACKAGE]...", "Move packages to the newest upstream version, then sync")
    },
    Cmd { opts: &[("--notify", "Also send a desktop notification"), HELP], ..cmd("check", "[OPTIONS]", "List packages with a newer upstream version") },
    cmd("doctor", "", "Check local dependencies, the store, and environment setup"),
    Cmd { args: &[("<COMMAND>", "Command name to trace")], ..cmd("why", "<COMMAND>", "Show the active provider of a command and other available providers") },
    Cmd {
        args: &[("<NAME>", "An environment: a packages.yaml section that is not a source (github, npm, ...)")],
        ..cmd("env", "<NAME> <COMMAND>", "Manage a distro environment (Kali, Arch, ...) and its generations")
    },
    Cmd {
        args: &[("[QUERY]", "A package name or part of one; SOURCE:QUERY searches one source (npm, cargo, pypi, appimage, flathub, aur or an environment); NAME@VERSION finds only that version [default: open the picker]")],
        opts: &[("--plain", "Tab-separated SOURCE:NAME, version and description per line"), HELP],
        ..cmd("search", "[OPTIONS] [QUERY]", "Search npm, PyPI, crates.io, the AUR and every environment's repos")
    },
    Cmd { args: &[("<SOURCE:NAME>", "As grabbit search shows it, e.g. npm:prettier or arch:aur/termius; SOURCE:NAME@VERSION keeps it at that version (a hold, or in a Kali, Debian, Ubuntu or Alpine environment a pin); lib:NAME adds a Python library to the pypi libs list; appimage:OWNER/REPO adds a GitHub AppImage; flathub:APP.ID adds a Flathub app")], ..cmd("add", "<SOURCE:NAME>", "Add a package to packages.yaml, then sync") },
    Cmd {
        args: &[("<SOURCE:NAME>", "The section and id (npm:prettier, kali:nmap), or the packages.yaml key; lib:NAME removes a Python library from the libs list")],
        ..cmd("remove", "<SOURCE:NAME>", "Remove a package from packages.yaml, then sync")
    },
    cmd("list", "", "List packages.yaml's packages and their installed versions"),
    Cmd {
        args: &[("<NAME>", "A packages.yaml key, SOURCE:NAME, or an environment package (kali/nmap, or nmap)")],
        ..cmd("info", "<NAME>", "Show a package's source, hold, locked version, hash, store dir, commands and dest")
    },
    Cmd {
        args: &[("<SOURCE:NAME|KEY>", "A source and id (npm:prettier, github:sharkdp/fd), a toolchain (toolchains:node, go, python or uv) or a packages.yaml key")],
        opts: &[("--all", "List every version [default: the newest 20]"), HELP],
        ..cmd("versions", "[OPTIONS] <SOURCE:NAME|KEY>", "List a package's upstream versions, newest first")
    },
    Cmd {
        args: &[("<SOURCE:NAME>", "A github, gitlab, codeberg, forgejo, appimage, npm, pypi, cargo, go or gem package"), ("[ARG]...", "Arguments for the command (a leading -- is dropped)")],
        opts: &[("--cmd <NAME>", "The command to run when the package has several"), HELP],
        ..cmd("x", "[OPTIONS] <SOURCE:NAME> [ARG]...", "Run a package's command without adding it to packages.yaml")
    },
    cmd("history", "", "List saved generations of the plain packages' lock"),
    Cmd { args: &[("[N]", "Generation to go back to [default: the one before the newest]")], ..cmd("rollback", "[N]", "Put the plain packages back at a saved generation's versions, then sync") },
    cmd("help", "[COMMAND]...", "Print this message or the help of the given subcommand(s)"),
];

pub const ENV: &[Cmd] = &[
    Cmd { opts: &[("--force", "Pull the image again and replace generation 0"), HELP], ..cmd("init", "[OPTIONS]", "Bootstrap generation 0 from the image, then build") },
    Cmd { opts: &[("--force", "Pull the image again and replace generation 0"), HELP], ..cmd("bootstrap", "[OPTIONS]", "Just the image and its package indexes, for search: no packages needed") },
    Cmd {
        opts: &[("--incremental", "Build on the current generation instead of generation 0"), ("--if-changed", "Keep the result only if packages or config changed"), HELP],
        ..cmd("switch", "[OPTIONS]", "Build a generation from packages.yaml, run its testcmds, make it current")
    },
    Cmd {
        opts: &[("--incremental", "Build on the current generation instead of generation 0"), HELP],
        ..cmd("update", "[OPTIONS]", "Rebuild with the newest packages; keep it only if something changed")
    },
    Cmd { args: &[("[N]", "Generation to make current [default: the previous one]")], ..cmd("rollback", "[N]", "Go back to an earlier generation") },
    cmd("list", "", "List generations [aliases: ls]"),
    Cmd { args: &[("<COMMAND>...", "Command and arguments to pass to the selected environment")], ..cmd("run", "-- <COMMAND>...", "Run a command inside the current generation, including unexported commands") },
    Cmd {
        args: &[("[A]", "Older generation [default: the one before B]"), ("[B]", "Newer generation [default: current]")],
        ..cmd("diff", "[A] [B]", "Show config and package changes between two generations")
    },
    Cmd { args: &[("[KEEP]", "Generations to keep [default: keep: in packages.yaml]")], ..cmd("gc", "[KEEP]", "Delete old generations, their logs and unused downloads") },
    Cmd { args: &[("<PACKAGE>...", "Packages to resolve")], ..cmd("plan", "<PACKAGE>...", "Show what installing packages would pull in") },
    Cmd { args: &[("<CMD>", "Command name, or a path for apt")], ..cmd("search", "<CMD>", "Find which package provides a command") },
    cmd("help", "[COMMAND]", "Print this message or the help of the given subcommand"),
];

struct Style(bool);

impl Style {
    fn head(&self, s: &str) -> String {
        if self.0 { format!("\x1b[1;4m{s}\x1b[0m") } else { s.into() }
    }
    fn lit(&self, s: &str) -> String {
        if self.0 { format!("\x1b[1m{s}\x1b[0m") } else { s.into() }
    }
}

fn table(st: &Style, out: &mut String, title: &str, rows: &[(&str, &str)]) {
    if rows.is_empty() {
        return;
    }
    // Like clap, a long-only flag lines up with the long half of `-h, --help`.
    let rows: Vec<(String, &str)> = rows.iter().map(|&(a, b)| (if a.starts_with("--") { format!("    {a}") } else { a.into() }, b)).collect();
    let w = rows.iter().map(|(a, _)| a.chars().count()).max().unwrap_or(0);
    out.push_str(&format!("\n{}\n", st.head(&format!("{title}:"))));
    for (a, b) in &rows {
        let pad = " ".repeat(w - a.chars().count());
        out.push_str(&format!("  {}{pad}  {b}\n", st.lit(a)));
    }
}

/// One help page.
fn page(st: &Style, about: &str, usage: &str, cmds: &[Cmd], args: &[(&str, &str)], opts: &[(&str, &str)]) -> String {
    let mut out = format!("{about}\n\n{} {}\n", st.head("Usage:"), st.lit(usage));
    let rows: Vec<(&str, &str)> = cmds.iter().map(|c| (c.name, c.about)).collect();
    table(st, &mut out, "Commands", &rows);
    table(st, &mut out, "Arguments", args);
    table(st, &mut out, "Options", opts);
    out
}

/// The help for `path` (`[]`, `["update"]`, `["env"]`, `["env", "diff"]`), or None if no such
/// command. `stdout`: where it will be printed, which decides colour.
pub fn render(path: &[&str], stdout: bool) -> Option<String> {
    let tty = if stdout { std::io::stdout().is_terminal() } else { std::io::stderr().is_terminal() };
    let st = Style(tty && std::env::var_os("NO_COLOR").is_none());
    let find = |cmds: &'static [Cmd], n: &str| cmds.iter().find(|c| c.name == n || (c.name == "list" && n == "ls"));
    let usage = |pre: &str, c: &Cmd| format!("{pre} {} {}", c.name, c.usage).trim_end().to_string();
    Some(match path {
        [] => page(
            &st,
            "Declarative user-level package manager for tools that live outside your distro",
            "grabbit [OPTIONS] <COMMAND>",
            TOP,
            &[],
            &[HELP, ("-V, --version", "Print version")],
        ),
        ["env"] => {
            let c = find(TOP, "env")?;
            page(&st, c.about, "grabbit env <NAME> <COMMAND>", ENV, c.args, c.opts)
        }
        ["env", sub] => {
            let c = find(ENV, sub)?;
            page(&st, c.about, &usage("grabbit env <NAME>", c), &[], c.args, c.opts)
        }
        [top] => {
            let c = find(TOP, top)?;
            page(&st, c.about, &usage("grabbit", c), &[], c.args, c.opts)
        }
        _ => return None,
    })
}

/// clap's message for a bad command line.
pub fn error(msg: &str, usage: &str) -> String {
    format!("{} {}", crate::ui::paint("1;31", "error:"), usage_error(msg, usage))
}

/// The body of `error`, for a command that returns it as its Err (main adds `error:`).
pub fn usage_error(msg: &str, usage: &str) -> String {
    format!("{msg}\n\n{} {usage}\n\nFor more information, try '--help'.", crate::ui::paint("1;4", "Usage:"))
}

/// The Usage line of `env <NAME> <sub>`.
pub fn env_usage(sub: &str) -> String {
    let sub = if sub == "ls" { "list" } else { sub };
    ENV.iter().find(|c| c.name == sub).map_or("grabbit env <NAME> <COMMAND>".into(), |c| format!("grabbit env <NAME> {} {}", c.name, c.usage).trim_end().into())
}

/// `grabbit env`'s page, with this machine's environments as NAME's possible values.
pub fn env_page(names: &[&str], stdout: bool) -> String {
    let text = render(&["env"], stdout).unwrap_or_default();
    let values = format!(" [possible values: {}]", names.join(", "));
    text.replacen("cargo and feed\n", &format!("cargo and feed{values}\n"), 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_texts_render() {
        assert!(render(&[], true).unwrap().contains("Commands:"));
        for c in TOP {
            assert!(render(&[c.name], true).is_some(), "{}", c.name);
        }
        for c in ENV {
            assert!(render(&["env", c.name], true).unwrap().contains("grabbit env <NAME>"), "{}", c.name);
        }
        assert!(render(&["nope"], true).is_none());
    }
}
