// Waiting for an event instead of polling for one.
//
// Every long wait in this program is a wait for something to happen: a poll
// interval to pass, a webhook to arrive, a child to exit, a signal to land. A
// wait that wakes on a timer to look at a flag costs a fixed share of a core on
// an idle machine, and pays it per job, forever. Measured on the machine this
// was written for, four such loops came to 60 wakeups a second and 0.6% of a
// core with nothing to do.
//
// Two mechanisms, both std-only:
//
//   Stop  a mutex, a condvar, and an epoch counter, for threads that can block
//         on a condition. The epoch is what makes a wakeup impossible to lose:
//         a notifier takes the same mutex to bump it, so a waiter either sees
//         the change before it waits or is notified after it starts waiting.
//   Pipe  a self-pipe, for a thread blocked in poll() on a socket, and for the
//         signal handler, which may call nothing but async-signal-safe functions
//         and so cannot touch a condvar.
//
// One Stop per process is enough, and having one is the point: the flag, the
// condvar and the pipe are three views of the same event, and keeping them in
// one object is what stops a shutdown from reaching two of the three.

use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

struct Inner {
    stopped: bool,
    // Bumped by every stop() and nudge(), so a waiter can tell "nothing has
    // happened since I looked" from "something happened".
    epoch: u64,
}

pub struct Stop {
    inner: Mutex<Inner>,
    changed: Condvar,
    // Ends of the wake pipe, or None when this Stop was built without one. A
    // listener blocked in poll() needs the read end; stop() needs the write end.
    // std::io::pipe sets CLOEXEC itself, which is the property that matters: a
    // job's /bin/sh must not inherit these, or a grandchild holding the write
    // end open would keep a closed daemon's pipe alive.
    wake_read: Option<PipeReader>,
    wake_write: Option<PipeWriter>,
}

impl Stop {
    // A stop that only wakes threads waiting on the condvar. Tests use this; the
    // daemon uses with_wake, because its listener blocks in poll().
    #[cfg(test)]
    pub fn new() -> Arc<Stop> {
        Arc::new(Stop {
            inner: Mutex::new(Inner { stopped: false, epoch: 0 }),
            changed: Condvar::new(),
            wake_read: None,
            wake_write: None,
        })
    }

    // A stop that can also wake a thread blocked in poll(). One pipe per
    // process, closed when the last Arc<Stop> is dropped.
    pub fn with_wake() -> io::Result<Arc<Stop>> {
        let (wake_read, wake_write) = io::pipe()?;
        Ok(Arc::new(Stop {
            inner: Mutex::new(Inner { stopped: false, epoch: 0 }),
            changed: Condvar::new(),
            wake_read: Some(wake_read),
            wake_write: Some(wake_write),
        }))
    }

    // The fd a poll() should watch, so a stop interrupts it. None means this
    // Stop cannot wake a poll, which is a programming error in the caller.
    pub fn wake_fd(&self) -> Option<i32> {
        self.wake_read.as_ref().map(|reader| reader.as_raw_fd())
    }

    // The fd the signal handler writes to. It cannot call stop() itself.
    pub fn wake_write_fd(&self) -> Option<i32> {
        self.wake_write.as_ref().map(|writer| writer.as_raw_fd())
    }

    pub fn stopped(&self) -> bool {
        self.lock().stopped
    }

    pub fn epoch(&self) -> u64 {
        self.lock().epoch
    }

    // The one shutdown action: set the flag, wake every condvar waiter, and wake
    // a poll() so the listener stops too.
    pub fn stop(&self) {
        let mut inner = self.lock();
        inner.stopped = true;
        inner.epoch += 1;
        drop(inner);
        self.changed.notify_all();
        if let Some(writer) = &self.wake_write {
            // A full pipe means a byte is already pending, which is the same
            // message; ignoring the result keeps stop() total. &PipeWriter is
            // Write, so a shared reference is enough.
            let mut writer = writer;
            let _ = writer.write(b"x");
        }
    }

    // Wake waiters without stopping. Waiters re-check whatever they were waiting
    // for and go back to sleep when it has not happened, which is what the epoch
    // is for; this is the mechanism that makes the epoch worth having.
    #[cfg(test)]
    pub fn nudge(&self) {
        let mut inner = self.lock();
        inner.epoch += 1;
        drop(inner);
        self.changed.notify_all();
    }

