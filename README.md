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
CUTEFISH_RDP_USER=<username> \
CUTEFISH_RDP_PASSWORD=<password> \
cutefish-rdp-server
```

`XDG_RUNTIME_DIR` is only needed when your launcher does not set it; the
server falls back to `/run/user/<uid>`.

### Credentials

Two accepted sources; the file wins when both are set.

- Environment variables `CUTEFISH_RDP_USER` / `CUTEFISH_RDP_PASSWORD` —
  one user, plain on the command line or unit file.
- An encrypted credentials file — several users, no secrets in the
  environment:

  ```bash
  cutefish-rdp-server credentials /var/lib/cutefish-rdp/credentials add <username>
  cutefish-rdp-server credentials /var/lib/cutefish-rdp/credentials list
  cutefish-rdp-server credentials /var/lib/cutefish-rdp/credentials remove <username>
  ```

  `add` prompts for the password without echoing. The file is written
  AES-256-GCM-encrypted; a 32-byte key file is generated next to it
  (`credentials.key`, mode `0600`) on first use. Keep both files private:
  the encryption protects a leaked or synced-away file, not a process
  running as the same user, because the key lives on the same machine.
  Edits apply without restarting the server.

  NLA (CredSSP) verifies the password the client sends, so the server
  needs the passwords in plain text in memory. The first user in the file
  is offered to CredSSP; every user works over a non-NLA logon too.

### TLS certificate

On first start the server generates a self-signed certificate and writes
it next to its key:

- `CUTEFISH_RDP_CERT` — path of the certificate file,
  default `/tmp/cutefish-rdp-server/cert.pem`; `key.pem` is written to
  the same directory with mode `0600`.

To bring your own certificate, place `cert.pem` and `key.pem` there
yourself, or generate a pair with OpenSSL:

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 3650 \
    -keyout /var/lib/cutefish-rdp/key.pem \
    -out /var/lib/cutefish-rdp/cert.pem \
    -subj "/CN=$(hostname -f)"
```

### Variables

| Variable | Meaning, default |
|---|---|
| `CUTEFISH_RDP_USER` / `CUTEFISH_RDP_PASSWORD` | One RDP user; required unless `CUTEFISH_RDP_CREDENTIALS` is set. |
| `CUTEFISH_RDP_CREDENTIALS` | Encrypted multi-user credentials file; takes priority over the pair above. Its key file defaults to `credentials.key` next to it. |
| `CUTEFISH_RDP_LISTEN` | Listen address, default `127.0.0.1:3389`. |
| `CUTEFISH_RDP_ALLOW_LAN` | Off by default; set to `1` to allow non-loopback listening. |
| `CUTEFISH_RDP_CERT` | Certificate file path, default `/tmp/cutefish-rdp-server/cert.pem`. A missing pair is generated self-signed. |
| `CUTEFISH_RDP_MAX_FPS` | Capture frame rate cap, 1–60, default 10. |
| `CUTEFISH_RDP_OUTPUT` | Monitor to capture: a `wl_output` name such as `HDMI-A-1`, or a 1-based index; default the first monitor. |
| `CUTEFISH_RDP_CLIPBOARD_MAX` | Clipboard payload limit in bytes, default 20 MiB; accepts 1 MiB–4 GiB. |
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
and its file signature. The Rust launcher at
[`src/bin/launcher.rs`](src/bin/launcher.rs) (built by `cargo build --release`)
is that stable parent process; pre-register it in
`~/.config/cutefish/compositor.conf` —
[`scripts/refresh_allowed_apps.py`](scripts/refresh_allowed_apps.py) writes the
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
