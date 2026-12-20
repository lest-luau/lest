//! Process-tree lifecycle management and bounded lossy-UTF-8 pipe readers.
//!
//! Spawning a runtime shim (such as Rokit) or a test that forks subprocesses
//! means `Child::kill()` alone only terminates the immediate parent: surviving
//! grandchildren keep inherited stdout/stderr pipe write handles open, causing
//! `JoinHandle::join()` to deadlock forever. [`ChildGuard`] isolates every
//! spawned command into a Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`)
//! or a Unix process group (`setpgid` + `killpg`), and guarantees kill+reap on
//! drop — even on early error returns or panics.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Write};
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

/// Maximum buffered stdout lines before applying backpressure to the child.
const STDOUT_CHANNEL_BOUND: usize = 4096;

/// Maximum bytes read for a single stdout/stderr line (prevents OOM on runaway
/// output with no newlines).
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Writes a line to stdout, ignoring `BrokenPipe` so a closed downstream pipe
/// never panics the runner.
pub fn write_stdout_line(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
}

/// Writes a line to stderr, ignoring `BrokenPipe` so a closed stderr pipe
/// never panics a reader thread.
pub fn write_stderr_line(line: &str) {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "{line}");
}

/// Reads lines from `reader` using raw bytes and lossy UTF-8 decoding so
/// invalid bytes never abort a suite or tear down a pipe early.
fn read_lossy_line<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> io::Result<Option<String>> {
    buf.clear();
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if total == 0 {
                Ok(None)
            } else {
                Ok(Some(String::from_utf8_lossy(buf).into_owned()))
            };
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            let remaining = MAX_LINE_BYTES.saturating_sub(buf.len());
            let copy = pos.min(remaining);
            buf.extend_from_slice(&available[..copy]);
            reader.consume(take);
            if buf.ends_with(b"\r") {
                buf.pop();
            }
            return Ok(Some(String::from_utf8_lossy(buf).into_owned()));
        }
        let len = available.len();
        let remaining = MAX_LINE_BYTES.saturating_sub(buf.len());
        let copy = len.min(remaining);
        buf.extend_from_slice(&available[..copy]);
        reader.consume(len);
        total += len;
    }
}

/// Spawns a background thread forwarding stdout lines (lossy UTF-8, bounded
/// channel) into a receiver.
pub fn spawn_stdout_reader(
    stdout: std::process::ChildStdout,
) -> (mpsc::Receiver<io::Result<String>>, JoinHandle<()>) {
    let (tx, rx): (SyncSender<io::Result<String>>, _) = mpsc::sync_channel(STDOUT_CHANNEL_BOUND);
    let handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        loop {
            match read_lossy_line(&mut reader, &mut buf) {
                Ok(Some(line)) => {
                    if tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let _ = tx.send(Err(err));
                    break;
                }
            }
        }
    });
    (rx, handle)
}

/// Spawns a background thread streaming stderr lines (lossy UTF-8) to our
/// stderr while retaining a bounded tail ring buffer.
pub fn spawn_stderr_reader(
    stderr: std::process::ChildStderr,
    tail_limit: usize,
) -> (Arc<Mutex<VecDeque<String>>>, JoinHandle<()>) {
    let tail = Arc::new(Mutex::new(VecDeque::with_capacity(tail_limit)));
    let tail_clone = Arc::clone(&tail);
    let handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut buf = Vec::with_capacity(1024);
        while let Ok(Some(line)) = read_lossy_line(&mut reader, &mut buf) {
            write_stderr_line(&line);
            let mut guard = tail_clone.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.len() >= tail_limit {
                guard.pop_front();
            }
            guard.push_back(line);
        }
    });
    (tail, handle)
}

/// Joins stdout/stderr reader threads after `ChildGuard::terminate()`.
pub fn join_readers(readers: (JoinHandle<()>, JoinHandle<()>)) {
    let _ = readers.0.join();
    let _ = readers.1.join();
}

/// Reads a bounded stderr tail snapshot, recovering gracefully if poisoned.
pub fn snapshot_stderr_tail(tail: &Mutex<VecDeque<String>>) -> Vec<String> {
    tail.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .cloned()
        .collect()
}

/// RAII wrapper around a spawned [`Child`] that owns its process tree and
/// guarantees kill + reap on drop.
pub struct ChildGuard {
    child: Child,
    reaped: bool,
    #[cfg(windows)]
    job: windows_sys::Win32::Foundation::HANDLE,
}

impl ChildGuard {
    /// Spawns `cmd` inside a dedicated process group (Unix) or Job Object
    /// (Windows) so [`terminate`](Self::terminate) kills the entire tree.
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: `setpgid(0, 0)` is async-signal-safe and places the child
            // in its own process group before exec.
            unsafe {
                cmd.pre_exec(|| {
                    if unsafe { libc::setpgid(0, 0) } != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        let child = cmd.spawn()?;

        #[cfg(windows)]
        let job = unsafe { create_kill_on_close_job(&child) };

        Ok(Self {
            child,
            reaped: false,
            #[cfg(windows)]
            job,
        })
    }

    pub fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.stderr.take()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self.child.try_wait()? {
            Some(status) => {
                self.reaped = true;
                Ok(Some(status))
            }
            None => Ok(None),
        }
    }

    /// Terminates the entire process tree and reaps the direct child.
    pub fn terminate(&mut self) {
        if self.reaped {
            self.close_job();
            return;
        }
        #[cfg(windows)]
        {
            self.close_job();
            let _ = self.child.kill();
        }
        #[cfg(unix)]
        {
            // Target the child's own process group (pgid == child pid from setpgid(0, 0)).
            if let Ok(pid) = libc::pid_t::try_from(self.child.id())
                && pid > 0
            {
                unsafe {
                    let _ = libc::killpg(pid, libc::SIGKILL);
                }
            }
            let _ = self.child.kill();
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        self.reaped = true;
    }

    #[cfg(windows)]
    fn close_job(&mut self) {
        if !self.job.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.job);
            }
            self.job = std::ptr::null_mut();
        }
    }

    #[cfg(not(windows))]
    fn close_job(&mut self) {}
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[cfg(windows)]
unsafe fn create_kill_on_close_job(child: &Child) -> windows_sys::Win32::Foundation::HANDLE {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return std::ptr::null_mut();
    }
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        unsafe { CloseHandle(job) };
        return std::ptr::null_mut();
    }
    let proc_handle = child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
    let assigned = unsafe { AssignProcessToJobObject(job, proc_handle) };
    if assigned == 0 {
        unsafe { CloseHandle(job) };
        return std::ptr::null_mut();
    }
    job
}
