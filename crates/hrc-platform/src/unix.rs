use super::Probe;
use anyhow::{Result, bail};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::{fs::OpenOptionsExt, process::CommandExt};
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

pub fn username() -> Option<String> {
    unsafe {
        let entry = libc::getpwuid(libc::geteuid());
        if entry.is_null() {
            None
        } else {
            Some(
                std::ffi::CStr::from_ptr((*entry).pw_name)
                    .to_string_lossy()
                    .into_owned(),
            )
        }
    }
}

pub fn lock_front(file: &File) -> bool {
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}
pub fn unlock_front(lock: &File) {
    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN) };
}

pub fn write_supervisor(path: &Path) -> std::io::Result<()> {
    fs::write(path, format!("{}\n", std::process::id()))
}

pub fn terminate_supervisor(pid: i64, socket: &Path) -> bool {
    if identified_by_pid(pid, socket) {
        // SAFETY: kill(2) on a live hrc-pty the pid file names for this socket.
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        true
    } else {
        false
    }
}

pub fn alive(pid: i64) -> bool {
    // SAFETY: signal 0 only probes for existence.
    pid > 0 && unsafe { libc::kill(pid as i32, 0) } == 0
}
/// Alive, named by the pid file beside the socket, and itself `hrc-pty serve
/// --socket <socket>` (an `hrc-pty attach` client of the same seat is not).
pub fn identified_by_pid(pid: i64, socket: &Path) -> bool {
    alive(pid) && supervises(pid, socket) && serves(pid, socket)
}
/// The pid file beside the socket still names this pid.
fn supervises(pid: i64, socket: &Path) -> bool {
    socket
        .parent()
        .and_then(|dir| fs::read_to_string(dir.join("hrcpty.pid")).ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
        == Some(pid)
}
/// The process's own argv is `hrc-pty serve ... --socket <socket>`; the
/// daemonizing forks keep the argv `serve` was started with.
fn serves(pid: i64, socket: &Path) -> bool {
    let Some(argv) = argv(pid) else {
        return false;
    };
    let socket = socket.to_string_lossy();
    argv.first()
        .and_then(|a| Path::new(a).file_name())
        .is_some_and(|n| n == "hrc-pty")
        && argv.get(1).is_some_and(|a| a == "serve")
        && argv
            .windows(2)
            .any(|w| w[0] == "--socket" && w[1] == *socket)
}
#[cfg(target_os = "macos")]
fn argv(pid: i64) -> Option<Vec<String>> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as i32];
    let mut size: libc::size_t = 0;
    // SAFETY: a size query with a null buffer.
    let sized = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if sized != 0 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: the kernel writes at most `size` bytes into `buf`.
    let read = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if read != 0 || size < 4 {
        return None;
    }
    buf.truncate(size);
    // argc, the exec path, NUL padding, then argc NUL-terminated strings.
    let argc = i32::from_ne_bytes(buf[..4].try_into().ok()?) as usize;
    let rest = &buf[4..];
    let mut at = rest.iter().position(|b| *b == 0)?;
    while rest.get(at) == Some(&0) {
        at += 1;
    }
    Some(
        rest[at..]
            .split(|b| *b == 0)
            .take(argc)
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect(),
    )
}
#[cfg(not(target_os = "macos"))]
fn argv(pid: i64) -> Option<Vec<String>> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(
        raw.split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect(),
    )
}
/// isLiveProcess: ESRCH is dead, EPERM is alive, anything else is an error.
pub fn pid_alive(pid: i32) -> Result<bool> {
    if unsafe { libc::kill(pid, 0) } == 0 {
        return Ok(true);
    }
    let e = std::io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ESRCH) => Ok(false),
        Some(libc::EPERM) => Ok(true),
        _ => Err(e.into()),
    }
}

/// Date.now() - os.uptime() in epoch milliseconds.
#[cfg(target_os = "macos")]
pub fn boot_ms() -> Option<f64> {
    let mut boot = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = size_of::<libc::timeval>();
    let mut mib = [libc::CTL_KERN, libc::KERN_BOOTTIME];
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&mut boot as *mut libc::timeval).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then(|| boot.tv_sec as f64 * 1000.0 + f64::from(boot.tv_usec) / 1000.0)
}

#[cfg(not(target_os = "macos"))]
pub fn boot_ms() -> Option<f64> {
    let uptime: f64 = fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(now.as_secs_f64() * 1000.0 - uptime * 1000.0)
}

pub(crate) fn load_reading() -> Option<(&'static str, f64)> {
    let mut average = 0.0;
    (unsafe { libc::getloadavg(&mut average, 1) } == 1).then_some(("loadAverage1m", average))
}

/// Bytes an ordinary process can still write on `path`'s volume, as `df` counts them.
pub fn disk_free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs is plain data and is read only after the call filled it.
    let mut volume: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(path.as_ptr(), &mut volume) } == 0)
        .then(|| volume.f_bavail as u64 * volume.f_frsize)
}

