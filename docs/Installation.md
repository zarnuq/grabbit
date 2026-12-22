## Build and install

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
