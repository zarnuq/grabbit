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
| npm / pypi / go entries | nothing extra: grabbit fetches Node, uv, Python and Go itself (see [Toolchains](Toolchains.md)) |
| cargo / gem entries | `cargo`, `gem` (ruby), and a C compiler for packages that build native code |
| environments | `bwrap`, `unshare` (util-linux newer than 2.39, so not Ubuntu 24.04's), `hardlink`, and entries for you in `/etc/subuid` and `/etc/subgid` |
| `flathub:` entries | `flatpak` from your distro's packages |
| AppImages | nothing extra: no FUSE, no libappimage |

grabbit writes its sandbox runner into the store (`.grabbit-run`) by itself.

## Starting over

`grabbit sync` alone rebuilds everything from scratch: delete `~/.local/share/grabbit` and run it again.
