#!/bin/bash
# Gate tagged macOS releases on Apple's ticket for the executable in the tarball.
set +x
set -euo pipefail

fail() {
  printf 'notarize-macos: %s\n' "$*" >&2
  exit 1
}

[[ $# == 3 ]] || fail "usage: notarize-macos.sh <target> <signed-executable> <release-tarball>"
target=$1
signed=$2
archive=$3
case "$target" in
  aarch64-apple-darwin) arch=arm64 ;;
  x86_64-apple-darwin) arch=x86_64 ;;
  *) fail "unsupported macOS target" ;;
esac
package=${archive##*/}
[[ "$package" == lorectl-*-"$target".tar.gz ]] || fail "archive name does not match the target"
package=${package%.tar.gz}

: "${LORE_SIGNING_TEAM_ID:?Set the Apple Developer team ID}"
: "${LORE_NOTARY_KEY_ID:?Set the App Store Connect team key ID}"
: "${LORE_NOTARY_ISSUER_ID:?Set the App Store Connect issuer UUID}"
: "${LORE_NOTARY_KEY_P8:?Set the base64-encoded App Store Connect team key}"
key_p8=$LORE_NOTARY_KEY_P8
unset LORE_NOTARY_KEY_P8

umask 077
scratch=$(mktemp -d "${RUNNER_TEMP:?Set the runner temp directory}/lore-notary.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
mkdir "$scratch/unpacked" "$scratch/payload" "$scratch/zip-verify"
tar -xzf "$archive" -C "$scratch/unpacked" "$package/lore"
executable="$scratch/unpacked/$package/lore"
[[ -f "$executable" && ! -L "$executable" && -x "$executable" ]] ||
  fail "archive is missing the executable"
cmp -s "$signed" "$executable" || fail "archive executable does not match the signed build"
codesign --verify --strict -R '=anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists' "$executable" ||
  fail "archive executable failed Developer ID verification"
[[ "$(lipo -archs "$executable")" == "$arch" ]] || fail "archive executable has the wrong architecture"
signature=$(codesign --display --verbose=4 --arch "$arch" "$executable" 2>&1) ||
  fail "could not inspect the archive executable's signature"
team=$(awk -F= '$1 == "TeamIdentifier" {print $2}' <<< "$signature")
cdhash=$(awk -F= '$1 == "CDHash" {print $2}' <<< "$signature")
[[ "$team" == "$LORE_SIGNING_TEAM_ID" ]] || fail "archive executable has the wrong signing team"
[[ "$cdhash" =~ ^[0-9a-f]{40}$ ]] || fail "archive executable has no valid CDHash"

cp -p "$executable" "$scratch/payload/lore"
zip="$scratch/lore-$target.zip"
/usr/bin/ditto -c -k --keepParent "$scratch/payload" "$zip"
/usr/bin/ditto -x -k "$zip" "$scratch/zip-verify"
cmp -s "$executable" "$scratch/zip-verify/payload/lore" || fail "ZIP and release payloads differ"
zip_sha=$(shasum -a 256 < "$zip")
zip_sha=${zip_sha%% *}

key="$scratch/AuthKey.p8"
printf '%s' "$key_p8" | base64 -D > "$key" 2>/dev/null ||
  fail "could not decode the App Store Connect team key"
unset key_p8
[[ -s "$key" ]] || fail "decoded App Store Connect team key is empty"
auth=(--key "$key" --key-id "$LORE_NOTARY_KEY_ID" --issuer "$LORE_NOTARY_ISSUER_ID")

# Capture service output privately. Log only the validated UUID and local hashes.
response="$scratch/response.json"
submit_ok=true
xcrun notarytool submit "$zip" "${auth[@]}" --wait --timeout 30m --output-format json > "$response" 2>/dev/null ||
  submit_ok=false
uuid='^[0-9a-fA-F]{8}(-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$'
submission=$(jq -ers --arg uuid "$uuid" '
  select(length == 1) | .[0].id | select(type == "string" and test($uuid))
' "$response" 2>/dev/null) || fail "submission did not return a valid ID"
printf 'Apple notary submission for %s: %s\n' "$target" "$submission"
log="$scratch/notary-log.json"
xcrun notarytool log "$submission" "${auth[@]}" "$log" >/dev/null 2>&1 ||
  fail "could not retrieve the Apple notary log"
[[ "$submit_ok" == true ]] || fail "notarytool submission or wait failed"
jq -es 'length == 1 and .[0].status == "Accepted"' "$response" >/dev/null 2>&1 ||
  fail "Apple did not accept the submission"

ticket_path="${zip##*/}/payload/lore"
warnings=$(jq -ers --arg id "$submission" --arg sha "$zip_sha" --arg hash "$cdhash" \
  --arg arch "$arch" --arg path "$ticket_path" '
    select(length == 1) | .[0] |
    select(.jobId == $id and .sha256 == $sha and .status == "Accepted") |
    select(any(.ticketContents[]; .cdhash == $hash and .arch == $arch and .path == $path)) |
    [.issues[]? | select(.severity == "warning")] | length
  ' "$log" 2>/dev/null) || fail "the Apple notary log does not match the submitted executable"
printf 'Accepted %s with CDHash %s (ZIP SHA-256 %s, warnings %s)\n' "$target" "$cdhash" "$zip_sha" "$warnings"
