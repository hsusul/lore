#!/bin/bash
# The release runner supplies an exported Developer ID Application identity.
set -euo pipefail
: "${LORE_SIGNING_IDENTITY:?Set the Developer ID Application identity}"
: "${LORE_CERTIFICATE_P12:?Set the base64-encoded signing certificate}"
: "${LORE_CERTIFICATE_PASSWORD?Set the PKCS12 password}"

scratch=$(mktemp -d "$RUNNER_TEMP/lore-sign.XXXXXX")
keychain="$scratch/signing.keychain-db"
trap 'security delete-keychain "$keychain" >/dev/null 2>&1 || true; rm -rf "$scratch"' EXIT
umask 077
printf %s "$LORE_CERTIFICATE_P12" | base64 -D > "$scratch/identity.p12"
password=$(openssl rand -hex 32)
security create-keychain -p "$password" "$keychain"
security unlock-keychain -p "$password" "$keychain"
security import "$scratch/identity.p12" -k "$keychain" -P "$LORE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign
security set-key-partition-list -S apple-tool:,apple:,codesign: -k "$password" "$keychain" >/dev/null
codesign --force --options runtime --timestamp --keychain "$keychain" --sign "$LORE_SIGNING_IDENTITY" "$1"
codesign --verify --strict --verbose -R '=anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists' "$1"
