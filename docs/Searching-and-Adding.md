## The picker

`grabbit search` with no query opens a full-screen picker that searches as you type.

| Key | Does |
|---|---|
| typing | search (200 ms after you stop) |
| ← →, Home End, `^a` `^e` | move in the query; Backspace, Delete and `^w` work there |
| ↑ ↓, Tab, `^n` `^p`, `^j` `^k`, PgUp PgDn | move |
| Enter | `grabbit add` the selected row, then sync |
| `^l` | on a PyPI row: add it as a library (`grabbit add lib:NAME`) |
| `^s` | cycle the source prefix (`npm:`, `cargo:`, `pypi:`, `appimage:`, `flathub:`, `aur:`, each environment) |
| `^u`, `^w` | clear the line, delete a word |
| Esc, `^c` | quit |

Enter and `^l` wait for results from the current query.

## A specific version: `NAME@VERSION`

`prettier@1.1.1`, in the picker or on the command line, shows only packages with that version, and only name matches. The version is a prefix that ends at a part, as in a [hold](Configuration.md): `prettier@3.9` finds the newest 3.9.x, not 3.90. Pre-releases need their letters typed (`4.0.0-beta`).

| Source | Versions checked | Adding the row |
|---|---|---|
| npm, crates.io, PyPI | every published one | writes `hold: "VERSION"` as you typed it |
| AppImageHub | those of the last 100 GitHub releases that have an AppImage, for the 5 best matches | same |
| apt and apk environments (Kali, Debian, Ubuntu, Alpine) | every one their repos have now | [pins](Environments.md) the exact version: `nmap=7.991+dfsg-1kali1` |
| other environments (Arch, Void, Fedora), the AUR | only the one the repo would install | adds the package unpinned: it follows its repo |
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
| npm, crates.io, the AUR | queried in parallel, 10 s timeout, cached an hour. The AUR refuses broad queries (`python`, `git`); those match names only, the 250 closest |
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
grabbit add kali:nmap@7.991                # pinned: nmap=7.991+dfsg-1kali1
grabbit add arch:aur/termius
grabbit add lib:requests                   # into the pypi libs list
grabbit add appimage:pbek/QOwnNotes
grabbit add flathub:com.usebottles.bottles
```

`add` writes the entry into the right section of `packages.yaml`, keeping your comments and layout, checks that the file still loads, then runs `sync`. If the sync fails, the entry stays in the file.

`grabbit remove SOURCE:NAME` is the reverse: it deletes the entry the same way and syncs. See [Commands](Commands.md).

`add` also takes the sources search doesn't cover, by id: `grabbit add gitlab:gitlab-org/cli`, `grabbit add go:golang.org/x/tools/cmd/goimports`, `grabbit add gem:rubocop`.

`@VERSION` works for every source that takes a [version prefix hold](Configuration.md), and for apt and apk environments, where it becomes a [pin](Environments.md) on the newest version it matches. Flathub, Arch, Void and Fedora can't keep one package at a version. A version that doesn't exist is an error, and nothing is written. If the package is already listed, edit its entry: set `hold`, or write the pin as `name=version`.

`add lib:NAME` appends to the first PyPI `libs` list; `add lib:NAME@VERSION` pins the newest version it matches (`requests@2.31` becomes `requests==2.31.0`). Inline mappings such as `python: { libs: [requests] }` and block lists both work.
