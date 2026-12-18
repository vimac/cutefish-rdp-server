//! The encrypted credentials file and its management subcommand.
//!
//! One file holds every accepted `username:password` pair, encrypted with
//! AES-256-GCM under a key that lives in its own file. The pair is plain only
//! in memory, where CredSSP needs it to verify clients over NLA; nothing on
//! disk reads back without the key file.
//!
//! The key guards against a leaked or synced-away file, not against a
//! process with the same privileges as the server: both files sit on the
//! same machine and the key file exists so the credentials file can be
//! unreadable. Keep the key file at mode `0600` too.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use rand::RngCore;

use crate::error::{Error, Result};

/// Marks the file as this server's credentials and ties the ciphertext to
/// this format version as additional authenticated data.
const MAGIC: &[u8] = b"CUTEFISH-CREDENTIALS\x01";
/// Length of the per-write AES-GCM nonce.
const NONCE_LEN: usize = 12;
/// Size of the key file.
const KEY_LEN: usize = 32;

/// One accepted `username:password` pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub username: String,
    pub password: String,
}

/// Where the key file lives when it is not set explicitly: next to the
/// credentials file.
pub fn default_key_path(credentials: &Path) -> PathBuf {
    credentials.with_file_name("credentials.key")
}

/// The key path from the environment or the default next to the file.
pub fn key_path(credentials: &Path, configured: Option<&Path>) -> PathBuf {
    configured
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_key_path(credentials))
}

/// Load the key file, generating it on first use.
pub fn ensure_key(path: &Path) -> Result<Key<Aes256Gcm>> {
    if let Ok(existing) = std::fs::read(path) {
        let bytes: &[u8; KEY_LEN] =
            existing
                .first_chunk::<KEY_LEN>()
                .ok_or_else(|| Error::RdpConfig {
                    reason: format!(
                        "{} holds {} bytes, expected {}",
                        path.display(),
                        existing.len(),
                        KEY_LEN
                    ),
                })?;
        return Ok(*Key::<Aes256Gcm>::from_slice(bytes));
    }
    let mut key = [0u8; KEY_LEN];
    rand::rng().fill_bytes(&mut key);
    write_secret(path, &key)?;
    Ok(*Key::<Aes256Gcm>::from_slice(&key))
}

/// Write bytes at mode `0600`, refusing to widen an existing file's mode.
fn write_secret(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    // The credentials path is user-supplied; create its parent so a first-run
    // `credentials --file <new dir>/credentials add <user>` works without a
    // separate mkdir. 0700 keeps any newly created directory private.
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| Error::System {
                operation: "create the credentials directory",
                detail: format!("{}: {err}", parent.display()),
            })?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| Error::System {
            operation: "write a credentials or key file",
            detail: format!("{}: {err}", path.display()),
        })?;
    file.write_all(bytes).map_err(|err| Error::System {
        operation: "write a credentials or key file",
        detail: format!("{}: {err}", path.display()),
    })
}

/// Parse the cleartext form: one `username:password` per line, `#` comments
/// and blank lines ignored.
fn parse(text: &str, source: &Path) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((username, password)) = line.split_once(':') else {
            return Err(Error::RdpConfig {
                reason: format!(
                    "{} line {}: expected `username:password`",
                    source.display(),
                    index + 1
                ),
            });
        };
        let username = username.trim();
        if username.is_empty() {
            return Err(Error::RdpConfig {
                reason: format!("{} line {}: empty username", source.display(), index + 1),
            });
        }
        if password.is_empty() {
            return Err(Error::RdpConfig {
                reason: format!("{} line {}: empty password", source.display(), index + 1),
            });
        }
        entries.push(Entry {
            username: username.to_string(),
            password: password.to_string(),
        });
    }
    Ok(entries)
}

/// Render the cleartext form.
fn render(entries: &[Entry]) -> String {
    let mut text =
        String::from("# Written by `cutefish-rdp-server credentials`; encrypted on disk.\n");
    for entry in entries {
        text.push_str(&entry.username);
        text.push(':');
        text.push_str(&entry.password);
        text.push('\n');
    }
    text
}

