# AGENTS.md — cutefish-rdp-server

This file is the highest-authority constraint for this project. Every commit,
piece of code, document, and build script must comply with it. When adding a new
module, update the "Architecture" and "Module Boundaries" sections in this file
before writing the code.

## 1. Goals and Non-Goals

**Goal**: provide an RDP server on top of Cutefish OS's existing Wayland
session, letting Windows `mstsc` / macOS Windows App / FreeRDP clients connect
to the **current physical desktop** and share the same screen, keyboard/mouse,
and clipboard. Do not replace the compositor and do not introduce an X11
session.

**Non-goals**:

- Do not create a separate virtual desktop or multi-user session (that is VDI,
  not desktop sharing).
- Do not implement the RDP protocol stack itself; use only mature libraries
  with clearly permissive licenses.
- Do not modify or vendor any GPL / AGPL / BUSL code into this repository.
- Build dependencies exist only inside the Docker image; never install them on
  the build host.

## 2. Engineering Principles (Mandatory)

1. **DRY**: one source of truth for protocol XML; keyboard/mouse mappings,
   pixel-format conversions, and error contexts are implemented in exactly one
   place. Wayland protocol bindings are generated uniformly with
   `wayland-scanner`; never hand-write duplicate definitions.
2. **KISS**: one connection, one event loop, one frame buffer. Each module has
   a single responsibility. For now only SHM capture + bitmap updates;
   DMA-BUF, H.264, and multi-monitor stitching are added only after the current
   pipeline is verified.
3. **Explicit errors, clear logs**:
   - Every `Result`'s `Err` must carry context: which component, doing what,
     why it failed, and what can be done about it.
   - User-visible errors are full sentences; never print only an error code or
     `None`.
   - Log levels: `error` means a connection/session failure; `warn` means
     degraded but still usable; `info` means a state change; `debug` means
     per-frame/per-event. Never log every frame at `info`.
   - On startup failure, state the missing configuration, permission, or
     executable and exit immediately — do not keep "guessing".
4. **No silent fallbacks**:
   - Missing configuration, insufficient permissions, a missing protocol
     global, or failed codec negotiation → report the error explicitly and
     exit or drop that connection.
   - Never use `unwrap_or_default()` to mask required configuration; no
     `catch_unwind`; never downgrade an error into a no-op or a default frame.
   - The only permitted degradation is to **explicitly notify the client and
     disconnect when protocol negotiation fails**, and a `warn` log stating
     the reason is mandatory.
5. **Security boundaries**:
   - The RDP listener binds to `127.0.0.1` by default; LAN listening requires
     explicit configuration.
   - Always require a password or system user authentication; unauthenticated
     listening is forbidden.
   - Input injection goes only through `cutefish_computer_control_v1`,
     authorized by the compositor; never write directly to `/dev/uinput`.
   - Prompt-free startup must go through the compositor's own RememberedApps
     mechanism: use `src/bin/launcher.rs` (the Rust launcher built by Cargo) as
     the stable parent process and pre-register its path and file signature in
     `compositor.conf`. This is a user-explicitly-configured trusted session,
     not a bypass of authorization; any unregistered process still triggers a
     prompt or is rejected.
   - TLS private keys are mode 0600; logs must never contain passwords,
     hashes, or key material.

## 3. Architecture

