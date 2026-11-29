//! Filesystem watch for the user-edited YAML file.
//!
//! Architecture §14 requires a directory watch rather than a single-file
//! watch, because editors may replace `config.yaml` with an atomic rename.
//! This module owns only notification mechanics: every notification is a hint
//! that asks the store worker to run the existing transactional reload. The
//! worker remains the authority on file contents and configuration validity.
//!
//! Linux inotify is used directly. It is event-driven and needs no extra
//! runtime or polling loop. The small `unsafe` blocks are confined to FFI
//! calls and to reading the fixed inotify event header; no raw pointer escapes
//! this module.

use std::ffi::CString;
use std::io::{self, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use libc::{
    EAGAIN, EFD_CLOEXEC, EFD_NONBLOCK, EINTR, IN_CLOSE_WRITE, IN_CREATE, IN_DELETE, IN_DELETE_SELF,
    IN_IGNORED, IN_MOVE_SELF, IN_MOVED_FROM, IN_MOVED_TO, IN_NONBLOCK, IN_ONLYDIR, IN_Q_OVERFLOW,
    IN_UNMOUNT, POLLIN, c_void, eventfd, inotify_add_watch, inotify_event, inotify_init1,
    inotify_rm_watch, poll, pollfd, read, write,
};

use crate::limits::{
    HOT_RELOAD_DEBOUNCE, INOTIFY_READ_BUFFER_BYTES, MAX_HOT_RELOAD_DELAY, WATCHER_RETRY_DELAY,
};

/// Notification produced by the configuration watcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigWatchEvent {
    /// A relevant change was seen and the debounce window elapsed.
    Reload,
    /// The watch failed; the daemon should report it without changing state.
    Failed,
    /// A failed watch was re-established; the daemon should reconcile files.
    Recovered,
}

/// Owns the watcher thread and stops it during orderly shutdown.
pub struct ConfigWatcher {
    stop: Arc<EventFd>,
    thread: Option<JoinHandle<()>>,
}

impl ConfigWatcher {
    /// Watches the directory containing `config_file` and forwards debounced events to `sink`.
    ///
    /// The sink may block briefly when the worker's bounded command queue is
    /// full. That is intentional backpressure: it avoids an unbounded event
    /// queue without dropping a reload notification.
    pub fn start<F>(config_file: PathBuf, sink: F) -> io::Result<Self>
    where
        F: Fn(ConfigWatchEvent) + Send + 'static,
    {
        let stop = Arc::new(EventFd::new()?);
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("theos-sessiond-config-watch".to_string())
            .spawn(move || run(config_file, sink, thread_stop))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }

