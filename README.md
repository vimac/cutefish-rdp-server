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

**Prerequisite:** the compositor must trust the server — see
[Compositor authorization](#compositor-authorization). With the .deb package,
run `sudo cutefish-rdp-authorize` once and log back in before continuing.

Run this in a terminal **inside the graphical session you want to share**.
The session already provides `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR`, so no
environment setup is needed:

```bash
cutefish-rdp-server --listen 127.0.0.1:3389 \
    --user <username> --password <password>
```

This is for a local trial only: the password appears in the process list and
in shell history. For a lasting setup, use the encrypted credentials file
described in [Recommended setup](#recommended-setup-credentials-file). To
accept clients from other machines, add `--allow-lan` and bind a non-loopback
address.

## Recommended setup (credentials file)

For real use, store users in an **encrypted credentials file** instead of
passing a password as an argument:

```bash
CREDS=~/.local/share/cutefish-rdp/credentials
cutefish-rdp-server credentials --file "$CREDS" add <username>
cutefish-rdp-server credentials --file "$CREDS" list
cutefish-rdp-server credentials --file "$CREDS" remove <username>
```

`add` prompts for the password without echoing (a piped line also works).
The parent directory is created on first use (mode `0700`). The file is
written AES-256-GCM-encrypted; a 32-byte key file (`credentials.key`) is
generated next to it with mode `0600` on first use.
Keep both files private: the encryption protects a leaked or synced-away
file, not a process running as the same user, because the key lives on the
same machine. Remove or add users any time — edits apply without restarting
the server.

NLA (CredSSP) verifies the password the client sends, so the server needs
passwords in plain text in memory. The first user in the file is offered to
CredSSP; every user also works over a non-NLA logon.

Then start the server with just the file:

```bash
cutefish-rdp-server --listen 0.0.0.0:3389 --allow-lan \
    --credentials ~/.local/share/cutefish-rdp/credentials \
    --cert ~/.local/share/cutefish-rdp/cert.pem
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

## Reference

### Commands

`serve` is the default: with no command, the arguments below apply directly
(`cutefish-rdp-server --max-fps 30` equals `cutefish-rdp-server serve --max-fps 30`).

| Command | Purpose |
|---|---|
| `serve` | Run the RDP server (default; options below). |
| `benchmark [FRAMES]` | Measure local frame-encoding capability; a diagnostic tool that never changes service settings. |
| `credentials --file <PATH> <list\|add USER\|remove USER>` | Manage the encrypted multi-user credentials file. |
| `help` | Print command-line help. |

### `serve` options

| Option | Meaning, default |
|---|---|
| `--user <USER>` / `--password <PASS>` | Single RDP user; for quick starts only. |
| `--credentials <PATH>` | Encrypted multi-user credentials file; takes priority over `--user`/`--password`. |
| `--listen <ADDR>` | Listen address, default `127.0.0.1:3389`. |
| `--allow-lan` | Off by default; required to listen on a non-loopback address. |
| `--cert <PATH>` | Certificate file path, default `/tmp/cutefish-rdp-server/cert.pem`; `key.pem` is read from the same directory. A missing pair is generated self-signed. |
| `--max-fps <N>` | Capture frame rate cap, 1–60, default 10. |
| `--output <NAME>` | Monitor to capture: a `wl_output` name such as `HDMI-A-1`, or a 1-based index; default the first monitor. |
| `--clipboard-max <BYTES>` | Clipboard payload ceiling in bytes, default 20 MiB; accepts 1 MiB–4 GiB. |
| `--probe` | Connect, capture one frame, print geometry, then exit; no listener. |
| `--probe-input` | As `--probe`, plus request control and move the pointer. |

### Environment variables

| Variable | Meaning, default |
|---|---|
| `WAYLAND_DISPLAY` | Compositor socket name, e.g. `cutefish-0`. Supplied by the graphical session; required. |
| `XDG_RUNTIME_DIR` | Runtime directory holding the Wayland socket. Supplied by the session; falls back to `/run/user/<uid>`. |
| `CUTEFISH_RDP_LOG` | `tracing` filter, default `info`. |

### TLS certificate

On first start, if the certificate and key are missing, the server generates
a self-signed pair at `--cert` and `key.pem` next to it (mode `0600`). To
bring your own, place both files there yourself or generate a pair with
OpenSSL:

```bash
mkdir -p ~/.local/share/cutefish-rdp
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
    -keyout ~/.local/share/cutefish-rdp/key.pem \
    -out ~/.local/share/cutefish-rdp/cert.pem \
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

`cutefish-rdp-server benchmark [frames]` reports conversion, YUV, and H.264
encoding time at several resolutions, to gauge the host's encoding ceiling.

## Compositor authorization

The Cutefish compositor only grants screen capture and computer control to
trusted executables, identified by the absolute path of `/proc/<pid>/exe`
and the same UID. It exposes the corresponding Wayland globals only to
executables named on its command line (`--capture-client`,
`--clipboard-client`, `--computer-control-client`). There is no config-file
switch, so some setup is required — this is a deliberate security boundary,
and installing the package does **not** silently grant it.

**After installing the .deb, run the authorization helper once:**

```bash
sudo cutefish-rdp-authorize
# log out and back in (restart the compositor) for it to take effect
```

The helper installs a small wrapper at `/usr/bin/cutefish-compositor` that
forwards to the original binary with the RDP clients added. It is idempotent
and reversible (`sudo cutefish-rdp-authorize --remove`). Re-run it after a
compositor package upgrade, which replaces the wrapper with the stock binary.
Building from source, you can instead launch the compositor directly with the
three client paths above.

**First connection:** the compositor shows a one-time authorization dialog.
Approve it once. That consent is remembered (see below), so subsequent starts
— including unattended ones — need no prompt. If the service stalls at
"requesting computer control" or reports the global is missing, the helper
has not been run, the compositor has not been restarted since, or the dialog
is still waiting on screen.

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
