# grabbit

A declarative, user-level package manager for tools that live outside your distro.
`~/.config/grabbit/packages.yaml` says what you want, `grabbit.lock` pins the versions you
have, and `grabbit sync` makes the disk match. Nothing needs root, except the optional
raw-mode helper.

It installs two kinds of things:

- **Single tools** from GitHub releases, npm, PyPI, crates.io or any JSON "latest version"
  feed. Each version is unpacked into `~/.local/share/grabbit/<name>/<version>`.
- **Distro environments**, such as Kali (apt), Arch (pacman) or Alpine (apk). The image's packages plus the
  ones you list are built into a root filesystem with numbered generations you can roll back,
  like a Nix profile. The listed packages' commands run sandboxed through bubblewrap, as if
  they were installed on the host.

Every command from both, plus `grabbit-run`, is linked into one profile,
`~/.local/share/grabbit/bin`. Put that one directory on your PATH. The profile is rebuilt and
swapped in one rename after every sync or environment command. Environment commands link into
`<env>/bin`, so a rollback still swaps an environment's commands at once. When two sources
provide the same name, a single tool wins over an environment, and environments are taken in
name order; `grabbit` reports each clash. `~/.local/bin` is left to you: grabbit removes the
links it used to put there.

## Install

```sh
cargo build --release
install -m755 target/release/grabbit ~/.local/bin/grabbit
cp packages.example.yaml ~/.config/grabbit/packages.yaml   # then edit
grabbit sync
```

Environments also need `bwrap`, `unshare`, `curl`, `tar` and `hardlink`. They also need
entries for you in `/etc/subuid` and `/etc/subgid`. grabbit writes its runner into the store
(`.grabbit-run`) by itself.

## packages.yaml

Sections say where things come from:

```yaml
github:
  codex: openai/codex                 # name: owner/repo (release asset for this OS/arch)
  fd: { src: sharkdp/fd, asset: x86_64-unknown-linux-musl.tar.gz }
  proton-ge:                           # dest: also link a path to the install (github and feed)
    src: GloriousEggroll/proton-ge-custom
    asset: x86_64.tar.gz
    dest: ~/.local/share/Steam/compatibilitytools.d/GE-Proton
appimage:                             # a GitHub release's AppImage: unpacked (no FUSE), menu entry + icon
  appimagetool: AppImage/appimagetool
flathub:                              # a Flathub app, in flatpak's user installation (needs flatpak)
  bottles: com.usebottles.bottles     # name: app id
npm:
  prettier:                           # `name:` alone when the package is called the same
  gemini: "@google/gemini-cli"
pypi:
  qmlls: { src: pyside6-essentials, bin: { qmlls: lib/python3.14/site-packages/PySide6/qmlls } }
  python: { libs: [impacket, pwntools, requests] }   # one shared venv: python3/pip on PATH, all importable
cargo:
  tokei:
feed:                                 # any JSON endpoint; values are JSON pointers
  agy: { src: https://example.com/manifest.json, version: /version, url: /url, hash: /sha512 }

kali:                                 # anything else is an environment; the kali module sets image and sources
  raw: [tcpdump, responder]           # run with network capabilities (raw sockets, low ports)
  testcmd: ["python3 -c 'import impacket'"]
  packages:
    nmap: { testcmd: nmap --version } # must pass before a new generation goes live
    wireshark:
    certipy-ad: { bin: { certipy: certipy-ad } }   # rename a command

arch:                                 # the arch module: backend pacman, archlinux:base, a mirror
  sources: ["https://archive.archlinux.org/repos/2026/12/15/$repo/os/$arch"]  # overrides it: a dated mirror freezes versions
  packages:
    ripgrep:
    aur/termius:                      # from the AUR, built inside the generation

tools:                                # any name, with module: picking the preset
  module: alpine                      # backend apk, alpine:latest, the image's repositories
  packages:
    htop:
    jq=1.8.2-r0:                      # pin a version: name=version
```

**Modules** are built-in presets. A section named `kali`, `debian`, `ubuntu`, `arch` or
`alpine` uses that module, and `module: NAME` picks one for a section with any name. The module
fills in whatever the section doesn't say, and anything the section writes wins:

| Module | backend | image | sources | packages |
|---|---|---|---|---|
| `kali` | apt | `kalilinux/kali-last-release` | `kali-last-snapshot` | `kali-menu`, `qt6-wayland` |
| `debian` | apt | `debian:stable-slim` | stable, stable-updates, stable-security | |
| `ubuntu` | apt | `ubuntu:24.04` | noble, noble-updates, noble-security | |
| `arch` | pacman | `archlinux:base` | `geo.mirror.pkgbuild.com` | |
| `alpine` | apk | `alpine:latest` | the image's own | |

A section that sets its own `image` should usually set `sources` too, since the module's
sources belong to its own image. To keep a key empty instead, write it empty
(`sources: []` keeps the image's own repositories). `module: none` turns the preset off,
including its packages.

A section with no `packages:` is never built by `sync`. To search a distro you don't install
from yet, `grabbit env NAME bootstrap` pulls just the image and its package indexes; then
`grabbit search NAME:QUERY` works, and adding packages later builds normally.

`aur/NAME` packages (pacman environments only) are built with makepkg after the repo install,
as an unprivileged build user inside the build sandbox. AUR dependencies are built first, repo
ones come from pacman, and build tools are removed afterwards. Built packages are cached by
version in the environment's pacman cache (`cache/pacman/aur`), so a rebuild with no AUR change
reinstalls without compiling. `grabbit update arch` picks up new AUR versions. A PKGBUILD is
code from strangers: read it on aur.archlinux.org before listing a package.

Quote versions, and anything else YAML could read as a number or yes/no.

Each environment can also set these:

| Setting | Meaning |
|---|---|
| `minimal` | Strip docs, man pages and translations. On by default. |
| `recommends` | Also install apt Recommends. apt only. |
| `exclude` | Path globs to leave out. |
| `keep` | How many generations gc keeps. Default 3. |
| `auto_gc` | Run gc after each build. On by default. |
| `binds` | Host paths to mount inside. |
| `hooks` | Shell commands run inside each build. |
| `elevate` | `doas` or `sudo`, for raw mode when the helper isn't setuid. |
| `home` | Somewhere else to store the environment. Raw mode then doesn't work. |

## Commands

```
grabbit sync                  install what packages.yaml lists, at the locked versions; remove the rest
grabbit update [pkg...]       move to the newest upstream versions, then sync
grabbit check [--notify]      list packages with a newer upstream version
grabbit env <name> init|switch|rollback [N]|list|diff [A [B]]|gc [KEEP]|plan PKG...|search CMD
grabbit search [QUERY]        search npm, PyPI, crates.io, the AUR and every environment's repos
grabbit add SOURCE:NAME       add a search hit to packages.yaml (keeps comments), then sync
```

`grabbit search nmap` groups hits by name, best first (exact name, prefix, contains, then
description), with each source's version, and marks what packages.yaml already lists.
Environments search their cached package lists, so they are instant and offline; npm,
crates.io and the AUR are queried in parallel with a 10 s timeout and cached for an hour in
`~/.cache/grabbit/search`. PyPI has no search API, so it only answers an exact name. GitHub
is not searched. Within an equally good name match, more popular packages come first: npm
weekly downloads, crates.io recent downloads, AUR popularity, Flathub monthly installs,
and for environments Arch's pkgstats (pacman) or Debian's popcon (apt, Kali too), both
refreshed daily. Alpine packages have no numbers and rank as fairly popular. `grabbit search` with no query opens a full-screen picker
that searches as you type, with aligned, coloured columns and a popularity bar; Enter runs
`grabbit add` on the selected row. On a PyPI row, `^l` adds it as a library instead: `grabbit add lib:NAME`
appends it to the `libs:` list under `pypi:` (comments kept) and syncs, which re-resolves the
shared venv. AppImageHub's catalogue (refreshed daily) is searched too, for apps with a GitHub
repo; `grabbit add appimage:OWNER/REPO` writes an `appimage:` entry. Flathub's search is
queried too (popularity from monthly installs); `grabbit add flathub:APP.ID` writes a `flathub:` entry. Prefix a query with a source to search only
that one: `grabbit search appimage:obsidian`, `flathub:steam`, `aur:claude`, `kali:nmap` (sources: npm, cargo,
pypi, appimage, flathub, aur, or an environment's name); in the picker `^s` cycles the prefix.

`sync` and `update` list every package by source and environment, with its version and
what changed (`↑ sops v3.12.0 → v3.13.3`); colour is off when stderr isn't a terminal or
`NO_COLOR` is set.

`grabbit sync` alone rebuilds everything from scratch: delete `~/.local/share/grabbit` and
run it again.

## Environments in more detail

- **Generations.** Generation 0 is the bare Docker Hub image, pulled without a Docker daemon.
  Each build clones it, installs exactly the listed packages and their dependencies, runs the
  testcmds, and only then points `current` at the new generation. If anything fails, the old
  generation stays current. Files that are identical across generations are hardlinked, so a
  file manager overstates the disk use. `du` over all generations at once counts each file
  only once.
- **Commands.** A command is exported when it is in a listed package's file list, or when it
  is a link in a bin directory that resolves to such a file. That covers update-alternatives
  links and Metasploit's `msf*` links. Exported commands go in
  `~/.local/share/grabbit/<env>/bin`, and the profile links to them.
- **Menu entries.** A `.desktop` file whose program is an exported command is installed as
  `~/.local/share/applications/grabbit-<env>-*.desktop`. Its `Exec` and `Icon` are rewritten
  to point into the environment. For Kali, list `kali-menu` to get entries for tools that
  don't ship their own, such as Ghidra.
- **Your locale, time zone and fonts.** Each build compiles your locales (`LANG` and any
  `LC_*`, as set when that build runs) inside the generation, and commands then run with
  your locale instead of `C.UTF-8`. A changed locale doesn't rebuild by itself; it lands with
  the next build (`grabbit update NAME`, or any package change). If a generation doesn't have one of your locales, or is older
  than this feature, the command falls back to `C.UTF-8`. Alpine (musl) takes any locale
  name, but sorts like C. Your time zone is passed as `TZ`. The host's `/usr/share/fonts` is
  mounted read-only at `/usr/local/share/fonts/host`, where fontconfig looks. Your
  `~/.local/share/fonts` and `~/.config/fontconfig` are visible anyway, since your home is.
  Translations are still stripped when `minimal` is on.
- **Raw mode.** Commands in `raw:` run through `/usr/local/libexec/grabbit-raw`, a small
  static helper that runs them as you with only `CAP_NET_RAW`, `CAP_NET_ADMIN` and
  `CAP_NET_BIND_SERVICE`. It picks the environment by name under
  `~/.local/share/grabbit`, never by path, and executes nothing from the generation while
  privileged. Install it:

  ```sh
  (cd raw && cargo build --release)
  doas install -D -o root -g "$(id -gn)" -m 4750 raw/target/release/grabbit-raw /usr/local/libexec/grabbit-raw
  ```

## Flatpak (flathub:)

Needs `flatpak` installed on the host (from your distro's packages); grabbit adds the `flathub` remote
to flatpak's user installation itself.

- **Install:** `flatpak install --user flathub ID`. Runtimes are shared and deduplicated by
  flatpak itself.
- **Lock:** the app's version plus the remote's commit (`1.9.10-3f2a…`, the full commit in
  `hash`). `grabbit update` moves it; putting an older lock entry back and syncing runs
  `flatpak update --commit=OLD`, a rollback.
- **Command and menu entry:** the entry's name runs `flatpak run ID` (`bottles` here), and
  the app's exported `.desktop` is copied to `grabbit-app-NAME.desktop` with an absolute
  icon path, since flatpak's export dir is only in `XDG_DATA_DIRS` when the session sources flatpak's profile script.
- **Prune:** removing the entry runs `flatpak uninstall --user ID`, then
  `flatpak uninstall --user --unused` for runtimes nothing needs any more. Apps installed by
  hand with flatpak are left alone. A hand `flatpak update` of a listed app is undone by the
  next sync, which puts it back on the locked commit.

## Layout

```
src/main.rs       manifest, sources (github/npm/pypi/cargo/feed), sync, update, check, prune
src/env_pkg.rs    environments: images, generations, apt/pacman/apk builds, bins, menu entries, gc
runner/grabbit-run  the sandbox runner (bash + bwrap), embedded into grabbit at build time
raw/              grabbit-raw, the setuid raw-mode helper (separate crate)
packages.example.yaml
```
