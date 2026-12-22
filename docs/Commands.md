```
grabbit sync                  install what packages.yaml lists, at the locked versions; remove the rest
grabbit sync --dry-run        preview sync using the manifest, lock, and local store
grabbit update [PACKAGE]...   move to the newest upstream versions, then sync (an environment name rebuilds it)
grabbit check [--notify]      list packages with a newer upstream version
grabbit doctor                check local dependencies, links, staging paths, and environment setup
grabbit why COMMAND           show which package or environment provides a command
grabbit search [QUERY]        search every source; no query opens the picker
grabbit add SOURCE:NAME       add a package to packages.yaml (keeps comments), then sync
grabbit remove SOURCE:NAME    remove a package from packages.yaml (keeps comments), then sync
grabbit list                  list packages.yaml's packages, their sources and installed versions
grabbit info NAME             one package's source, hold, locked version, hash, store dir, commands and dest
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
| `gc [KEEP]` | Delete old generations, their logs and unused downloads |
| `plan PACKAGE...` | Show what installing packages would pull in |
| `search CMD` | Find which package provides a command |

## Output

`sync` and `update` list every package by source and environment, with its version and what changed (`↑ sops v3.12.0 → v3.13.3`). `update` leaves a package with `hold: true` where it is and shows it as `= NAME VERSION (held)`; to move it, drop the hold. Colour is off when stderr isn't a terminal or `NO_COLOR` is set.

`sync --dry-run` previews local installs, removals, link changes, and environment builds or switches without contacting sources or writing the store. A package that needs resolution shows its version as pending, and new exports are known once its artifact is available.

`list` and `info` read packages.yaml, the lock and the store; they fetch nothing. `info` takes the packages.yaml key, `SOURCE:ID`, or an environment package (`kali/nmap`, or `nmap` when one environment lists it).

`remove` takes `SOURCE:ID` (the section and the id `list` shows, like `npm:prettier` or `kali:nmap`), `SECTION:KEY`, the packages.yaml key alone, or `lib:NAME` for a library in the `libs` list. It deletes the entry with every line under it and keeps everything else as written. A package a [module](Modules.md) adds can't be removed this way: set `module: none`. Removing the last library of a `libs` list is refused; remove the whole entry.

`doctor` reports actionable local problems and exits nonzero if any check fails. It does not fetch package metadata or repair files. `why COMMAND` traces the installed profile link, shows other installed providers, and reports the first executable found on your current `PATH`.

## Checking for updates on a timer

`grabbit check --notify` sends a desktop notification listing available updates. Run it from cron or a user service; it changes nothing. Held packages (`hold: true`) are shown with their newest version but left out of the notification.
