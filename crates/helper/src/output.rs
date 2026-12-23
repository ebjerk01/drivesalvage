// SPDX-License-Identifier: GPL-3.0-or-later
//! The reply channel with a deadline: a client that stops reading its
//! replies counts as gone.
//!
//! The helper's stdout is non-blocking ([`set_nonblocking`], set at start):
//! POLLOUT alone does not promise that a write will not block (a terminal
//! stopped with ^S, a pipe the client refills, a socket with a small send
//! buffer). [`TimedWriter`] waits for room with `poll(POLLOUT)`, writes at
//! most [`CHUNK`] bytes, and on EAGAIN tries a smaller piece and then waits
//! again, checking the deadline and the SIGTERM flag every time. Once a
//! frame has waited longer than its budget in total, or SIGTERM arrived,
//! the write fails; the session then ends and the drives are restored.
//! `flush` ends a frame and resets the budget.
//!
//! Provenance: poll(2), pipe(7) (PIPE_BUF, O_NONBLOCK writes), fcntl(2),
//! through `nix`. Original code.

use std::fs::Metadata;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nix::poll::{poll, PollFd, PollFlags, PollTimeout};

/// How long one reply may wait for the client to read (the helper's own).
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// The most written by one `write` call: PIPE_BUF on Linux.
pub const CHUNK: usize = 4096;

/// How often a wait looks at the SIGTERM flag.
const SLICE: Duration = Duration::from_millis(100);

/// The pause after EAGAIN on a one-byte write (no room at all).
const BACKOFF: Duration = Duration::from_millis(10);

/// Sets O_NONBLOCK on the open file behind `fd`.
pub fn set_nonblocking(fd: impl AsFd) -> io::Result<()> {
    use nix::fcntl::{fcntl, FcntlArg, OFlag};
    let fl = fcntl(fd.as_fd(), FcntlArg::F_GETFL)?;
    fcntl(
        fd.as_fd(),
        FcntlArg::F_SETFL(OFlag::from_bits_truncate(fl) | OFlag::O_NONBLOCK),
    )?;
    Ok(())
}

/// The channel to the client must be two pipes or sockets (drivesalvage
/// starts the helper with a pipe for each), not a terminal or a file, and
/// stdin and stdout must be different ones (O_NONBLOCK on stdout must not
/// reach the reader).
pub fn check_channel(stdin: &Metadata, stdout: &Metadata) -> Result<(), String> {
    let ok = |m: &Metadata| m.file_type().is_fifo() || m.file_type().is_socket();
    if !ok(stdin) || !ok(stdout) {
        return Err(
            "stdin and stdout must be pipes or sockets: the helper is started by drivesalvage \
             (through pkexec), not by hand"
                .into(),
        );
    }
    if stdin.dev() == stdout.dev() && stdin.ino() == stdout.ino() {
        return Err("stdin and stdout must be two separate channels".into());
    }
    Ok(())
}

/// A writer whose frames must be taken within `budget`.
pub struct TimedWriter<W: Write + AsFd> {
    inner: W,
    budget: Duration,
    deadline: Option<Instant>,
    stop: Arc<AtomicBool>,
}

impl<W: Write + AsFd> TimedWriter<W> {
    pub fn new(inner: W, budget: Duration, stop: Arc<AtomicBool>) -> Self {
        TimedWriter {
            inner,
            budget,
            deadline: None,
            stop,
        }
    }

