## Install a prebuilt binary

Every push to `main` builds static binaries for x86_64 and aarch64 Linux and publishes them as a [release](https://github.com/zarnuq/grabbit/releases). They have no library dependencies, so they run on any distro.

```sh
a=grabbit-$(uname -m)-unknown-linux-musl.tar.gz
cd "$(mktemp -d)"
curl -fsSLO "https://github.com/zarnuq/grabbit/releases/latest/download/$a"
curl -fsSLO "https://github.com/zarnuq/grabbit/releases/latest/download/$a.sha256"
sha256sum -c "$a.sha256" && tar -xzf "$a" && install -Dm755 grabbit ~/.local/bin/grabbit
mkdir -p ~/.config/grabbit
curl -fsSL https://raw.githubusercontent.com/zarnuq/grabbit/main/packages.example.yaml -o ~/.config/grabbit/packages.yaml   # then edit
grabbit sync
```

To update, run the same commands again. The raw-mode helper (`grabbit-raw`) isn't included; it is installed setuid root, so build it from source (see [Environments](Environments.md)).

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
| npm / pypi / cargo / go / gem entries | `npm`, `python3`, `cargo`, `go`, `gem` (ruby) |
| environments | `bwrap`, `unshare`, `hardlink`, and entries for you in `/etc/subuid` and `/etc/subgid` |
| `flathub:` entries | `flatpak` from your distro's packages |
| AppImages | nothing extra: no FUSE, no libappimage |

grabbit writes its sandbox runner into the store (`.grabbit-run`) by itself.

## Starting over

`grabbit sync` alone rebuilds everything from scratch: delete `~/.local/share/grabbit` and run it again.