```
RDP client (mstsc / Microsoft RD / FreeRDP)
        │  TLS + RDP
        ▼
┌──────────────────────────────────────────────┐
│ rdp/            IronRDP acceptor + session   │  <- RDP protocol, auth,
│   ├─ display    turn captured frames into    │     channels, update queue
│   │             EGFX/bitmap updates          │
│   ├─ gfx        EGFX encoding and streaming  │
│   └─ input      translate RDP input into     │
│                 domain events                │
└───────────┬──────────────────────┬───────────┘
            │ Frame { rect, data } │ InputEvent
            ▼                      ▼
┌───────────────────┐   ┌──────────────────────────┐
│ capture/          │   │ input/                   │
│ ext-image-        │   │ cutefish-computer-       │
│ copy-capture-v1   │   │ control-v1               │
│ (SHM -> BgrX32)   │   │ (motion/button/axis/key) │
└─────────┬─────────┘   └────────────┬─────────────┘
          │                          │
          └──────── Wayland ─────────┘
                      │
                      ▼
        cutefish-compositor (trust list checked
        against /proc/<pid>/exe)
                      │
                      ▼
              current physical desktop / seat

The system pointer bitmap is read at startup from the installed Xcursor theme
(no license-restricted third-party artwork is copied into the repository);
the parsed result is handed to rdp/ as a domain type.

clipboard/ (src/clipboard/): clipboard domain types (`mod.rs`: RDP-to-local
  `Content`, local file entries), the single MIME <-> RDP format mapping table
  (`mime.rs`), payload encode/decode (`adapter.rs`), URI/path/descriptor
  conversion (`files.rs`), bridges to both sides (`bridge.rs`)
rdp/clipboard/: CLIPRDR backend + factory (`backend.rs`, `factory.rs`), paste
  state machine (`incoming.rs`: decide which formats (including file lists) to
  request from the client, pair responses in order, expire unanswered
  requests), client file downloads (`download.rs`, state per connection;
  invalidated when the clipboard changes)
wayland/clipboard/: wlr-data-control-v1 client (dedicated thread; wl_display
  never crosses threads); `selection.rs` tracks which offer is the clipboard
  selection, `transfer.rs` is the non-blocking pipe read/write pump with
  timeouts
tray/ (src/tray.rs): tray icon (StatusNotifierItem) exposing service start/stop
  and quit
frame.rs: latest-frame-only slot shared between the Wayland worker and RDP
```

**Data flow never calls back across layers in reverse**: `rdp/` only consumes
frames from `capture/` and interfaces from `input/`; Wayland types must not
appear in `rdp/`'s public API.

Three platform constraints for the clipboard (read before changing any
clipboard code):

- `data_offer` is used for both `selection` and `primary_selection`: only the
  following `selection` event tells us an offer belongs to the clipboard; the
  primary selection (text selected with the mouse) must never enter clipboard
  state.
- cutefish-services reads and republishes every new selection: when publishing
  remote content, attach `application/x-cutefish-clipboard`, otherwise the same
  content is republished once and looks like a new local copy.
- The peer of a clipboard pipe may be non-blocking or may stop reading at any
  moment: reads and writes may only be advanced non-blockingly by the worker's
  poll loop, with timeouts; no read or write may block inside the Wayland event
  loop. Our own read end is non-blocking; the write end handed to a data
  provider stays blocking so the peer can write more than the pipe buffer with
  ordinary `write_all`.
- Clipboard payloads share one ceiling (`config.clipboard_max_bytes`, default
  20 MiB, configurable via `--clipboard-max`, range 1 MiB–4 GiB): local reads,
  remote format data, an individual downloaded file, total downloads, and
  outbound file advertisements must each stay within it. File downloads are
  streamed to disk in 4 MiB chunks and the protocol sizes/offsets are 64-bit;
  the real constraints are tmpfs memory for downloads and format-data messages
  that cannot be chunked (text/images) and must fit in a single message. Large
  payloads crowd out the display update stream on the shared RDP connection,
  so the default must stay small.

## 4. Module Boundaries and Domains

| Directory | Sole Responsibility | Allowed Dependencies | Forbidden |
|---|---|---|---|
| `src/rdp/` | RDP connections, authentication, graphics updates, input and clipboard event I/O (`mod.rs`: server construction and credentials; `display.rs`: display updates; `gfx.rs`: EGFX encoding and streaming; `input.rs`: input translation; `clipboard/`: CLIPRDR backend, paste state machine, client file downloads) | `ironrdp-server`, `ironrdp-cliprdr`, `ironrdp-cliprdr-format`, `wayland::capture`, `wayland::input`, `clipboard` domain types, `frame`, `cursor`; file transfers may use `std::fs`/`tokio::fs` | Wayland APIs, D-Bus, direct file I/O outside `clipboard/` |
| `src/clipboard/` | clipboard domain types (`mod.rs`), the single MIME <-> RDP format mapping table (`mime.rs`), payload encode/decode (`adapter.rs`), URI/path <-> RDP descriptor conversion and local file enumeration (`files.rs`), the domain bridge between the RDP backend and the Wayland worker (`bridge.rs`) | types from `ironrdp-cliprdr` and `ironrdp-cliprdr-format`, `image`, `std::fs` (only `files.rs`), `tokio` (only `bridge.rs`) | Wayland APIs, IronRDP session state |
| `src/frame.rs` | latest-frame-only `FrameSlot`, the bridge between the Wayland worker and the RDP layer | `wayland::capture`, `tokio` | Wayland APIs, RDP types |
| `src/cursor.rs` | read the system Xcursor theme at startup and produce RDP pointer domain types | `std::fs`, pointer types from `ironrdp-server` | Wayland APIs, RDP session state |
| `src/tray.rs` | expose a tray icon and service control commands via StatusNotifierItem | `ksni` (SNI D-Bus client), `tokio` | Wayland APIs, RDP protocol details |
| `src/i18n.rs` | select Chinese/English UI text by system locale (LC_ALL -> LC_MESSAGES -> LANG) | `std::env` | hard-coded UI strings |
| `src/wayland/` | connect to the compositor, enumerate globals and all wl_outputs, select the capture target by name or index (`mod.rs`); `protocol.rs` is private protocol codegen; `capture/`, `input/`, `clipboard/` are per-domain submodules (`clipboard/selection.rs` tracks only the clipboard selection, `clipboard/transfer.rs` keeps pipe I/O from blocking the event loop) | `wayland-client`, `protocols/`, `libc` (pipes and poll), `clipboard` domain types and `mime` | RDP types, `clipboard::adapter` |
| `src/config.rs` | parse and validate configuration; error on anything missing | `serde` | default values masking errors |
| `src/error.rs` | unified error type with context | `thiserror` | bare string `Err` |
| `src/logging.rs` | initialize tracing with consistent fields | `tracing` | initializing the subscriber in library modules |

