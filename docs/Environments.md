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

A section named `kali`, `debian`, `ubuntu`, `arch`, `alpine`, `void` or `fedora` gets its backend, image and sources from a [module](Modules.md). Any other section names its module (`module: alpine`) or sets them itself.

A section with no packages is **bootstrapped** by `sync`: its image and package indexes, nothing installed, so `grabbit search void:NAME` works before you pick anything. `grabbit env void bootstrap` (any module name) does the same and adds the section to packages.yaml when it isn't there. Emptying a section's packages switches it back to generation 0 (nothing exported; the other generations stay for rollback), and deleting the section deletes the environment with its generations and menu entries.

```yaml
void:          # bootstrapped on the next sync
  packages:
```

## Settings

| Setting | Meaning |
|---|---|
| `backend` | `apt` (default), `pacman`, `apk`, `xbps` (Void) or `dnf` (Fedora) |
| `image` | the image for generation 0, `[registry/]name[:tag]`, pulled without a Docker daemon. Without a registry it is Docker Hub; `ghcr.io/void-linux/void-glibc` and other registries that allow anonymous pulls work too |
| `sources` | apt source lines, pacman mirror URLs, or apk or xbps repository URLs. For pacman, apk and xbps, empty keeps the image's own. dnf always uses the image's repositories |
| `module` | a [module](Modules.md) name, or `none` |
| `minimal` | Strip docs, man pages and translations. On by default |
| `recommends` | Also install apt Recommends, or dnf weak dependencies. Off by default |
| `exclude` | Path globs to leave out |
| `keep` | How many generations gc keeps, the current one included. Default 2. Changing it never rebuilds; it applies after the next build, or with `grabbit env NAME gc` |
| `auto_gc` | Run gc after each build. On by default. A generation a program still runs from is kept until a later gc |
| `testcmd` | Commands that must pass before a new generation goes live |
| `raw` | Commands that run with network capabilities, see Raw mode |
| `binds` | Host paths to mount inside |
| `ro_binds` | Host paths to mount read-only at the same absolute paths |
| `hooks` | Shell commands run inside each build |
| `elevate` | `doas` or `sudo`, for raw mode when the helper isn't setuid |
| `display` | `auto` (default: follow the host), `wayland` or `x11`. See Graphical apps |
| `gpu` | `auto` (default: the host's GPUs), `amd`, `intel`, `nvidia` or `none`. See Graphical apps |
| `home` | Somewhere else to store the environment. Raw mode then doesn't work |

A top-level `defaults:` section gives every environment settings it doesn't write itself, ahead of its module's:

```yaml
defaults:
  minimal: true
  keep: 3
```

Each package can take `testcmd` and `bin` (extra commands to put on `PATH`, or a rename: `bin: { certipy: certipy-ad }`). xbps and dnf take plain package names, which may have capitals (`perl-Text-CSV`).

### Pinning a version

| Environment | How |
|---|---|
| Kali, Debian, Ubuntu (apt), Alpine (apk) | `name=version` as the entry, with the exact version: `nmap=7.991+dfsg-1kali1:`. `grabbit add kali:nmap@7.991` or Enter on a `nmap@7.991` search writes it for you, and refuses a version the repos don't have |
| Arch (pacman) | no single packages; `sources` can hold every repo package at a date: `https://archive.archlinux.org/repos/2026/12/15/$repo/os/$arch`. `aur/` packages still build the newest |
| Void, Fedora | not supported |

With an apt pin, the packages built from the same source move to that version too, since they often need each other's exact version (`apache2` and `apache2-bin`).

A pin works while the repos still have that version. Once they drop it, the next build fails (apt says `Version '…' for 'nmap' was not found`) and the current generation stays live. Kali's default source, `kali-last-snapshot`, changes only with a Kali release.

You may not need one: a generation never changes by itself. Versions move when you run `grabbit update NAME` or change the section, and `grabbit env NAME rollback` goes back.

Void and Fedora differ from the others in a few ways:

- **Void** (`xbps`): the base image has no bash, `find` or user tools, so each build installs `bash`, `util-linux` and `findutils`. xbps has no index of which package ships which command, so `grabbit env NAME search CMD` lists packages *named* like the command instead.
- **Fedora** (`dnf`): each build also fetches the repositories' file lists into the shared cache, which `env NAME search CMD` reads. Downloaded packages stay in the shared cache (`keepcache`), so a rebuild downloads nothing new.

## Generations

Generation 0 is the bare image. Each build clones it, installs exactly the listed packages and their dependencies, runs the testcmds, and only then points `current` at the new generation. The exported commands and their runtime settings follow that pointer during a switch or rollback.

```sh
grabbit env arch list          # generations, with dates and package counts
grabbit env arch diff          # what changed between the last two
grabbit env arch rollback      # back to the previous one (or rollback N)
grabbit update arch            # rebuild with the newest packages
grabbit env arch gc 2          # delete old generations
```

The staging copy has independent files so package scripts cannot modify older generations through shared inodes. Grabbit hardlinks identical files after the build, so a file manager can overstate disk use. `du` over all generations at once counts each shared file once.

A section with no `packages:` is never built by `sync`. `grabbit env NAME bootstrap` pulls just the image and its package indexes, so `grabbit search NAME:QUERY` works before you install anything.

## Commands and menu entries

Use `grabbit env NAME run -- COMMAND [ARG]...` to select an environment explicitly. It can run commands that are absent from the profile or whose name another package owns. Arguments after `--` go to the environment command, and the command's exit status is returned to your shell. Configured `bin:` aliases and raw-mode settings still apply.

- A command is exported when it is in a listed package's file list, or when it is a link in a bin directory that resolves to such a file. That covers update-alternatives links and Metasploit's `msf*` links.
- A command the host already has in `/usr/bin`, `/bin`, `/usr/sbin` or `/sbin` stays the host's, so inetutils can't replace your `hostname`. The exceptions are a listed package's own name (`hashcat:` exports `hashcat`) and anything under the package's `bin:` (`netcat-openbsd: { bin: [nc] }`). The build log names the commands it left to the host.
- Exported commands go in `~/.local/share/grabbit/<env>/bin`, and the profile links to them.
- A `.desktop` file whose program is an exported command is installed as `~/.local/share/applications/grabbit-<env>-*.desktop`, with `Exec` and `Icon` pointing into the environment. Each command gets one entry; when several files run the same command, one that menus show wins over a hidden one (`NoDisplay=true`). For Kali, `kali-menu` (included by the kali module) provides entries for tools that don't ship their own, such as Ghidra.
- `grabbit env NAME search CMD` finds which package provides a command.

## Background processes

A command returns as soon as it exits. A daemon it started (`rbw-agent`, `adb`), or an app whose launcher forks, keeps running, as on the host. Killing the command while it runs (Ctrl+C, `timeout`, closing the terminal) also kills everything it started. Each call has its own PID namespace, so a later call reaches a daemon through its socket, not by PID; stop a leftover one from the host with `pkill`. It keeps using the generation it started from, which `gc` may later delete: restart it after an update.

## Locale, time zone and fonts

- **Locale:** each build compiles your locales (`LANG` and any `LC_*`, as set when that build runs), and commands then run with your locale instead of `C.UTF-8`. A changed locale lands with the next build. If a generation lacks one of your locales, commands fall back to `C.UTF-8`. Alpine (musl) takes any locale name but sorts like C.
- **Time zone:** passed as `TZ`, from your `/etc/localtime`.
- **Fonts:** the host's `/usr/share/fonts` is mounted read-only at `/usr/local/share/fonts/host`, where fontconfig looks. Your `~/.local/share/fonts` and `~/.config/fontconfig` are visible anyway.
- **Themes and icons:** the host's `/usr/share/themes` and `/usr/share/icons` are mounted read-only under `/usr/local/share`. Your `~/.local/share/themes`, `~/.local/share/icons` and `~/.config/gtk-3.0` are visible anyway, so GTK apps get your theme, icons and cursor.

## Graphical apps

Each build adds packages that follow the host, only where something that needs them is installed:

| When | Added |
|---|---|
| Qt is installed and `display` is `auto` or `wayland` | the Qt Wayland plugin: `qt6-wayland`/`qtwayland5` (apt), `qt6-wayland`/`qt5-wayland` (pacman), `qt6-qtwayland`/`qt5-qtwayland` (apk) |
| The host sets `QT_QPA_PLATFORMTHEME=qt6ct` and Qt 6 is installed | `qt6ct` |
| An AMD or Intel GPU (`gpu: auto` finds them in `/sys/class/drm`) and the OpenCL loader is installed | `mesa-opencl-icd`/`intel-opencl-icd` (apt), `opencl-mesa`/`intel-compute-runtime` (pacman) |
| An AMD or Intel GPU and the Vulkan loader is installed | `mesa-vulkan-drivers` (apt, dnf), `vulkan-radeon`/`vulkan-intel` and their `lib32-` twins (pacman), `mesa-vulkan-radeon`/`mesa-vulkan-intel` (xbps), `mesa-vulkan-ati`/`mesa-vulkan-intel` (apk) |

Like locales, these extras follow the machine that runs the build and never trigger a rebuild on their own. OpenGL comes with Mesa, which GUI packages pull in anyway.

### NVIDIA

An NVIDIA GPU needs no driver package: the driver's libraries must match its kernel module, so commands use the host's own. When `/dev/nvidiactl` exists, the runner mounts every host NVIDIA library (OpenGL, EGL, Vulkan, GBM, OpenCL, CUDA, NVENC) at `/usr/lib/kbinbox/nvidia`, 32-bit ones at `/usr/lib/kbinbox/nvidia/32`, with the driver's Vulkan, EGL and Wayland config files, and points the loaders there (`LD_LIBRARY_PATH`, `VK_ADD_DRIVER_FILES`, `__EGL_VENDOR_LIBRARY_DIRS`, `__EGL_EXTERNAL_PLATFORM_CONFIG_DIRS`, `GBM_BACKENDS_PATH`). A driver update on the host applies to the next command, with no rebuild. 32-bit apps (Steam, Wine) need the host's 32-bit driver: on Gentoo, `abi_x86_32` on `x11-drivers/nvidia-drivers`.

### Steam and other games (pacman)

Pacman environments enable Arch's `[multilib]` repo on x86_64, so `steam` and `wine` and their `lib32-` libraries install:

```yaml
arch:
  packages:
    steam:
    prismlauncher:
```

Steam depends on "a Vulkan driver", and pacman would pick `nvidia-utils` on its own, whose version never matches your kernel module. grabbit names this machine's driver instead: `vulkan-radeon` (AMD), `vulkan-intel` (Intel), or the tiny `vulkan-nouveau` on NVIDIA, which shows no device beside the proprietary driver the runner mounts. Steam runs each game in its own container (pressure-vessel) inside the environment; that needs unprivileged user namespaces, which the runner already uses.

At run time, `display: x11` selects native X11 or XWayland, depending on the session. In `auto`, a stale Wayland socket falls back to X11 when `DISPLAY` is set. In a working Wayland session Electron and Chromium apps get `ELECTRON_OZONE_PLATFORM_HINT=auto` by default. Qt Wayland packages are selected on the next generation build, including when that build runs on X11.

### Opening files and links

In a desktop session, normal environments with a store visible inside the environment get an `xdg-open` wrapper on PATH. With `gdbus` and `gio` inside the environment, it asks the host OpenURI portal to open URLs, files and directories. The host desktop picks the handler. When OpenURI or its client tools are unavailable, the wrapper uses the environment's `xdg-open` or `gio open`. Apps with their own desktop integration may call a portal or opener directly. Run `grabbit doctor` from the desktop session to check the display and advertised portal interfaces, including FileChooser and ScreenCast.

Exported desktop entries use their `Exec` fallback for D-Bus-activatable apps. Desktop actions are kept in their original order when their commands can run inside the environment. An entry that only supports D-Bus activation still needs an executable launcher to be exported.

For files outside your home and the standard shared paths, add the mount explicitly:

```yaml
arch:
  ro_binds:
    - /mnt/photos
  binds:
    - /mnt/projects
```

Make the paths available on the host before building the generation so grabbit can prepare their mount points. In normal mode the examples expose photos read-only and projects read-write. Raw mode uses its own mount handling and has no support for `ro_binds`.

## The AUR

`aur/NAME` packages (pacman environments only) are built with makepkg after the repo install, as an unprivileged build user inside the build sandbox. AUR dependencies are built first, repo ones come from pacman, and build tools are removed afterwards. Built packages are cached by version, so a rebuild with no AUR change reinstalls without compiling. `grabbit update arch` picks up new AUR versions.

A PKGBUILD is code from strangers: read it on aur.archlinux.org before listing a package.

## Raw mode

Commands in `raw:` run through the root-owned `/usr/local/libexec/grabbit-raw` helper as you with `CAP_NET_RAW`, `CAP_NET_ADMIN` and `CAP_NET_BIND_SERVICE`. These capabilities allow raw sockets, monitor mode and low ports. The helper selects an environment by name under `~/.local/share/grabbit` and drops its other privileges before running a command in the generation.

Raw commands are the exception to background processes outliving their command: the helper waits until everything the command started has exited.

For a sudo-based setup, install the executable without setuid and set `elevate: sudo` in the environment. The runner invokes sudo on the absolute helper path. `grabbit-run sudo COMMAND` also selects raw mode explicitly. Start the runner and its exported commands as your regular user.

```sh
(cd raw && cargo build --release)
sudo install -D -o root -g root -m 0755 raw/target/release/grabbit-raw /usr/local/libexec/grabbit-raw
```

For a setuid installation, use mode `4750` and a dedicated group containing only users who should receive the host network capabilities. Every member of the helper's group can run it.

To build a helper without a host ELF interpreter dependency, set `RUSTFLAGS='-C target-feature=+crt-static'` on the cargo build command.

On NixOS, build the dynamic helper with the NixOS toolchain so it uses that system's loader. For a helper built on another machine, use a static build compatible with the VM's CPU.