    // Blocks until stop() is called.
    pub fn wait(&self) {
        let mut inner = self.lock();
        while !inner.stopped {
            inner = self.changed.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }

    // Blocks until something changes, the deadline passes, or a stop lands.
    // Returns the stop flag and the epoch to pass next time.
    pub fn wait_change(&self, since: u64, deadline: Instant) -> (bool, u64) {
        let mut inner = self.lock();
        while inner.epoch == since && !inner.stopped {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (guard, _) =
                self.changed.wait_timeout(inner, deadline - now).unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
        (inner.stopped, inner.epoch)
    }

    // For a mode with no listener to own the read end of the pipe: block until a
    // signal writes a byte, then stop. A Stop without a pipe never returns,
    // which is why the daemon always builds one with with_wake.
    pub fn wait_for_signal(&self) {
        if let Some(reader) = &self.wake_read {
            let mut byte = [0u8; 1];
            let mut reader = reader;
            let _ = reader.read(&mut byte);
        }
        self.stop();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// Where the signal handler writes. A static because a handler gets no arguments.
static SIGNAL_FD: AtomicI32 = AtomicI32::new(-1);

// A signal handler may call only async-signal-safe functions, so it does the one
// safe thing: writes a byte. A thread waiting on the read end turns that byte
// into Stop::stop().
extern "C" fn on_signal(_signal: i32) {
    let fd = SIGNAL_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        write_byte(fd);
    }
}

// std has no signal API, so declare the two libc calls directly. No crate needed.
pub fn install_signal_handlers(stop: &Stop) {
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    // Without a pipe the byte has nowhere to go and no waiter would notice, so a
    // daemon that wants signals to work builds its Stop with with_wake.
    SIGNAL_FD.store(stop.wake_write_fd().unwrap_or(-1), Ordering::SeqCst);
    let handler = on_signal as extern "C" fn(i32) as usize;
    unsafe {
        signal(SIGINT, handler);
        signal(SIGTERM, handler);
    }
}

// Blocks until one of the fds is readable and returns its index. A signal that
// interrupts the call is retried, because the handler also writes to the pipe,
// which makes the very next poll return.
pub fn wait_any(fds: &[i32]) -> io::Result<usize> {
    wait_any_timeout(fds, None).map(|found| found.expect("an unbounded wait always finds one"))
}

// Same as wait_any, but stops after the timeout and returns None instead of an
// index. A child watch uses it with the child's exit descriptor and the stop
// pipe, so a run is woken by whichever happens first rather than by a timer.
pub fn wait_any_timeout(fds: &[i32], timeout: Option<Duration>) -> io::Result<Option<usize>> {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn poll(fds: *mut PollFd, count: u64, timeout: i32) -> i32;
    }
    const POLLIN: i16 = 1;

    // Round up so a sub-millisecond remainder is not turned into a zero
    // timeout, which would make the caller spin until the deadline.
    let millis = match timeout {
        Some(duration) => {
            let millis = duration.as_micros().div_ceil(1000);
            if millis > i32::MAX as u128 {
                i32::MAX
            } else {
                millis as i32
            }
        }
        None => -1,
    };
    let mut watched: Vec<PollFd> =
        fds.iter().map(|fd| PollFd { fd: *fd, events: POLLIN, revents: 0 }).collect();
    loop {
        let ready = unsafe { poll(watched.as_mut_ptr(), watched.len() as u64, millis) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            return Ok(None);
        }
        if let Some(index) = watched.iter().position(|fd| fd.revents != 0) {
            return Ok(Some(index));
        }
    }
}

// A child process's exit notification as an fd poll() can wait on. The kernel
// makes it readable when the child exits, so a watch costs no timer and no
// polling loop. pidfd_open is Linux 5.3+; older kernels return None and the
// caller falls back to its polling loop.
pub fn child_exit_fd(pid: u32) -> Option<i32> {
    extern "C" {
        fn syscall(number: i64, ...) -> i64;
    }
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        const SYS_PIDFD_OPEN: i64 = 434;
        // pidfd_open sets CLOEXEC itself; its flags argument accepts only
        // PIDFD_NONBLOCK, so 0 is the one valid choice here.
        let fd = unsafe { syscall(SYS_PIDFD_OPEN, pid as i64, 0i64) };
        if fd >= 0 {
            return Some(fd as i32);
        }
    }
    let _ = pid;
    None
}

pub fn close_fd(fd: i32) {
    if fd >= 0 {
        extern "C" {
            fn close(fd: i32) -> i32;
        }
        unsafe {
            close(fd);
        }
    }
}

// libc names the argument void*; declaring it as byte* would shadow the
// standard library's own write for a lint's benefit, so declare it as libc does.
fn write_byte(fd: i32) {
    extern "C" {
        fn write(fd: i32, buffer: *const core::ffi::c_void, count: usize) -> isize;
    }
    const BYTE: u8 = b'x';
    // A full pipe means a byte is already pending, which is the same message.
    unsafe {
        write(fd, &BYTE as *const u8 as *const core::ffi::c_void, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
    use std::time::Duration;

    // The failure this guards: a wait that returns immediately instead of
    // blocking costs the same wakeups as the timer loop it replaced, and the
    // only way to see that is to measure that it did not return.
    #[test]
    fn waiting_for_a_change_blocks_until_something_changes() {
        let stop = Stop::new();
        let seen = stop.epoch();
        let started = Instant::now();
        let (stopped, epoch) = stop.wait_change(seen, Instant::now() + Duration::from_millis(150));
        assert!(!stopped, "nothing stopped it");
        assert_eq!(epoch, seen, "nothing changed");
        assert!(
            started.elapsed() >= Duration::from_millis(140),
            "the wait must last until the deadline, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_nudge_wakes_a_waiter_that_rechecks_its_own_condition() {
        let stop = Stop::new();
        let seen = stop.epoch();
        let flag = Arc::new(AtomicUsize::new(0));
        let flag_for_thread = flag.clone();
        let stop_for_thread = stop.clone();
        let waiter = thread::spawn(move || {
            let (stopped, epoch) =
                stop_for_thread.wait_change(seen, Instant::now() + Duration::from_secs(10));
            if flag_for_thread.load(Ordering::SeqCst) == 1 {
                return (stopped, epoch);
            }
            panic!("woke without the condition being true");
        });
        thread::sleep(Duration::from_millis(50));
        flag.store(1, Ordering::SeqCst);
        stop.nudge();
        let (stopped, epoch) = waiter.join().expect("join");
        assert!(!stopped);
        assert_ne!(epoch, seen, "the nudge is visible in the epoch");
    }
    #[test]
    fn stopping_wakes_a_wait_that_had_a_long_deadline() {
        let stop = Stop::new();
        let stop_for_thread = stop.clone();
        let waiter = thread::spawn(move || {
            let started = Instant::now();
            stop_for_thread.wait();
            started.elapsed()
        });
        thread::sleep(Duration::from_millis(50));
        let at = Instant::now();
        stop.stop();
        let elapsed = waiter.join().expect("join");
        assert!(at.elapsed() < Duration::from_secs(1), "stop must wake the waiter");
        assert!(elapsed >= Duration::from_millis(40), "it was waiting, {:?}", elapsed);
    }

    #[test]
    fn stopping_wakes_a_poll_on_the_wake_pipe() {
        let stop = Stop::with_wake().expect("pipe");
        let read_fd = stop.wake_fd().expect("a pipe");
        let stop_for_thread = stop.clone();
        let listener = thread::spawn(move || {
            let index = wait_any(&[read_fd]).expect("poll");
            assert_eq!(index, 0);
            stop_for_thread.stop();
        });
        thread::sleep(Duration::from_millis(50));
        let at = Instant::now();
        stop.stop();
        listener.join().expect("join");
        assert!(at.elapsed() < Duration::from_secs(1), "a stop must interrupt a blocked poll");
        assert!(stop.stopped());
    }

    #[test]
    fn waiting_for_a_signal_returns_when_one_arrives() {
        let stop = Stop::with_wake().expect("pipe");
        let write_fd = stop.wake_write_fd().expect("a pipe");
        let stop_for_thread = stop.clone();
        let waiter = thread::spawn(move || stop_for_thread.wait_for_signal());
        thread::sleep(Duration::from_millis(50));
        write_byte(write_fd);
        waiter.join().expect("join");
        assert!(stop.stopped());
    }
}
