#!/bin/sh
# Deploy the RDP server on the target machine (run from the source tree).
#
# Copies the server + launcher into /usr/bin, refreshes the compositor's
# remembered computer-control grant (the launcher's inode/ctime changes on
# every copy), restarts the compositor to reload that grant, then starts the
# server with command-line arguments (no service env vars).
#
# Usage:
#   CUTEFISH_RDP_USER=mac CUTEFISH_RDP_PASSWORD=... ./scripts/deploy.sh \
#       [--max-fps 30] [--listen 0.0.0.0:3389] [--cert PATH] ...
#
# Any arguments passed here are forwarded verbatim to cutefish-rdp-server.
set -eu

SRC_DIR=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
SERVER=/usr/bin/cutefish-rdp-server
LAUNCHER=/usr/bin/cutefish-rdp-launcher
CERT=${CERT:-$HOME/.local/share/cutefish-rdp/cert.pem}
USER_NAME=${CUTEFISH_RDP_USER:?set CUTEFISH_RDP_USER}
PASSWORD=${CUTEFISH_RDP_PASSWORD:?set CUTEFISH_RDP_PASSWORD}

# 1. Build the launcher if a compiler is available, else use the committed build hint.
if command -v cc >/dev/null 2>&1; then
    cc -O2 -o "$SRC_DIR/cutefish-rdp-launcher" "$SRC_DIR/src/bin/launcher.rs"
fi
[ -f "$SRC_DIR/target/release/cutefish-rdp-server" ] || {
    echo "build the server first: scripts/build.sh build --release" >&2
    exit 1
}

# 2. Install binaries. NOTE: this changes the launcher's inode/ctime.
sudo install -m 0755 "$SRC_DIR/target/release/cutefish-rdp-server" "$SERVER"
if [ -f "$SRC_DIR/cutefish-rdp-launcher" ]; then
    sudo install -m 0755 "$SRC_DIR/cutefish-rdp-launcher" "$LAUNCHER"
fi

# 3. Refresh the remembered computer-control grant for the new launcher inode.
sudo -u "$(id -un)" python3 "$SRC_DIR/scripts/refresh_allowed_apps.py" "$LAUNCHER" || {
    echo "grant refresh failed; approve the desktop prompt once, then re-run" >&2
}

# 4. Restart the compositor so it reloads the refreshed grant.
COMPOSITOR_PID=$(ps -eo pid,comm | awk '$2 ~ /cutefish-compos/ {print $1}' | head -1)
if [ -n "$COMPOSITOR_PID" ]; then
    kill -9 "$COMPOSITOR_PID" || true
    sleep 5
fi

# 5. Stop any existing server, then start with CLI arguments.
for pid in $(ps -eo pid,comm | awk '$2 ~ /^cutefish-rdp/ {print $1}'); do
    kill -9 "$pid" 2>/dev/null || true
done
sleep 1

WAYLAND_DISPLAY=${WAYLAND_DISPLAY:-cutefish-0} \
XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-/run/user/1000} \
CUTEFISH_RDP_LOG=${CUTEFISH_RDP_LOG:-debug} \
nohup "$LAUNCHER" \
    --listen "${CUTEFISH_RDP_LISTEN:-0.0.0.0:3389}" \
    --allow-lan \
    --user "$USER_NAME" \
    --password "$PASSWORD" \
    --max-fps "${CUTEFISH_RDP_MAX_FPS:-30}" \
    --cert "$CERT" \
    "$@" >/tmp/cutefish-rdp.log 2>&1 </dev/null &

sleep 5
if ss -tln | grep -q ":3389"; then
    echo "RDP server listening on 3389"
else
    echo "server did not start; check /tmp/cutefish-rdp.log" >&2
    tail -5 /tmp/cutefish-rdp.log >&2
    exit 1
fi
