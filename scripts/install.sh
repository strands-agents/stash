#!/bin/sh
# Install the latest stash release into ~/.local/bin:
#
#   curl -fsSL https://github.com/strands-agents/stash/releases/latest/download/install.sh | sh
set -eu

release_url="https://github.com/strands-agents/stash/releases/latest/download"
bin_dir="$HOME/.local/bin"

fail() {
    echo "stash install: $*" >&2
    exit 1
}

# The whole script is one function that the last line calls, so a download that
# stops early runs nothing.
main() {
    platform="$(uname -s) $(uname -m)"
    case "$platform" in
        "Linux x86_64") target=x86_64-unknown-linux-gnu ;;
        "Linux aarch64" | "Linux arm64") target=aarch64-unknown-linux-gnu ;;
        "Darwin arm64") target=aarch64-apple-darwin ;;
        *) fail "no prebuilt binary for $platform; build from source instead" ;;
    esac

    # The Linux binaries link against glibc, so they do not start on musl.
    if [ "$(uname -s)" = Linux ] && ldd --version 2>&1 | grep -qi musl; then
        fail "the Linux binaries need glibc; build from source on musl"
    fi

    if command -v sha256sum >/dev/null 2>&1; then
        check_sha256() { sha256sum -c "$1"; }
    elif command -v shasum >/dev/null 2>&1; then
        check_sha256() { shasum -a 256 -c "$1"; }
    else
        fail "sha256sum or shasum is needed to check the download"
    fi

    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT

    asset="stash-$target.tar.gz"
    echo "Downloading $asset"
    for file in "$asset" "$asset.sha256"; do
        curl -fsSL "$release_url/$file" -o "$tmp/$file" || fail "could not download $file from $release_url"
    done
    (cd "$tmp" && check_sha256 "$asset.sha256" >/dev/null) ||
        fail "the checksum of $asset does not match"
    tar -xzf "$tmp/$asset" -C "$tmp"

    # A rename replaces the file and leaves a running daemon's binary intact; a
    # copy over it fails with "Text file busy" on Linux.
    upgrade=false
    [ -e "$bin_dir/stash" ] && upgrade=true
    mkdir -p "$bin_dir"
    cp "$tmp/stash-$target/stash" "$bin_dir/.stash.new"
    chmod 0755 "$bin_dir/.stash.new"
    # A binary that does not start here must not replace one that does.
    if ! version=$("$bin_dir/.stash.new" --version); then
        rm -f "$bin_dir/.stash.new"
        fail "the downloaded binary does not start on this system"
    fi
    mv -f "$bin_dir/.stash.new" "$bin_dir/stash"
    echo "Installed $version at $bin_dir/stash"

    if [ "$upgrade" = true ]; then
        echo "A running daemon keeps the old binary. Restart it: stash daemon stop && stash daemon start"
    fi
    case ":$PATH:" in
        *":$bin_dir:"*) ;;
        *) echo "Add $bin_dir to your PATH: export PATH=\"$bin_dir:\$PATH\"" ;;
    esac
}

main "$@"
