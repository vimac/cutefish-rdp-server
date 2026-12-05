# cutefish-rdp-server

An RDP server for the [Cutefish desktop](https://github.com/cutefishos).

It works with standard RDP clients:

- Windows — Microsoft Remote Desktop (`mstsc`)
- macOS — Windows App
- Linux — FreeRDP

## Building

Docker is the recommended way to build:

```bash
./scripts/build.sh check          # cargo check
./scripts/build.sh test           # cargo test
./scripts/build.sh build --release
./scripts/build.sh clippy -- -D warnings
./scripts/build.sh fmt -- --check
```

The image comes from [`docker/Dockerfile`](docker/Dockerfile). If your
network needs a proxy, set `CUTEFISH_PROXY` before running the script.
The binary lands at `target/release/cutefish-rdp-server`.

## Running

Start it inside the graphical session it captures:

```bash
WAYLAND_DISPLAY=cutefish-0 \
XDG_RUNTIME_DIR=/run/user/1000 \
CUTEFISH_RDP_USER=<username> \
CUTEFISH_RDP_PASSWORD=<password> \
cutefish-rdp-server
```

| Variable | Meaning |
|---|---|
| `CUTEFISH_RDP_USER` / `CUTEFISH_RDP_PASSWORD` | Required. RDP/NLA credentials. |
| `CUTEFISH_RDP_LISTEN` | Listen address, default `127.0.0.1:3389`. |
| `CUTEFISH_RDP_ALLOW_LAN` | Set to `1` to allow non-loopback listening. |
| `CUTEFISH_RDP_CERT_DIR` | Directory for the self-signed certificate; the key is written with mode `0600`. |
| `CUTEFISH_RDP_MAX_FPS` | Capture frame rate cap, 1–60, default 10. |
| `CUTEFISH_RDP_OUTPUT` | Monitor to capture: a `wl_output` name such as `HDMI-A-1`, or a 1-based index. |
| `CUTEFISH_RDP_CONFIRM` | Connection approval mode, `ask` (default) or `auto`. In `ask` mode every incoming connection waits — before any RDP protocol data is exchanged — for a local decision shown as a desktop notification (with Allow/Deny buttons) and in the tray menu. The client simply stays at the connecting stage; unanswered connections are rejected after 5 minutes, and client retries refresh that window instead of raising new prompts. Switchable at runtime from the tray. |
| `CUTEFISH_RDP_LOG` | `tracing` filter, default `info`. |

A tray icon (StatusNotifierItem) lets you start/stop the service and switch
monitors on the fly; UI text follows the system locale (English/Chinese).

To verify the environment without a client:

```bash
cutefish-rdp-server --probe         # connect, capture one frame, print geometry
cutefish-rdp-server --probe-input   # additionally request control and move the pointer
```

## Compositor authorization

The Cutefish compositor only grants screen capture and computer control to
trusted executables, identified by the absolute path of `/proc/<pid>/exe`
and the same UID. Two ways in:

- Patch `cutefish-compositor` (two allow-list entries) so
  `/usr/bin/cutefish-rdp-server` is trusted by default; or
- launch the compositor with `--capture-client <path>` and
  `--computer-control-client <path>`.

For unattended startup without the authorization dialog, the compositor's
remembered-apps mechanism keys on the requesting process's parent executable
and its file signature. Build [[`src/bin/launcher.rs`](src/bin/launcher.rs) as a
stable parent process and pre-register it in
`~/.config/cutefish/compositor.conf` —
[`tools/refresh_allowed_apps.py`](tools/refresh_allowed_apps.py) writes the
entry with the correct escaping and signature (a compositor restart is
required afterwards). Without authorization the compositor rejects capture
and input requests, and the server reports that instead of retrying.

## Notes

- RDP stack: [IronRDP](https://github.com/Devolutions/IronRDP)
  (MIT OR Apache-2.0), pinned to an upstream commit because crates.io
  `ironrdp` 0.17 predates the fix for 32bpp pointers with an empty AND mask
  (Devolutions/IronRDP#2108). Read-only pin, not a fork.
- Architecture and module layout: [`AGENTS.md`](AGENTS.md).

## License

BSD 3-Clause. See [LICENSE](LICENSE).
