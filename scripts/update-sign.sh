#!/usr/bin/env bash
# Generates and signs Orrery's auto-update manifest (latest.json + latest.json.sig)
# using OpenSSL 3 Ed25519 keys compatible with `ring::signature::ED25519`.
#
# Usage:
#   scripts/update-sign.sh keygen <out.pem>
#   scripts/update-sign.sh pubkey <key.pem>
#   scripts/update-sign.sh sign <key.pem> <file>
#   scripts/update-sign.sh manifest <version> <owner/repo> <dist-dir>
set -euo pipefail

cmd=${1:-}

pubkey_from_pem() {
  local key=$1
  # An Ed25519 SubjectPublicKeyInfo DER is 44 bytes: 12-byte ASN.1 prefix + 32-byte raw key.
  openssl pkey -in "$key" -pubout -outform DER | tail -c 32 | base64 | tr -d '\n'
}

sha256_file() {
  local file=$1
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print $1}'
  else
    shasum -a 256 "$file" | awk '{print $1}'
  fi
}

case "$cmd" in
  keygen)
    out=${2:?usage: scripts/update-sign.sh keygen <out.pem>}
    umask 077
    openssl genpkey -algorithm ED25519 -out "$out"
    pub=$(pubkey_from_pem "$out")
    echo "Private key written to: $out"
    echo "Public key (ORRERY_UPDATE_PUBLIC_KEY): $pub"
    echo
    echo "To enable signed auto-updates in GitHub Actions:"
    echo "  1. Store the contents of $out as repository secret ORRERY_UPDATE_SIGNING_KEY."
    echo "  2. Optionally store $pub as repository variable ORRERY_UPDATE_PUBLIC_KEY"
    echo "     (otherwise release.yml derives it automatically from the signing key)."
    ;;

  pubkey)
    key=${2:?usage: scripts/update-sign.sh pubkey <key.pem>}
    pubkey_from_pem "$key"
    echo
    ;;

  sign)
    key=${2:?usage: scripts/update-sign.sh sign <key.pem> <file>}
    file=${3:?usage: scripts/update-sign.sh sign <key.pem> <file>}
    openssl pkeyutl -sign -inkey "$key" -rawin -in "$file" | base64 | tr -d '\n' > "${file}.sig"
    printf '\n' >> "${file}.sig"
    ;;

  manifest)
    version=${2:?usage: scripts/update-sign.sh manifest <version> <owner/repo> <dist-dir>}
    repo=${3:?usage: scripts/update-sign.sh manifest <version> <owner/repo> <dist-dir>}
    dist=${4:?usage: scripts/update-sign.sh manifest <version> <owner/repo> <dist-dir>}
    tag="v${version}"
    base="https://github.com/${repo}/releases/download/${tag}"
    release_url="https://github.com/${repo}/releases/tag/${tag}"

    targets_json="{}"
    add_target() {
      local target_key=$1
      local filename=$2
      local path="${dist}/${filename}"
      if [[ -f "$path" ]]; then
        local sum
        sum=$(sha256_file "$path")
        targets_json=$(jq -n \
          --argjson prev "$targets_json" \
          --arg key "$target_key" \
          --arg url "${base}/${filename}" \
          --arg sha "$sum" \
          '$prev + {($key): {url: $url, sha256: $sha}}')
      fi
    }

    add_target "aarch64-apple-darwin" "Orrery-${version}-macos-arm64.tar.gz"
    add_target "x86_64-unknown-linux-gnu" "orrery-${version}-linux-x86_64.tar.gz"
    add_target "x86_64-pc-windows-msvc-msi" "Orrery-${version}-windows-x64.msi"
    add_target "x86_64-pc-windows-msvc-zip" "Orrery-${version}-windows-x64.zip"

    jq -n \
      --arg version "$version" \
      --arg release_url "$release_url" \
      --argjson targets "$targets_json" \
      '{schema: 1, version: $version, release_url: $release_url, targets: $targets}' \
      > "${dist}/latest.json"
    ;;

  *)
    echo "usage: $0 <keygen|pubkey|sign|manifest> ..." >&2
    exit 1
    ;;
esac
