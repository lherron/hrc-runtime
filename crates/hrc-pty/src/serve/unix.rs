use super::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
pub(super) type Terminal = RawFd;
pub(super) const KILL: i32 = libc::SIGKILL;
/// Stripped from the caller's env: each one makes Claude decide it is in tmux
/// or overrides its own terminal decision (§4.2).
const STRIPPED_ENV: [&str; 4] = [
    "TMUX",
    "TMUX_PANE",
    "CLAUDE_CODE_TMUX_TRUECOLOR",
    "CLAUDE_CODE_FORCE_TERMINAL_IMAGES",
];

pub(super) fn set_winsize(
    fd: &RawFd,
    cols: u16,
    rows: u16,
    cell_w: u32,
    cell_h: u32,
) -> anyhow::Result<()> {
    let ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: (u32::from(cols) * cell_w).min(u32::from(u16::MAX)) as u16,
        ws_ypixel: (u32::from(rows) * cell_h).min(u32::from(u16::MAX)) as u16,
    };
    // SAFETY: TIOCSWINSZ reads a winsize from a valid pointer.
    unsafe { libc::ioctl(*fd, libc::TIOCSWINSZ, &ws) };
    Ok(())
}

pub(super) fn random_id() -> String {
    let mut bytes = [0u8; 16];
    if File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_err()
    {
        bytes[..16].copy_from_slice(&unix_ms().to_le_bytes());
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Children start with no blocked signals and default SIGPIPE, whatever this
/// process set for itself. Async-signal-safe; runs in `pre_exec`.
fn reset_child_signals() {
    // SAFETY: sigprocmask/signal on a local empty set.
    unsafe {
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

pub(super) fn block_signals() -> libc::sigset_t {
    // SAFETY: sigset manipulation on a local.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        set
    }
}

pub(super) fn signal_loop(shared: Arc<Shared>, set: libc::sigset_t) {
    loop {
        let mut sig = 0;
        // SAFETY: waits for one of the signals blocked in `block_signals`.
        if unsafe { libc::sigwait(&set, &mut sig) } != 0 {
            continue;
        }
        log(&format!("signal {sig}"));
        if sig == libc::SIGHUP {
            continue;
        }
        signal_child(&shared, libc::SIGTERM);
        shutdown(&shared);
    }
}

pub(super) fn prepare_broker(cmd: &mut Command) {
    // SAFETY: reset_child_signals only calls async-signal-safe functions.
    unsafe {
        cmd.pre_exec(|| {
            reset_child_signals();
            Ok(())
        });
    }
}
pub(super) fn signal_child(shared: &Shared, sig: i32) -> bool {
    let st = shared.state.lock().unwrap();
    match (st.child.pid, st.child.running) {
        // SAFETY: the child is a session leader, so its pgid is its pid.
        (Some(pid), true) => hrc_platform::signal_group(pid, sig),
        _ => false,
    }
}

fn terminfo_present(env: &HashMap<String, String>) -> bool {
    let mut cmd = Command::new("/usr/bin/infocmp");
    cmd.arg("xterm-ghostty")
        .env_clear()
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for key in ["HOME", "TERMINFO", "TERMINFO_DIRS"] {
        if let Some(v) = env.get(key) {
            cmd.env(key, v);
        }
    }
    cmd.env("PRAESIDIUM_CALLER", "hrc-pty")
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn child_env(params: &Value) -> HashMap<String, String> {
    let mut env: HashMap<String, String> = match params["env"].as_object() {
        Some(map) => map
            .iter()
            .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
            .collect(),
        None => std::env::vars().collect(),
    };
    for key in STRIPPED_ENV {
        env.remove(key);
    }
    env.insert("TERM".into(), "xterm-ghostty".into());
    env.insert("TERM_PROGRAM".into(), "ghostty".into());
    env.insert(
        "TERM_PROGRAM_VERSION".into(),
        env!("HRC_PTY_GHOSTTY_VERSION").into(),
    );
    env.insert("COLORTERM".into(), "truecolor".into());
    let home = env.get("HOME").cloned().unwrap_or_default();
    // The trailing empty entry keeps the system database searched (§4.7).
    let dirs = match env.get("TERMINFO_DIRS") {
        Some(existing) if !existing.is_empty() => format!("{home}/.terminfo:{existing}"),
        _ => format!("{home}/.terminfo:"),
    };
    env.insert("TERMINFO_DIRS".into(), dirs);
    env
}

pub(super) fn environment(
    shared: &Shared,
    params: &Value,
) -> anyhow::Result<HashMap<String, String>> {
    let mut env = child_env(params);
    // §4.3: the child can reach its supervisor (token at <ipcDir>/attach.token).
    env.insert(
        "HRC_PTY_SOCKET".into(),
        shared.socket.to_string_lossy().into_owned(),
    );
    anyhow::ensure!(
        terminfo_present(&env),
        "terminfo_missing: infocmp xterm-ghostty failed"
    );
    Ok(env)
}

pub(super) fn launch(
    env: HashMap<String, String>,
    params: &Value,
    argv: &[String],
    cols: u16,
    rows: u16,
) -> anyhow::Result<(std::process::Child, Terminal, File, File)> {
    let shell = env
        .get("SHELL")
        .cloned()
        .unwrap_or_else(|| "/bin/sh".into());
    let cwd = params["cwd"].as_str().map(PathBuf::from);

    let (mut master, mut slave) = (0, 0);
    let mut ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: out-pointers to locals; null name and termios.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    };
    anyhow::ensure!(
        rc == 0,
        "pty_failed: openpty: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: openpty returned two fresh fds we now own.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // SAFETY: mark the master close-on-exec so neither child inherits it.
    unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };

    let mut cmd = Command::new(&shell);
    // One login shell whose only job is to exec the argv: Claude inherits the
    // login environment with no interactive shell under it (§4.2).
    cmd.arg("-lc").arg("exec \"$@\"").arg("hrc-pty").args(argv);
    cmd.env_clear().envs(&env).env_remove("PRAESIDIUM_CALLER");
    if let Some(cwd) = &cwd {
        cmd.current_dir(cwd);
    }
    cmd.stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: setsid and TIOCSCTTY are async-signal-safe; stdio is already
    // the slave when pre_exec runs.
    unsafe {
        cmd.pre_exec(|| {
            reset_child_signals();
            hrc_platform::new_session()?;
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd
        .spawn()
        .with_context(|| format!("spawn_failed: {shell}"))?;
    drop(cmd);
    let pid = child.id();
    log(&format!(
        "spawned child pid {pid}: {shell} -lc 'exec \"$@\"' {argv:?}"
    ));

    Ok((
        child,
        master.as_raw_fd(),
        File::from(master.try_clone()?),
        File::from(master),
    ))
}
pub(super) fn exit(s: std::process::ExitStatus) -> (Option<i32>, Option<i32>) {
    (s.code(), s.signal())
}
pub(super) fn signal(name: &str) -> anyhow::Result<i32> {
    Ok(match name {
        "TERM" => libc::SIGTERM,
        "HUP" => libc::SIGHUP,
        "KILL" => libc::SIGKILL,
        "INT" => libc::SIGINT,
        other => bail!("bad_request: unsupported signal {other:?}"),
    })
}
