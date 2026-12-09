#!/usr/bin/env bash
# End-to-end clipboard smoke test against a real Wayland compositor.
#
# Runs sway headless inside a container derived from the build image, starts
# the clipboard worker from the test suite, and round-trips content between
# it and wl-copy/wl-paste:
#
#   CUTEFISH_PROXY=http://127.0.0.1:7890 ./scripts/smoke-clipboard.sh
#
# On the first run the sway/wl-clipboard packages are installed through
# CUTEFISH_PROXY (required) and kept in a separate cutefish-rdp-smoke image;
# the build image itself is never modified.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="cutefish-rdp-build:trixie"
SMOKE_IMAGE="cutefish-rdp-smoke:trixie"

if [ -z "${CUTEFISH_PROXY:-}" ]; then
    echo "error: set CUTEFISH_PROXY (e.g. http://127.0.0.1:7890); the first run installs sway" >&2
    exit 1
fi

if ! docker image inspect "$SMOKE_IMAGE" >/dev/null 2>&1; then
    echo "installing sway and wl-clipboard into $SMOKE_IMAGE (once) ..."
    # No --rm: the commit below needs the container to still exist.
    docker run --network=host --name cutefish-rdp-smoke-setup \
        -e "http_proxy=$CUTEFISH_PROXY" -e "https_proxy=$CUTEFISH_PROXY" \
        -e "HTTP_PROXY=$CUTEFISH_PROXY" -e "HTTPS_PROXY=$CUTEFISH_PROXY" \
        "$IMAGE" bash -c '
            set -euo pipefail
            apt-get -o Acquire::Retries=8 update -qq
            apt-get -o Acquire::Retries=8 install -y -qq --no-install-recommends sway wl-clipboard
        '
    docker commit cutefish-rdp-smoke-setup "$SMOKE_IMAGE" >/dev/null
    echo "smoke image created"
fi

exec docker run --rm --network=host \
    -e "WLR_BACKENDS=headless" \
    -e "WLR_LIBINPUT_NO_DEVICES=1" \
    -e "WLR_RENDERER=pixman" \
    -e "XDG_RUNTIME_DIR=/tmp/xdg" \
    -e "WAYLAND_DISPLAY=wayland-1" \
    -v "$ROOT:/workspace" \
    -v "$ROOT/.cargo-cache/registry:/usr/local/cargo/registry" \
    -v "$ROOT/.cargo-cache/git:/usr/local/cargo/git" \
    -w /workspace \
    "$SMOKE_IMAGE" bash -c '
        set -euo pipefail
        mkdir -p /tmp/xdg && chmod 700 /tmp/xdg
        sway -d >/tmp/sway.log 2>&1 &
        for _ in $(seq 1 50); do
            [ -S "/tmp/xdg/wayland-1" ] && break
            sleep 0.2
        done
        [ -S "/tmp/xdg/wayland-1" ] || { echo "sway did not create its socket"; tail -20 /tmp/sway.log; exit 1; }
        echo "sway headless is up"
        cargo test -- --ignored clipboard_worker_round_trips_through_the_compositor
    '
