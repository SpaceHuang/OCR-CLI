#!/usr/bin/env bash
# publish-npm (review BLOCK-1 + BLOCK-9): publishes the FOUR packages from
# EXPLICIT tarball paths (never guessed scoped filenames) and, on re-runs,
# verifies the registry copy is byte-identical to this build before skipping.
# Any identity mismatch or registry error FAILS the run — a silent mix of
# differently-built versions can never ship.
#
# §5.9 (npm-primary-distribution v0.3): publishes ride TRUSTED PUBLISHING —
# each `npm publish --provenance` authenticates via the workflow's OIDC
# identity (id-token: write); there is no NODE_AUTH_TOKEN in the pipeline.
# Publish order is frozen: platform packages, then the launcher, then the
# plugin (its optionalDependencies pin exact platform versions).
#
# Usage:
#   bash publish-npm.sh <tag-version> <plugin.tgz> <win32.tgz> <darwin.tgz> <launcher.tgz>
# Env:
#   PATH              may carry a fake npm in tests (behavioral coverage)
set -euo pipefail

VERSION="${1:?tag version required}"
PLUGIN_TGZ="${2:?plugin tarball required}"
WIN_TGZ="${3:?win32 tarball required}"
MAC_TGZ="${4:?darwin tarball required}"
LAUNCHER_TGZ="${5:?launcher tarball required}"

fail() { echo "publish-npm: $*" >&2; exit 1; }

for tarball in "$PLUGIN_TGZ" "$WIN_TGZ" "$MAC_TGZ" "$LAUNCHER_TGZ"; do
  [[ -f "$tarball" ]] || fail "tarball missing: $tarball"
done

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

# §5.9 bootstrap face (launcher only): the maintainer publishes the FIRST
# launcher version MANUALLY — on Windows that pack carries CRLF while CI
# packs LF from the identical commit (verified 2026-12-18: user tarball
# fcb72944… vs CI 7315d416…, same source). Line-ending normalization is the
# documented acceptable shape; anything else stays a hard mismatch.
# Content fingerprint of a launcher tarball: every packaged file's path plus
# its CR-stripped sha256, sorted. The manual Windows bootstrap pack (CRLF)
# and the CI LF pack of the same commit collapse to the same fingerprint;
# any content difference does not.
tarball_content_fingerprint() {
  local tgz="$1" dir
  dir=$(mktemp -d)
  tar -xzf "$tgz" -C "$dir"
  ( cd "$dir" && find . -type f | LC_ALL=C sort | while IFS= read -r f; do
      printf '%s ' "${f#./}"
      tr -d '\r' < "$f" | sha256sum | cut -c1-64
    done )
  rm -rf "$dir"
}