**Domain types** live in each module's `mod.rs`; types passed across modules
use only `u16/u32`, never `wl_*` pointers.

## 5. Technology Choices

- RDP protocol: **IronRDP** (MIT OR Apache-2.0), with `RdpServerDisplay`,
  `RdpServerDisplayUpdates`, and `RdpServerInputHandler` from `ironrdp-server`
  as integration points. Dependencies are pinned to an upstream commit
  (crates.io 0.17 does not yet include the 32bpp pointer AND-mask fix);
  read-only pin, no fork, no patches.
- Capture: **ext-image-copy-capture-v1** + ext-image-capture-source-v1 (SHM
  preferred).
- Input: **cutefish_computer_control_v1** (compositor-authorized, real input
  takes priority).
- Clipboard: **wlr-data-control-v1 / ext-data-control-v1**.
- Not adopted: GNOME Remote Desktop (GPLv2, hard-coded Mutter D-Bus);
  BUSL-licensed RDP server implementations; xrdp/Xwayland (not Wayland-native).

## 6. Licensing

This project itself is released under **BSD-3-Clause**; the full license text
is in the root `LICENSE`, and the `license` field in `Cargo.toml` must match it.

### Dependency License Policy

Allowed: MIT / Apache-2.0 / BSD-3-Clause / ISC.
Forbidden from entering this repository: GPL / LGPL (except dynamic linking
against system runtime libraries) / AGPL / BUSL / SSPL source code.
Upstream project sources (IronRDP, GNOME Remote Desktop, wayrdp, etc.) are
read-only references; they do not enter this repository and are not
dependencies of this crate.

## 7. Build and Verification

- **Build only in Docker**: `./scripts/build.sh check|build|test`.
- The build image is defined in `docker/Dockerfile`; clean up dangling images
  after building.
- Build dependencies (rustc, cargo, wayland-dev) exist only inside the Docker
  image.
- Before every commit: `cargo fmt --check`, `cargo clippy -- -D warnings`,
  `cargo test`.
- Integration verification (probe, real client connections) is performed in a
  real Cutefish graphical session.
- This repository contains only what is needed to build and run this project
  (source, protocol XML, build scripts, README, LICENSE, AGENTS.md). Review
  notes, implementation plans, research notes, and other internal working
  documents live outside the repository and are not distributed with it.

## 8. Roadmap

Done: Wayland capture, EGFX/NSCodec graphics, input injection, system pointer,
monitor enumeration and switching, tray, i18n, clipboard sync (text, HTML,
images, files and directory trees, bidirectional, including
`CAN_LOCK_CLIPDATA`: after a peer Lock, previously selected files remain
servable; Unlock releases them).

Not doing: payloads above the clipboard ceiling (default 20 MiB, configurable,
max 4 GiB) — downloads are streamed in chunks, but tmpfs memory, the size of a
single format-data message, and display-stream bandwidth are the real
constraints.
Done: systemd user unit (`packaging/cutefish-rdp-server.service`) for autostart.
Planned: damage tracking, DMA-BUF, multi-monitor stitching, dynamic resolution.
