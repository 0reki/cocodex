#!/usr/bin/env bash
# Installs one published release (gateway + console) and restarts what changed.
#
# Production runs with docker compose (/opt/cocodex). Each release carries the
# gateway binary and the console build (dist + server.mjs). This script wraps
# each in a thin image, points the compose service's image line at it and
# recreates only that container: the backend as cocodex-backend:<tag>, the
# frontend as cocodex-frontend:<console commit>, which is skipped when the
# compose file already runs that commit. Nothing is compiled on the server.
#
# Meant as the forced command of the deploy key (see README.md): the GitHub
# Actions deploy job connects with that key and sends only a release tag,
# which arrives here as SSH_ORIGINAL_COMMAND. Run by hand as
# `cocodex-deploy <tag>` to install or roll back a specific release; images
# still on the server are reused without downloading.
#
# Its output appears in the public Actions log: print nothing secret.
set -euo pipefail

REPO="0reki/cocodex"
BACKEND_ASSET="cocodex-x86_64-unknown-linux-gnu"
FRONTEND_ASSET="cocodex-frontend.tar.gz"
FRONTEND_COMMIT_ASSET="cocodex-frontend.commit"
COMPOSE_DIR="${COCODEX_COMPOSE_DIR:-/opt/cocodex}"
COMPOSE_FILE="$COMPOSE_DIR/docker-compose.yml"
BACKEND_HEALTH_URL="${COCODEX_HEALTH_URL:-http://127.0.0.1:53141/health}"
# The console proxies /health to the backend, so this checks both its server
# and its API proxy.
FRONTEND_HEALTH_URL="${COCODEX_FRONTEND_HEALTH_URL:-http://127.0.0.1:53332/health}"
HEALTH_WAIT_SECS="${COCODEX_HEALTH_WAIT_SECS:-60}"

tag="${SSH_ORIGINAL_COMMAND:-${1:-}}"
if [[ ! "$tag" =~ ^build-[0-9]+-[0-9a-f]{7,40}$ ]]; then
  echo "expected a release tag like build-12-abc1234" >&2
  exit 2
fi
base="https://github.com/${REPO}/releases/download/${tag}"

# One deploy at a time (shared with the manual deploys' lock file).
exec 9>"$COMPOSE_DIR/deploy.lock"
if ! flock -n 9; then
  echo "another deploy is running" >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fetch() {
  curl -fsSL --proto '=https' --retry 3 -o "$2" "$base/$1"
}

# Downloads a release asset into $1 and checks it against its .sha256.
fetch_verified() {
  local dir="$1" asset="$2"
  mkdir -p "$dir"
  fetch "$asset" "$dir/$asset"
  fetch "$asset.sha256" "$dir/$asset.sha256"
  (cd "$dir" && sha256sum --check --quiet "$asset.sha256")
  rm -f "$dir/$asset.sha256"
}

