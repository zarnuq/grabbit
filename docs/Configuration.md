`~/.config/grabbit/packages.yaml` is the whole configuration. Top-level sections say where things come from: `github`, `gitlab`, `codeberg`, `forgejo`, `appimage`, `flathub`, `npm`, `pypi`, `cargo`, `go`, `gem` and `feed` are sources. `toolchains` puts Node, Go, Python and uv versions on `PATH` (see [Toolchains](Toolchains.md)), `options` holds grabbit-wide settings, and `defaults` holds settings every environment gets (see [Environments](Environments.md)). **Any other section is an [environment](Environments.md).**

Whole example files for different uses (CLI tools, development, desktop apps, pentesting, verified downloads, several distros) are in [`examples/`](https://github.com/zarnuq/grabbit/tree/main/examples).

An entry is `name: id`, `name:` alone when the id is the name, or `name: { src: id, ...options }`. Quote versions, and anything else YAML could read as a number or yes/no.

```yaml
toolchains:                           # optional: only for ones you want as commands
  node: ["24", "20"]                  # node = 24, plus node20
  go: ["1.27", "1.21"]                # go = 1.27, plus go1.21
  python: ["3.14", "3.12"]            # python3.14 and python3.12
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
  ropper: { python: "3.12" }          # just this tool uses Python 3.12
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
| `npm` | package name | `npm install -g` into its own prefix, with [grabbit's Node](Toolchains.md) |
| `pypi` | package name | a venv per package, made by [grabbit's uv](Toolchains.md); only the package's own scripts go on `PATH` |
| `cargo` | crate name | `cargo install --locked` into its own root |
| `go` | a package path, `golang.org/x/tools/cmd/goimports` | `go install PATH@VERSION` into its own dir, with [grabbit's Go](Toolchains.md). The version is its module's, from `go list -m` through your `GOPROXY`/`GOPRIVATE`. The shared module cache is `.go` in the store |
| `gem` | gem name | `gem install --install-dir` into its own dir; only the gem's own executables go on `PATH`, through shims that set `GEM_HOME` |
| `feed` | an `https://` URL | whatever the feed points at (see below) |

How a release asset is picked: it must name Linux and no other OS or arch. The name that best fits your arch and libc wins: fewest unexplained words, then your arch named. On a musl system that is a musl build, or an unlabelled one when there is none, never a glibc (`gnu`) build; on glibc a glibc build beats a musl one. A plain x86-64 build beats one for a microarchitecture level (`amd64-v3` needs a newer CPU); with only levels on offer, the lowest wins. A tarball beats a `.zip` of the same build, and `.7z` files are never picked. If the build it picked can't start on your system, the release's other libc gets a try (see [Missing libraries](Installation.md#missing-libraries)). When the guess is wrong, set `asset`.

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
| `python` | pypi | the Python version its venv uses, `"3.12"`; grabbit fetches it. See [Toolchains](Toolchains.md) |
| `version`, `url`, `hash` | feed | JSON pointers into the feed, see below |
| `verify` | github, gitlab, codeberg, forgejo, appimage, feed | also check the download's signature before unpacking it, see below |
| `ref` | github, gitlab, codeberg, forgejo, with `build` | build this branch, tag or commit instead of the latest release, see below |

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

### Building from git: `ref`

```yaml
github:
  grabbit: { src: zarnuq/grabbit, ref: main, build: "cargo build --release && cp target/release/grabbit $OUT/" }
```

- `build` alone builds the latest release's source tarball. With `ref` it builds the branch, tag or commit you name, from that commit's source tarball.
- The version is the ref and the commit, `main-e9ee6b8` (a commit given as the ref shows as itself). The lock pins the commit: `sync` keeps building nothing new, and `grabbit update` moves to the ref's newest commit and rebuilds.
- `hold: true` keeps the locked commit; a version prefix hold doesn't apply. Changing `ref` resolves again on the next `sync`.
- A commit tarball has no published checksum: its hash is recorded on the first download, and `verify` doesn't go with `build`.
- Each update compiles on your machine, with the build tools on your host.
- A build (and a `cargo:` install) prints `==> building NAME OLD → NEW` and its command, then one line showing the build's latest output, then how long it took. The full output goes to `~/.local/share/grabbit/.logs/build-NAME.log`; a failed build also prints its last 20 lines.

### Checksums and signatures: `verify`

Every download is checked against a hash before it is unpacked. That hash comes from the first of these that exists:

1. what the lock already has,
2. the forge's own digest of the asset (GitHub),
3. the asset's line in a checksum file published in the same release (`checksums.txt`, `SHA256SUMS`, `<asset>.sha256` and similar),
4. for a feed, its `hash` pointer.

With none of them, the first download's sha256 is pinned in the lock.

`verify` adds a signature check, and a failed or impossible check fails the install:

```yaml
github:
  gh: { src: cli/cli, verify: attestation }   # GitHub artifact attestation, checked by gh
gitlab:
  tool: { src: group/tool, verify: "minisign:PUBLIC_KEY" }   # the .pub file's base64 line
feed:
  helm: { src: https://..., url: ..., verify: attestation:helm/helm }
```

- `attestation` runs `gh attestation verify FILE --repo OWNER/REPO`, so it needs `gh`, logged in. A feed names the repo: `attestation:OWNER/REPO`.
- `minisign:KEY` fetches `<download url>.minisig` and checks it with `minisign` against the public key (the base64 line of the `.pub` file).
- Not with `build`: that downloads the source tarball, which nothing signs.
- Adding or changing `verify` downloads the package again, so what is installed gets checked too.

### Python libraries: `libs`

```yaml
pypi:
  python: { libs: [impacket, pwntools, requests] }
```

One venv holds every library in the list, resolved together by uv and pinned in the lock. `python`, `python3`, `pip` and the libraries' own scripts go on `PATH`, so `import pwn` just works. `grabbit add lib:NAME` appends to the list, and `lib:NAME@VERSION` pins it there (`NAME==1.2.3`). Editing the list re-resolves it on the next sync. Add `python: "3.13"` to use another Python than your system's.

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

## Grabbit-wide options: `options`

```yaml
options:
  completions: true   # shell completions from release archives
  manpages: true      # man pages from release archives
  keep: 3             # generations of the plain packages, for grabbit rollback
```

`keep` counts the current generation. The default is 1: only the installed versions stay on disk and `grabbit rollback` has nothing to go back to. A lower count applies on the next `sync`. Environments have their own [`keep`](Environments.md).

`completions` and `manpages` are off by default. When on, `sync` links the completions and man pages it finds in github, gitlab, codeberg, forgejo and feed installs into `share/` in the store (`~/.local/share/grabbit/share`), and nowhere else. Turning both off removes `share/`. A file counts as:

- a man page: `name.N` or `name.N.gz` (N is 1-9), with roff or gzip inside;
- a zsh completion: `_name` starting with `#compdef`;
- a bash completion: `name.bash`, `name.bash-completion`, or a file in a directory named for bash;
- a fish completion: `name.fish`.

Bundled `node_modules` and anything more than four directories deep are skipped. When two packages ship the same file, the first by name wins.

To use them:

- **man:** man-db finds `share/man` on its own from the profile's `bin` on `PATH`, unless `MANPATH` is set (Gentoo sets it). Then add `export MANPATH="$HOME/.local/share/grabbit/share/man:$MANPATH"`.
- **zsh:** `fpath=(~/.local/share/grabbit/share/zsh/site-functions $fpath)` before `compinit`.
- **bash** (bash-completion 2): `source` a file from `share/bash-completion/completions`, or link that directory to `~/.local/share/bash-completion/completions`.
- **fish:** `set -a fish_complete_path ~/.local/share/grabbit/share/fish/vendor_completions.d`.

## The lock file

`grabbit.lock` sits next to `packages.yaml` and records each package's version, download URL, hash, and install inputs. `sync` installs the locked version unless a source, asset, feed selector, or build command changes. `grabbit update` looks for new versions upstream.

Older locks establish their install-input baseline on the first successful sync. If the manifest was already edited before upgrading Grabbit, run `grabbit update NAME` for a source change, or reinstall the package when the old and new builds use the same release and download URL.

## Command name clashes

When two entries provide the same command, a single tool wins over an environment, and environments are taken in name order. Between two single tools the later one wins and `sync` prints a warning; rename one with `bin: { NEW: path }`.
