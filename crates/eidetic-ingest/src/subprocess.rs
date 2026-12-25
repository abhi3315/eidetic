//! Run a media subprocess (ffmpeg, ffprobe) to completion under a deadline.
//!
//! A decoder wedged on a corrupt file would otherwise hold its caller (an
//! ingest worker, an MCP render) forever. On expiry [`run`] and [`run_with`]
//! kill and reap the child, and only that child; [`run_group`] is for
//! programs that start children of their own, and kills those too. The error
//! names the program, the file the run was about, the elapsed time and the
//! end of its stderr.
//!
//! Synchronous on purpose: callers run it from plain threads and from
//! blocking sections of async tasks alike.

use crate::{Error, Result};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How much of stderr an error message carries.
pub const STDERR_TAIL_BYTES: usize = 1024;

/// Most of stderr a run keeps. Past it only the latest bytes survive, so a
/// decoder that keeps logging errors cannot grow memory without bound.
pub const STDERR_CAP_BYTES: usize = 8 << 20;

/// How long stderr may stay open once the child has exited (or been
/// killed). Longer means something other than the child holds it. Stdout
/// has no such grace: a descendant holding it runs into the deadline.
pub const STDERR_GRACE: Duration = Duration::from_secs(1);

/// Media length assumed when the real one is unknown (no container duration,
/// or no ffprobe to read it).
pub const ASSUMED_MEDIA_SECS: f64 = 3600.0;

/// Longest media length a [`Budget`] scales to.
const MAX_MEDIA_SECS: f64 = 24.0 * 3600.0;

/// A completed run: whatever stdout became, plus its stderr.
#[derive(Debug)]
pub struct Finished<T> {
    pub stdout: T,
    /// All of stderr, or only its last [`STDERR_CAP_BYTES`] when
    /// `stderr_truncated` is set.
    pub stderr: Vec<u8>,
    pub stderr_truncated: bool,
}

/// A deadline that grows with the length of the media being processed:
/// `base + per_media_sec × duration`.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    base: Duration,
    per_media_sec: f64,
}

impl Budget {
    pub const fn new(base: Duration, per_media_sec: f64) -> Self {
        Self {
            base,
            per_media_sec,
        }
    }

    /// The deadline for `media_secs` of media. Unknown, NaN, negative or
    /// infinite durations count as [`ASSUMED_MEDIA_SECS`]; huge ones are
    /// clamped to a day of media.
    pub fn deadline(&self, media_secs: Option<f64>) -> Duration {
        let secs = media_secs
            .filter(|s| s.is_finite() && *s >= 0.0)
            .unwrap_or(ASSUMED_MEDIA_SECS)
            .min(MAX_MEDIA_SECS);
        let scaled =
            Duration::try_from_secs_f64(secs * self.per_media_sec).unwrap_or(Duration::MAX);
        self.base.saturating_add(scaled)
    }
}

/// Run `cmd` to completion within `deadline`, collecting stdout.
///
/// `subject` is the file the run is about (its input, or the file it
/// produces when there is no single input); errors name it. A non-zero exit
/// is [`Error::SubprocessFailed`], expiry is [`Error::SubprocessTimeout`].
pub fn run(cmd: &mut Command, subject: &Path, deadline: Duration) -> Result<Finished<Vec<u8>>> {
    run_with(cmd, subject, deadline, |mut out| {
        let mut buf = Vec::new();
        out.read_to_end(&mut buf)?;
        Ok(buf)
    })
}

/// [`run`], but stdout is handed to `read` on a reader thread, so a large
/// output can be decoded as it streams instead of being buffered first.
/// `read` must read to EOF.
pub fn run_with<T, F>(
    cmd: &mut Command,
    subject: &Path,
    deadline: Duration,
    read: F,
) -> Result<Finished<T>>
where
    T: Send + 'static,
    F: FnOnce(ChildStdout) -> io::Result<T> + Send + 'static,
{
    run_inner(cmd, subject, deadline, false, read)
}