    /// Stops the watcher and waits for its thread to exit.
    pub fn shutdown(&mut self) {
        self.stop.notify();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for ConfigWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Tracks the trailing debounce window for reload notifications.
#[derive(Debug, Default, PartialEq, Eq)]
struct ReloadDebounce {
    first_at: Option<Instant>,
    last_at: Option<Instant>,
}

impl ReloadDebounce {
    /// Records a relevant notification and returns the next reload deadline.
    fn note_change(&mut self, now: Instant) -> Instant {
        self.first_at.get_or_insert(now);
        self.last_at = Some(now);
        self.deadline().expect("a recorded change has a deadline")
    }

    /// Returns the earlier of the trailing debounce and the absolute maximum delay.
    fn deadline(&self) -> Option<Instant> {
        let first = self.first_at?;
        let last = self.last_at?;
        Some((last + HOT_RELOAD_DEBOUNCE).min(first + MAX_HOT_RELOAD_DELAY))
    }

    fn is_due(&self, now: Instant) -> bool {
        self.deadline().is_some_and(|deadline| now >= deadline)
    }

    fn clear(&mut self) {
        self.first_at = None;
        self.last_at = None;
    }
}

fn run<F>(config_file: PathBuf, sink: F, stop: Arc<EventFd>)
where
    F: Fn(ConfigWatchEvent),
{
    let directory = config_file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Some(file_name) = config_file.file_name() else {
        eprintln!("theos-sessiond: config watcher has no file name to watch");
        return;
    };
    let target_name = file_name.as_bytes().to_vec();
    let mut buffer = vec![0u8; INOTIFY_READ_BUFFER_BYTES];
    let mut watch = None;
    let mut healthy = false;
    let mut needs_recovery_notice = false;
    let mut debounce = ReloadDebounce::default();

    loop {
        if stop.take() {
            return;
        }

        if watch.is_none() {
            match InotifyWatch::open(directory) {
                Ok(new_watch) => {
                    if needs_recovery_notice {
                        debounce.clear();
                        sink(ConfigWatchEvent::Recovered);
                        needs_recovery_notice = false;
                    }
                    watch = Some(new_watch);
                    healthy = true;
                }
                Err(error) => {
                    if healthy {
                        sink(ConfigWatchEvent::Failed);
                        healthy = false;
                        needs_recovery_notice = true;
                    }
                    eprintln!("theos-sessiond: config watcher cannot start: {error}");
                    if wait_for_stop(&stop, WATCHER_RETRY_DELAY) {
                        return;
                    }
                    continue;
                }
            }
        }

        let current = watch.as_ref().expect("watch is installed");
        let timeout = debounce
            .deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        match poll_fds(current.as_raw_fd(), stop.as_raw_fd(), timeout) {
            Ok(PollResult::Stop) => return,
            Ok(PollResult::Closed) => {
                if healthy {
                    sink(ConfigWatchEvent::Failed);
                    healthy = false;
                    needs_recovery_notice = true;
                }
                debounce.clear();
                watch = None;
            }
            Ok(PollResult::Timeout) => {}
            Ok(PollResult::Ready) => {
                if stop.take() {
                    return;
                }
                match drain_events(current, &mut buffer, &target_name) {
                    Ok(EventOutcome::WatchFailed) | Err(_) => {
                        if healthy {
                            sink(ConfigWatchEvent::Failed);
                            healthy = false;
                            needs_recovery_notice = true;
                        }
                        debounce.clear();
                        watch = None;
                    }
                    Ok(EventOutcome::ConfigChanged) => {
                        debounce.note_change(Instant::now());
                    }
                    Ok(EventOutcome::Ignored) => {}
                }
            }
            Err(error) => {
                eprintln!("theos-sessiond: config watcher poll failed: {error}");
                if healthy {
                    sink(ConfigWatchEvent::Failed);
                    healthy = false;
                    needs_recovery_notice = true;
                }
                debounce.clear();
                watch = None;
            }
        }

        if debounce.is_due(Instant::now()) {
            sink(ConfigWatchEvent::Reload);
            debounce.clear();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum EventOutcome {
    Ignored,
    ConfigChanged,
    WatchFailed,
}

/// Reads all currently queued inotify events without blocking.
fn drain_events(
    watch: &InotifyWatch,
    buffer: &mut [u8],
    target_name: &[u8],
) -> io::Result<EventOutcome> {
    let mut outcome = EventOutcome::Ignored;
    loop {
        let count = watch.read(buffer)?;
        if count == 0 {
            return Ok(outcome);
        }
        match inspect_events(&buffer[..count], target_name) {
            EventOutcome::WatchFailed => return Ok(EventOutcome::WatchFailed),
            EventOutcome::ConfigChanged => outcome = EventOutcome::ConfigChanged,
            EventOutcome::Ignored => {}
        }
    }
}

/// Parses one inotify read into the two outcomes the daemon cares about.
fn inspect_events(bytes: &[u8], target_name: &[u8]) -> EventOutcome {
    let header_size = size_of::<inotify_event>();
    let mut offset = 0;
    while offset + header_size <= bytes.len() {
        // The kernel returns native-endian, packed-on-alignment headers in a
        // byte buffer. `read_unaligned` avoids assuming a stricter alignment.
        let header =
            unsafe { ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<inotify_event>()) };
        let name_len = header.len as usize;
        let Some(name_end) = offset
            .checked_add(header_size)
            .and_then(|start| start.checked_add(name_len))
            .filter(|end| *end <= bytes.len())
        else {
            break;
        };
        let mask = header.mask;
        if mask & WATCH_FAILURE_MASK != 0 {
            return EventOutcome::WatchFailed;
        }
        if mask & RELOAD_EVENT_MASK != 0 {
            let name = &bytes[offset + header_size..name_end];
            let name = name.split(|byte| *byte == 0).next().unwrap_or(name);
            if name == target_name {
                return EventOutcome::ConfigChanged;
            }
        }
        offset = name_end;
    }
    EventOutcome::Ignored
}

const RELOAD_EVENT_MASK: u32 = IN_CLOSE_WRITE | IN_MOVED_TO | IN_MOVED_FROM | IN_CREATE | IN_DELETE;
const WATCH_FAILURE_MASK: u32 =
    IN_DELETE_SELF | IN_MOVE_SELF | IN_IGNORED | IN_UNMOUNT | IN_Q_OVERFLOW;
const WATCH_MASK: u32 = RELOAD_EVENT_MASK | WATCH_FAILURE_MASK | IN_ONLYDIR;

struct InotifyWatch {
    fd: OwnedFd,
    descriptor: i32,
}

impl InotifyWatch {
    fn open(directory: &Path) -> io::Result<Self> {
        let raw_fd = unsafe { inotify_init1(IN_NONBLOCK | libc::IN_CLOEXEC) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // The kernel-owned descriptor is transferred to `OwnedFd` once, so
        // every later exit path closes it exactly once.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let path = CString::new(directory.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "watch path contains NUL"))?;
        let descriptor = unsafe { inotify_add_watch(fd.as_raw_fd(), path.as_ptr(), WATCH_MASK) };
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, descriptor })
    }

    fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let count = unsafe {
                read(
                    self.fd.as_raw_fd(),
                    buffer.as_mut_ptr().cast::<c_void>(),
                    buffer.len(),
                )
            };
            if count >= 0 {
                return Ok(count as usize);
            }
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            if error.raw_os_error() == Some(EAGAIN) {
                return Ok(0);
            }
            return Err(error);
        }
    }
}

impl AsRawFd for InotifyWatch {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

impl Drop for InotifyWatch {
    fn drop(&mut self) {
        if self.descriptor >= 0 {
            unsafe {
                inotify_rm_watch(self.fd.as_raw_fd(), self.descriptor);
            }
        }
    }
}

struct EventFd {
    fd: OwnedFd,
}

impl EventFd {
    fn new() -> io::Result<Self> {
        let raw_fd = unsafe { eventfd(0, EFD_CLOEXEC | EFD_NONBLOCK) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        Ok(Self { fd })
    }

    fn notify(&self) {
        let value = 1u64;
        loop {
            let written = unsafe {
                write(
                    self.fd.as_raw_fd(),
                    ptr::from_ref(&value).cast::<c_void>(),
                    size_of::<u64>(),
                )
            };
            if written >= 0 {
                return;
            }
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            if error.raw_os_error() == Some(EAGAIN) {
                return;
            }
            eprintln!("theos-sessiond: cannot wake config watcher: {error}");
            return;
        }
    }

    /// Consumes a pending wakeup, if any.
    fn take(&self) -> bool {
        let mut value = 0u64;
        loop {
            let count = unsafe {
                read(
                    self.fd.as_raw_fd(),
                    ptr::from_mut(&mut value).cast::<c_void>(),
                    size_of::<u64>(),
                )
            };
            if count >= 0 {
                return true;
            }
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
    }
}

impl AsRawFd for EventFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

enum PollResult {
    Ready,
    Timeout,
    Stop,
    Closed,
}

fn poll_fds(
    inotify_fd: RawFd,
    stop_fd: RawFd,
    timeout: Option<Duration>,
) -> io::Result<PollResult> {
    let timeout_ms = match timeout {
        Some(duration) => duration.as_millis().min(i32::MAX as u128) as i32,
        None => -1,
    };
    let mut descriptors = [
        pollfd {
            fd: inotify_fd,
            events: POLLIN,
            revents: 0,
        },
        pollfd {
            fd: stop_fd,
            events: POLLIN,
            revents: 0,
        },
    ];
    loop {
        let count = unsafe {
            poll(
                descriptors.as_mut_ptr(),
                descriptors.len() as u64,
                timeout_ms,
            )
        };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(EINTR) {
                continue;
            }
            return Err(error);
        }
        if count == 0 {
            return Ok(PollResult::Timeout);
        }
        if descriptors[1].revents & POLLIN != 0 {
            return Ok(PollResult::Stop);
        }
        if descriptors[0].revents & POLLIN != 0 {
            return Ok(PollResult::Ready);
        }
        return Ok(PollResult::Closed);
    }
}

fn wait_for_stop(stop: &EventFd, timeout: Duration) -> bool {
    match poll_fds(-1, stop.as_raw_fd(), Some(timeout)) {
        Ok(PollResult::Stop) => stop.take(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_config_file_events_trigger_reload() {
        let name = b"config.yaml";
        assert_eq!(
            inspect_events(&inotify_bytes(IN_CLOSE_WRITE, name), name),
            EventOutcome::ConfigChanged
        );
        assert_eq!(
            inspect_events(&inotify_bytes(IN_MOVED_TO, name), name),
            EventOutcome::ConfigChanged
        );
        assert_eq!(
            inspect_events(&inotify_bytes(IN_DELETE, name), name),
            EventOutcome::ConfigChanged
        );
        assert_eq!(
            inspect_events(&inotify_bytes(IN_CLOSE_WRITE, b"config.yaml.tmp"), name),
            EventOutcome::Ignored
        );
        assert_eq!(
            inspect_events(&inotify_bytes(IN_CLOSE_WRITE, b"overrides.json"), name),
            EventOutcome::Ignored
        );
        assert_eq!(
            inspect_events(&inotify_bytes(IN_IGNORED, b""), name),
            EventOutcome::WatchFailed
        );
    }

    #[test]
    fn debounce_extends_until_the_maximum_delay() {
        let start = Instant::now();
        let mut debounce = ReloadDebounce::default();
        assert_eq!(debounce.deadline(), None);
        assert_eq!(debounce.note_change(start), start + HOT_RELOAD_DEBOUNCE);
        let later = start + HOT_RELOAD_DEBOUNCE / 2;
        assert_eq!(debounce.note_change(later), later + HOT_RELOAD_DEBOUNCE);
        assert!(!debounce.is_due(start + HOT_RELOAD_DEBOUNCE));

        let much_later = start + MAX_HOT_RELOAD_DELAY;
        assert_eq!(
            debounce.note_change(much_later),
            start + MAX_HOT_RELOAD_DELAY
        );
        assert!(debounce.is_due(much_later));

        debounce.clear();
        assert_eq!(debounce.deadline(), None);
    }

    /// Builds one kernel-style event record for the parser test.
    fn inotify_bytes(mask: u32, name: &[u8]) -> Vec<u8> {
        let header_size = size_of::<inotify_event>();
        let mut bytes = vec![0u8; header_size + name.len() + 1];
        let header = inotify_event {
            wd: 1,
            mask,
            cookie: 0,
            len: (name.len() + 1) as u32,
        };
        unsafe {
            ptr::write_unaligned(bytes.as_mut_ptr().cast::<inotify_event>(), header);
        }
        bytes[header_size..header_size + name.len()].copy_from_slice(name);
        bytes
    }
}
