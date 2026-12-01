#!/bin/sh
# Install the latest standalone release into ~/.local/bin. Set LORE_VERSION
# to a release tag or LORE_BIN_DIR to choose another installation directory.
set -eu

download() {
    curl -q --fail --silent --show-error --location --proto '=https' --proto-redir '=https' "$@"
}

main() {
    os=$(uname -s)
    machine=$(uname -m)
    case "$os/$machine" in
        Darwin/arm64|Darwin/aarch64) target=aarch64-apple-darwin ;;
        Darwin/x86_64) target=x86_64-apple-darwin ;;
        Linux/x86_64) target=x86_64-unknown-linux-gnu ;;
        *) echo "Unsupported Lore platform: $os/$machine" >&2; exit 1 ;;
    esac

    releases=https://github.com/hsusul/lore/releases
    version=${LORE_VERSION:-}
    if [ -z "$version" ]; then
        location=$(download --head --output /dev/null --write-out '%{url_effective}' "$releases/latest")
        case "$location" in
            "$releases/tag/"*) version=${location#"$releases/tag/"} ;;
            *) echo 'Could not resolve the latest Lore release tag.' >&2; exit 1 ;;
        esac
    fi
    case "$version" in
        v[0-9]*) ;;
        *) echo 'Expected a release tag such as v1.0.0.' >&2; exit 1 ;;
    esac
    case "$version" in
        *[!a-zA-Z0-9._-]*) echo 'Invalid character in release tag.' >&2; exit 1 ;;
    esac

    package=lorectl-$version-$target
    archive=$package.tar.gz
    url=$releases/download/$version
    temp=$(mktemp -d "${TMPDIR:-/tmp}/lore-bootstrap.XXXXXX")
    trap 'rm -rf "$temp"' EXIT
    trap 'exit 1' HUP INT TERM

    download --output "$temp/SHA256SUMS" "$url/SHA256SUMS"
    expected=$(awk -v file="$archive" '$2 == file { print $1 }' "$temp/SHA256SUMS")
    if [ "${#expected}" -ne 64 ]; then
        echo "Missing or invalid SHA256SUMS entry for $archive" >&2
        exit 1
    fi
    download --output "$temp/$archive" "$url/$archive"
    if command -v sha256sum >/dev/null 2>&1; then
        checksum=$(sha256sum < "$temp/$archive")
    else
        checksum=$(shasum -a 256 < "$temp/$archive")
    fi
    if [ "${checksum%% *}" != "$expected" ]; then
        echo "Checksum mismatch for $archive" >&2
        exit 1
    fi

    tar -xzf "$temp/$archive" -C "$temp" "$package/lore" "$package/install-cli.sh"
    dest=${LORE_BIN_DIR:-"$HOME/.local/bin"}
    sh "$temp/$package/install-cli.sh" "$temp/$package/lore" "$dest"
    printf 'Installed Lore %s in %s\n' "$version" "$dest"
}

main "$@"
