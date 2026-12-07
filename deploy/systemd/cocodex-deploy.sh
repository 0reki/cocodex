#!/usr/bin/env bash
# Installs one published release of the gateway and restarts it.
#
# Meant as the forced command of the deploy key (see README.md): the GitHub
# Actions deploy job connects with that key and sends only a release tag,
# which arrives here as SSH_ORIGINAL_COMMAND. Run by hand as
# `cocodex-deploy.sh <tag>` to install or roll back a specific release.
#
# Its output appears in the public Actions log: print nothing secret.
set -euo pipefail

REPO="0reki/cocodex"
ASSET="cocodex-x86_64-unknown-linux-gnu"
# Where cocodex.service's ExecStart points.
BIN="${COCODEX_BIN:-$HOME/cocodex/crates/proxy/target/release/cocodex}"
SERVICE="${COCODEX_SERVICE:-cocodex.service}"
HEALTH_URL="${COCODEX_HEALTH_URL:-http://127.0.0.1:53141/health}"
HEALTH_WAIT_SECS="${COCODEX_HEALTH_WAIT_SECS:-60}"

tag="${SSH_ORIGINAL_COMMAND:-${1:-}}"
if [[ ! "$tag" =~ ^build-[0-9]+-[0-9a-f]{7,40}$ ]]; then
  echo "expected a release tag like build-12-abc1234" >&2
  exit 2
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
base="https://github.com/${REPO}/releases/download/${tag}"
curl -fsSL --proto '=https' --retry 3 -o "$work/$ASSET" "$base/$ASSET"
curl -fsSL --proto '=https' --retry 3 -o "$work/$ASSET.sha256" "$base/$ASSET.sha256"
(cd "$work" && sha256sum --check --quiet "$ASSET.sha256")
chmod 0755 "$work/$ASSET"

mkdir -p "$(dirname "$BIN")"
cp "$work/$ASSET" "$BIN.new"
if [[ -f "$BIN" ]]; then
  cp -p "$BIN" "$BIN.previous"
fi
mv -f "$BIN.new" "$BIN"

healthy() {
  local deadline=$((SECONDS + HEALTH_WAIT_SECS))
  while ((SECONDS < deadline)); do
    if curl -fs -o /dev/null --max-time 5 "$HEALTH_URL"; then
      return 0
    fi
    sleep 2
  done
  return 1
}

sudo -n systemctl restart "$SERVICE"
if healthy; then
  echo "$tag" > "$BIN.release"
  echo "deployed $tag"
  exit 0
fi

echo "$tag did not become healthy; rolling back" >&2
if [[ -f "$BIN.previous" ]]; then
  mv -f "$BIN.previous" "$BIN"
  sudo -n systemctl restart "$SERVICE"
  if healthy; then
    echo "rolled back to $(cat "$BIN.release" 2>/dev/null || echo 'the previous binary')" >&2
  else
    echo "the previous binary is not healthy either" >&2
  fi
fi
exit 1
