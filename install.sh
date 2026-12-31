#!/bin/sh
# Install or update cfleet in ~/.local, without root:
#   curl -fsSL https://raw.githubusercontent.com/ishaanrajiv/cfleet/main/install.sh | sh
# CFLEET_VERSION=v1.2.3 picks a release, CFLEET_PREFIX=/some/folder another place.
# It downloads one archive, checks its SHA-256 and runs `cfleet install` from it.
set -eu
main() {
    case "$(uname -sm)" in
        "Linux x86_64") platform=linux-x86_64 ;;
        "Linux aarch64") platform=linux-aarch64 ;;
        "Darwin arm64") platform=macos-aarch64 ;;
        "Darwin x86_64") platform=macos-x86_64 ;;
        *) echo "cfleet runs on Linux and macOS, on x86-64 and Arm64. This is $(uname -sm)." >&2; exit 1 ;;
    esac
    releases=https://github.com/ishaanrajiv/cfleet/releases
    if [ -n "${CFLEET_VERSION:-}" ]; then from="$releases/download/$CFLEET_VERSION"; else from="$releases/latest/download"; fi
    from="${CFLEET_DOWNLOAD:-$from}"
    file="cfleet-$platform.tar.gz"
    dir=$(mktemp -d)
    trap 'rm -rf "$dir"' EXIT
    curl -fsSL "$from/$file" -o "$dir/$file"
    curl -fsSL "$from/SHA256SUMS" -o "$dir/SHA256SUMS"
    want=$(awk -v f="$file" '$2 == f { print $1 }' "$dir/SHA256SUMS")
    got=$( (sha256sum "$dir/$file" 2>/dev/null || shasum -a 256 "$dir/$file") | cut -d ' ' -f 1)
    if [ -z "$want" ] || [ "$want" != "$got" ]; then
        echo "The download doesn't match its checksum. Nothing was installed." >&2
        exit 1
    fi
    tar -xzf "$dir/$file" -C "$dir"
    "$dir/cfleet-$platform/cfleet" install ${CFLEET_PREFIX:+--prefix "$CFLEET_PREFIX"}
    echo "Next: cfleet init, then cfleet add <ssh-name> for each other machine."
}
# The last line, so a download that breaks off runs nothing.
main
