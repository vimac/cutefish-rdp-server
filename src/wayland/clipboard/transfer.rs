//! Non-blocking clipboard pipe I/O.
//!
//! A clipboard transfer is a pipe to the clipboard owner or to whoever pastes.
//! That peer may use a non-blocking pipe, may be slow, or may never read: a
//! blocking `write_all` truncates at the pipe buffer in the first case and
//! freezes the event loop in the last. Both directions are therefore pumped a
//! chunk at a time from the worker's poll loop, each with a deadline.

use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd};
use std::time::{Duration, Instant};

/// How long a pipe has to finish. Shorter than the RDP side's reply timeout,
/// so the worker still gets to state the reason, and than the 5 s cutefish-services
/// allows a transfer it takes over.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(4);
/// Size of one read or write attempt.
const CHUNK: usize = 64 * 1024;

/// What one read attempt found.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadOutcome {
    /// The owner still has something to write.
    Pending,
    /// The owner closed its end; the data is complete.
    Done,
    /// The data passed the limit the [`PipeRead`] was given; reading stopped.
    TooLarge,
}

/// A close-on-exec pipe for one transfer: `(read end, write end)`.
///
/// Only the read end is made non-blocking, as it is the end this side polls.
/// The write end is handed to whoever serves the transfer and stays blocking
/// like the one any other pasting client hands out: a plain `write_all` on a
/// non-blocking end fails as soon as the pipe buffer is full.
pub fn pipe() -> io::Result<(std::fs::File, std::fs::File)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid pointer to two ints; on success both
    // descriptors are owned by this function alone.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe2` just created both descriptors and nothing else owns them.
    let (read, write) = unsafe {
        (
            std::fs::File::from_raw_fd(fds[0]),
            std::fs::File::from_raw_fd(fds[1]),
        )
    };
    set_non_blocking(&read)?;
    Ok((read, write))
}

