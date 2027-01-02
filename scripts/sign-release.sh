#!/bin/bash
# Signs a release with the release key and publishes it. The key never goes to GitHub: run
# this on the maintainer's computer once the tag's CI run has made the draft release.
#
#   scripts/sign-release.sh new-key     once: makes the key and prints its public half, which
#                                       goes into app/src/platform/update.rs (RELEASE_KEY).
#                                       Back the file up: without it no update can be signed.
#   scripts/sign-release.sh v0.31.7     checks that our CI built the packages, signs, publishes
#
# The key file: $MANYDESK_RELEASE_KEY, or ~/.manydesk-release.key
set -euo pipefail
cd "$(dirname "$0")/.."
REPO=manydesk/many-desk
KEY="${MANYDESK_RELEASE_KEY:-$HOME/.manydesk-release.key}"
tool() { cargo run -q --release --manifest-path app/Cargo.toml --example release-sign -- "$@"; }

case "${1:-}" in
  new-key) tool new-key "$KEY"; echo "The secret key is in $KEY: back it up, offline." >&2; exit ;;
  v*) TAG="$1" ;;
  *) sed -n '2,11p' "$0"; exit 1 ;;
esac

want="$(sed -n 's/^pub const RELEASE_KEY: &str = "\(.*\)";.*/\1/p' app/src/platform/update.rs)"
[ "$(tool public "$KEY")" = "$want" ] || { echo "$KEY is not the key in update.rs" >&2; exit 1; }

D="$(mktemp -d)"; trap 'rm -rf "$D"' EXIT
gh release download "$TAG" -R "$REPO" -D "$D"
(cd "$D" && shasum -a 256 -c SHA256SUMS)
# nothing in the list that was not built by this repository's workflow, from this tag
while read -r _ f; do
  gh attestation verify "$D/${f#\*}" -R "$REPO" --signer-workflow "$REPO/.github/workflows/build.yml" --source-ref "refs/tags/$TAG"
done < "$D/SHA256SUMS"
tool sign "$KEY" "$D/SHA256SUMS"
gh release upload "$TAG" "$D/SHA256SUMS.sig" -R "$REPO" --clobber
gh release edit "$TAG" -R "$REPO" --draft=false --latest
echo "$TAG is signed and published"
