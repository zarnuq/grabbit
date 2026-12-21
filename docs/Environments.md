Any section of `packages.yaml` that isn't a source is an **environment**: a distro's packages built together into one root filesystem, with numbered generations you can roll back. Commands from the packages you list go on your `PATH` and run sandboxed through bubblewrap, with your home, `/tmp` and `/run` visible, as if they were installed on the host.

```yaml
kali:
  raw: [tcpdump, responder]
  testcmd: ["python3 -c 'import impacket'"]
  packages:
    nmap: { testcmd: nmap --version }
    wireshark:
    certipy-ad: { bin: { certipy: certipy-ad } }   # rename a command

arch:
  packages:
    ripgrep:
    aur/termius:                     # from the AUR

tools:
  module: alpine
  packages:
    jq=1.8.2-r0:                     # pin a version
```

A section named `kali`, `debian`, `ubuntu`, `arch` or `alpine` gets its backend, image and sources from a [module](Modules.md). Any other section names its module (`module: alpine`) or sets them itself.

## Settings

| Setting | Meaning |
|---|---|
| `backend` | `apt` (default), `pacman` or `apk` |
| `image` | Docker Hub image for generation 0, `name[:tag]`, pulled without a Docker daemon |
| `sources` | apt source lines, pacman mirror URLs, or apk repository URLs. For pacman and apk, empty keeps the image's own |
| `module` | a [module](Modules.md) name, or `none` |
| `minimal` | Strip docs, man pages and translations. On by default |
| `recommends` | Also install apt Recommends. Off by default |
| `exclude` | Path globs to leave out |
| `keep` | How many generations gc keeps. Default 3 |
| `auto_gc` | Run gc after each build. On by default |
| `testcmd` | Commands that must pass before a new generation goes live |
| `raw` | Commands that run with network capabilities, see Raw mode |
| `binds` | Host paths to mount inside |
| `hooks` | Shell commands run inside each build |
| `elevate` | `doas` or `sudo`, for raw mode when the helper isn't setuid |
| `home` | Somewhere else to store the environment. Raw mode then doesn't work |

Each package can take `testcmd` and `bin` (extra commands to put on `PATH`, or a rename: `bin: { certipy: certipy-ad }`). Pin a version with `name=version`.

## Generations

Generation 0 is the bare image. Each build clones it, installs exactly the listed packages and their dependencies, runs the testcmds, and only then points `current` at the new generation. If anything fails, the old generation stays current.

```sh
grabbit env arch list          # generations, with dates and package counts
grabbit env arch diff          # what changed between the last two
grabbit env arch rollback      # back to the previous one (or rollback N)
grabbit update arch            # rebuild with the newest packages
grabbit env arch gc 2          # delete old generations
```

Files identical across generations are hardlinked, so a file manager overstates the disk use. `du` over all generations at once counts each file only once.

A section with no `packages:` is never built by `sync`. `grabbit env NAME bootstrap` pulls just the image and its package indexes, so `grabbit search NAME:QUERY` works before you install anything.

## Commands and menu entries

- A command is exported when it is in a listed package's file list, or when it is a link in a bin directory that resolves to such a file. That covers update-alternatives links and Metasploit's `msf*` links.
- Exported commands go in `~/.local/share/grabbit/<env>/bin`, and the profile links to them.
- A `.desktop` file whose program is an exported command is installed as `~/.local/share/applications/grabbit-<env>-*.desktop`, with `Exec` and `Icon` pointing into the environment. For Kali, `kali-menu` (included by the kali module) provides entries for tools that don't ship their own, such as Ghidra.
- `grabbit env NAME search CMD` finds which package provides a command.

## Locale, time zone and fonts

- **Locale:** each build compiles your locales (`LANG` and any `LC_*`, as set when that build runs), and commands then run with your locale instead of `C.UTF-8`. A changed locale lands with the next build. If a generation lacks one of your locales, commands fall back to `C.UTF-8`. Alpine (musl) takes any locale name but sorts like C.
- **Time zone:** passed as `TZ`, from your `/etc/localtime`.
- **Fonts:** the host's `/usr/share/fonts` is mounted read-only at `/usr/local/share/fonts/host`, where fontconfig looks. Your `~/.local/share/fonts` and `~/.config/fontconfig` are visible anyway.

## The AUR

`aur/NAME` packages (pacman environments only) are built with makepkg after the repo install, as an unprivileged build user inside the build sandbox. AUR dependencies are built first, repo ones come from pacman, and build tools are removed afterwards. Built packages are cached by version, so a rebuild with no AUR change reinstalls without compiling. `grabbit update arch` picks up new AUR versions.

A PKGBUILD is code from strangers: read it on aur.archlinux.org before listing a package.

## Raw mode

Commands in `raw:` run through `/usr/local/libexec/grabbit-raw`, a small static helper that runs them as you with only `CAP_NET_RAW`, `CAP_NET_ADMIN` and `CAP_NET_BIND_SERVICE`: enough for raw sockets, monitor mode and low ports. It picks the environment by name under `~/.local/share/grabbit`, never by path, and executes nothing from the generation while privileged. Install it:

```sh
(cd raw && cargo build --release)
sudo install -D -o root -g "$(id -gn)" -m 4750 raw/target/release/grabbit-raw /usr/local/libexec/grabbit-raw
```
