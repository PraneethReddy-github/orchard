//! Descriptors and threads shared by every route.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_setfl};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};
use rustix::rand::{GetRandomFlags, getrandom};

use crate::{ClipboardError, failed};

/// Changes closer together than this are reported once.
pub(crate) const BURST: Duration = Duration::from_millis(50);
/// A watcher only asks the owner for its marker briefly, so a stuck owner cannot stall it.
pub(crate) const MARKER_WAIT: Duration = Duration::from_millis(500);
/// A program that pastes may stop taking data for this long before it is dropped...
pub(crate) const PASTE_IDLE: Duration = Duration::from_secs(10);
/// ...and gets this long at most, however slowly it goes on.
pub(crate) const PASTE_TOTAL: Duration = Duration::from_secs(60);
/// Pastes served at once; more are closed right away.
pub(crate) const PASTES: usize = 8;
/// Dropping a worker waits this long for its thread, then leaves it to finish alone.
const JOIN_WAIT: Duration = Duration::from_secs(5);

fn random_hex() -> Result<String, ClipboardError> {
    let mut bytes = [0u8; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        match getrandom(&mut bytes[filled..], GetRandomFlags::empty()) {
            Ok(count) => filled += count,
            Err(Errno::INTR) => {}
            Err(error) => return Err(failed(error)),
        }
    }
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Names this process in every marker it writes.
pub(crate) fn process_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    // Without randomness the process number still tells this process from the others.
    ID.get_or_init(|| random_hex().unwrap_or_else(|_| format!("pid{}", std::process::id())))
}

/// Random per write, so a watcher can tell one write from the next.
pub(crate) fn new_token() -> Result<String, ClipboardError> {
    Ok(format!("{}.{}", process_id(), random_hex()?))
}

/// Whether a marker was written by this process: its id, then the separator.
pub(crate) fn is_own_token(token: &str) -> bool {
    token
        .strip_prefix(process_id())
        .is_some_and(|rest| rest.starts_with('.'))
}