/// Make sure I/O on `file` reports `WouldBlock` instead of waiting.
fn set_non_blocking(file: &std::fs::File) -> io::Result<()> {
    // SAFETY: `fcntl` only reads the status flags of a live, owned descriptor.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: as above; `flags` is the value `F_GETFL` just returned.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A pipe being drained into memory, never past `limit` bytes.
#[derive(Debug)]
pub struct PipeRead {
    file: std::fs::File,
    data: Vec<u8>,
    limit: usize,
    deadline: Instant,
}

impl PipeRead {
    pub fn new(file: std::fs::File, deadline: Instant, limit: usize) -> Self {
        Self {
            file,
            data: Vec::new(),
            limit,
            deadline,
        }
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// Reads what is available without blocking, stopping as soon as the data
    /// passed the limit: the owner of a huge selection must not be buffered
    /// until it is done writing.
    pub fn pump(&mut self) -> io::Result<ReadOutcome> {
        let mut buffer = [0u8; CHUNK];
        loop {
            match self.file.read(&mut buffer) {
                Ok(0) => return Ok(ReadOutcome::Done),
                Ok(count) => {
                    self.data.extend_from_slice(&buffer[..count]);
                    if self.data.len() > self.limit {
                        return Ok(ReadOutcome::TooLarge);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(ReadOutcome::Pending)
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }

    pub fn into_data(self) -> Vec<u8> {
        self.data
    }
}

/// A pipe being filled from memory.
#[derive(Debug)]
pub struct PipeWrite {
    file: std::fs::File,
    data: Vec<u8>,
    offset: usize,
    deadline: Instant,
}

impl PipeWrite {
    /// Takes the write end a `send` event handed out and makes sure it never
    /// blocks, whatever kind of pipe the reader created.
    pub fn new(file: std::fs::File, data: Vec<u8>, deadline: Instant) -> io::Result<Self> {
        set_non_blocking(&file)?;
        Ok(Self {
            file,
            data,
            offset: 0,
            deadline,
        })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.deadline
    }

    /// How much of the data the reader has taken so far.
    pub fn bytes_written(&self) -> usize {
        self.offset
    }

    /// Writes what the reader currently accepts without blocking. Returns
    /// `Ok(true)` once everything is written.
    pub fn pump(&mut self) -> io::Result<bool> {
        while self.offset < self.data.len() {
            match self.file.write(&self.data[self.offset..]) {
                // A pipe reports EAGAIN rather than 0 when it is full; never spin on it.
                Ok(0) => return Ok(false),
                Ok(count) => self.offset += count,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deadline() -> Instant {
        Instant::now() + TRANSFER_TIMEOUT
    }

    /// Reads a pipe to its end in the polling style of cutefish-services.
    fn drain(mut read: std::fs::File) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut received = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                match read.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => received.extend_from_slice(&buffer[..count]),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                    Err(err) => panic!("{err}"),
                }
            }
            received
        })
    }

    fn is_non_blocking(file: &std::fs::File) -> bool {
        // SAFETY: `fcntl` only reads the status flags of a live, owned descriptor.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        flags & libc::O_NONBLOCK != 0
    }

    #[test]
    fn write_delivers_more_than_the_pipe_buffer() {
        let (read, write) = pipe().unwrap();
        // Far more than any pipe holds back (8 KiB in the build container,
        // 64 KiB usually): a non-blocking plain write_all stops with WouldBlock.
        let payload = vec![0xAB; 200 * 1024];
        let mut write = PipeWrite::new(write, payload.clone(), deadline()).unwrap();
        let reader = drain(read);
        let give_up = Instant::now() + Duration::from_secs(30);
        loop {
            std::thread::yield_now();
            if write.pump().unwrap() {
                break;
            }
            assert!(Instant::now() < give_up, "the write never completed");
        }
        drop(write);
        assert_eq!(reader.join().unwrap(), payload);
    }

    #[test]
    fn write_does_not_block_or_fail_on_a_full_pipe() {
        let (_read, write) = pipe().unwrap();
        let payload = vec![0; 200 * 1024];
        let mut write = PipeWrite::new(write, payload, deadline()).unwrap();
        // The reader never reads: the pump reports progress pending, not an error.
        assert!(!write.pump().unwrap());
        assert!(write.offset > 0 && write.offset < write.data.len());
        assert!(write.is_expired(write.deadline));
    }

    #[test]
    fn write_reports_a_reader_that_went_away() {
        let (read, write) = pipe().unwrap();
        drop(read);
        let mut write = PipeWrite::new(write, vec![0; 10], deadline()).unwrap();
        assert_eq!(write.pump().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_blocking_pipe_is_made_non_blocking() {
        let (read, write) = pipe().unwrap();
        assert!(!is_non_blocking(&write));
        let mut write = PipeWrite::new(write, vec![0; 200 * 1024], deadline()).unwrap();
        assert!(is_non_blocking(&write.file));
        // With a blocking pipe and nobody reading, this call would hang.
        assert!(!write.pump().unwrap());
        let accepted = write.offset;
        assert!(accepted > 0);
        drop(write);
        assert_eq!(drain(read).join().unwrap().len(), accepted);
    }

    #[test]
    fn only_the_read_end_is_non_blocking() {
        let (read, mut write) = pipe().unwrap();
        assert!(is_non_blocking(&read));
        // The clipboard owner gets the write end: it must be able to write
        // more than the pipe buffer the plain, blocking way.
        assert!(!is_non_blocking(&write));
        let payload = vec![7; 200 * 1024];
        let reader = drain(read);
        write.write_all(&payload).unwrap();
        drop(write);
        assert_eq!(reader.join().unwrap(), payload);
    }

    #[test]
    fn read_collects_until_the_peer_closes() {
        let (read, mut write) = pipe().unwrap();
        let mut read = PipeRead::new(read, deadline(), usize::MAX);
        // Nothing written yet: WouldBlock, which must not pass for EOF.
        assert_eq!(read.pump().unwrap(), ReadOutcome::Pending);
        write.write_all(&[1, 2, 3]).unwrap();
        drop(write);
        assert_eq!(read.pump().unwrap(), ReadOutcome::Done);
        assert_eq!(read.into_data(), vec![1, 2, 3]);
    }

    #[test]
    fn read_stops_at_its_limit_before_the_peer_is_done() {
        let (read, mut write) = pipe().unwrap();
        // One page is all a pipe takes for certain without a reader (the
        // build container's pipes hold 8 KiB, not the usual 64 KiB), so the
        // write ends although nobody drains the pipe.
        let mut read = PipeRead::new(read, deadline(), 1000);
        write.write_all(&[9; 3000]).unwrap();
        assert_eq!(read.pump().unwrap(), ReadOutcome::TooLarge);
        // Barely over the limit, not the whole selection.
        assert!(read.into_data().len() <= 1000 + CHUNK);
    }

    #[test]
    fn read_reports_an_unreadable_descriptor() {
        // The write end of a pipe answers read() with EBADF.
        let (_read, write) = pipe().unwrap();
        let mut read = PipeRead::new(write, deadline(), usize::MAX);
        assert_eq!(read.pump().unwrap_err().raw_os_error(), Some(libc::EBADF));
    }
}
