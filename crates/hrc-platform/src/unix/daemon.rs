//! Unix process and terminal primitives used by the daemon and CLI.
use std::path::Path;

pub fn uid() -> u32 {
    // SAFETY: getuid takes no arguments.
    unsafe { libc::getuid() }
}

pub fn nonblocking(fd: std::os::fd::RawFd) -> bool {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

pub fn is_socket(t: std::fs::FileType) -> bool {
    std::os::unix::fs::FileTypeExt::is_socket(&t)
}
pub fn executable(p: std::fs::Permissions) -> bool {
    std::os::unix::fs::PermissionsExt::mode(&p) & 0o111 != 0
}
pub fn permissions(mode: u32) -> std::fs::Permissions {
    std::os::unix::fs::PermissionsExt::from_mode(mode)
}
pub fn stale_socket(e: &std::io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOENT | libc::ECONNREFUSED | libc::ENOTSOCK)
    )
}
pub fn socket_responsive(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
        if fd < 0 {
            return false;
        }
        let result = (|| {
            let mut addr: libc::sockaddr_un = std::mem::zeroed();
            addr.sun_family = libc::AF_UNIX as _;
            let bytes = path.as_os_str().as_bytes();
            if bytes.len() >= addr.sun_path.len() {
                return false;
            }
            for (to, from) in addr.sun_path.iter_mut().zip(bytes) {
                *to = *from as _;
            }
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                return false;
            }
            if libc::connect(
                fd,
                &addr as *const _ as *const libc::sockaddr,
                size_of_val(&addr) as _,
            ) == 0
            {
                return true;
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINPROGRESS) {
                return false;
            }
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            if libc::poll(&mut poll, 1, 200) <= 0 {
                return false;
            }
            let mut error = 0i32;
            let mut len = size_of_val(&error) as libc::socklen_t;
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                &mut error as *mut _ as *mut _,
                &mut len,
            ) == 0
                && error == 0
        })();
        libc::close(fd);
        result
    }
}

pub fn wait_for_key(timeout_ms: Option<f64>) {
    unsafe {
        let mut saved: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut saved) != 0 {
            return;
        }
        let mut raw = saved;
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(0, libc::TCSANOW, &raw);
        let mut pfd = libc::pollfd {
            fd: 0,
            events: libc::POLLIN,
            revents: 0,
        };
        let wait = timeout_ms.map_or(-1, |ms| ms.min(i32::MAX as f64) as i32);
        if libc::poll(&mut pfd, 1, wait) > 0 {
            let mut byte = [0u8; 64];
            libc::read(0, byte.as_mut_ptr().cast(), byte.len());
        }
        libc::tcsetattr(0, libc::TCSANOW, &saved);
    }
}
pub fn stdin_tty() -> Option<String> {
    unsafe {
        let p = libc::ttyname(0);
        if p.is_null() {
            None
        } else {
            Some(std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
        }
    }
}
pub fn console_columns() -> Option<usize> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    (unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0).then_some(ws.ws_col as usize)
}
/// launchd starts the daemon at a 256 soft open-file limit. Every runtime holds
/// broker and kernel sockets, so ~80 runtimes exhausted it and SQLite opens
/// failed with CANTOPEN, condemning live runtimes as crashed. Raise the soft
/// limit toward the hard one; macOS refuses values above kern.maxfilesperproc,
/// so step down until one is accepted.
pub fn raise_open_file_limit() -> Option<(u64, u64)> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return None;
    }
    let before = limit.rlim_cur;
    for target in [65536, 10240] {
        let target = target.min(limit.rlim_max);
        if target <= before {
            break;
        }
        let raised = libc::rlimit {
            rlim_cur: target,
            rlim_max: limit.rlim_max,
        };
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
            return Some((before, target));
        }
    }
    None
}
pub fn exit_signal(status: std::process::ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(&status)
}
pub fn signal_name(signal: i32) -> String {
    let names = [
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGQUIT, "SIGQUIT"),
        (libc::SIGILL, "SIGILL"),
        (libc::SIGTRAP, "SIGTRAP"),
        (libc::SIGABRT, "SIGABRT"),
        (libc::SIGBUS, "SIGBUS"),
        (libc::SIGFPE, "SIGFPE"),
        (libc::SIGKILL, "SIGKILL"),
        (libc::SIGUSR1, "SIGUSR1"),
        (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGUSR2, "SIGUSR2"),
        (libc::SIGPIPE, "SIGPIPE"),
        (libc::SIGALRM, "SIGALRM"),
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGXCPU, "SIGXCPU"),
        (libc::SIGXFSZ, "SIGXFSZ"),
        (libc::SIGSYS, "SIGSYS"),
    ];
    names
        .iter()
        .find(|(number, _)| *number == signal)
        .map_or_else(|| format!("SIG{signal}"), |(_, name)| (*name).into())
}
