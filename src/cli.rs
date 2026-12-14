//! Command-line interface. All service settings are command-line arguments;
//! the only environment variables left are the compositor session variables
//! (`WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR`) and the optional log filter.
//!
//! `benchmark` is a standalone subcommand that measures the local machine's
//! frame-encoding capability. It never changes service settings automatically.

use std::path::PathBuf;
use std::time::Instant;

use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, RateControlMode, UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer};
use openh264::OpenH264API;

use crate::config::{Config, MAX_CLIPBOARD_MAX_BYTES, MIN_CLIPBOARD_MAX_BYTES};
use crate::error::{Error, Result};

/// Parsed top-level command.
#[derive(Debug)]
pub enum Command {
    /// Run the RDP service with this configuration.
    Serve(Config),
    /// Probe mode: enumerate Wayland globals without listening.
    Probe { input: bool },
    /// Credentials manager (handled before parsing).
    Credentials,
    /// Encoding benchmark (`benchmark [frames]`).
    Benchmark { frames: usize },
    /// Print usage.
    Help,
}

/// Parse arguments into a command. `--key value` and `--key=value` both work.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Command> {
    let args: Vec<String> = args.into_iter().collect();
    // `serve` is the default command: options may be given with or without it.
    let mut i = 0;
    if let Some(first) = args.first().map(String::as_str) {
        match first {
            "credentials" => return Ok(Command::Credentials),
            "benchmark" => {
                let frames = match args.get(1) {
                    None => 60,
                    Some(value) => value.parse().map_err(|_| Error::InvalidConfig {
                        reason: "benchmark frames must be a positive integer".into(),
                    })?,
                };
                if frames == 0 || args.len() > 2 {
                    return Err(Error::InvalidConfig {
                        reason: "usage: cutefish-rdp-server benchmark [frames]".into(),
                    });
                }
                return Ok(Command::Benchmark { frames });
            }
            "help" | "--help" | "-h" => return Ok(Command::Help),
            "serve" => i = 1,
            _ => {}
        }
    }

    let mut config = Config::for_probe();
    let mut probe = false;
    let mut probe_input = false;
    while i < args.len() {
        let (key, inline) = match args[i].split_once('=') {
            Some((key, value)) => (key, Some(value.to_string())),
            None => (args[i].as_str(), None),
        };
        let next = |i: &mut usize| -> Result<String> {
            if let Some(value) = inline.clone() {
                return Ok(value);
            }
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| Error::InvalidConfig {
                reason: format!("{key} requires a value"),
            })
        };
        match key {
            "--probe" => probe = true,
            "--probe-input" => probe_input = true,
            "--listen" => {
                config.listen = next(&mut i)?.parse().map_err(|_| Error::InvalidConfig {
                    reason: "--listen must be a socket address like 127.0.0.1:3389".into(),
                })?
            }
            "--allow-lan" => config.allow_lan = true,
            "--cert" => config.cert = PathBuf::from(next(&mut i)?),
            "--user" => config.username = next(&mut i)?,
            "--password" => config.password = next(&mut i)?,
            "--credentials" => {
                let path = PathBuf::from(next(&mut i)?);
                if path.as_os_str().is_empty() {
                    return Err(Error::InvalidConfig {
                        reason: "--credentials requires a non-empty path".into(),
                    });
                }
                config.credentials = Some(path);
            }
            "--max-fps" => {
                config.max_fps = next(&mut i)?.parse().map_err(|_| Error::InvalidConfig {
                    reason: "--max-fps must be a number between 1 and 60".into(),
                })?;
            }
            "--output" => {
                let value = next(&mut i)?.trim().to_string();
                if !value.is_empty() {
                    config.output = Some(value);
                }
            }
            "--clipboard-max" => {
                let parsed =
                    next(&mut i)?
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| Error::InvalidConfig {
                            reason: "--clipboard-max must be a number of bytes".into(),
                        })?;
                if !(MIN_CLIPBOARD_MAX_BYTES..=MAX_CLIPBOARD_MAX_BYTES).contains(&parsed) {
                    return Err(Error::InvalidConfig {
                        reason: format!(
                            "--clipboard-max must be between {MIN_CLIPBOARD_MAX_BYTES} and \
                             {MAX_CLIPBOARD_MAX_BYTES} bytes"
                        ),
                    });
                }
                config.clipboard_max_bytes = parsed;
            }
            other => {
                return Err(Error::InvalidConfig {
                    reason: format!("unknown argument {other}; run with --help for usage"),
                })
            }
        }
        i += 1;
    }

    if probe || probe_input {
        return Ok(Command::Probe { input: probe_input });
    }
    config.validate_listener()?;
    Ok(Command::Serve(config))
}

pub fn usage() -> &'static str {
    "\
Usage: cutefish-rdp-server [serve] [OPTIONS]
       cutefish-rdp-server <COMMAND> [ARGS]