/// [`run`] for a program that starts children of its own (a browser, an
/// encoder), so they die with it.
///
/// On Unix the child leads a new process group. On expiry, a failing or
/// panicking reader, or [`kill_running_groups`], the whole group gets
/// SIGKILL before the leader is reaped. On Linux, descendants that moved to
/// another group or session (a browser started `setsid`/detached) are found
/// through `/proc` and killed as well; on other Unixes only the group is. On
/// other platforms only the direct child is killed, as [`run`] does.
///
/// When the leader exits by itself, whatever is left of its tree is killed
/// the same way before the leader is reaped, so nothing it started outlives
/// the run. Out of reach everywhere: a process that left the group and
/// whose parent then exited (a double fork after `setsid`), since init
/// adopted it and no ancestry leads to it.
pub fn run_group(
    cmd: &mut Command,
    subject: &Path,
    deadline: Duration,
) -> Result<Finished<Vec<u8>>> {
    run_inner(cmd, subject, deadline, cfg!(unix), |mut out| {
        let mut buf = Vec::new();
        out.read_to_end(&mut buf)?;
        Ok(buf)
    })
}

/// Kill every process group [`run_group`] is running now, with all their
/// descendants (see [`run_group`] for what each platform covers). Each run
/// then returns [`Error::SubprocessFailed`] from its own thread.
///
/// A group leader does not get the terminal's Ctrl-C, so a binary that
/// handles SIGINT calls this, from a normal thread or task (never inside a
/// signal handler). A group spawned while the call runs is either registered
/// before the call takes the lock (and is killed) or spawned after the call
/// releases the lock (and is not affected), so a caller that must stop a
/// sequence of runs calls it until the sequence ends.
///
/// Off Unix it does nothing: [`run_group`] starts no group there, so the
/// child shares the console and gets its Ctrl-C directly.
pub fn kill_running_groups() {
    #[cfg(unix)]
    {
        let running = running_groups();
        for &leader in running.iter() {
            kill_tree(leader);
        }
    }
}

