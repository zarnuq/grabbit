```
grabbit sync                  install what packages.yaml lists, at the locked versions; remove the rest
grabbit sync --dry-run        preview sync using the manifest, lock, and local store
grabbit update [PACKAGE]...   move to the newest upstream versions, then sync (an environment name rebuilds it; a source name like feed or github, or toolchains, updates all its packages)
grabbit check [--notify]      list packages with a newer upstream version
grabbit doctor                check local dependencies, links, staging paths, and environment setup
grabbit why COMMAND           show which package or environment provides a command
grabbit search [QUERY]        search every source; no query opens the picker; NAME@VERSION finds one version
grabbit add SOURCE:NAME       add a package to packages.yaml (keeps comments), then sync; SOURCE:NAME@VERSION keeps it there
grabbit remove SOURCE:NAME    remove a package from packages.yaml (keeps comments), then sync
grabbit list                  list packages.yaml's packages, their sources and installed versions
grabbit info NAME             one package's source, hold, locked version, hash, store dir, commands and dest
grabbit versions SPEC [--all] a package's upstream versions, newest first (SOURCE:NAME or a packages.yaml key)
grabbit x SOURCE:NAME [ARG]...  run a package's command without adding it to packages.yaml
grabbit history               saved generations of the plain packages' lock
grabbit rollback [N]          put the plain packages back at generation N's versions (default: the previous)
grabbit env NAME COMMAND      manage an environment (below)
grabbit help [COMMAND]
```

## grabbit env NAME …

| Command | Does |
|---|---|
| `init [--force]` | Pull the image as generation 0, then build. `--force` pulls it again |
| `bootstrap [--force]` | Just the image and its package indexes, so search works with no packages |
| `switch [--incremental] [--if-changed]` | Build a generation from packages.yaml, run its testcmds, make it current |
| `update [--incremental]` | Rebuild with the newest packages; keep it only if something changed |
| `rollback [N]` | Go back to generation N, or the previous one |
| `list` (`ls`) | List generations |
| `run -- COMMAND [ARG]...` | Run a command inside the current generation and return its exit status |
| `diff [A] [B]` | Config and package changes between two generations |
| `gc [KEEP]` | Delete old generations, their logs and unused downloads. One a program still runs from stays |
| `plan PACKAGE...` | Show what installing packages would pull in |
| `search CMD` | Find which package provides a command |

## Output

`sync` and `update` resolve and download packages in parallel (up to 8 at a time; cargo and flathub installs one at a time), then link them in order. They list every package by source and environment, a removed one (`- NAME`) under the section it was in,, with its version and what changed (`↑ sops v3.12.0 → v3.13.3`). `update` leaves a package with `hold: true` where it is and shows it as `= NAME VERSION (held)`; to move it, drop the hold. An environment build first lists the packages.yaml packages it adds (`+`) and drops (`-`) against the current generation. While it builds, one line counts the packages being installed (`installing 120/412 firefox`), and the build ends with one total for all its package manager runs (`downloaded 57.6 MiB, unpacked 6.2 GiB`) in place of each run's size lines; the full output is in its log. Colour and that line are off when stderr isn't a terminal, and colour also when `NO_COLOR` is set.

`sync --dry-run` previews local installs, removals, link changes, and environment builds or switches without contacting sources or writing the store. A package that needs resolution shows its version as pending, and new exports are known once its artifact is available.

`list` prints one table: Package, Version (locked, or the environment's current generation's; `missing` when not installed), Source (`SOURCE:ID`, or the environment and its generation) and Requested (`latest`, `held`, the hold's prefix, an environment entry's [pin](Environments.md), or `automatic` for a [toolchain](Toolchains.md) grabbit fetched for its own installs). `list` and `info` read packages.yaml, the lock and the store; they fetch nothing. `info` takes the packages.yaml key, `SOURCE:ID`, or an environment package (`kali/nmap`, or `nmap` when one environment lists it).

