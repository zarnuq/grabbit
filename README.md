# grabbit

A declarative, user-level package manager for tools that live outside your distro.
`~/.config/grabbit/packages.yaml` says what you want, `grabbit.lock` pins the versions you
have, and `grabbit sync` makes the disk match. Nothing needs root, except the optional
raw-mode helper.

![A terminal: packages.yaml lists three tools, grabbit sync installs them, then nmap from Kali, and grabbit search adds one more](docs/demo.gif)

It installs two kinds of things:

- **Single tools** from GitHub, GitLab, Codeberg or Forgejo releases, npm, PyPI, crates.io,
  Go modules, RubyGems or any JSON "latest version" feed. Each version is unpacked into `~/.local/share/grabbit/<name>/<version>`.
- **Distro environments**, such as Kali (apt), Arch (pacman), Alpine (apk), Void (xbps) or
  Fedora (dnf). The image's packages plus the
  ones you list are built into a root filesystem with numbered generations you can roll back,
  like a Nix profile. The listed packages' commands run sandboxed through bubblewrap, as if
  they were installed on the host.

Node, Go, uv and Python for the npm, Go and PyPI packages come along by themselves; list the
versions you want as commands under `toolchains:`, several side by side if you need an older one
for a project.

Every command from both, plus `grabbit-run`, is linked into one profile,
`~/.local/share/grabbit/bin`. Put that one directory on your PATH. The profile is rebuilt and
swapped in one rename after every sync or environment command. Environment commands link into
`<env>/bin`, so a rollback still swaps an environment's commands at once. When two sources
provide the same name, a single tool wins over an environment, and environments are taken in
name order; `grabbit` reports each clash. `~/.local/bin` is left to you: grabbit removes the
links it used to put there.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/zarnuq/grabbit/main/install.sh | sh
$EDITOR ~/.config/grabbit/packages.yaml
grabbit sync
```

`install.sh` puts the newest static release binary (x86_64 or aarch64, built on every push to
`main`) in `~/.local/bin` after checking its checksum. If you have no config yet, it writes a
starter that lists grabbit itself under `github:`, so `grabbit update` keeps grabbit current.
It never runs `sync`. To build from source instead, see [Installation](docs/Installation.md).

Environments also need `bwrap`, `unshare`, `curl`, `tar` and `hardlink`. They also need
entries for you in `/etc/subuid` and `/etc/subgid`. grabbit writes its runner into the store
(`.grabbit-run`) by itself.

## Quick look

```yaml
# ~/.config/grabbit/packages.yaml
github:
  codex: openai/codex
flathub:
  bottles: com.usebottles.bottles
toolchains:                 # optional: only for ones you want as commands
  node: ["24", "20"]        # node = 24, plus node20
  go: ["1.27", "1.21"]      # go = 1.27, plus go1.21
  python: ["3.14", "3.12"]  # python3.14 and python3.12
npm:
  prettier:                 # grabbit fetches Node for it
pypi:
  ropper: { python: "3.12" } # just this tool uses 3.12
  python: { libs: [requests, rich] }
arch:                       # an environment, from the arch module
  packages:
    ripgrep:
    aur/termius:
```

```sh
grabbit sync --dry-run    # preview what sync would change
grabbit sync              # make the disk match
grabbit why nc            # which package or environment provides a command
grabbit list              # every package, its source and installed version
grabbit remove npm:prettier   # out of packages.yaml, then sync
grabbit search            # full-screen picker over every source; NAME@1.2 finds one version
grabbit add npm:prettier@3.9  # add a package, held at 3.9.x
grabbit add kali:nmap@7.991   # the same for an environment, pinned to the exact version
grabbit update            # newest versions, then sync
grabbit rollback          # undo the last update of the plain packages
grabbit x npm:cowsay hi   # run a package once, without adding it
grabbit versions npm:prettier # upstream versions, for a hold prefix
grabbit env arch rollback # back to the previous arch generation
```

## Documentation

The full docs are in [`docs/`](docs/README.md), also published as the
[wiki](https://github.com/zarnuq/grabbit/wiki):

- [Installation](docs/Installation.md)
- [Configuration](docs/Configuration.md): `packages.yaml` and every source
- [Searching and Adding](docs/Searching-and-Adding.md)
- [Toolchains](docs/Toolchains.md): Node, Go, Python and uv, several versions side by side
- [Environments](docs/Environments.md): generations, rollback, menu entries, locale and fonts, raw mode
- [Modules](docs/Modules.md)
- [AppImages](docs/AppImages.md) and [Flatpak](docs/Flatpak.md)
- [Commands](docs/Commands.md)

Edit `docs/`, not the wiki: a workflow copies `docs/` over the wiki on every push to `main`.

## Layout

```
src/main.rs       manifest, sources (github/appimage/flathub/npm/pypi/cargo/feed), sync, update, check, prune
src/tools.rs      toolchains: the Node, Go, Python and uv grabbit fetches
src/search.rs     search sources, ranking, grabbit add; src/tui.rs is the picker
src/env_pkg.rs    environments: images, generations, apt/pacman/apk builds, bins, menu entries, gc
runner/grabbit-run  the sandbox runner (bash + bwrap), embedded into grabbit at build time
raw/              grabbit-raw, the setuid raw-mode helper (separate crate)
docs/             the documentation (published to the wiki by .github/workflows/wiki.yml)
docs/demo.tape    records docs/demo.gif, the demo above, with vhs
packages.example.yaml
examples/         packages.yaml files for different uses: cli-basics, developer, desktop, pentest, verified, distros
```