/// A thread that stops and is joined when dropped. Everything it waits for must
/// also wait for the descriptor it is given.
pub(crate) struct Worker {
    wake: OwnedFd,
    /// Disconnects when the thread ends.
    ended: mpsc::Receiver<()>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub(crate) fn spawn(
        run: impl FnOnce(OwnedFd) + Send + 'static,
    ) -> Result<Self, ClipboardError> {
        let (stop, wake) = pipe_with(PipeFlags::CLOEXEC).map_err(failed)?;
        let (alive, ended) = mpsc::channel::<()>();
        let thread = thread::Builder::new()
            .name("orchard-clipboard".into())
            .spawn(move || {
                run(stop);
                drop(alive);
            })
            .map_err(failed)?;
        Ok(Self {
            wake,
            ended,
            thread: Some(thread),
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = rustix::io::write(&self.wake, b"x");
        // A callback may drop its own watch, and a thread cannot join itself. A thread
        // stuck on a display server that stopped answering is left behind.
        if let Some(thread) = self.thread.take()
            && thread.thread().id() != thread::current().id()
            && !matches!(
                self.ended.recv_timeout(JOIN_WAIT),
                Err(RecvTimeoutError::Timeout)
            )
        {
            let _ = thread.join();
        }
    }
}

/// What `bounded` shares with its helper thread.
#[derive(Default)]
struct Gate {
    done: bool,
    abandoned: bool,
}

/// Runs a call that cannot be given a deadline, such as the X11 handshake, on a helper
/// thread and stops waiting after `wait`. The work is told when it was given up on, so
/// that it does not act late. At most one helper is ever left behind: while it is still
/// stuck, further calls fail at once, because the display is known not to answer.
pub(crate) fn bounded<T: Send + 'static>(
    wait: Duration,
    work: impl FnOnce(&AtomicBool) -> Result<T, ClipboardError> + Send + 'static,
) -> Result<T, ClipboardError> {
    static STUCK: AtomicBool = AtomicBool::new(false);
    if STUCK.load(Ordering::Acquire) {
        return Err(ClipboardError::Timeout);
    }
    let gate = Arc::new(Mutex::new(Gate::default()));
    let abandoned = Arc::new(AtomicBool::new(false));
    let (send, receive) = mpsc::channel();
    let (helper_gate, helper_flag) = (gate.clone(), abandoned.clone());
    thread::Builder::new()
        .name("orchard-clipboard-call".into())
        .spawn(move || {
            let result = work(&helper_flag);
            let mut gate = helper_gate.lock().unwrap_or_else(PoisonError::into_inner);
            gate.done = true;
            if gate.abandoned {
                STUCK.store(false, Ordering::Release);
            }
            drop(gate);
            let _ = send.send(result);
        })
        .map_err(failed)?;
    match receive.recv_timeout(wait) {
        Ok(result) => result,
        Err(RecvTimeoutError::Disconnected) => Err(failed("the clipboard call failed")),
        Err(RecvTimeoutError::Timeout) => {
            let mut gate = gate.lock().unwrap_or_else(PoisonError::into_inner);
            if gate.done {
                drop(gate);
                return receive.recv().unwrap_or(Err(ClipboardError::Timeout));
            }
            gate.abandoned = true;
            abandoned.store(true, Ordering::Release);
            STUCK.store(true, Ordering::Release);
            Err(ClipboardError::Timeout)
        }
    }
}

/// Waits for a descriptor or the deadline. False means the deadline passed.
pub(crate) fn wait(
    fds: &mut [PollFd<'_>],
    deadline: Option<Instant>,
) -> Result<bool, ClipboardError> {
    loop {
        let timeout = deadline.map(|deadline| {
            let left = deadline.saturating_duration_since(Instant::now());
            Timespec {
                tv_sec: i64::try_from(left.as_secs()).unwrap_or(i64::MAX),
                tv_nsec: left.subsec_nanos().into(),
            }
        });
        match poll(fds, timeout.as_ref()) {
            Ok(ready) => return Ok(ready > 0),
            Err(Errno::INTR) => {}
            Err(error) => return Err(failed(error)),
        }
    }
}

pub(crate) fn readable(fd: &impl AsFd) -> bool {
    let mut fds = [PollFd::new(fd, PollFlags::IN)];
    matches!(poll(&mut fds, Some(&Timespec::default())), Ok(1..))
}

/// Reads until the sender closes. Never takes more than `limit` bytes plus one,
/// and gives up at the deadline or when `stop` becomes readable.
pub(crate) fn read_limited(
    fd: &OwnedFd,
    limit: usize,
    deadline: Instant,
    stop: Option<BorrowedFd<'_>>,
) -> Result<Vec<u8>, ClipboardError> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        let mut fds = vec![PollFd::new(fd, PollFlags::IN)];
        fds.extend(stop.as_ref().map(|stop| PollFd::new(stop, PollFlags::IN)));
        if !wait(&mut fds, Some(deadline))? {
            return Err(ClipboardError::Timeout);
        }
        if fds.get(1).is_some_and(|stop| !stop.revents().is_empty()) {
            return Err(failed("the clipboard was closed"));
        }
        let room = (limit - out.len()).saturating_add(1).min(chunk.len());
        match rustix::io::read(fd, &mut chunk[..room]) {
            Ok(0) => return Ok(out),
            Ok(count) if out.len() + count > limit => {
                return Err(ClipboardError::TooLarge { limit });
            }
            Ok(count) => out.extend_from_slice(&chunk[..count]),
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(error) => return Err(failed(error)),
        }
    }
}