With no command (or with `serve`), the RDP server runs with the options below.
`serve` is implicit, so `cutefish-rdp-server --max-fps 30` and
`cutefish-rdp-server serve --max-fps 30` are equivalent.

Commands:
  serve [OPTIONS]           Run the RDP server (default)
  benchmark [FRAMES]        Measure local frame-encoding capability
  credentials <...>         Manage the encrypted credentials file
  help                      Show this help

Serve options:
  --listen <ADDR>           Listen address (default 127.0.0.1:3389)
  --allow-lan               Allow non-loopback listen addresses
  --cert <PATH>             TLS certificate file (default /tmp/cutefish-rdp-server/cert.pem;
                            key.pem is read from the same directory, mode 0600)
  --user <USER>             RDP username (quick start only)
  --password <PASS>         RDP password (quick start only)
  --credentials <PATH>      Encrypted multi-user credentials file, created with
                            the credentials subcommand; takes priority over user/password
  --max-fps <N>             Capture fps, 1-60 (default 10)
  --output <NAME>           wl_output name to capture (default: first)
  --clipboard-max <BYTES>   Clipboard payload ceiling (default 20 MiB)
  --probe                   Connect, capture one frame, print geometry; no listener
  --probe-input             As --probe, plus request control and move the pointer

Environment (session-provided):
  WAYLAND_DISPLAY, XDG_RUNTIME_DIR   Compositor session
  CUTEFISH_RDP_LOG                  Optional tracing filter"
}

// ---------------------------------------------------------------------------
// Benchmark subcommand (see module doc; never affects service settings).
// ---------------------------------------------------------------------------

const WIDTH: usize = 1360;
const HEIGHT: usize = 768;

fn bgrx_to_rgba(bgra: &[u8], width: usize, height: usize, stride: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(width * height * 4);
    for y in 0..height {
        let row = y * stride;
        for x in 0..width {
            let source = row + x * 4;
            data.push(bgra[source + 2]);
            data.push(bgra[source + 1]);
            data.push(bgra[source]);
            data.push(0xff);
        }
    }
    data
}

struct BenchConfig {
    name: &'static str,
    bitrate: u32,
    complexity: Complexity,
    threads: u16,
    skip_frames: bool,
    usage: UsageType,
}

fn bench_config(cfg: BenchConfig, bgra: &[u8], frames: usize, target_w: usize, target_h: usize) {
    let enc_cfg = EncoderConfig::new()
        .bitrate(BitRate::from_bps(cfg.bitrate))
        .max_frame_rate(FrameRate::from_hz(30.0))
        .usage_type(cfg.usage)
        .rate_control_mode(RateControlMode::Bitrate)
        .complexity(cfg.complexity)
        .skip_frames(cfg.skip_frames)
        .num_threads(cfg.threads);
    let mut encoder = match Encoder::with_api_config(OpenH264API::from_source(), enc_cfg) {
        Ok(e) => e,
        Err(err) => {
            println!("  {}: FAILED to create encoder: {err}", cfg.name);
            return;
        }
    };

    let mut rgba = if target_w == WIDTH && target_h == HEIGHT {
        bgrx_to_rgba(bgra, WIDTH, HEIGHT, WIDTH * 4)
    } else {
        let mut v = vec![0u8; target_w * target_h * 4];
        for y in 0..target_h {
            for x in 0..target_w {
                let sx = x * WIDTH / target_w;
                let sy = y * HEIGHT / target_h;
                let s = (sy * WIDTH + sx) * 4;
                let d = (y * target_w + x) * 4;
                v[d] = bgra[s + 2];
                v[d + 1] = bgra[s + 1];
                v[d + 2] = bgra[s];
                v[d + 3] = 0xff;
            }
        }
        v
    };

    let mut total_encode = std::time::Duration::ZERO;
    let mut total_yuv = std::time::Duration::ZERO;
    let mut total_bytes = 0usize;
    let mut emitted = 0usize;
    for _ in 0..frames {
        let t0 = Instant::now();
        let yuv = {
            let slice = RgbaSliceU8::new(&rgba, (target_w, target_h));
            YUVBuffer::from_rgb_source(slice)
        };
        total_yuv += t0.elapsed();

        let t1 = Instant::now();
        match encoder.encode(&yuv) {
            Ok(stream) => {
                total_encode += t1.elapsed();
                total_bytes += stream.to_vec().len();
                emitted += 1;
            }
            Err(err) => {
                println!("  {}: encode error: {err}", cfg.name);
                return;
            }
        }
        rgba[0] = rgba[0].wrapping_add(17);
    }
    let enc_ms = total_encode.as_secs_f64() * 1000.0 / frames as f64;
    let yuv_ms = total_yuv.as_secs_f64() * 1000.0 / frames as f64;
    println!(
        "  {:38} enc={:6.1}ms yuv={:5.1}ms total={:6.1}ms (~{:4.1}fps) out={:6.0}B/frame emitted={}/{}",
        cfg.name, enc_ms, yuv_ms, enc_ms + yuv_ms, 1000.0 / (enc_ms + yuv_ms),
        total_bytes as f64 / emitted.max(1) as f64, emitted, frames,
    );
}

