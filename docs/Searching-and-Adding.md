## The picker

`grabbit search` with no query opens a full-screen picker that searches as you type.

| Key | Does |
|---|---|
| typing | search (200 ms after you stop) |
| ↑ ↓, Tab, `^n` `^p`, `^j` `^k`, PgUp PgDn | move |
| Enter | `grabbit add` the selected row, then sync |
| `^l` | on a PyPI row: add it as a library (`grabbit add lib:NAME`) |
| `^s` | cycle the source prefix (`npm:`, `cargo:`, `pypi:`, `appimage:`, `flathub:`, `aur:`, each environment) |
| `^u`, `^w` | clear the line, delete a word |
| Esc, `^c` | quit |

Enter and `^l` wait for results from the current query.

## A specific version: `NAME@VERSION`

`prettier@1.1.1`, in the picker or on the command line, shows only packages with that version, and only name matches. The version is a prefix, as in a [hold](Configuration.md): `prettier@3.9` finds the newest 3.9.x. Pre-releases need their letters typed (`4.0.0-beta`).

| Source | Versions checked | Adding the row |
|---|---|---|
| npm, crates.io, PyPI | every published one | writes `hold: "VERSION"` as you typed it |
| AppImageHub | those of the last 100 GitHub releases that have an AppImage, for the 5 best matches | same |
| environments, the AUR | only the one the repo has now | adds the package without a hold: it follows its repo |
| Flathub | none, it keeps only the current build | not searched |

`^l` on a PyPI row pins the library to the version shown (`requests==2.31.0`). AppImage lookups count against GitHub's limit of 60 requests an hour; set `GITHUB_TOKEN` to raise it.

## On the command line

```sh
grabbit search nmap              # every source
grabbit search kali:nmap         # one source
grabbit search --plain ripgrep   # tab-separated, for scripts
grabbit search prettier@3.9      # only packages with a 3.9 version
```

Hits are grouped by name, best first: exact name, prefix, contains, then description. Packages already in `packages.yaml` are marked `✓ listed`.

## Sources searched

| Source | How |
|---|---|
| environments | their cached package lists: instant and offline |
| npm, crates.io, the AUR | queried in parallel, 10 s timeout, cached an hour |
| PyPI | exact name only (PyPI has no search API) |
| AppImageHub | its catalogue, refreshed daily; apps with a GitHub repo |
| Flathub | its search API |

GitHub itself is not searched.

To search a distro you don't install from yet, add an empty section for it (see [Modules](Modules.md)) and run `grabbit env NAME bootstrap`. That pulls just the image and its package indexes.

## Popularity

Within an equally good name match, more popular packages come first. The bar shows:

- npm: weekly downloads
- crates.io: recent downloads
- the AUR: its popularity score
- Flathub: monthly installs
- Arch packages: pkgstats; Debian, Kali and other apt packages: Debian's popcon. Both are refreshed daily.

Alpine packages have no numbers and rank as fairly popular. popcon only counts Debian machines, so Kali-only tools score low.

## grabbit add

```sh
grabbit add npm:prettier
grabbit add npm:prettier@3.9               # held at 3.9.x
grabbit add arch:aur/termius
grabbit add lib:requests                   # into the pypi libs list
grabbit add appimage:pbek/QOwnNotes
grabbit add flathub:com.usebottles.bottles
```

`add` writes the entry into the right section of `packages.yaml`, keeping your comments and layout, checks that the file still loads, then runs `sync`. If the sync fails, the entry stays in the file.

`grabbit remove SOURCE:NAME` is the reverse: it deletes the entry the same way and syncs. See [Commands](Commands.md).

`add` also takes the sources search doesn't cover, by id: `grabbit add gitlab:gitlab-org/cli`, `grabbit add go:golang.org/x/tools/cmd/goimports`, `grabbit add gem:rubocop`.

`@VERSION` works for every source that takes a [version prefix hold](Configuration.md), so not for Flathub or environments. A version nobody published is an error, and nothing is written. If the package is already listed, set `hold` on its entry instead.

`add lib:NAME` appends to the first PyPI `libs` list; `add lib:NAME@VERSION` pins the newest version it matches (`requests@2.31` becomes `requests==2.31.0`). Inline mappings such as `python: { libs: [requests] }` and block lists both work.