# classify <pkg> <local-tgz>: echoes "publish" when the registry has no such
# version (E404 only); echoes "skip" when the registry version is
# byte-identical to this build; FAILS on any mismatch or registry error.
classify() {
  local pkg="$1" local_tgz="$2"
  local err_file
  err_file=$(mktemp)
  if npm view "$pkg@$VERSION" version > /dev/null 2>"$err_file"; then
    rm -f "$err_file"
    # Published already — the ONLY legal skip is byte-identical content.
    local probe_dir downloaded
    probe_dir=$(mktemp -d)
    if ! (cd "$probe_dir" && npm pack "$pkg@$VERSION" > /dev/null 2>&1); then
      rm -rf "$probe_dir"
      fail "cannot download the published $pkg@$VERSION for the identity check"
    fi
    downloaded=$(ls "$probe_dir"/*.tgz 2>/dev/null | head -1)
    [[ -n "$downloaded" ]] || { rm -rf "$probe_dir"; fail "registry pack of $pkg@$VERSION produced no tarball"; }
    local local_sum remote_sum
    local_sum=$(sha256_of "$local_tgz")
    remote_sum=$(sha256_of "$downloaded")
    if [[ "$local_sum" != "$remote_sum" ]]; then
      # §5.9 bootstrap face (launcher only): the manual first publish from a
      # Windows checkout differs from the CI tarball by line endings alone —
      # same source, CRLF vs LF. That shape is an accepted skip (warned);
      # any other divergence stays a hard mismatch.
      if [[ "$pkg" == "@ocrx/ocrx" ]] \
         && [[ "$(tarball_content_fingerprint "$local_tgz")" == "$(tarball_content_fingerprint "$downloaded")" ]]; then
        echo "publish-npm: WARNING: launcher tarball differs from the registry copy by line endings only (manual Windows bootstrap vs CI LF pack); treating as identical (§5.9)" >&2
        rm -rf "$probe_dir"
        echo "skip"
        return 0
      fi
      rm -rf "$probe_dir"
      fail "IDENTITY MISMATCH for $pkg@$VERSION (registry sha256 $remote_sum != local $local_sum) — refusing to mix differently-built versions; unpublish within the 72h window or bump the version"
    fi
    rm -rf "$probe_dir"
    echo "skip"
  else
    if grep -q 'E404' "$err_file"; then
      rm -f "$err_file"
      echo "publish"
    else
      local detail
      detail=$(tail -3 "$err_file" | tr '\n' ' ')
      rm -f "$err_file"
      fail "npm view $pkg@$VERSION failed (network/auth errors must not be treated as missing): $detail"
    fi
  fi
}

PLUGIN_STATE=$(classify "@ocrx/dsh" "$PLUGIN_TGZ")
WIN_STATE=$(classify "@ocrx/ocrx-win32-x64" "$WIN_TGZ")
MAC_STATE=$(classify "@ocrx/ocrx-darwin-arm64" "$MAC_TGZ")
LAUNCHER_STATE=$(classify "@ocrx/ocrx" "$LAUNCHER_TGZ")
echo "classify: plugin=$PLUGIN_STATE win=$WIN_STATE mac=$MAC_STATE launcher=$LAUNCHER_STATE"

if [[ "$PLUGIN_STATE" == "skip" && "$WIN_STATE" == "skip" && "$MAC_STATE" == "skip" && "$LAUNCHER_STATE" == "skip" ]]; then
  echo "all four versions already published and identical — idempotent re-run, nothing to do"
  exit 0
fi

publish() {
  local tarball="$1" pkg="$2"
  # Publish against the OFFICIAL registry explicitly: runner or user .npmrc
  # files often point at a mirror (npmmirror etc.), which is read-only and
  # would reject publishes with a confusing auth error.
  local err_file
  err_file=$(mktemp)
  # --provenance: trusted publishing (§5.9) — the workflow's OIDC identity
  # (id-token: write) authenticates and signs provenance; no token env.
  if npm publish --access public --provenance --registry=https://registry.npmjs.org "$tarball" 2>"$err_file"; then
    rm -f "$err_file"
    echo "published $pkg@$VERSION from $tarball"
    return 0
  fi
  # Publish failed: distinguish EOTP (the account's 2FA mode demands OTP even
  # for token publishes — unfixable from CI, must be changed on npmjs.com)
  # from other errors, so the runner output explains itself.
  if grep -q 'EOTP' "$err_file"; then
    fail "npm publish rejected with EOTP: the npm account's 2FA mode demands a one-time password even for token publishes. Change the account 2FA mode to 'Authorization only' on npmjs.com (Account -> Two-Factor Authentication), then re-run this job."
  fi
  fail "npm publish failed: $(tail -3 "$err_file" | tr '
' ' ')"
}

# Order is frozen (plan stage 8 + §5.9): platform packages FIRST, then the
# launcher, then the plugin — every dependent's exact pins must already
# exist. The launcher's FIRST version (0.2.1) is published manually per the
# bootstrap procedure; this script then sees it as "skip" on identical bytes.
if [[ "$WIN_STATE" == "publish" ]]; then publish "$WIN_TGZ" "@ocrx/ocrx-win32-x64"; fi
if [[ "$MAC_STATE" == "publish" ]]; then publish "$MAC_TGZ" "@ocrx/ocrx-darwin-arm64"; fi
if [[ "$LAUNCHER_STATE" == "publish" ]]; then publish "$LAUNCHER_TGZ" "@ocrx/ocrx"; fi
if [[ "$PLUGIN_STATE" == "publish" ]]; then publish "$PLUGIN_TGZ" "@ocrx/dsh"; fi

echo "publish complete for $VERSION"