fn run_inner<T, F>(
    cmd: &mut Command,
    subject: &Path,
    deadline: Duration,
    group: bool,
    read: F,
) -> Result<Finished<T>>
where
    T: Send + 'static,
    F: FnOnce(ChildStdout) -> io::Result<T> + Send + 'static,
{
    let program = program_name(cmd);
    let io_err = |source: io::Error| Error::Io {
        path: subject.to_path_buf(),
        source,
    };
    #[cfg(unix)]
    if group {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let start = Instant::now();
    // A group's leader is registered before the lock that spawned it is
    // released, so `kill_running_groups` never sees the gap between the two.
    // The guard ends with this block: a `Reaped` takes the same lock.
    let mut child = {
        let mut running = group.then(running_groups);
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| Error::Io {
                path: PathBuf::from(cmd.get_program()),
                source,
            })?;
        if let Some(running) = running.as_mut() {
            running.push(child.id());
        }
        child
    };
    let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
    let mut child = Reaped { child, group };
    let (Some(stdout), Some(stderr)) = (stdout, stderr) else {
        return Err(io_err(io::Error::other(
            "child output pipes were not captured",
        )));
    };

    // Each reader drains its pipe to EOF and reports once, so a full pipe
    // can never stall the child and the waits below never block on a join.
    let (out_tx, out_rx) = mpsc::channel();
    thread::Builder::new()
        .name(format!("{program}-stdout"))
        .spawn(move || {
            let _ = out_tx.send(read(stdout));
        })
        .map_err(io_err)?;
    let (err_tx, err_rx) = mpsc::channel();
    thread::Builder::new()
        .name(format!("{program}-stderr"))
        .spawn(move || {
            let _ = err_tx.send(read_capped(stderr));
        })
        .map_err(io_err)?;

    let remaining = || deadline.saturating_sub(start.elapsed());
    let timed_out = |child: Reaped, err_rx: &Receiver<(Vec<u8>, bool)>| {
        drop(child);
        let elapsed = start.elapsed();
        let (stderr, _) = err_rx.recv_timeout(STDERR_GRACE).unwrap_or_default();
        Error::SubprocessTimeout {
            program: program.clone(),
            subject: subject.to_path_buf(),
            elapsed,
            deadline,
            stderr_tail: stderr_tail(&stderr),
        }
    };

    // Stdout first: this blocks without polling for as long as the child
    // is producing output.
    let stdout = match out_rx.recv_timeout(remaining()) {
        Ok(read) => read.map_err(io_err)?,
        Err(RecvTimeoutError::Timeout) => return Err(timed_out(child, &err_rx)),
        Err(RecvTimeoutError::Disconnected) => {
            return Err(io_err(io::Error::other("stdout reader thread panicked")));
        }
    };

    // Stdout at EOF normally means the child is exiting; poll briefly.
    let mut nap = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(io_err)? {
            break status;
        }
        let left = remaining();
        if left.is_zero() {
            return Err(timed_out(child, &err_rx));
        }
        thread::sleep(nap.min(left));
        nap = (nap * 2).min(Duration::from_millis(5));
    };

    // The child is gone, so its stderr must reach EOF almost at once. If
    // something else still holds the pipe, stderr may be incomplete, and a
    // caller parsing it must not see a truncated success.
    let (stderr, stderr_truncated) = match err_rx.recv_timeout(STDERR_GRACE) {
        Ok(read) => read,
        Err(RecvTimeoutError::Timeout) => {
            return Err(io_err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{program} exited but its stderr stayed open"),
            )));
        }
        Err(RecvTimeoutError::Disconnected) => {
            return Err(io_err(io::Error::other("stderr reader thread panicked")));
        }
    };

    if !status.success() {
        return Err(Error::SubprocessFailed {
            program,
            subject: subject.to_path_buf(),
            status,
            elapsed: start.elapsed(),
            stderr_tail: stderr_tail(&stderr),
        });
    }
    Ok(Finished {
        stdout,
        stderr,
        stderr_truncated,
    })
}

/// Read `r` to EOF, keeping at most the last [`STDERR_CAP_BYTES`]; the flag
/// says whether anything was dropped. The buffer may reach twice the cap
/// before its front is dropped, so the trimming copy stays rare.
fn read_capped(mut r: impl Read) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > 2 * STDERR_CAP_BYTES {
                    buf.drain(..buf.len() - STDERR_CAP_BYTES);
                    truncated = true;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    if buf.len() > STDERR_CAP_BYTES {
        buf.drain(..buf.len() - STDERR_CAP_BYTES);
        truncated = true;
    }
    (buf, truncated)
}

/// The last [`STDERR_TAIL_BYTES`] of `stderr`, trimmed, lossily decoded and
/// cut on a character boundary, with a leading "…" when cut.
pub fn stderr_tail(stderr: &[u8]) -> String {
    let text = stderr.trim_ascii();
    if text.len() <= STDERR_TAIL_BYTES {
        return String::from_utf8_lossy(text).into_owned();
    }
    let mut cut = text.len() - STDERR_TAIL_BYTES;
    // Skip UTF-8 continuation bytes so the tail starts on a whole character.
    while cut < text.len() && text[cut] & 0xC0 == 0x80 {
        cut += 1;
    }
    format!("…{}", String::from_utf8_lossy(&text[cut..]))
}

