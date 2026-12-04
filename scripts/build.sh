#!/usr/bin/env bash
# Run cargo inside Docker; the build toolchain lives only in the image.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="cutefish-rdp-build:trixie"

build_args=()
run_env=()
# Proxy is optional; set CUTEFISH_PROXY (e.g. http://proxy:3128) only if
# your network requires one. Nothing is hardcoded here.
if [ -n "${CUTEFISH_PROXY:-}" ]; then
    build_args+=(--build-arg "http_proxy=$CUTEFISH_PROXY" --build-arg "https_proxy=$CUTEFISH_PROXY")
    run_env+=(-e "http_proxy=$CUTEFISH_PROXY" -e "https_proxy=$CUTEFISH_PROXY"
        -e "HTTP_PROXY=$CUTEFISH_PROXY" -e "HTTPS_PROXY=$CUTEFISH_PROXY")
fi

docker build --rm --force-rm --network=host \
    "${build_args[@]}" \
    -t "$IMAGE" "$ROOT/docker" >/dev/null

set +e
docker run --rm --network=host \
    "${run_env[@]}" \
    -v "$ROOT:/workspace" \
    -v "$ROOT/.cargo-cache/registry:/usr/local/cargo/registry" \
    -v "$ROOT/.cargo-cache/git:/usr/local/cargo/git" \
    -w /workspace \
    "$IMAGE" cargo "$@"
status=$?
set -e

# Remove dangling images; keep the named build image to reuse its cache.
docker image prune -f >/dev/null 2>&1 || true
exit "$status"