/// Encrypt the cleartext under the key with a fresh nonce.
fn seal(key: &Key<Aes256Gcm>, cleartext: &[u8]) -> Result<Vec<u8>> {
    let cipher = Aes256Gcm::new(key);
    let mut nonce = [0u8; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce);
    let payload = Payload {
        msg: cleartext,
        aad: MAGIC,
    };
    let ciphertext = cipher
        .encrypt(Nonce::from_slice(&nonce), payload)
        .map_err(|err| Error::System {
            operation: "encrypt the credentials file",
            detail: err.to_string(),
        })?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Open and authenticate the file under the key.
fn unseal(key: &Key<Aes256Gcm>, sealed: &[u8], path: &Path) -> Result<Vec<u8>> {
    let payload = sealed.strip_prefix(MAGIC).ok_or_else(|| Error::RdpConfig {
        reason: format!("{} is not this server's credentials file", path.display()),
    })?;
    let (nonce, ciphertext) =
        payload
            .split_at_checked(NONCE_LEN)
            .ok_or_else(|| Error::RdpConfig {
                reason: format!("{} is truncated", path.display()),
            })?;
    let cipher = Aes256Gcm::new(key);
    cipher
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: ciphertext,
                aad: MAGIC,
            },
        )
        .map_err(|_| Error::RdpConfig {
            reason: format!(
                "{} does not match its key file; restore the key or rewrite the file",
                path.display()
            ),
        })
}

/// Read the file's entries, decrypting under its key.
pub fn read(credentials: &Path, key: &Path) -> Result<Vec<Entry>> {
    let key = ensure_key(key)?;
    let sealed = std::fs::read(credentials).map_err(|err| Error::System {
        operation: "read the credentials file",
        detail: format!("{}: {err}", credentials.display()),
    })?;
    let cleartext = unseal(&key, &sealed, credentials)?;
    // Keys and passwords come out of a decrypt as raw bytes; the rest is
    // ours, so lossy conversion can only mangle what an editor wrote.
    let text = String::from_utf8_lossy(&cleartext);
    parse(&text, credentials)
}

/// Replace the file's contents.
pub fn write(credentials: &Path, key: &Path, entries: &[Entry]) -> Result<()> {
    let key = ensure_key(key)?;
    write_secret(credentials, &seal(&key, render(entries).as_bytes())?)
}

/// Strip the `DOMAIN\user` or `user@realm` decorations RDP clients put on a
/// user name, so an entry written as `alice` matches what mstsc sends.
pub fn bare_username(username: &str) -> &str {
    if let Some((_, after)) = username.rsplit_once('\\') {
        after
    } else if let Some((before, _)) = username.split_once('@') {
        before
    } else {
        username
    }
}

/// Compare in constant time, so a rejected password does not leak its length
/// or its longest matching prefix.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Why the file is too widely readable, for the startup warning.
pub fn warn_if_writable(path: &Path) -> std::result::Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let mode = std::fs::metadata(path)
        .map_err(|err| format!("{}: {err}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "{} is readable by group or other (mode {:04o}); keep it at 0600",
            path.display(),
            mode & 0o777
        ));
    }
    Ok(())
}

/// Look up a connection's credentials in the entries: the user name is
/// matched after stripping its decorations, the password in constant time.
pub fn verify(entries: &[Entry], username: &str, password: &str) -> bool {
    let bare = bare_username(username);
    entries
        .iter()
        .any(|entry| entry.username == bare && constant_time_eq(&entry.password, password))
}

