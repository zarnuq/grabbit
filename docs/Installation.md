## Install a prebuilt binary

Every push to `main` builds static binaries for x86_64 and aarch64 Linux and publishes them as a [release](https://github.com/zarnuq/grabbit/releases). They have no library dependencies, so they run on any distro.

```sh
curl -fsSL https://raw.githubusercontent.com/zarnuq/grabbit/main/install.sh | sh
$EDITOR ~/.config/grabbit/packages.yaml
grabbit sync
```

[`install.sh`](../install.sh) downloads `grabbit-<arch>-unknown-linux-musl.tar.gz` from the latest release, checks it against its `.sha256`, and installs `grabbit` into `~/.local/bin` (set `GRABBIT_BIN` for another directory). When you have no `packages.yaml`, it writes a starter that lists only grabbit itself (`github: grabbit: zarnuq/grabbit`), so after your first `sync` grabbit is a package like any other and `grabbit update` updates it; the profile copy wins once the profile comes first on `PATH`. It never runs `sync`: it ends by telling you to tailor `packages.yaml`, then run `grabbit sync`. Without the starter entry, run `install.sh` again to update. The raw-mode helper (`grabbit-raw`) isn't included; it is installed setuid root, so build it from source (see [Environments](Environments.md)).

## Build from source

```sh
git clone https://github.com/zarnuq/grabbit
cd grabbit
cargo build --release
install -m755 target/release/grabbit ~/.local/bin/grabbit
mkdir -p ~/.config/grabbit
cp packages.example.yaml ~/.config/grabbit/packages.yaml   # then edit
grabbit sync
```

Then put the profile on your `PATH`:

```sh
export PATH="$HOME/.local/share/grabbit/bin:$PATH"
```

## Requirements

| For | Needs |
|---|---|
| everything | `curl`, `tar`, `unzip`, `sha256sum` |
| npm / pypi / go entries | no Node, uv, Python or Go: grabbit fetches them itself (see [Toolchains](Toolchains.md)). Node needs a library or two that a minimal system may lack; grabbit names them (see [Missing libraries](#missing-libraries)) |
| cargo / gem entries | `cargo`, `gem` (ruby), and a C compiler for packages that build native code |
| environments | `bwrap`, `unshare` (util-linux newer than 2.39, so not Ubuntu 24.04's), `hardlink`, and entries for you in `/etc/subuid` and `/etc/subgid` |
| `flathub:` entries | `flatpak` from your distro's packages |
| AppImages | nothing extra: no FUSE, no libappimage |

grabbit writes its sandbox runner into the store (`.grabbit-run`) by itself.

## Missing libraries

Most prebuilt programs use a few of your system's libraries, and a minimal server or container may lack one. After installing a package, grabbit asks your system's loader what each of its programs still needs, as `ldd` does, without running them:

```
✗ node@lts   can't start here: libatomic.so.1 is missing (install libatomic1 with apt)
```

- **Nothing in it starts:** the package counts as failed. An update that can't start leaves you on the version that works. When a release has a build for the other libc (usually self-contained), grabbit tries that one first, and stays with it for later versions.
- **Only some of it can't start:** a `!` line under the package says what and why. It is a warning; you may never use that part.
- **The package to install** is named when your package manager knows it: apt, dnf, apk, and pacman once `pacman -Fy` has run. grabbit never installs it for you.
- **Later:** `grabbit doctor` checks everything again, for when a system update took a library away.

It can't see libraries that a program loads only while running (pgcli and PostgreSQL's `libpq`, for one), plugins, or other programs it starts.

**Electron apps** (Obsidian, Kiro and most editors built on VS Code) need desktop libraries such as CUPS (`libcups`), NSS (`libnss3`, `libnspr4`) and GTK, even if you never print. A normal desktop usually has them. A minimal one (a bare window manager, or Gentoo without printing) may not: install the ones grabbit lists. On Gentoo, where it can't name the packages, those are usually `net-print/cups`, `dev-libs/nss` and `dev-libs/nspr`; the CUPS service doesn't have to run. An Electron app from a release or feed gets a menu entry, `~/.local/share/applications/grabbit-app-NAME.desktop`, made from the app's own name and icon.

**NixOS** doesn't start programs built for other distros at all until its configuration has `programs.nix-ld.enable = true;`. Without it, only self-contained builds work, and grabbit takes those where a release has them. With it, a library reported as missing goes in `programs.nix-ld.libraries`.

## Starting over

`grabbit sync` alone rebuilds everything from scratch: delete `~/.local/share/grabbit` and run it again.
