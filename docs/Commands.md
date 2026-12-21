```
grabbit sync                  install what packages.yaml lists, at the locked versions; remove the rest
grabbit update [PACKAGE]...   move to the newest upstream versions, then sync (an environment name rebuilds it)
grabbit check [--notify]      list packages with a newer upstream version
grabbit search [QUERY]        search every source; no query opens the picker
grabbit add SOURCE:NAME       add a package to packages.yaml (keeps comments), then sync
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
| `diff [A] [B]` | Config and package changes between two generations |
| `gc [KEEP]` | Delete old generations, their logs and unused downloads |
| `plan PACKAGE...` | Show what installing packages would pull in |
| `search CMD` | Find which package provides a command |

## Output

`sync` and `update` list every package by source and environment, with its version and what changed (`↑ sops v3.12.0 → v3.13.3`). Colour is off when stderr isn't a terminal or `NO_COLOR` is set.

## Checking for updates on a timer

`grabbit check --notify` sends a desktop notification listing available updates. Run it from cron or a user service; it changes nothing.