`remove` takes `SOURCE:ID` (the section and the id `list` shows, like `npm:prettier` or `kali:nmap`), `SECTION:KEY`, the packages.yaml key alone (a pinned `nmap=7.95-1` also by its name), or `lib:NAME` for a library in the `libs` list. It deletes the entry with every line under it and keeps everything else as written. A package a [module](Modules.md) adds can't be removed this way: set `module: none`. Removing the last library of a `libs` list is refused; remove the whole entry.

`doctor` reports actionable local problems and exits nonzero if any check fails. That includes installed programs your system can no longer start (see [Missing libraries](Installation.md#missing-libraries)); a `warning` line, for a part of a package, doesn't change the exit status. It does not fetch package metadata or repair files. `why COMMAND` traces the installed profile link, shows other installed providers, and reports the first executable found on your current `PATH`.

## History and rollback

Each `sync`, `update` or `rollback` that changes `grabbit.lock` saves a copy of it as the next generation in `<store>/.history` (only the last one is kept unless [`options: keep:`](Configuration.md) says more). `grabbit history` lists them with their dates and what each changed (`↑ fd v10.1.0 → v10.5.2`), and marks the one that matches the lock now. The first sync after upgrading saves the lock it starts from too, so that sync can already be rolled back. Old versions a saved generation names stay in the store while the package is listed, so `grabbit rollback` relinks them without downloading anything; each kept generation costs disk for the versions only it names.

By default there is therefore nothing to roll back to: set `options: { keep: 2 }` or more first.

`grabbit rollback [N]` puts every plain package back at generation N's version (default: the one before the newest), then syncs, which saves a new generation, so a rollback can itself be rolled back. It follows packages.yaml as it is now: a package added since stays as it is, one removed since stays removed, and one whose entry changed since (another `asset`, `build` or `src`) or whose hold excludes the old version resolves again, with a warning. Environments have their own generations: use `grabbit env NAME rollback`.

## Running a package once

`grabbit x SOURCE:NAME [ARG]...` installs a package and runs its command with the arguments, without touching packages.yaml, the lock or the profile: `grabbit x github:sharkdp/fd --version`, `grabbit x npm:cowsay hello`. Everything after the package goes to the command (a leading `--` is dropped). It works for github, gitlab, codeberg, forgejo, appimage, npm, pypi, cargo, go and gem packages. The command is the one named after the repo or package (`fd`, `cowsay`, `goimports`), or the only one it has; `--cmd NAME` picks another (`grabbit x --cmd cowthink npm:cowsay hmm`).

These installs live in `<store>/.x` with their own lock. A run resolves the newest version at most once a day; offline, it runs what an earlier run installed. An npm, pypi or go package uses the [toolchains](Toolchains.md) your packages.yaml entries already have, or fetches its own. `sync` deletes whatever no run has used for 30 days, and a version an older run used once the newer one has been in place for a day (a command started from it may still be running before then).

## Listing versions

`grabbit versions SPEC` lists upstream versions newest first, the same lists a [hold prefix](Configuration.md) picks from: a forge's releases (no drafts or pre-releases), or a registry's versions (no yanked ones). SPEC is SOURCE:NAME (`npm:prettier`, `github:sharkdp/fd`, `go:golang.org/x/tools/cmd/goimports`) or a packages.yaml key; `toolchains:node` (`go`, `python`, `uv`) lists a [toolchain](Toolchains.md)'s. The locked version is marked `(locked)`, and under a prefix hold the versions it takes are marked `(in hold)`. It shows the newest 20 and leaves out registry pre-releases (versions with letters); `--all` lists everything. Flathub and feeds publish only their current version.

## Checking for updates on a timer

`grabbit check --notify` sends a desktop notification listing available updates. Run it from cron or a user service; it changes nothing. Held packages (`hold: true`) are shown with their newest version but left out of the notification.
