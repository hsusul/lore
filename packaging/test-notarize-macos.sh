#!/bin/bash
# Exercise the production gate with real archives and offline Apple tool fixtures.
set -euo pipefail
cd "$(dirname "$0")"

scratch=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/lore-notary-test.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
mkdir "$scratch/bin" "$scratch/runner"
export RUNNER_TEMP="$scratch/runner"
export PATH="$scratch/bin:$PATH"
export LORE_SIGNING_TEAM_ID=NOTARYTEST
export LORE_NOTARY_ISSUER_ID=00000000-0000-0000-0000-000000000001
export LORE_NOTARY_KEY_ID=TESTKEY123
export LORE_NOTARY_KEY_P8=b2ZmbGluZS1maXh0dXJlLWtleQ==
export FIXTURE_SUBMISSION=00000000-0000-0000-0000-000000000002
export FIXTURE_CDHASH=1111111111111111111111111111111111111111
export FIXTURE_RECORD="$scratch/submission"
export FIXTURE_SIGNED="$scratch/signed"

cat > "$scratch/bin/codesign" <<'MOCK'
#!/bin/bash
set -eu
case "$1" in
  --verify)
    [[ "$FIXTURE_CASE" != bad-signature && "$2" == --strict && "$3" == -R ]] || exit 1
    [[ "$4" == *1.2.840.113635.100.6.1.13* ]] || exit 1
    ;;
  --display)
    [[ "$2" == --verbose=4 && "$3" == --arch && "$4" == "$(cat "$5")" ]] || exit 1
    team=NOTARYTEST
    if [[ "$FIXTURE_CASE" == wrong-team ]]; then team=OTHERTEAM1; fi
    printf 'TeamIdentifier=%s\nCDHash=%s\n' "$team" "$FIXTURE_CDHASH" >&2
    ;;
  *) exit 1 ;;
esac
MOCK

cat > "$scratch/bin/lipo" <<'MOCK'
#!/bin/bash
set -eu
[[ "$1" == -archs ]] || exit 1
cat "$2"
MOCK

cat > "$scratch/bin/xcrun" <<'MOCK'
#!/bin/bash
set -euo pipefail
[[ "$1" == notarytool && "$4" == --key && "$6" == --key-id && "$8" == --issuer ]] || exit 1
[[ "$7" == "$LORE_NOTARY_KEY_ID" && "$9" == "$LORE_NOTARY_ISSUER_ID" ]] || exit 1
[[ "$(cat "$5")" == offline-fixture-key && -z "${LORE_NOTARY_KEY_P8:-}" ]] || exit 1
case "$2" in
  submit)
    printf '%s\n' "$3" > "$FIXTURE_RECORD"
    [[ "${*:10}" == '--wait --timeout 30m --output-format json' ]] || exit 1
    tar -xOf "$3" payload/lore | cmp -s "$FIXTURE_SIGNED" - || exit 1
    printf '%s\n' 'service diagnostic contains offline-fixture-key' >&2
    status=Accepted
    case "$FIXTURE_CASE" in
      malformed) printf 'incomplete JSON\n'; exit 0 ;;
      invalid) status=Invalid ;;
      rejected) status=Rejected ;;
      pending) status='In Progress' ;;
    esac
    jq -n --arg id "$FIXTURE_SUBMISSION" --arg status "$status" '{id: $id, status: $status}'
    [[ "$FIXTURE_CASE" != wait-failure ]] || exit 1
    ;;
  log)
    [[ "$3" == "$FIXTURE_SUBMISSION" ]] || exit 1
    [[ "$FIXTURE_CASE" != log-failure ]] || exit 1
    zip=$(cat "$FIXTURE_RECORD")
    sha=$(shasum -a 256 < "$zip")
    sha=${sha%% *}
    id=$FIXTURE_SUBMISSION
    arch=$(cat "$FIXTURE_SIGNED")
    hash=$FIXTURE_CDHASH
    path="${zip##*/}/payload/lore"
    case "$FIXTURE_CASE" in
      wrong-zip) sha=wrong ;;
      wrong-uuid) id=wrong ;;
      wrong-arch) arch=wrong ;;
      wrong-path) path=wrong ;;
      wrong-hash) hash=wrong ;;
    esac
    jq -n --arg id "$id" --arg sha "$sha" --arg arch "$arch" --arg hash "$hash" --arg path "$path" \
      --arg mode "$FIXTURE_CASE" '{
        jobId: $id, status: "Accepted", sha256: $sha,
        ticketContents: (if $mode == "missing-ticket" then null
          else [{cdhash: $hash, arch: $arch, path: $path}] end),
        issues: [{severity: "warning", message: "offline-fixture-key"}]
      }' > "${10}"
    ;;
  *) exit 1 ;;
esac
MOCK
chmod +x "$scratch/bin/"*

build_archive() {
  local arch=$1
  local member_arch=$2
  target="$arch-apple-darwin"
  package="lorectl-v0.0.0-fixture-$target"
  archive="$scratch/$package.tar.gz"
  mkdir -p "$scratch/$package"
  printf '%s\n' "$member_arch" > "$FIXTURE_SIGNED"
  cp "$FIXTURE_SIGNED" "$scratch/$package/lore"
  chmod 755 "$scratch/$package/lore"
  tar -czf "$archive" -C "$scratch" "$package"
}

run_case() {
  local mode=$1
  local expected=$2
  local reached_apple=$3
  local result=0
  rm -f "$FIXTURE_RECORD"
  FIXTURE_CASE=$mode bash notarize-macos.sh "$target" "$FIXTURE_SIGNED" "$archive" > "$scratch/output" 2>&1 ||
    result=$?
  if [[ "$result" != "$expected" ]] ||
    ! grep -Fq -- "$4" "$scratch/output" ||
    grep -Fq 'offline-fixture-key' "$scratch/output"; then
    printf 'case %s failed (exit %s, expected %s)\n' "$mode" "$result" "$expected" >&2
    exit 1
  fi
  if [[ "$reached_apple" == yes ]]; then
    test -s "$FIXTURE_RECORD"
  else
    test ! -e "$FIXTURE_RECORD"
  fi
  test -z "$(ls -A "$RUNNER_TEMP")"
  printf 'PASS %s %s\n' "$target" "$mode"
}

build_archive x86_64 x86_64
run_case accept 0 yes 'warnings 1'
build_archive aarch64 arm64
run_case accept 0 yes 'warnings 1'
run_case invalid 1 yes 'Apple did not accept'
run_case rejected 1 yes 'Apple did not accept'
run_case pending 1 yes 'Apple did not accept'
run_case malformed 1 yes 'did not return a valid ID'
run_case wait-failure 1 yes 'submission or wait failed'
run_case log-failure 1 yes 'could not retrieve'
for mode in missing-ticket wrong-zip wrong-uuid wrong-arch wrong-path wrong-hash; do
  run_case "$mode" 1 yes 'notary log does not match'
done
run_case bad-signature 1 no 'failed Developer ID verification'
run_case wrong-team 1 no 'wrong signing team'
LORE_NOTARY_KEY_P8= run_case missing-key 1 no 'Set the base64-encoded App Store Connect team key'
printf 'changed executable\n' > "$FIXTURE_SIGNED"
run_case changed-payload 1 no 'does not match the signed build'
build_archive aarch64 x86_64
run_case wrong-binary-arch 1 no 'wrong architecture'
