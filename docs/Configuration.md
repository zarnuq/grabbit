`~/.config/grabbit/packages.yaml` is the whole configuration. Top-level sections say where things come from: `github`, `appimage`, `flathub`, `npm`, `pypi`, `cargo` and `feed` are sources. **Any other section is an [environment](Environments.md).**

An entry is `name: id`, `name:` alone when the id is the name, or `name: { src: id, ...options }`. Quote versions, and anything else YAML could read as a number or yes/no.

```yaml
github:
  codex: openai/codex                 # name: owner/repo (release asset for this OS/arch)
  fd: { src: sharkdp/fd, asset: x86_64-unknown-linux-musl.tar.gz }
  proton-ge:
    src: GloriousEggroll/proton-ge-custom
    asset: x86_64.tar.gz
    dest: ~/.local/share/Steam/compatibilitytools.d/GE-Proton
appimage:
  appimagetool: AppImage/appimagetool
flathub:
  bottles: com.usebottles.bottles
npm:
  prettier:
  gemini: "@google/gemini-cli"
pypi:
  ruff:
  python: { libs: [impacket, pwntools, requests] }
cargo:
  tokei:
feed:
  agy: { src: https://example.com/manifest.json, version: /version, url: /url, hash: /sha512 }

kali:                                 # an environment; the kali module sets image and sources
  packages:
    nmap: { testcmd: nmap --version }
```

## Sources

| Section | id | Installs |
|---|---|---|
| `github` | `owner/repo` | the latest release's asset for your OS, arch and libc, unpacked |
| `appimage` | `owner/repo` | the latest release's `.AppImage`, unpacked, with a menu entry. See [AppImages](AppImages.md) |
| `flathub` | an app id, `com.usebottles.bottles` | the app in flatpak's user installation. See [Flatpak](Flatpak.md) |
| `npm` | package name | `npm install -g` into its own prefix |
| `pypi` | package name | a venv per package; only the package's own scripts go on `PATH` |
| `cargo` | crate name | `cargo install --locked` into its own root |
| `feed` | an `https://` URL | whatever the feed points at (see below) |

## Options

| Option | For | Meaning |
|---|---|---|
| `src` | all | the id, when it differs from the entry's name |
| `bin` | all | command name -> path inside the install, instead of guessing. A list `[a, b]` maps each name to itself |
| `asset` | github, appimage | pick the release asset whose name ends with this |
| `build` | github | build the source tarball with this shell command; install into `$OUT` |
| `dest` | github, feed | also link this path (`~` allowed) to the install, for things that aren't commands (a Steam compatibility tool, a theme). Without `bin`, nothing goes on `PATH` |
| `libs` | pypi | libraries installed together into one shared venv, see below |
| `version`, `url`, `hash` | feed | JSON pointers into the feed, see below |

### Python libraries: `libs`

```yaml
pypi:
  python: { libs: [impacket, pwntools, requests] }
```

One venv holds every library in the list, resolved together by pip and pinned in the lock. `python`, `python3`, `pip` and the libraries' own scripts go on `PATH`, so `import pwn` just works. `grabbit add lib:NAME` appends to the list. Editing the list re-resolves it on the next sync.

### Feeds

A feed is any URL that answers with the latest version:

```yaml
feed:
  claude:
    src: https://downloads.claude.ai/claude-code-releases/latest
    url: https://downloads.claude.ai/claude-code-releases/{version}/linux-x64/claude
```

- Without `version`, the response body is the version. With it, `version` is a JSON pointer (`/tag_name`).
- `url` is a JSON pointer, or a template using `{version}`.
- `hash` is a JSON pointer to a sha256 or sha512 hex digest. Without it, the first download's sha256 is pinned in the lock.

## The lock file

`grabbit.lock` sits next to `packages.yaml` and records each package's version, download URL and hash. `sync` installs exactly what is locked; only `grabbit update` moves versions. Commit both files to your dotfiles and every machine gets the same versions.

## Command name clashes

When two entries provide the same command, a single tool wins over an environment, and environments are taken in name order. Between two single tools the later one wins and `sync` prints a warning; rename one with `bin: { NEW: path }`.
