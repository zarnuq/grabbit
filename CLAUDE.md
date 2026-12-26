# CLAUDE.md

grabbit is a declarative user-level package manager written in Rust: `packages.yaml` holds the
wanted state, `grabbit.lock` pins versions, and `grabbit sync` makes the disk match. See
`README.md` for the overview. User docs live in `docs/` (one page per topic, plain `Page.md`
links); `.github/workflows/wiki.yml` copies them over the GitHub wiki on push, so never edit the
wiki. `.github/workflows/release.yml` builds static musl binaries (x86_64, aarch64)
on every push to main that touches code and publishes release `v<version>-<run number>`; the
install docs fetch `releases/latest/download/grabbit-<arch>-unknown-linux-musl.tar.gz`, so
keep those asset names. `install.sh` (curl | sh) fetches them too; it never overwrites an
existing packages.yaml. A user-visible change updates the matching `docs/` page. At every
stopping point and after each major task, update the wiki: bring the `docs/` pages in line with
everything changed since they were last touched (the wiki is copied from them, never edited).
`AGENTS.md` is a link to this
file. Git repo: github.com/zarnuq/grabbit (public); commits and pushes need the user's OK.

## Build and check

```sh
cargo build --release && cargo clippy --release && cargo test --release
(cd raw && cargo build --release && cargo clippy --release)
install -m755 target/release/grabbit ~/.local/bin/grabbit   # clippy and test don't rebuild target/release
```

- Tests: `tests/cli.rs` snapshots whole CLI transcripts (`tests/snapshots/`, insta), unit and
  property tests live in `src/` (`src/snapshots/` holds the rendered env config), and
  `tests/env_live.rs` builds a real Alpine env (`#[ignore]`). `cargo vtest` prints every
  transcript, `cargo livetest` runs the live tier. `cargo manytest [DISTRO]` (`tests/many_live.rs`)
  installs the ~150 packages of `tests/many.yaml` in bare Ubuntu, Debian 12, Fedora, Arch and
  Alpine images, starts every command and compares that with what `src/needs.rs` said: run it
  after changing needs.rs, the asset picker or a source's install (several GB, about 25 min for all
  five; logs in `target/tmp/many/`). After a deliberate output change rerun with
  `INSTA_UPDATE=always` and read the snapshot diff: a `rendered_config_snapshot` change
  rebuilds every user's environments. Shared fixture: `tests/common/mod.rs`.
- Verify through the real entry point (`grabbit sync`, `grabbit env <name> ...`), not only
  through unit tests.
