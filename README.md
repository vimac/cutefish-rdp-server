# cutefish-rdp-server

An RDP server for the [Cutefish desktop](https://github.com/cutefishos).

It works with standard RDP clients:

- Windows — Microsoft Remote Desktop (`mstsc`)
- macOS — Windows App
- Linux — FreeRDP

The server shares the **current physical desktop** — the same screen,
keyboard/mouse, and clipboard as the local session. It does not start a
separate virtual desktop or replace the compositor. See
[`AGENTS.md`](AGENTS.md) for the architecture and the rules that govern this
project.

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
Both binaries land in `target/release/`: `cutefish-rdp-server` and the tiny
`cutefish-rdp-launcher` used for unattended startup.

## Quick start

Start it **inside the graphical session it captures**. This is the shortest
path to see it work — one user with the password passed as an argument:

```bash
WAYLAND_DISPLAY=cutefish-0 \
cutefish-rdp-server --listen 127.0.0.1:3389 \
    --user <username> --password <password>
```

`XDG_RUNTIME_DIR` is only needed when your launcher does not set it; the
server falls back to `/run/user/<uid>`. This form is fine for a local trial,
but the password is visible in the process list and in your shell history —
use the credentials file below for anything lasting. If you want to reach the
server from another machine, add `--allow-lan` and bind a non-loopback address.

## Recommended setup (credentials file)

For real use, store users in an **encrypted credentials file** instead of
passing a password as an argument:

```bash
cutefish-rdp-server credentials /var/lib/cutefish-rdp/credentials add <username>
cutefish-rdp-server credentials /var/lib/cutefish-rdp/credentials list
cutefish-rdp-server credentials /var/lib/cutefish-rdp/credentials remove <username>
```

`add` prompts for the password without echoing (a piped line also works).
The file is written AES-256-GCM-encrypted; a 32-byte key file
(`credentials.key`) is generated next to it with mode `0600` on first use.
Keep both files private: the encryption protects a leaked or synced-away
file, not a process running as the same user, because the key lives on the
same machine. Remove or add users any time — edits apply without restarting
the server.

NLA (CredSSP) verifies the password the client sends, so the server needs
passwords in plain text in memory. The first user in the file is offered to
CredSSP; every user also works over a non-NLA logon.

Then start the server with just the file:

```bash
WAYLAND_DISPLAY=cutefish-0 \
cutefish-rdp-server --listen 0.0.0.0:3389 --allow-lan \
    --credentials /var/lib/cutefish-rdp/credentials \
    --cert /var/lib/cutefish-rdp/cert.pem
```

The encrypted file takes priority if `--user`/`--password` are also given.
On the target machine the full deploy sequence (build, install, refresh the
compositor grant, restart it, start with arguments) is automated by
[`scripts/deploy.sh`](scripts/deploy.sh).

## Running as a user service

For autostart, install the supplied systemd **user** unit. It runs the
launcher (required for the compositor's trusted-parent authorization), waits
for the Wayland socket, and restarts if the compositor restarts and revokes
computer control.

```bash
# One-time setup
mkdir -p ~/.config/systemd/user
cp packaging/cutefish-rdp-server.service ~/.config/systemd/user/
# Edit the unit: set the correct --credentials / --cert paths and options.
systemctl --user daemon-reload
systemctl --user enable --now cutefish-rdp-server

# Day-to-day
systemctl --user status cutefish-rdp-server
journalctl --user -u cutefish-rdp-server -f
systemctl --user restart cutefish-rdp-server
```

Notes specific to this setup:

- The unit starts at login (`WantedBy=default.target`) and uses an
  `ExecStartPre` that waits up to 30 s for `$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY`.
  Cutefish starts its compositor from `cutefish-session`, not via systemd and
  without activating `graphical-session.target`, so the unit does not order
  against that target. If your session does activate it, switching
  `After=`/`WantedBy=` to `graphical-session.target` is also fine.
- **No secret in the unit**: it passes `--credentials` pointing at the
  encrypted file. If you use `--user`/`--password` instead, remember the
  password is readable by anyone who can read the unit file.
- `WAYLAND_DISPLAY=cutefish-0` is set in the unit. If your compositor uses a
  different socket name, edit that `Environment=` line. `XDG_RUNTIME_DIR` and
  `DBUS_SESSION_BUS_ADDRESS` come from the user manager.
- **After every redeploy that replaces `/usr/bin/cutefish-rdp-launcher`**, its
  file signature changes. Stop the service, run
  [`scripts/refresh_allowed_apps.py`](scripts/refresh_allowed_apps.py), restart
  the compositor, then start the service again — otherwise it will fail at the
  authorization prompt. `scripts/deploy.sh` performs this sequence for
  direct-start deployments; do it manually when running under systemd.

## Options

Every service setting is a command-line argument. The only environment
inputs are the compositor session variables (`WAYLAND_DISPLAY`,
`XDG_RUNTIME_DIR`) and the optional `CUTEFISH_RDP_LOG` tracing filter.

| Option | Meaning, default |
|---|---|
| `--user` / `--password` | One RDP user; for quick starts only. |
| `--credentials <PATH>` | Encrypted multi-user credentials file; takes priority over `--user`/`--password`. |
| `--listen <ADDR>` | Listen address, default `127.0.0.1:3389`. |
| `--allow-lan` | Off by default; required to listen on a non-loopback address. |
| `--cert <PATH>` | Certificate file path, default `/tmp/cutefish-rdp-server/cert.pem`; `key.pem` is read from the same directory. A missing pair is generated self-signed. |
| `--max-fps <N>` | Capture frame rate cap, 1–60, default 10. |
| `--output <NAME>` | Monitor to capture: a `wl_output` name such as `HDMI-A-1`, or a 1-based index; default the first monitor. |
| `--clipboard-max <BYTES>` | Clipboard payload ceiling in bytes, default 20 MiB; accepts 1 MiB–4 GiB. |
| `--probe` / `--probe-input` | Verify the environment without a client (see below). |

Run `cutefish-rdp-server --help` for the full list.

### TLS certificate

On first start, if the certificate and key are missing, the server generates
a self-signed pair at `--cert` and `key.pem` next to it (mode `0600`). To
bring your own, place both files there yourself or generate a pair with
OpenSSL:

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
    -keyout /var/lib/cutefish-rdp/key.pem \
    -out /var/lib/cutefish-rdp/cert.pem \
    -subj "/CN=$(hostname -f)"
```

Note `--cert` is the **full path to `cert.pem`**, not the containing
directory.

A tray icon (StatusNotifierItem) lets you start/stop the service and switch
monitors on the fly; UI text follows the system locale (English/Chinese).

To verify the environment without a client:

```bash
cutefish-rdp-server --probe         # connect, capture one frame, print geometry
cutefish-rdp-server --probe-input   # additionally request control and move the pointer
```

`cutefish-rdp-server benchmark [frames]` measures this machine's frame-encoding
capability (conversion, YUV, and H.264 time at several resolutions). It is a
standalone diagnostic tool and never changes service settings.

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
and its file signature. The Rust launcher at
[`src/bin/launcher.rs`](src/bin/launcher.rs) (built by
`./scripts/build.sh build --release`) is that stable parent process;
pre-register it in `~/.config/cutefish/compositor.conf` —
[`scripts/refresh_allowed_apps.py`](scripts/refresh_allowed_apps.py) writes the
entry with the correct escaping and signature (a compositor restart is
required afterwards). **Replacing the launcher changes its file signature,
so re-run the helper after every redeploy** — otherwise startup stalls at an
authorization prompt. Without authorization the compositor rejects capture
and input requests, and the server reports that instead of retrying.

## Notes

- RDP stack: [IronRDP](https://github.com/Devolutions/IronRDP)
  (MIT OR Apache-2.0), pinned to an upstream commit because crates.io
  `ironrdp` 0.17 predates the fix for 32bpp pointers with an empty AND mask
  (Devolutions/IronRDP#2108). Read-only pin, not a fork.
- Architecture and module layout: [`AGENTS.md`](AGENTS.md).
- For the full target-machine deployment procedure (including the compositor
  grant and the launcher file signature), see `docs/DEPLOYMENT.md` in the
  working tree; it is an internal document kept outside this repository.

## License

BSD 3-Clause. See [LICENSE](LICENSE).