/// The program's file name, for error messages.
fn program_name(cmd: &Command) -> String {
    let program = Path::new(cmd.get_program());
    program
        .file_name()
        .unwrap_or(program.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Kills and reaps the child on drop, so every early return (deadline, a
/// failing reader, a panic) leaves no process behind. Once the child has
/// been reaped, `kill` is a no-op that sends no signal.
struct Reaped {
    child: Child,
    /// The child leads a process group registered in [`RUNNING_GROUPS`] and
    /// has not been reaped: dropping it kills the whole tree first. Cleared
    /// the moment the child is reaped, so no group is signalled after its
    /// leader's pid is free for reuse.
    group: bool,
}

impl Reaped {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        if !self.group {
            return self.child.try_wait();
        }
        // Reap and deregister under the lock, so a concurrent
        // kill_running_groups never signals a reaped leader's group.
        let mut running = running_groups();
        // A member left behind (holding stderr open, say) would outlive
        // the run once the leader is reaped and deregistered, so the tree
        // is killed while the unreaped leader still pins the group id.
        #[cfg(unix)]
        if exited_unreaped(self.child.id())? {
            kill_tree(self.child.id());
        }
        let status = self.child.try_wait()?;
        if status.is_some() {
            let pid = self.child.id();
            running.retain(|&p| p != pid);
            self.group = false;
        }
        Ok(status)
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        if self.group {
            let mut running = running_groups();
            let pid = self.child.id();
            #[cfg(unix)]
            kill_tree(pid);
            running.retain(|&p| p != pid);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Leader pids of the [`run_group`] runs in progress. Only group runs take
/// the lock; plain runs never touch it. A pid is pushed under the same lock
/// that spawned its process.
static RUNNING_GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// The registry, even after a panic elsewhere poisoned it: it holds plain
/// pids, and `Drop` must reach it while unwinding.
fn running_groups() -> MutexGuard<'static, Vec<u32>> {
    RUNNING_GROUPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// Whether `pid`, a child of this process, has exited, without reaping it.
#[cfg(unix)]
fn exited_unreaped(pid: u32) -> io::Result<bool> {
    let id = libc::id_t::from(pid);
    // SAFETY: a zeroed siginfo_t is a valid out-parameter for waitid, which
    // leaves si_pid 0 under WNOHANG when the child has not exited.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    if unsafe { libc::waitid(libc::P_PID, id, &mut info, flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: waitid filled `info` (or left it zeroed) for a child event.
    Ok(unsafe { info.si_pid() } != 0)
}

/// SIGKILL the process group `leader` leads and, on Linux, every descendant
/// that left it. The caller holds the registry lock and has not reaped the
/// leader, so the group id still names this group.
#[cfg(unix)]
fn kill_tree(leader: u32) {
    let Ok(pgid) = libc::pid_t::try_from(leader) else {
        return;
    };
    // Freeze the group first, so nothing in it forks while the sweep reads
    // its children. SAFETY: no pointers; ESRCH (group gone) is ignored.
    unsafe { libc::killpg(pgid, libc::SIGSTOP) };
    #[cfg(target_os = "linux")]
    let swept = sweep::freeze_descendants(pgid);
    // SIGKILL ends stopped processes too, so no SIGCONT is needed.
    // SAFETY: no pointers; ESRCH is ignored.
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    #[cfg(target_os = "linux")]
    for pid in swept {
        // SAFETY: no pointers; ESRCH (already gone) is ignored.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

/// Finds a frozen group's descendants outside it through `/proc`.
#[cfg(target_os = "linux")]
mod sweep {
    use std::collections::HashSet;
    use std::thread;
    use std::time::{Duration, Instant};

    /// Rounds of "stop the children of stopped processes" before giving up.
    const MAX_PASSES: usize = 32;
    /// How long one round waits for its SIGSTOPs to land.
    const STOP_WAIT: Duration = Duration::from_millis(50);

    struct Stat {
        pid: libc::pid_t,
        ppid: libc::pid_t,
        pgrp: libc::pid_t,
        state: u8,
    }

    /// `/proc/<pid>/stat`: the fields after the command name, which is in
    /// parentheses and may itself contain spaces and parentheses.
    fn stat(pid: libc::pid_t) -> Option<Stat> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &text[text.rfind(')')? + 1..];
        let mut fields = rest.split_ascii_whitespace();
        let state = *fields.next()?.as_bytes().first()?;
        let ppid = fields.next()?.parse().ok()?;
        let pgrp = fields.next()?.parse().ok()?;
        Some(Stat {
            pid,
            ppid,
            pgrp,
            state,
        })
    }

    fn processes() -> Vec<Stat> {
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .filter_map(stat)
            .collect()
    }

    /// SIGSTOP every descendant of the (already SIGSTOPped) group `pgid`
    /// that is not in it, and return their pids for the SIGKILL.
    ///
    /// Only children of processes seen in the stopped state are signalled:
    /// a stopped parent cannot fork, and cannot reap the child, so the walk
    /// converges and the pid normally still names that child (an
    /// auto-reaping parent is the exception). A child that never reaches
    /// the stopped state (a zombie, uninterruptible sleep) is still killed
    /// but not walked.
    pub(super) fn freeze_descendants(pgid: libc::pid_t) -> Vec<libc::pid_t> {
        let members: Vec<_> = processes()
            .into_iter()
            .filter(|p| p.pgrp == pgid)
            .map(|p| p.pid)
            .collect();
        let mut known: HashSet<_> = members.iter().copied().collect();
        let mut parents: HashSet<_> = wait_stopped(&members).into_iter().collect();
        let mut swept = Vec::new();
        for _ in 0..MAX_PASSES {
            let fresh: Vec<_> = processes()
                .into_iter()
                .filter(|p| parents.contains(&p.ppid) && !known.contains(&p.pid))
                .map(|p| p.pid)
                .collect();
            if fresh.is_empty() {
                break;
            }
            for &pid in &fresh {
                // SAFETY: no pointers; ESRCH (already gone) is ignored.
                unsafe { libc::kill(pid, libc::SIGSTOP) };
            }
            known.extend(&fresh);
            parents.extend(wait_stopped(&fresh));
            swept.extend(fresh);
        }
        swept
    }

    /// The pids among `pids` that reach the stopped state within
    /// [`STOP_WAIT`]. Exited ones drop out at once.
    fn wait_stopped(pids: &[libc::pid_t]) -> Vec<libc::pid_t> {
        let start = Instant::now();
        let mut pending = pids.to_vec();
        let mut stopped = Vec::new();
        loop {
            pending.retain(|&pid| match stat(pid).map(|s| s.state) {
                Some(b'T' | b't') => {
                    stopped.push(pid);
                    false
                }
                Some(b'Z' | b'X') | None => false,
                Some(_) => true,
            });
            if pending.is_empty() || start.elapsed() >= STOP_WAIT {
                return stopped;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_tail_keeps_short_output_whole() {
        assert_eq!(stderr_tail(b"  boom\n"), "boom");
        assert_eq!(stderr_tail(b""), "");
    }

    #[test]
    fn read_capped_keeps_short_stderr_whole_and_long_stderr_by_its_end() {
        assert_eq!(read_capped(&b"note\n"[..]), (b"note\n".to_vec(), false));

        let long = io::repeat(b'x')
            .take(2 * STDERR_CAP_BYTES as u64 + 5)
            .chain(&b"END"[..]);
        let (kept, truncated) = read_capped(long);
        assert!(truncated);
        assert_eq!(kept.len(), STDERR_CAP_BYTES);
        assert!(kept.ends_with(b"xEND"));
    }

    #[test]
    fn stderr_tail_cuts_long_output_on_a_char_boundary() {
        // Multi-byte characters straddle every possible cut point.
        let long = "é".repeat(STDERR_TAIL_BYTES);
        let tail = stderr_tail(long.as_bytes());
        assert!(tail.starts_with('…'), "{tail}");
        assert!(!tail.contains('\u{FFFD}'), "cut mid-character");
        assert!(tail.len() <= STDERR_TAIL_BYTES + '…'.len_utf8());
    }
}

/// Group runs against stub shell scripts that leave processes behind. Run as
/// `sh <script> <dir>` so nothing executes a just-written file.
#[cfg(all(test, unix))]
mod group_tests {
    use super::*;

    const DEADLINE: Duration = Duration::from_secs(2);

    /// `kill_running_groups` kills every registered group in this binary, so
    /// the group tests take turns. Only these tests call `run_group` or
    /// `kill_running_groups` in this binary (other modules use `run` and
    /// `run_with`, which never register; `tests/` are separate processes), so
    /// a test that runs or kills groups belongs in this module.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stub(dir: &Path, script: &str) -> Command {
        let path = dir.join("stub.sh");
        std::fs::write(&path, script).unwrap();
        let mut cmd = Command::new("sh");
        cmd.arg(&path).arg(dir);
        cmd
    }

    /// The pid the stub wrote to `name`, waiting briefly for it.
    fn read_pid(dir: &Path, name: &str) -> libc::pid_t {
        let path = dir.join(name);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if let Ok(s) = std::fs::read_to_string(&path)
                && let Ok(pid) = s.trim().parse()
            {
                return pid;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("stub never wrote {name}");
    }

    /// Exists and has not exited (an orphan's reaping by init is
    /// asynchronous: a killed process shows as a zombie, `Z`, then briefly as
    /// dead, `X`, while it is released, and `kill(pid, 0)` still succeeds for
    /// both; neither runs anything).
    fn running(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks for existence; no pointers.
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with(['Z', 'X'])),
            // No /proc (macOS): kill(pid, 0) is all there is.
            Err(_) => !Path::new("/proc/self").exists(),
        }
    }

    /// Wait up to 5 s for every pid to stop running; SIGKILL any survivor so
    /// nothing leaks, and name them.
    fn assert_gone(pids: &[libc::pid_t]) {
        let start = Instant::now();
        while pids.iter().any(|&p| running(p)) && start.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        let survivors: Vec<_> = pids.iter().copied().filter(|&p| running(p)).collect();
        for &pid in &survivors {
            // SAFETY: no pointers.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(survivors.is_empty(), "still running: {survivors:?}");
    }

    #[test]
    fn a_group_run_kills_grandchildren_at_the_deadline() {
        let _turn = serial();
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = stub(
            dir.path(),
            "sleep 600 </dev/null >/dev/null 2>&1 & echo $! > \"$1/grandchild.pid\"\n\
             exec sleep 600\n",
        );
        let start = Instant::now();
        let err = run_group(&mut cmd, &dir.path().join("out.mp4"), DEADLINE).unwrap_err();
        let grandchild = read_pid(dir.path(), "grandchild.pid");
        assert!(
            matches!(err, Error::SubprocessTimeout { .. }),
            "expected a timeout, got {err}"
        );
        assert!(start.elapsed() < Duration::from_secs(8));
        assert_gone(&[grandchild]);
        assert!(running_groups().is_empty(), "the run deregistered itself");
    }

    #[test]
    fn a_group_run_kills_members_left_behind_when_the_leader_exits() {
        let _turn = serial();
        let dir = tempfile::tempdir().unwrap();
        // The leftover keeps the run's stderr pipe open after the leader
        // exits cleanly.
        let mut cmd = stub(
            dir.path(),
            "sleep 600 </dev/null >/dev/null & echo $! > \"$1/leftover.pid\"\n\
             exit 0\n",
        );
        let start = Instant::now();
        let out = run_group(&mut cmd, &dir.path().join("out.mp4"), DEADLINE);
        let leftover = read_pid(dir.path(), "leftover.pid");
        assert_gone(&[leftover]);
        assert!(out.is_ok(), "the leader succeeded: {:?}", out.err());
        assert!(
            start.elapsed() < DEADLINE,
            "noticed without waiting out the deadline"
        );
        assert!(running_groups().is_empty(), "the run deregistered itself");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_group_run_kills_descendants_that_left_the_group() {
        let has_setsid = Command::new("setsid")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !has_setsid {
            eprintln!("skipping: no setsid(1) to start a process in its own session");
            return;
        }
        let _turn = serial();
        let dir = tempfile::tempdir().unwrap();
        // The escaped process starts a child of its own, so the sweep has to
        // walk a second level outside the group.
        let mut cmd = stub(
            dir.path(),
            "setsid sh -c 'sleep 600 & echo $! > \"$1/escaped-child.pid\"; \
             echo $$ > \"$1/escaped.pid\"; exec sleep 600' _ \"$1\" \
             </dev/null >/dev/null 2>&1 &\n\
             exec sleep 600\n",
        );
        let err = run_group(&mut cmd, &dir.path().join("out.mp4"), DEADLINE).unwrap_err();
        let escaped = read_pid(dir.path(), "escaped.pid");
        let escaped_child = read_pid(dir.path(), "escaped-child.pid");
        assert!(
            matches!(err, Error::SubprocessTimeout { .. }),
            "expected a timeout, got {err}"
        );
        assert_gone(&[escaped, escaped_child]);
    }

    #[test]
    fn kill_running_groups_stops_a_run_before_its_deadline() {
        let _turn = serial();
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = stub(
            dir.path(),
            "sleep 600 </dev/null >/dev/null 2>&1 & echo $! > \"$1/grandchild.pid\"\n\
             exec sleep 600\n",
        );
        let subject = dir.path().join("out.mp4");
        let start = Instant::now();
        let run = thread::spawn(move || run_group(&mut cmd, &subject, Duration::from_secs(60)));
        let grandchild = read_pid(dir.path(), "grandchild.pid");
        // The stub may write its pid file before the run pushes its group, but
        // the run holds the registry lock from before the spawn until after
        // the push, so this call blocks until the group is registered.
        assert_eq!(running_groups().len(), 1, "the run registered its group");
        kill_running_groups();

        let err = run.join().unwrap().unwrap_err();
        assert!(
            matches!(err, Error::SubprocessFailed { .. }),
            "expected a killed run, got {err}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
        assert_gone(&[grandchild]);
        assert!(running_groups().is_empty(), "the run deregistered itself");
    }

    #[test]
    fn a_group_is_not_spawned_while_the_registry_is_held() {
        let _turn = serial();
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = stub(dir.path(), "echo $$ > \"$1/leader.pid\"\nexec sleep 600\n");
        let subject = dir.path().join("out.mp4");
        // Whoever holds the registry (a kill, say) cannot miss a group: the
        // run must not spawn until the registry is released.
        let held = running_groups();
        let run = thread::spawn(move || run_group(&mut cmd, &subject, Duration::from_secs(60)));
        thread::sleep(Duration::from_secs(1));
        let spawned_early = dir.path().join("leader.pid").exists();
        drop(held);
        let leader = read_pid(dir.path(), "leader.pid");
        kill_running_groups();
        let result = run.join().unwrap();
        assert!(
            !spawned_early,
            "the group spawned while the registry was held"
        );
        assert!(matches!(result, Err(Error::SubprocessFailed { .. })));
        assert_gone(&[leader]);
        assert!(running_groups().is_empty(), "the run deregistered itself");
    }

    #[test]
    fn a_group_that_fails_to_spawn_registers_nothing() {
        let _turn = serial();
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = Command::new(dir.path().join("missing"));
        let err = run_group(&mut cmd, &dir.path().join("out.mp4"), DEADLINE).unwrap_err();
        assert!(matches!(err, Error::Io { .. }), "expected Io, got {err}");
        // Taking the registry again also shows the failed spawn released it.
        assert!(
            running_groups().is_empty(),
            "a failed spawn registered a pid"
        );
    }
}
