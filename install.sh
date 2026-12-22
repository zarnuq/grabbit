#!/bin/sh
# Installs the newest grabbit release binary:
#   curl -fsSL https://raw.githubusercontent.com/zarnuq/grabbit/main/install.sh | sh
# GRABBIT_BIN sets the install dir (default ~/.local/bin). An existing packages.yaml is never
# touched; without one, the example config is put in place for you to edit.
set -eu

main() {
    repo=zarnuq/grabbit
    bin=${GRABBIT_BIN:-$HOME/.local/bin}
    config=${XDG_CONFIG_HOME:-$HOME/.config}/grabbit
    profile=${XDG_DATA_HOME:-$HOME/.local/share}/grabbit/bin

    [ "$(uname -s)" = Linux ] || die "grabbit runs on Linux only"
    case $(uname -m) in
        x86_64 | amd64) arch=x86_64 ;;
        aarch64 | arm64) arch=aarch64 ;;
        *) die "no prebuilt binary for $(uname -m); build from source: https://github.com/$repo#install" ;;
    esac
    for t in curl tar sha256sum; do
        command -v "$t" >/dev/null || die "needs $t"
    done

    asset=grabbit-$arch-unknown-linux-musl.tar.gz
    url=https://github.com/$repo/releases/latest/download/$asset
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT INT TERM

    echo "downloading $asset"
    curl -fsSL -o "$tmp/$asset" "$url"
    curl -fsSL -o "$tmp/$asset.sha256" "$url.sha256"
    (cd "$tmp" && sha256sum -c --quiet "$asset.sha256") || die "checksum mismatch for $asset"
    tar -xzf "$tmp/$asset" -C "$tmp" grabbit
    mkdir -p "$bin"
    # by rename: a running grabbit keeps its old inode
    install -m755 "$tmp/grabbit" "$bin/.grabbit.new"
    mv -f "$bin/.grabbit.new" "$bin/grabbit"
    echo "installed $("$bin/grabbit" --version) to $bin/grabbit"

    if [ -e "$config/packages.yaml" ]; then
        echo "kept $config/packages.yaml"
    else
        mkdir -p "$config"
        curl -fsSL -o "$config/packages.yaml" "https://raw.githubusercontent.com/$repo/main/packages.example.yaml"
        echo "wrote the example config to $config/packages.yaml: edit it, then run grabbit sync"
    fi

    case :$PATH: in
        *":$bin:"*) ;;
        *) echo "note: $bin is not on your PATH" ;;
    esac
    case :$PATH: in
        *":$profile:"*) ;;
        *) echo "note: add the profile to PATH: export PATH=\"$profile:\$PATH\"" ;;
    esac
}

die() {
    echo "install.sh: $*" >&2
    exit 1
}

# everything runs from here, so a download cut short runs nothing
main "$@"