/// Feeds a program that pastes. Giving up needs no progress for `idle`, or `total` to
/// pass, so a big picture reaches a slow program but a stalled one is let go.
pub(crate) fn write_all(fd: OwnedFd, mut data: &[u8], idle: Duration, total: Duration) {
    if fcntl_setfl(&fd, OFlags::NONBLOCK).is_err() {
        return;
    }
    let end = Instant::now() + total;
    let mut deadline = Instant::now() + idle;
    while !data.is_empty() {
        match rustix::io::write(&fd, data) {
            Ok(count) => {
                data = &data[count..];
                deadline = (Instant::now() + idle).min(end);
            }
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => {
                let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
                if !matches!(wait(&mut fds, Some(deadline)), Ok(true)) {
                    return;
                }
            }
            Err(_) => return,
        }
        if Instant::now() >= end {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soon(millis: u64) -> Instant {
        Instant::now() + Duration::from_millis(millis)
    }

    fn pipe() -> (OwnedFd, OwnedFd) {
        pipe_with(PipeFlags::CLOEXEC).unwrap()
    }

    #[test]
    fn reads_up_to_the_limit_and_no_further() {
        let (rx, tx) = pipe();
        rustix::io::write(&tx, &[7u8; 100]).unwrap();
        drop(tx);
        let ok = read_limited(&rx, 100, soon(1000), None).unwrap();
        assert_eq!(ok.len(), 100);

        let (rx, tx) = pipe();
        rustix::io::write(&tx, &[7u8; 101]).unwrap();
        drop(tx);
        let error = read_limited(&rx, 100, soon(1000), None).unwrap_err();
        assert!(matches!(error, ClipboardError::TooLarge { limit: 100 }));
    }

    #[test]
    fn a_silent_sender_times_out() {
        let (rx, _tx) = pipe();
        let started = Instant::now();
        let error = read_limited(&rx, 10, soon(100), None).unwrap_err();
        assert!(matches!(error, ClipboardError::Timeout));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_stop_signal_ends_the_wait() {
        let (rx, _tx) = pipe();
        let (stop, wake) = pipe();
        rustix::io::write(&wake, b"x").unwrap();
        let error = read_limited(&rx, 10, soon(5000), Some(stop.as_fd())).unwrap_err();
        assert!(matches!(error, ClipboardError::Failed(_)));
    }

    #[test]
    fn a_worker_is_joined_on_drop() {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = done.clone();
        let worker = Worker::spawn(move |stop| {
            let mut fds = [PollFd::new(&stop, PollFlags::IN)];
            let _ = wait(&mut fds, None);
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        })
        .unwrap();
        drop(worker);
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn tokens_name_the_process_and_differ() {
        let (first, second) = (new_token().unwrap(), new_token().unwrap());
        assert_ne!(first, second);
        assert!(is_own_token(&first));
    }

    #[test]
    fn only_a_marker_with_this_process_and_a_separator_is_own() {
        let id = process_id();
        assert!(is_own_token(&format!("{id}.abc")));
        assert!(!is_own_token(id));
        assert!(!is_own_token(&format!("{id}x.abc")));
        assert!(!is_own_token(&format!("other.{id}")));
        assert!(!is_own_token(""));
    }

    #[test]
    fn a_slow_reader_gets_everything_but_a_stalled_one_is_let_go() {
        let (rx, tx) = pipe();
        let data = vec![9u8; 512 * 1024];
        let sender = thread::spawn(move || {
            write_all(
                tx,
                &data,
                Duration::from_millis(300),
                Duration::from_secs(20),
            )
        });
        thread::sleep(Duration::from_millis(100));
        let got = read_limited(&rx, 1 << 20, soon(5000), None).unwrap();
        assert_eq!(got.len(), 512 * 1024);
        sender.join().unwrap();

        let (_rx, tx) = pipe();
        let started = Instant::now();
        write_all(
            tx,
            &vec![0u8; 1 << 20],
            Duration::from_millis(200),
            Duration::from_secs(20),
        );
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_stuck_call_is_given_up_once_and_blocks_no_second_helper() {
        assert_eq!(bounded(Duration::from_secs(5), |_| Ok(7)).unwrap(), 7);
        let (release, hold) = mpsc::channel::<()>();
        let started = Instant::now();
        let result = bounded(Duration::from_millis(100), move |_| {
            let _ = hold.recv();
            Ok(())
        });
        assert!(matches!(result, Err(ClipboardError::Timeout)));
        assert!(started.elapsed() < Duration::from_secs(2));
        // While the first helper is stuck, nothing else is started.
        let second = bounded(Duration::from_secs(5), |_| Ok(1));
        assert!(matches!(second, Err(ClipboardError::Timeout)));
        drop(release);
        // Once it has ended, calls work again.
        let mut again = Err(ClipboardError::Timeout);
        for _ in 0..100 {
            again = bounded(Duration::from_secs(5), |_| Ok(2));
            if again.is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(again.unwrap(), 2);
    }
}