pub fn run_benchmark(frames: usize) {
    println!(
        "=== CPU: {} logical cores ===",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0)
    );
    println!("=== benchmark: {WIDTH}x{HEIGHT}, {frames} frames each ===\n");

    let mut bgra = vec![0u8; WIDTH * HEIGHT * 4];
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let i = (y * WIDTH + x) * 4;
            bgra[i] = (x % 256) as u8;
            bgra[i + 1] = (y % 256) as u8;
            bgra[i + 2] = ((x + y) % 256) as u8;
            bgra[i + 3] = 0;
        }
    }

    let t0 = Instant::now();
    for _ in 0..frames {
        let _ = bgrx_to_rgba(&bgra, WIDTH, HEIGHT, WIDTH * 4);
    }
    println!(
        "BGRX->RGBA conversion alone: {:.2}ms/frame\n",
        t0.elapsed().as_secs_f64() * 1000.0 / frames as f64
    );

    println!("--- Full encode @ {WIDTH}x{HEIGHT} (current resolution) ---");
    bench_config(
        BenchConfig {
            name: "current: 2Mbps Low 2thr noskip Screen",
            bitrate: 2_000_000,
            complexity: Complexity::Low,
            threads: 2,
            skip_frames: false,
            usage: UsageType::ScreenContentRealTime,
        },
        &bgra,
        frames,
        WIDTH,
        HEIGHT,
    );
    bench_config(
        BenchConfig {
            name: "8Mbps Low 2thr skip Screen",
            bitrate: 8_000_000,
            complexity: Complexity::Low,
            threads: 2,
            skip_frames: true,
            usage: UsageType::ScreenContentRealTime,
        },
        &bgra,
        frames,
        WIDTH,
        HEIGHT,
    );

    println!("\n--- Reduced resolution (downscale before encode) ---");
    for (w, h) in [(1024u32, 576u32), (960, 540), (800, 450)] {
        bench_config(
            BenchConfig {
                name: "2Mbps Low 2thr Screen",
                bitrate: 2_000_000,
                complexity: Complexity::Low,
                threads: 2,
                skip_frames: false,
                usage: UsageType::ScreenContentRealTime,
            },
            &bgra,
            frames,
            w as usize,
            h as usize,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_serve_args() {
        let cmd = parse([
            "--listen".into(),
            "0.0.0.0:3389".into(),
            "--allow-lan".into(),
            "--user".into(),
            "mac".into(),
            "--password".into(),
            "pw".into(),
            "--max-fps=30".into(),
        ])
        .unwrap();
        match cmd {
            Command::Serve(c) => {
                assert_eq!(c.max_fps, 30);
                assert!(c.allow_lan);
                assert_eq!(c.username, "mac");
                assert_eq!(c.listen.to_string(), "0.0.0.0:3389");
            }
            _ => panic!("expected Serve"),
        }
    }

    #[test]
    fn serve_is_implicit_and_explicit() {
        let base = vec![
            "--user".to_string(),
            "u".into(),
            "--password".into(),
            "p".into(),
        ];
        let mut implicit = base.clone();
        implicit.extend(["--max-fps".into(), "24".into()]);
        let mut explicit = vec!["serve".to_string()];
        explicit.extend(base);
        explicit.extend(["--max-fps".into(), "24".into()]);
        match (parse(implicit).unwrap(), parse(explicit).unwrap()) {
            (Command::Serve(a), Command::Serve(b)) => {
                assert_eq!(a.max_fps, 24);
                assert_eq!(b.max_fps, 24);
            }
            _ => panic!("both forms must parse as Serve"),
        }
        // No arguments means Serve with defaults; it is rejected for missing
        // credentials rather than showing help, proving Serve is the default.
        let err = parse(Vec::<String>::new()).unwrap_err();
        assert!(format!("{err}").contains("credentials"));
    }

    #[test]
    fn parses_benchmark_and_credentials() {
        assert!(matches!(
            parse(["benchmark".into()]).unwrap(),
            Command::Benchmark { frames: 60 }
        ));
        assert!(matches!(
            parse(["benchmark".into(), "10".into()]).unwrap(),
            Command::Benchmark { frames: 10 }
        ));
        assert!(matches!(
            parse(["credentials".into(), "list".into()]).unwrap(),
            Command::Credentials
        ));
    }

    #[test]
    fn rejects_unknown_and_bad_values() {
        assert!(parse(["--bogus".into()]).is_err());
        assert!(parse(["--max-fps".into(), "abc".into()]).is_err());
        assert!(parse(["benchmark".into(), "0".into()]).is_err());
    }
}