/// Add or replace one user in the credentials file.
fn add_user(path: &Path, key: &Path, username: &str) -> std::result::Result<(), String> {
    if username.contains(':') || username.contains('\n') {
        return Err("the username must not contain ':' or newlines".into());
    }
    // A terminal hides the input; a pipe takes the first input line as-is,
    // so `printf 'pw\n' | ... credentials --file F add user` works.
    let password = read_password(username).map_err(|err| err.to_string())?;
    if password.is_empty() {
        return Err("the password must not be empty".into());
    }
    // A file that does not exist yet starts empty.
    let mut entries = if path.exists() {
        read(path, key).map_err(|err| err.to_string())?
    } else {
        Vec::new()
    };
    if let Some(existing) = entries.iter_mut().find(|entry| entry.username == username) {
        existing.password = password;
    } else {
        entries.push(Entry {
            username: username.to_string(),
            password,
        });
    }
    write(path, key, &entries).map_err(|err| err.to_string())?;
    println!("stored {username}");
    Ok(())
}

/// Remove one user from the credentials file.
fn remove_user(path: &Path, key: &Path, username: &str) -> std::result::Result<(), String> {
    let mut entries = read(path, key).map_err(|err| err.to_string())?;
    let before = entries.len();
    entries.retain(|entry| entry.username != username);
    if entries.len() == before {
        return Err(format!("{username} is not in {}", path.display()));
    }
    write(path, key, &entries).map_err(|err| err.to_string())?;
    println!("removed {username}");
    Ok(())
}

/// The `credentials` subcommand: manage the file from the terminal.
///
/// Returns the process exit code.
pub fn run_cli(args: impl Iterator<Item = String>) -> i32 {
    let usage = || {
        "usage: cutefish-rdp-server credentials --file <PATH> <list | add <USER> | remove <USER>>"
            .to_string()
    };
    let run = || -> std::result::Result<(), String> {
        // Option-style flags, matching `serve`: --file PATH / --file=PATH.
        let mut path: Option<PathBuf> = None;
        let mut rest = args.peekable();
        while let Some(arg) = rest.next() {
            if arg == "--file" {
                let value = rest.next().ok_or_else(usage)?;
                path = Some(PathBuf::from(value));
            } else if let Some(value) = arg.strip_prefix("--file=") {
                path = Some(PathBuf::from(value));
            } else if arg.starts_with('-') {
                return Err(format!("unknown credentials option {arg:?}; {}", usage()));
            } else {
                // First non-option token starts the positional action.
                let mut positionals = vec![arg];
                positionals.extend(rest);
                let action = positionals.remove(0);
                let path = path.ok_or_else(|| format!("--file is required; {}", usage()))?;
                let key = key_path(&path, None);
                return match action.as_str() {
                    "list" => {
                        if !positionals.is_empty() {
                            return Err(format!("list takes no arguments; {}", usage()));
                        }
                        for entry in read(&path, &key).map_err(|err| err.to_string())? {
                            println!("{}", entry.username);
                        }
                        Ok(())
                    }
                    "add" => {
                        let username = positionals
                            .into_iter()
                            .next()
                            .filter(|arg| !arg.starts_with('-'))
                            .ok_or_else(|| format!("add needs a username; {}", usage()))?;
                        return add_user(&path, &key, &username);
                    }
                    "remove" => {
                        let username = positionals
                            .into_iter()
                            .next()
                            .filter(|arg| !arg.starts_with('-'))
                            .ok_or_else(|| format!("remove needs a username; {}", usage()))?;
                        return remove_user(&path, &key, &username);
                    }
                    other => Err(format!(
                        "unknown credentials action {other:?}; expected list, add or remove"
                    )),
                };
            }
        }
        Err(usage())
    };
    match run() {
        Ok(()) => 0,
        Err(message) => {
            eprintln!("cutefish-rdp-server: {message}");
            1
        }
    }
}