- Test an environment against throwaway XDG dirs: put a wrapper script in the scratchpad that
  sets `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `XDG_BIN_HOME`. Never run `grabbit sync` with a
  test `packages.yaml` against the real store: prune deletes every store dir the test file
  doesn't list.
- Throwaway environments contain files owned by subordinate ids. Delete them with
  `unshare --user --map-root-user --map-users=auto --map-groups=auto rm -rf <dir>`.

## Invariants

- **No accidental Kali rebuild.** The rendered environment config (`render()`, saved as
  `live.conf` and per generation as `gen.conf`) decides whether `sync` rebuilds. An unchanged
  `kali:` section must render byte-identically, comment lines aside: `conf_body` ignores
  them. New settings render only when they're set, the way `backend=` appears only for
  non-apt environments. A rebuild of the real Kali environment takes many minutes and about
  7 GB.
- **Metadata by rename.** Generations share inodes, except `etc`, `var`, `root` and
  `gen.*` (older stores: `cyber.*`, which `migrate_meta_names` renames). Write generation metadata by rename (`put`), never in place.
- **Failed builds leave nothing.** A failed build must leave `current` and `bin` unchanged.
  `SwitchGuard` removes `N.tmp` and `bin.new`.
- **No deletion under a running program.** gc deletes through `drop_generation`: look
  (`gens_in_use`), rename to `N.tmp` so nothing new enters, look again, then delete or rename
  back. In use = a process whose `/proc/PID/root` is the generation (device and inode), an
  `unshare`/`bwrap` with its path as an argument, or a `grabbit-raw` naming it (`raw_generation`):
  change those with the runner's calls. Not covered: `make_gen0` replacing generation 0, and
  `prune` removing a dropped section's environment.
- **Unquoted shell input.** Package names reach `apt-get install`, `pacman -S` and apk's world file unquoted.
  `validate()` restricts them per backend; keep it that way.
- **Raw-mode helper** (`raw/`, setuid root):
  - Nothing from the generation is executed, loaded or parsed while it is privileged.
  - The environment is chosen by a plain name (`--box`, rule `is_box_name`, matched by
    grabbit's environment-name check in `main.rs`), never by path.
  - Every change to the helper gets an adversarial review (zq-critic) before the user
    installs it.
  - Only the user runs `doas`.
- **Runner sync.** `runner/grabbit-run` is embedded (`include_str!`) and written to
  `<store>/.grabbit-run` on the next environment command. Edit it here, never the
  installed copy. It talks to grabbit through `GRABBIT_*` env vars; change both sides
  together.
- **Old names inside generations.** Paths inside generations keep the old kbinbox names
  (`/root/.kbinbox`, `/usr/lib/kbinbox/{terminfo,nvidia}`, `99kbinboxctl`) so existing
  generations keep working. Don't rename them without a planned rebuild.

## Where things are

- `src/main.rs`
  - `load_manifest`: the YAML sections. `SOURCES` (github, gitlab, codeberg, forgejo, appimage,
    flathub, npm, pypi, cargo, go, gem, feed) are sources, ids checked by `source_id_ok`; `toolchains` goes to `tools::listed`, any
    other section is an environment. A new source also goes in `env_pkg::RESERVED`.
  - Forges: `release` fetches a release from any of `FORGES` and normalises it to GitHub's
    shape (`tag_name`, `assets[].browser_download_url`, `tarball_url`), so `pick_asset`,
    `asset` and `build` are shared. GitLab maps `assets.links`; `GITHUB_TOKEN` only reaches
    api.github.com. `pick_asset_for` takes arch and libc so tests set them; its sort key puts
    the musl and microarch-level terms where a glibc host's plain builds sort as before.
    `picker_regressions_from_ubi` holds ubi's asset lists: a picker change runs against them.
  - go: `resolve` walks the package path up with `go list -m -json P@latest` (the user's
    GOPROXY/GOPRIVATE; only "no matching versions"/"not found" walks up); `install` runs
    `go install PATH@V`; both through `go_cmd` (module cache `<store>/.go`, `-modcacherw`) with
    grabbit's own Go (`src/tools.rs`).
    GitLab ids are gitlab.com only: a dotted first part is a legal group name, never a host. gem: `gem install --install-dir`,
    then sh shims (`GEM_HOME`) for the gemspec's own `executables` (`gem_executables`).
  - `hold` (`Hold::Keep` / `Hold::Prefix`): not in `install_spec`, so editing a hold never
    reinstalls. `prepare_one` treats a refresh of a Keep as held (`ui::Change::Held`) and
    re-resolves a lock outside a prefix; `resolve` picks the prefix's newest from each
    source's version list (`newest_held`, numeric-aware `version_key`).
  - `remove` (main.rs) maps SOURCE:ID or a key to the YAML key and calls
    `search::remove_from_yaml` (the key's line plus everything more indented) or
    `remove_lib_from_yaml`; `save_edit` checks the result loads before renaming it over.
  - The package sources, `sync`, `update`, `check`, and `prune`, which skips environment
    store dirs, `bin`, `share` and dot-entries.
  - `sync`: `prepare_all` runs `prepare_one` (resolve + install into the package's own store
    dir) on up to 8 scoped threads (`SERIAL_KINDS` flathub and cargo one at a time; curl goes
    quiet); `commit_one` then links, locks and prints on the main thread in group order.
    Nothing in `prepare_one` may touch the lock, the profile or a shared path.
  - Hashes: `asset_hash` takes the forge `digest`, else the asset's line in a checksum file in
    the release (`is_checksum_file`, `checksum_for`). `verify:` (`verify_spec_ok`,
    `verify_signature`: `gh attestation verify` or `minisign` with `<url>.minisig`) runs after
    the hash check, before unpacking; it joins `install_spec` only when set, so existing specs
    don't change.
  - `ref` (forge entries with `build`): `ref_commit` resolves the branch/tag/commit through the
    forge's commits API to a sha and that commit's tarball; version `REF-sha7`. Joins
    `install_spec` only when set, like `verify`; `git_ref_ok` bars anything unsafe in a URL.
  - Environments without packages: `sync` runs `Ctx::sync_empty` (bootstrap's generation 0 and
    indexes, current = 0, nothing exported); dry-run uses `preview_empty`. A deleted section's
    store dir goes in `prune`.
  - Removals: `Lock.source` records the section; `sync` lists a removed package (`-`) in that
    group and passes it to `prune` as `reported`; locks without `source` fall back to prune's
    "removed" list. Env builds: `tee` feeds `Progress`, one in-place line on a terminal only.
  - `options:` (top-level, in RESERVED; `Options`, `read_options`): `completions`/`manpages`,
    both off. `refresh_share` rebuilds `<store>/share` from forge/feed installs and swaps it
    in like the profile; both off removes it.
  - `refresh_profile` builds the profile and removes legacy links from `$XDG_BIN_HOME`.
  - `dest` (github/feed): `link_dest` points the path at the install's single top-level dir
    (else the install dir), never over something grabbit didn't link; the lock records it so
    `commit_one` and the removal loop in `sync` unlink a moved or dropped dest. With `dest` and
    no `bin`, nothing goes on PATH.
  - pypi `libs:` entries: one venv for a library list. `uv pip compile` resolves the whole
    list; the lock keeps every pin, and the version is `<list hash>-<pins hash>`, so an edited
    list re-resolves on plain `sync`. `same_resolution` compares pins by `py_norm` (locks from
    pip have PyYAML, uv says pyyaml). Install is `uv pip install --no-deps <pins>`.
    `python`/`python3` link to sh shims (a symlinked venv python doesn't find its venv). A pypi
    venv uses its entry's `python:`, else `/usr/bin/python3` (`PYTHON`) by its versioned name,
    asked from the interpreter because Gentoo's is the python-exec wrapper; never PATH's.
- `src/tools.rs`: toolchains (node, go, python, uv). Each is an ordinary `Pkg`, key
  `TOOL@WANT`, src `toolchains:TOOL@WANT`, so lock, history, list and why need no special case.
  `listed` reads the `toolchains:` section; `fill_in` (end of `load_manifest`, and in `x`) sets
  `Pkg.runtime` and adds the unlisted ones as `Names::Hidden` (no commands, left out of `check`).
  `sync` runs in stages (`stage`: uv, the other toolchains, everything else), each prepared and
  committed before the next. `commit_one` points `<store>/.tools/KEY` and `.tools/KEY-LINE`
  (`node@lts-24`; LINE = Node major, Python minor: `line`) at the version. Venvs and npm shims
  name the KEY-LINE link, so a patch release moves it and needs no rebuild; a new line gets its
  own link, and the old link plus its store dir stay while an installed entry or one under `.x`
  runs on it (`tools::prune`, then `prune` keeps what `linked` returns). What an install runs on
  is in its marker (`OK_MARK`, written by `marker`): a toolchain's version, or the KEY-LINE name.
  `moved` compares that with `runs_on` and reinstalls at the same version (a `libs` list
  re-resolves). An empty marker = the system's python or node: npm is left alone until its next
  version, pypi moves when the entry gets a `python:`. `will_move` is the dry run's `moved`;
  `broken` spots a deleted toolchain; `for_here` swaps a lock URL from another CPU or libc.
  npm commands are `shims/` scripts that exec grabbit's node (`node_flags` reads the shebang) and
  append it to PATH. uv always runs in the store, so no project's uv.toml or pyproject applies.
- `src/needs.rs`: what an install misses on this machine. `look` asks each program's own loader
  (glibc: `LD_TRACE_LOADED_OBJECTS=1`, the file started directly so NixOS's stub or nix-ld answers;
  musl: `LOADER --list`), never a list of libraries, and `provider` asks dnf/apk/pacman/apt who has
  one. No program may run: a loader without a listing mode, or from inside the store, is not asked.
  `dead` commands are certain; `wrapped` (a script named like a program that can't start) and
  `parts` (programs, Python and Node extensions; `lib*.so` only through what links to it) are
  warnings. `install_working` (main.rs) runs it after `install`: when no command starts it tries
  `other_build` (the release's other libc, only if grabbit picked the asset), else deletes the
  install and fails, so an update keeps the old version. It writes `OK_MARK` only after the look. A
  lock whose URL is a musl build makes the next resolve prefer musl. `Prepared.notes` are the `!`
  lines; `doctor` runs `look` again. A toolchain that fails is one line for all its dependents
  (`waiting` in `sync`).
- `src/history.rs`: `record` (called in `sync` after the lock is saved, before `prune`) saves a
  changed lock as `<store>/.history/N.lock`, last `options: keep:` (default `KEEP`, 1); `kept_dirs` is what `prune` and the
  dry-run keep for those. `rollback` passes the merged generation to `sync` as `pins`, which
  only `prepare_all` reads, so output and the lock still compare against the current lock.
- `src/x.rs`: `grabbit x`, split off in `cli()` before argument parsing (args reach the command
  unparsed). Installs through `prepare_one` with a `Paths` whose store is `<store>/.x`, its own
  `x.lock` and `.lock` guard (not the store's write guard, so it runs during a sync); `x::prune`
  runs near the end of `sync`, before `tools::prune`, because its links keep store toolchains
  alive. Its toolchains are `.x/.tools/` links, to the store's own links when it has one, else to
  x's own copy (`provide`); `tools::find` falls back to them for `check`, `versions`
  and `add` before a first sync, and looks before it takes the `.x` lock, which a run holds. `versions`/`print_versions` (main.rs) share the per-source version
  lists with hold-prefix resolution (`releases`, `npm_versions`, `go_module`, ...).
- `src/list.rs`: `grabbit list` (one mise-style table: Package, Version, Source, Requested) and `info`, read-only like `why`.
- `src/search.rs`: `grabbit search` and `add`. Every source returns `Hit`s; remotes (npm,
  crates.io, PyPI exact name, the AUR per pacman env) run in scoped threads with a curl
  timeout and an hour's cache; environments use `Ctx::search_pkgs` (`apt-cache search` +
  `policy`, or `pacman -Ss`) on the current generation. `add_to_yaml` inserts text into
  packages.yaml without reserialising it, so comments survive; `add` re-loads the result
  before renaming it over the file, then runs `sync`. `Hit.pop` (0..1, log scale) ranks within
  a name-match tier; environment hits get `distro_pop` (pkgstats top 10,000 for pacman, absent = 0.3%;
  popcon `by_inst.gz` for apt, minus its Total row; cached a day as `popularity-BACKEND.json`)
  through `share(pct)`; `rank_pop` defaults the rest (Alpine, unknown) to 0.8. Popcon is Debian's,
  so Kali-only tools score near zero. `NAME@VERSION` (`parse_query`, `split_version`; chars from
  `hold_prefix`): `at_version` checks each name match's list from `versions` with `newest_held`,
  so the row shows what the hold installs, and sets `Hit.at`, which `spec()` appends for `add`;
  environments compare what their repos have (`repo_has`; apt through `madison`). Where entries can
  name a version (`Ctx::pins`: apt, apk) `Hit.at` is the exact version and `add` writes
  `NAME=VERSION` (`Ctx::pin` checks a typed one against `repo_versions`); `unpinned` gives the name back for the listed set,
  `list`, `info`, `remove`, `update` and the module's own packages. `APPLY` writes apt preferences
  (priority 1001) for each pin and its source's other packages, and removes them after
  `full-upgrade`, which would otherwise move them to a newer version the sources also have.
  The AUR refuses broad queries: `aur_by_name` takes the best names of `packages.gz` instead.
  `installable` leaves out releases without an AppImage, there and in `resolve`. `cached` keeps
  one fetch (or failure) per file across overlapping searches; `SEARCHING` keeps curl quiet
  under the picker and reads crate versions from the index instead of the API. `sync` warns when two plain packages link one command. The picker is
  `src/tui.rs` (ratatui, crossterm only): 200 ms debounce, each search on a scoped thread,
  stale results dropped by sequence number; it calls `process::exit` inside the scope so
  quitting never waits on a running curl, and Enter runs `grabbit add` as a child. `add lib:NAME` (`add_lib` in main.rs, `add_lib_to_yaml`) appends to
  the first `libs:` under `pypi:`, flow `[...]` or block `- x`; names compare by `py_norm`
  (PEP 503), and `pkgs_listed` marks libs as both `pypi:N` and `lib:N`.
- AppImages: the `appimage:` section (src `appimage:owner/repo`, resolved like github) picks the release's `.AppImage` (`pick_appimage`: no
  foreign arch token, own arch preferred); any downloaded `.appimage` is unpacked by
  `extract` with its own `--appimage-extract` into `squashfs-root/`, run through the
  `appimage-run` sh launcher (sets APPDIR). `export_appimage_desktop` writes
  `applications/grabbit-app-<name>.desktop` (Exec = profile bin, Icon = bundled file);
  `prune` removes entries whose package is gone. An unpacked Electron app (`electron_app`) gets
  one too, written from its product.json/package.json (`write_electron_desktop`). Search reads AppImageHub's `feed.json`
  (cached a day, GitHub-linked apps only, HTML stripped); `add appimage:OWNER/REPO` writes
  an `appimage:` entry via `add_keyed_to_yaml`, named by `appimage_key` (AppImageHub's app name, else the repo's).
- Flathub: the `flathub:` section (src `flathub:APP.ID`, checked by `flathub_id_ok`) shells out to the
  host `flatpak --user`. `resolve` parses `LC_ALL=C flatpak remote-info` (version = app
  version + 10 hex of the commit, `hash` = full commit, `url` = the app id, so a changed id
  re-resolves in `prepare_one`); `install` runs on every sync for flathub (re-pins hand updates):
  installs if missing, then `update --commit=` when the installed commit differs, and writes
  `flatpak-id` plus the `flatpak-run` launcher (`bins` links it like `appimage-run`). `export_flatpak_desktop` copies
  `$XDG_DATA_HOME/flatpak/exports/share/applications/ID.desktop` with the largest hicolor
  icon. `prune` calls `forget_flatpak` on every store dir it deletes: it uninstalls (`--unused`
  too) that dir's id unless an entry lists it, and a failed uninstall keeps the dir for a retry. Search posts to `flathub.org/api/v2/search`; `Hit::bare` is the id's last part,
  grouping is case-insensitive, and `Hit::key` (lowercase spec) checks the listed set.
  Tested only against a stub `flatpak` (no flatpak on the host yet).
- Modules: `env_pkg::MODULES` (kali, debian, ubuntu, arch, alpine, void, fedora), applied in `load_manifest`
  by section name or `module:` (`none` disables): its YAML `settings` fill keys the section
  lacks, its `packages` are added unless listed.
- Locale and fonts: `host_locales()` (`LOCALE_VARS` minus C/POSIX) goes into `render` (but
  `conf_body` drops `locales=()`, so it never triggers a rebuild: cron/ssh syncs differ) and the build env `LOCALES`; FIXUPS runs `localedef --no-archive` into
  `/usr/lib/locale/<lang>.<normcodeset>` (apt adds `locales` for the definitions) and makes
  the `/usr/local/share/fonts/host` mount point. The runner keeps your LANG/LC_* only when
  every one has its dir (or `$R/etc/alpine-release`), else `LC_ALL=C.UTF-8` (also for C/POSIX), and ro-binds
  `/usr/share/fonts` there outside builds and raw mode (and `/usr/share/{themes,icons}` onto
  `/usr/local/share/{themes,icons}`, mount points made by FIXUPS).
- `defaults:` (top-level, in RESERVED): settings for every env, applied in `load_manifest`
  after the section's own and before the module's; `packages`/`module` are refused there.
- Host extras: `Ctx::host_extras()` gives `trigger extra` lines from `display` (auto =
  `WAYLAND_DISPLAY`), the host `QT_QPA_PLATFORMTHEME=qt6ct` and `gpu` (auto = `host_gpus()`,
  PCI vendor ids in /sys/class/drm). Build env `EXTRAS`; each APPLY installs an extra whose
  trigger got installed (pacman marks them explicit). Rendered as `extras=()`, which
  `conf_body` drops like `locales=()`. `display`/`gpu` render only when not `auto`, so old
  configs don't rebuild. The runner reads `display` from gen.runtime: x11 unsets
  WAYLAND_DISPLAY, else sets `ELECTRON_OZONE_PLATFORM_HINT=auto` on Wayland.
- GPU: the runner binds every host NVIDIA library (ELF class decides `nvidia` or `nvidia/32`, read
  with `read -N5`, no forks) plus its icd/egl/gbm configs onto a tmpfs at `/usr/lib/kbinbox/nvidia`
  and sets the loader vars. pacman: `MULTILIB` adds [multilib] (x86_64) in builds and bootstrap;
  EXTRAS lines `@virtual pkg` are provider picks (`PACMAN_APPLY`: name `pkg` in the transaction
  when pacman's default provider of `virtual` is in the dependency closure); other backends' loops
  skip them, since `@x` is never installed.
- Host commands win: `populate_bins` skips a name the host has in /usr/bin, /bin, /usr/sbin or
  /sbin unless it is a listed package's name or under its `bin:` (logged as "left to the host").
- `glob_path` (main.rs): `*` in a `bin` path component, numeric-aware newest match. Feed
  `asset`: finds the file in a GitHub-style `assets` array, replacing `url`/`hash`.
- `src/env_pkg.rs`
  - `Ctx` holds one environment. `render` writes its config.
  - `build_bins` (with `linked_cmds`) decides the exported commands.
  - `flip` switches generations, and `export_desktop` writes the menu entries.
  - `switch_locked` builds; its shell scripts are `APPLY` (apt), `PACMAN_APPLY` (after the
    `AUR` functions), or `APK_BOOT` (sh: writes repositories, installs bash) then `APK_APPLY`,
    then `FIXUPS`, then `APT_TAIL` for apt.
  - apk: the listed specs plus base.list, bash, setpriv and tzdata are written to
    `/etc/apk/world` and `apk upgrade --available` commits it (installs and removes).
    `/etc/apk/cache` links to `/var/cache/apk`, which holds both the shared package cache and
    the indexes (`cache_dir` == `lists_dir` == `cache/apk`). `apk_db` parses
    `/lib/apk/db/installed` for versions and file lists; `apk_split` splits `name-ver-rN`;
    `search_cmd_provides` answers `env NAME search` from `cmd:` provides. `is_pacman()` is
    `backend == "pacman"`, not `!apt()`.
  - `bootstrap` (search-only): `make_gen0` (shared with `init`), then `INDEX_APT` /
    `INDEX_PACMAN` (a /tmp copy of pacman.conf without the sandbox options) / `INDEX_APK`
    (also installs bash and setpriv: the runner needs both to run as you) as namespace root
    on generation 0, writing into the shared lists dir; `current` -> gens/0 if unset.
    `validate` = `validate_env` (bootstrap uses only this) + the packages checks.
  - AUR: `aur/` packages go to `/root/.kbinbox/aur`, not `packages`; `aur_all` (in `AUR`) runs
    after `pacman -Suu`. Builds run as the generation's `aurbuild` user (a subuid on the host)
    in the build's tmpfs /tmp; deps from `.SRCINFO`, AUR-only ones through the RPC (`info`, then
    `search by=provides`). Everything installs `--asdeps`; the explicit marking and the
    `-Qdttq` orphan sweep then drop base-devel and makedepends. `pkg_name` maps a listed spec
    (`aur/x`, `repo/x`, apt `x=ver`) to the installed name.
  - Also `gc_locked`, `plan`, `search` (apt Contents index, `pacman -F`, apk `cmd:` provides,
    dnf filelists via `search_repo_files`; xbps has no file index, so a name search) and the
    image pull: `image_ref` gives (registry, repo, tag), Docker Hub by default; any other
    registry's anonymous token comes from its `/v2/` WWW-Authenticate challenge (`hub_token`).
  - xbps (Void, ghcr.io image): `XBPS_BOOT` (sh: sources, `xbps-install -Syu xbps`, bash) then
    `XBPS_APPLY`, which also installs util-linux and findutils (the base has neither) and marks
    auto/manual with `xbps-pkgdb`; indexes stay in the generation's own /var/db/xbps, only
    /var/cache/xbps is shared. dnf (Fedora): `DNF_APPLY` with keepcache and filelists into
    the shared /var/cache/libdnf5 (packages under `<repo>/packages/`), `dnf mark` for reasons;
    `sources` are refused. `USER_SETUP` falls back to writing /etc/passwd and /etc/group.
- `src/preview.rs` (`sync --dry-run`, plus `Ctx::preview_sync`), `src/doctor.rs`, `src/why.rs`:
  read-only, no write guard. `doctor` exits nonzero on a problem or a skipped check (lock held).
  `env NAME run -- CMD` is split off in `cli()` before option parsing and execs the runner.
- `src/ui.rs`: status output on stderr, coloured when it is a terminal (`NO_COLOR` turns it
  off). `sync` and `update` print one list per source (`✓` same, `+` new, `↑` old → new,
  `-` removed, `✗` failed), then each environment. A group with no changes is one
  `✓ up to date` line; a new generation lists its changed packages.yaml packages one by one,
  other packages as counts, then a grid of its packages and versions.
- `runner/grabbit-run`: bash plus bwrap, in three modes: build (namespace root), normal, and
  raw (hands off to `grabbit-raw`).
- `raw/src/main.rs`: the setuid helper. It uses openat2 with no symlinks, the new mount API,
  and drops to the caller with network capabilities only.

## Live state on this machine

- Config: `~/.config/grabbit/packages.yaml`
- Store: `~/.local/share/grabbit`. Kali is in `kali/`.
- Profile: `~/.local/share/grabbit/bin` holds every command, built by `refresh_profile` in
  `main.rs`. It is the one PATH entry, set in the dotfiles' `.zshenv`, `.zprofile` and reach's
  `config.zon` `.env`.
- The helper is installed at `/usr/local/libexec/grabbit-raw`.