/// Double-fork and setsid (§4.1). The original process waits on a pipe until
/// the grandchild has bound the socket, so a caller that sees exit 0 can dial.
pub fn daemonize(log_path: &Path) -> Result<File> {
    let mut fds = [0; 2];
    // SAFETY: pipe fills two fds.
    anyhow::ensure!(unsafe { libc::pipe(fds.as_mut_ptr()) } == 0, "pipe");
    // CLOEXEC: the broker and child must not inherit the ready pipe, or the
    // waiting parent never sees EOF.
    for fd in fds {
        // SAFETY: fcntl on fds just returned by pipe.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    // SAFETY: fork before any thread exists; both branches only call
    // async-signal-safe functions until they exec or continue single-threaded.
    match unsafe { libc::fork() } {
        -1 => bail!("fork failed"),
        0 => {}
        _ => {
            // SAFETY: fds[0] is ours; the write end belongs to the child.
            unsafe { libc::close(fds[1]) };
            // SAFETY: fds[0] is a valid owned fd.
            let mut ready = unsafe { File::from_raw_fd(fds[0]) };
            let mut report = String::new();
            let _ = ready.read_to_string(&mut report);
            if let Some(pid) = report.strip_prefix("ready ") {
                println!("{}", pid.trim());
                std::process::exit(0);
            }
            eprintln!(
                "hrc-pty serve failed to start: {}",
                if report.is_empty() {
                    "no report"
                } else {
                    &report
                }
            );
            std::process::exit(1);
        }
    }
    // SAFETY: as above; the session leader forks once more so the server can
    // never reacquire a controlling terminal.
    unsafe {
        libc::close(fds[0]);
        libc::setsid();
        match libc::fork() {
            -1 => libc::_exit(1),
            0 => {}
            _ => libc::_exit(0),
        }
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log_path)?;
    let null = File::open("/dev/null")?;
    // SAFETY: dup2 onto the standard fds.
    unsafe {
        libc::dup2(null.as_raw_fd(), 0);
        libc::dup2(log.as_raw_fd(), 1);
        libc::dup2(log.as_raw_fd(), 2);
        libc::umask(0o077);
    }
    // SAFETY: fds[1] is the pipe's write end, now owned here.
    Ok(unsafe { File::from_raw_fd(fds[1]) })
}

pub fn new_session() -> std::io::Result<()> {
    if unsafe { libc::setsid() } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn detach(command: &mut Command) {
    unsafe {
        command.pre_exec(new_session);
    }
}

pub fn signal_group(pid: u32, sig: i32) -> bool {
    unsafe { libc::killpg(pid as i32, sig) == 0 }
}

pub fn spawn_tree(cmd: &mut Command) -> std::io::Result<(Child, ProcessTree)> {
    let child = cmd.process_group(0).spawn()?;
    let group = ProcessTree(child.id());
    Ok((child, group))
}

pub fn spawn_session(cmd: &mut Command) -> std::io::Result<(Child, ProcessTree)> {
    detach(cmd);
    let child = cmd.spawn()?;
    let group = ProcessTree(child.id());
    Ok((child, group))
}

pub struct ProcessTree(u32);
impl ProcessTree {
    pub fn kill(&self) {
        unsafe {
            libc::kill(-(self.0 as i32), libc::SIGKILL);
        }
    }
    pub fn kill_group(&self) {
        unsafe {
            libc::killpg(self.0 as libc::pid_t, libc::SIGKILL);
        }
    }

    pub fn end(&self, grace: Duration, log: fn(&str)) {
        end_group(self.0, grace, log)
    }
}

fn group_alive(pgid: u32) -> bool {
    // SAFETY: signal 0 only probes for the group's existence.
    let probed = unsafe { libc::killpg(pgid as i32, 0) };
    probed == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// TERM a process group, then KILL it if any member outlives `grace`.
fn end_group(pgid: u32, grace: Duration, log: fn(&str)) {
    // SAFETY: killpg on a group this process created.
    if unsafe { libc::killpg(pgid as i32, libc::SIGTERM) } != 0 {
        return;
    }
    let deadline = Instant::now() + grace;
    while group_alive(pgid) {
        if Instant::now() >= deadline {
            log(&format!(
                "broker group {pgid} outlived {grace:?} after TERM; KILL"
            ));
            // SAFETY: as above.
            unsafe { libc::killpg(pgid as i32, libc::SIGKILL) };
            let killed = Instant::now() + Duration::from_secs(1);
            while group_alive(pgid) && Instant::now() < killed {
                std::thread::sleep(Duration::from_millis(10));
            }
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn process_command(probe: Probe) -> Command {
    let mut cmd = Command::new("ps");
    match probe {
        Probe::Command(pid) => cmd.args(["-p", &pid.to_string(), "-o", "command="]),
        Probe::Commands => cmd.args(["-axo", "command="]),
        Probe::WideCommands => cmd.args(["-axww", "-o", "command="]),
    };
    cmd
}

pub fn prepare_tree(cmd: &mut Command) {
    cmd.process_group(0);
}

pub fn child_group(pid: u32) -> ProcessTree {
    ProcessTree(pid)
}

pub fn socket_holders() -> Command {
    let mut cmd = Command::new("lsof");
    cmd.args(["-b", "-w", "-U", "-Fn"]);
    cmd
}

mod daemon;
pub use daemon::*;