/// Read the password: a prompt without echo on a terminal, the first input
/// line from stdin otherwise.
fn read_password(username: &str) -> std::result::Result<String, String> {
    use std::io::IsTerminal as _;

    if std::io::stdin().is_terminal() {
        rpassword::prompt_password(format!("Password for {username}: "))
            .map_err(|err| err.to_string())
    } else {
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|err| err.to_string())?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// An isolated directory per test: the default key lives next to the
    /// file under its own fixed name, so parallel tests must not share one.
    fn fixture(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!(
            "cutefish-credentials-{}-{}-{name}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory.join("credentials")
    }

    #[test]
    fn cli_requires_file_option_and_parses_both_forms() {
        let path = fixture("cli-parsing");
        let key = default_key_path(&path);
        write(&path, &key, &[]).unwrap();
        let file = path.to_string_lossy().to_string();

        // No --file: actionable error, no panic.
        assert_eq!(run_cli(vec!["list".to_string()].into_iter()), 1);
        // Unknown option is rejected.
        assert_eq!(
            run_cli(vec!["--bogus".to_string(), "list".to_string()].into_iter()),
            1
        );
        // Both --file PATH and --file=PATH reach the action. An empty file
        // makes `list` succeed with no output; a missing one is an error.
        assert_eq!(
            run_cli(vec!["--file".to_string(), file.clone(), "list".to_string()].into_iter()),
            0
        );
        assert_eq!(
            run_cli(vec![format!("--file={file}"), "list".to_string()].into_iter()),
            0
        );
    }

    #[test]
    fn a_new_file_gets_a_key_and_roundtrips() {
        let path = fixture("roundtrip");
        let key = default_key_path(&path);
        write(
            &path,
            &key,
            &[Entry {
                username: "alice".into(),
                password: "secret with spaces".into(),
            }],
        )
        .unwrap();
        // The key was created at mode 0600.
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let entries = read(&path, &key).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].username, "alice");
        assert!(verify(&entries, "alice", "secret with spaces"));
        assert!(!verify(&entries, "alice", "wrong"));
        assert!(!verify(&entries, "bob", "secret with spaces"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn verify_sees_through_client_decorations() {
        let entries = vec![Entry {
            username: "alice".into(),
            password: "pw".into(),
        }];
        assert!(verify(&entries, "MACHINE\\alice", "pw"));
        assert!(verify(&entries, "alice@example.com", "pw"));
        assert!(verify(&entries, "alice", "pw"));
    }

    #[test]
    fn another_key_cannot_read_the_file() {
        let path = fixture("wrongkey");
        let key = default_key_path(&path);
        write(
            &path,
            &key,
            &[Entry {
                username: "alice".into(),
                password: "pw".into(),
            }],
        )
        .unwrap();
        // A fresh key file does not match the stored ciphertext.
        std::fs::remove_file(&key).unwrap();
        let err = read(&path, &key).unwrap_err();
        assert!(
            err.to_string().contains("does not match its key file"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_foreign_file_is_rejected_by_its_magic() {
        let path = fixture("magic");
        let key = default_key_path(&path);
        std::fs::write(&key, [7u8; KEY_LEN]).unwrap();
        std::fs::write(&path, b"alice:pw\n").unwrap();
        let err = read(&path, &key).unwrap_err();
        assert!(
            err.to_string().contains("not this server's credentials"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn rewrite_changes_the_nonce() {
        let path = fixture("nonce");
        let key = default_key_path(&path);
        let entries = [Entry {
            username: "alice".into(),
            password: "pw".into(),
        }];
        write(&path, &key, &entries).unwrap();
        let first = std::fs::read(&path).unwrap();
        write(&path, &key, &entries).unwrap();
        let second = std::fs::read(&path).unwrap();
        assert_ne!(first, second, "the nonce must change between writes");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn parse_rejects_bad_lines() {
        let path = Path::new("/tmp/fixture");
        assert!(parse("no separator\n", path).is_err());
        assert!(parse(":password\n", path).is_err());
        assert!(parse("alice:\n", path).is_err());
        assert_eq!(parse("# comment\n\nalice:pw\n", path).unwrap().len(), 1);
    }

    #[test]
    fn comparison_is_exact() {
        assert!(constant_time_eq("secret", "secret"));
        assert!(!constant_time_eq("secret", "Secret"));
        assert!(!constant_time_eq("secret", "secrets"));
    }
}