    fn wait_writable(&mut self) -> io::Result<()> {
        let deadline = *self
            .deadline
            .get_or_insert_with(|| Instant::now() + self.budget);
        loop {
            if self.stop.load(Ordering::SeqCst) {
                // Not ErrorKind::Interrupted: `write_all` retries that.
                return Err(io::Error::other("SIGTERM while waiting for the client"));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "the client has not read its replies for {} s",
                        self.budget.as_secs_f32()
                    ),
                ));
            }
            let ms = u16::try_from(left.min(SLICE).as_millis()).unwrap_or(u16::MAX);
            let mut fds = [PollFd::new(self.inner.as_fd(), PollFlags::POLLOUT)];
            match poll(&mut fds, PollTimeout::from(ms.max(1))) {
                Ok(0) => continue,
                Ok(_) => return Ok(()),
                Err(nix::errno::Errno::EINTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
}

impl<W: Write + AsFd> Write for TimedWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut chunk = buf.len().min(CHUNK);
        loop {
            self.wait_writable()?;
            match self.inner.write(&buf[..chunk]) {
                // Room was announced but not this much (a pipe write up to
                // PIPE_BUF is all or nothing): a smaller piece, then a wait.
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if chunk > 1 {
                        chunk /= 2;
                    } else {
                        std::thread::sleep(BACKOFF);
                    }
                }
                r => return r,
            }
        }
    }

    /// Ends a frame: the next one gets a full budget.
    fn flush(&mut self) -> io::Result<()> {
        self.deadline = None;
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::watchdog;
    use std::fs::File;
    use std::io::Read;

    /// A non-blocking pipe, its write end full.
    fn full_pipe() -> (File, File) {
        let (r, w) = nix::unistd::pipe().unwrap();
        let (r, mut w) = (File::from(r), File::from(w));
        set_nonblocking(&w).unwrap();
        let block = [0u8; 4096];
        loop {
            match w.write(&block) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        (r, w)
    }

    #[test]
    fn a_full_pipe_times_out_instead_of_blocking() {
        let _wd = watchdog("a_full_pipe_times_out_instead_of_blocking", 60);
        let (_r, w) = full_pipe();
        let stop = Arc::new(AtomicBool::new(false));
        let mut t = TimedWriter::new(w, Duration::from_millis(300), stop);
        let start = Instant::now();
        let e = t.write_all(&[1u8; 100]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        let took = start.elapsed();
        assert!(
            took >= Duration::from_millis(250) && took < Duration::from_secs(5),
            "{took:?}"
        );
    }

    #[test]
    fn sigterm_ends_a_blocked_write() {
        let _wd = watchdog("sigterm_ends_a_blocked_write", 60);
        let (_r, w) = full_pipe();
        let stop = Arc::new(AtomicBool::new(false));
        let mut t = TimedWriter::new(w, Duration::from_secs(60), stop.clone());
        let s = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            stop.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        let e = t.write_all(&[1u8; 100]).unwrap_err();
        assert!(e.to_string().contains("SIGTERM"), "{e}");
        assert!(start.elapsed() < Duration::from_secs(5));
        s.join().unwrap();
    }

    /// A slow reader: the writer waits for room (EAGAIN, smaller pieces,
    /// waits) and delivers everything, in order, within its budget.
    #[test]
    fn a_slow_reader_gets_everything() {
        let _wd = watchdog("a_slow_reader_gets_everything", 60);
        let (mut r, w) = full_pipe();
        let stop = Arc::new(AtomicBool::new(false));
        let mut t = TimedWriter::new(w, Duration::from_secs(10), stop);
        let reader = std::thread::spawn(move || {
            let mut all = Vec::new();
            let mut buf = [0u8; 1000];
            loop {
                std::thread::sleep(Duration::from_millis(2));
                match r.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => all.extend_from_slice(&buf[..n]),
                    Err(e) => panic!("{e}"),
                }
            }
            all
        });
        let data: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8 + 1).collect();
        t.write_all(&data).unwrap();
        t.flush().unwrap();
        drop(t);
        let all = reader.join().unwrap();
        // The pipe was full of zeros first.
        let tail: Vec<u8> = all.into_iter().skip_while(|&b| b == 0).collect();
        assert_eq!(tail, data);
    }

    #[test]
    fn the_channel_must_be_two_pipes() {
        let (r, w) = nix::unistd::pipe().unwrap();
        let (r, w) = (File::from(r), File::from(w));
        let (mr, mw) = (r.metadata().unwrap(), w.metadata().unwrap());
        assert!(check_channel(&mr, &mw).is_err(), "one pipe for both");
        let (r2, _w2) = nix::unistd::pipe().unwrap();
        let mr2 = File::from(r2).metadata().unwrap();
        assert!(check_channel(&mr2, &mw).is_ok());
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert!(check_channel(&a.metadata_for_test(), &b.metadata_for_test()).is_ok());
        let file = std::fs::metadata("/proc/self/status").unwrap();
        assert!(check_channel(&file, &mw).is_err());
        assert!(check_channel(&mr2, &file).is_err());
    }

    trait MetaForTest {
        fn metadata_for_test(&self) -> Metadata;
    }

    impl MetaForTest for std::os::unix::net::UnixStream {
        fn metadata_for_test(&self) -> Metadata {
            let fd = self.as_fd().try_clone_to_owned().unwrap();
            File::from(fd).metadata().unwrap()
        }
    }
}
