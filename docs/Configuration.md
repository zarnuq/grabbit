`~/.config/grabbit/packages.yaml` is the whole configuration. Top-level sections say where things come from: `github`, `gitlab`, `codeberg`, `forgejo`, `appimage`, `flathub`, `npm`, `pypi`, `cargo`, `go`, `gem` and `feed` are sources. **Any other section is an [environment](Environments.md).**

An entry is `name: id`, `name:` alone when the id is the name, or `name: { src: id, ...options }`. Quote versions, and anything else YAML could read as a number or yes/no.

```yaml
github:
  codex: openai/codex                 # name: owner/repo (release asset for this OS/arch)
  fd: { src: sharkdp/fd, asset: x86_64-unknown-linux-musl.tar.gz }
  proton-ge:
    src: GloriousEggroll/proton-ge-custom
    asset: x86_64.tar.gz
    dest: ~/.local/share/Steam/compatibilitytools.d/GE-Proton
  rg: { src: BurntSushi/ripgrep, hold: "14" }   # newest 14.x only
gitlab:
  glab: gitlab-org/cli                # group/project on gitlab.com
codeberg:
  forgejo: forgejo/forgejo
forgejo:
  tea: gitea.com/gitea/tea            # host/owner/repo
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
go:
  goimports: golang.org/x/tools/cmd/goimports
gem:
  rubocop:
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
| `gitlab` | `group/project` on gitlab.com, nested groups allowed | the latest release's asset (its release links), picked the same way. Self-hosted GitLab isn't supported: a dotted group name can't be told from a host |
| `codeberg` | `owner/repo` | the latest Codeberg release's asset |
| `forgejo` | `host/owner/repo` | the latest release's asset from any Forgejo or Gitea host |
| `appimage` | `owner/repo` | the latest release's `.AppImage`, unpacked, with a menu entry. See [AppImages](AppImages.md) |
| `flathub` | an app id, `com.usebottles.bottles` | the app in flatpak's user installation. See [Flatpak](Flatpak.md) |
| `npm` | package name | `npm install -g` into its own prefix |
| `pypi` | package name | a venv per package; only the package's own scripts go on `PATH` |
| `cargo` | crate name | `cargo install --locked` into its own root |
| `go` | a package path, `golang.org/x/tools/cmd/goimports` | `go install PATH@VERSION` into its own dir. The version is its module's, from `go list -m` through your `GOPROXY`/`GOPRIVATE`. The shared module cache is `.go` in the store |
| `gem` | gem name | `gem install --install-dir` into its own dir; only the gem's own executables go on `PATH`, through shims that set `GEM_HOME` |
| `feed` | an `https://` URL | whatever the feed points at (see below) |

## Options

| Option | For | Meaning |
|---|---|---|
| `src` | all | the id, when it differs from the entry's name |
| `bin` | all | command name -> path inside the install, instead of guessing. A list `[a, b]` maps each name to itself. A `*` matches within one path component, newest version first: `lib/python*/site-packages/...` |
| `asset` | github, gitlab, codeberg, forgejo, appimage, feed | pick the release asset whose name ends with this |
| `build` | github, gitlab, codeberg, forgejo | build the source tarball with this shell command; install into `$OUT` |
| `hold` | all | `true` keeps the locked version; a quoted prefix like `"1.2"` takes the newest 1.2.x. See below |
| `dest` | github, gitlab, codeberg, forgejo, feed | also link this path (`~` allowed) to the install, for things that aren't commands (a Steam compatibility tool, a theme). Without `bin`, nothing goes on `PATH` |
| `libs` | pypi | libraries installed together into one shared venv, see below |
| `version`, `url`, `hash` | feed | JSON pointers into the feed, see below |

Each `dest` belongs to one package. A destination already occupied by a regular file or another package's link blocks publication and leaves the previous install active.

### Holding a version: `hold`

```yaml
npm:
  semver: { hold: true }                    # stays at the locked version
github:
  rg: { src: BurntSushi/ripgrep, hold: "14.0" }   # newest 14.0.x
```

- `hold: true` keeps whatever the lock has. `grabbit update` leaves it alone and says so, and `check` shows the newer version without counting it as an update. A first install, or a changed `src`, `asset` or `build`, still resolves the newest version.
- A prefix takes the newest version equal to it or continuing it at a `.`, `-` or `+`: `"1.2"` takes 1.2, 1.2.9 and 1.2.10, but not 1.20. Versions with letters (betas, rcs) count only when the prefix has letters too. A lock outside the prefix re-resolves on the next `sync`.
- Quote the prefix: YAML reads `1.10` as the number 1.1.
- The prefix matches from the start of the tag (a leading `v` aside), so tags like `cli-v2.1` need it spelled out: `hold: "cli-v2"`.
- A prefix needs the source's version list, so it isn't for `feed`, `flathub` or `libs` entries; `hold: true` is. For release sources it looks through the newest 100 releases (50 on Codeberg and Forgejo).
- Editing a hold never reinstalls a version that already fits it.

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
- `url` is a JSON pointer, or a template using `{version}`. Downloads and redirects must use HTTPS.
- `hash` is a JSON pointer to a sha256 or sha512 hex digest. Without it, the first download's sha256 is pinned in the lock.
- For a GitHub-style release JSON, `asset` replaces `url` and `hash`: the file in `assets` whose name ends with it, and its digest. Use this to pin a tag:

```yaml
feed:
  zls:
    src: https://api.github.com/repos/zigtools/zls/releases/tags/0.16.1
    version: /tag_name
    asset: zls-x86_64-linux.tar.xz
```

## The lock file

`grabbit.lock` sits next to `packages.yaml` and records each package's version, download URL, hash, and install inputs. `sync` installs the locked version unless a source, asset, feed selector, or build command changes. `grabbit update` looks for new versions upstream.

Older locks establish their install-input baseline on the first successful sync. If the manifest was already edited before upgrading Grabbit, run `grabbit update NAME` for a source change, or reinstall the package when the old and new builds use the same release and download URL.

## Command name clashes

When two entries provide the same command, a single tool wins over an environment, and environments are taken in name order. Between two single tools the later one wins and `sync` prints a warning; rename one with `bin: { NEW: path }`.