# The image line of a service's block in the compose file.
current_image() {
  awk -v svc="  $1:" '
    /^  [^ #]/ { in_svc = ($0 == svc) }
    in_svc && /^    image:/ { sub(/^    image:[ ]*/, ""); print; exit }
  ' "$COMPOSE_FILE"
}

# Points a service at an image: rewrites only the image line inside its block.
set_image() {
  local service="$1" image="$2" tmp="$COMPOSE_FILE.tmp"
  awk -v svc="  $service:" -v img="$image" '
    /^  [^ #]/ { in_svc = ($0 == svc) }
    in_svc && /^    image:/ { sub(/image:.*/, "image: " img); done = 1 }
    { print }
    END { exit done ? 0 : 1 }
  ' "$COMPOSE_FILE" > "$tmp"
  mv -f "$tmp" "$COMPOSE_FILE"
  [[ "$(current_image "$service")" == "$image" ]]
}

healthy() {
  local url="$1" deadline=$((SECONDS + HEALTH_WAIT_SECS))
  while ((SECONDS < deadline)); do
    if curl -fs -o /dev/null --max-time 5 "$url"; then
      return 0
    fi
    sleep 2
  done
  return 1
}

# Switches a service to an image and waits for it; puts the previous image
# back if it does not turn healthy.
roll_out() {
  local service="$1" image="$2" url="$3" previous
  previous="$(current_image "$service")"
  if [[ -z "$previous" ]]; then
    echo "no image line for $service in $COMPOSE_FILE" >&2
    return 1
  fi
  if [[ "$previous" == "$image" ]]; then
    echo "$service: $image is already deployed"
    return 0
  fi
  set_image "$service" "$image"
  docker compose -f "$COMPOSE_FILE" up -d --no-deps "$service"
  if healthy "$url"; then
    echo "$service: deployed $image (previous: $previous)"
    return 0
  fi
  echo "$service: $image did not become healthy; rolling back to $previous" >&2
  set_image "$service" "$previous"
  docker compose -f "$COMPOSE_FILE" up -d --no-deps "$service"
  if healthy "$url"; then
    echo "$service: rolled back to $previous" >&2
  else
    echo "$service: $previous is not healthy either" >&2
  fi
  return 1
}

# --- images -----------------------------------------------------------------

backend_image="cocodex-backend:$tag"
if docker image inspect "$backend_image" >/dev/null 2>&1; then
  echo "reusing image $backend_image"
else
  ctx="$work/backend"
  fetch_verified "$ctx" "$BACKEND_ASSET"
  chmod 0755 "$ctx/$BACKEND_ASSET"
  # Same runtime as the repository Dockerfile's final stage.
  cat > "$ctx/Dockerfile" <<EOF
FROM debian:bookworm-slim
RUN apt-get update \\
  && apt-get install -y --no-install-recommends ca-certificates \\
  && rm -rf /var/lib/apt/lists/*
COPY $BACKEND_ASSET /usr/local/bin/cocodex
ENV HOST=0.0.0.0 \\
    PORT=53141 \\
    COCODEX_CONFIG_PATH=/data/config.json \\
    NODE_ENV=production
WORKDIR /data
EXPOSE 53141
LABEL org.opencontainers.image.version=$tag
CMD ["cocodex"]
EOF
  docker build --quiet --tag "$backend_image" "$ctx" >/dev/null
  echo "built image $backend_image"
fi

fetch "$FRONTEND_COMMIT_ASSET" "$work/$FRONTEND_COMMIT_ASSET"
frontend_commit="$(tr -d '[:space:]' < "$work/$FRONTEND_COMMIT_ASSET")"
if [[ ! "$frontend_commit" =~ ^[0-9a-f]{40}$ ]]; then
  echo "release has no valid console commit" >&2
  exit 1
fi
frontend_image="cocodex-frontend:${frontend_commit::12}"
if [[ "$(current_image frontend)" == "$frontend_image" ]]; then
  echo "frontend: console ${frontend_commit::12} is already deployed"
elif docker image inspect "$frontend_image" >/dev/null 2>&1; then
  echo "reusing image $frontend_image"
else
  ctx="$work/frontend"
  fetch_verified "$ctx" "$FRONTEND_ASSET"
  tar -xzf "$ctx/$FRONTEND_ASSET" -C "$ctx"
  rm -f "$ctx/$FRONTEND_ASSET"
  # Same runtime as the console Dockerfile's final stage.
  cat > "$ctx/Dockerfile" <<EOF
FROM node:24-alpine
WORKDIR /app
ENV NODE_ENV=production \\
    WEB_HOST=0.0.0.0 \\
    WEB_PORT=53332 \\
    API_PROXY_TARGET=http://host.docker.internal:53141
COPY --chown=node:node dist ./dist
COPY --chown=node:node server.mjs ./server.mjs
USER node
EXPOSE 53332
LABEL org.opencontainers.image.revision=$frontend_commit \\
      org.opencontainers.image.version=$tag
CMD ["node", "server.mjs"]
EOF
  docker build --quiet --tag "$frontend_image" "$ctx" >/dev/null
  echo "built image $frontend_image"
fi

# --- roll out ---------------------------------------------------------------

cp -p "$COMPOSE_FILE" "$COMPOSE_FILE.bak-$tag"
# The backend first: a new console may call APIs only the new gateway has.
roll_out backend "$backend_image" "$BACKEND_HEALTH_URL"
roll_out frontend "$frontend_image" "$FRONTEND_HEALTH_URL"
echo "release $tag is live"
