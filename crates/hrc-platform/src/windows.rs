use anyhow::{Context, Result, ensure};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::Path,
    process::{self, Command},
    ptr::null_mut,
    time::{SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::*,
    System::{Console::*, SystemInformation::GetTickCount64, Threading::*},
};

mod detached;
mod jobs;
mod probe;
pub use jobs::*;
pub use probe::enumerate;

pub fn username() -> Option<String> {
    env::var("USERNAME").ok()
}

pub fn lock_front(file: &File) -> bool {
    super::try_lock(file).is_ok()
}

pub fn unlock_front(file: &File) {
    let _ = file.unlock();
}

pub fn boot_ms() -> Option<f64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    Some(now.as_secs_f64() * 1000.0 - unsafe { GetTickCount64() } as f64)
}

// Only for fresh handles returned by Win32 functions that transfer ownership.
fn owned(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }
}

fn open(pid: u32, rights: u32) -> io::Result<OwnedHandle> {
    owned(unsafe { OpenProcess(rights, 0, pid) })
}

fn running(handle: HANDLE) -> io::Result<bool> {
    match unsafe { WaitForSingleObject(handle, 0) } {
        WAIT_TIMEOUT => Ok(true),
        WAIT_OBJECT_0 => Ok(false),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn alive(pid: i64) -> bool {
    u32::try_from(pid)
        .ok()
        .and_then(|pid| open(pid, PROCESS_SYNCHRONIZE).ok())
        .is_some_and(|handle| running(handle.as_raw_handle()).unwrap_or(false))
}

pub fn pid_alive(pid: i32) -> Result<bool> {
    match open(pid as u32, PROCESS_SYNCHRONIZE) {
        Ok(handle) => Ok(running(handle.as_raw_handle())?),
        Err(error) if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Windows FILETIME ticks from the original child handle, without reopening a pid.
pub fn child_creation_time(child: &process::Child) -> Result<u64> {
    creation_time(child.as_raw_handle())
}

fn creation_time(handle: HANDLE) -> Result<u64> {
    let mut times = [FILETIME::default(); 4];
    let [created, exit, kernel, user] = &mut times;
    if unsafe { GetProcessTimes(handle, created, exit, kernel, user) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
}

// Record the actual release image because the current junction may point
// to another release by the time we reconnect.
fn identity(handle: HANDLE) -> Result<String> {
    let ticks = creation_time(handle)?;
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let image = String::from_utf16(&buf[..len as usize])?;
    ensure!(
        Path::new(&image)
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case("hrc-pty.exe")),
        "unexpected supervisor image"
    );
    Ok(format!("{} {ticks}\n{image}\n", unsafe {
        GetProcessId(handle)
    }))
}

pub fn write_supervisor(path: &Path) -> Result<()> {
    fs::write(path, identity(unsafe { GetCurrentProcess() })?)?;
    Ok(())
}

fn supervisor(pid: i64, socket: &Path, rights: u32) -> Result<OwnedHandle> {
    let path = socket
        .parent()
        .context("missing socket directory")?
        .join("hrcpty.pid");
    let expected = fs::read_to_string(path)?;
    let handle = open(
        pid.try_into()?,
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE | rights,
    )?;
    ensure!(
        running(handle.as_raw_handle())? && identity(handle.as_raw_handle())? == expected,
        "stale supervisor identity"
    );
    Ok(handle)
}

pub fn identified_by_pid(pid: i64, socket: &Path) -> bool {
    supervisor(pid, socket, 0).is_ok()
}

pub fn terminate_supervisor(pid: i64, socket: &Path) -> bool {
    supervisor(pid, socket, PROCESS_TERMINATE)
        .is_ok_and(|handle| unsafe { TerminateProcess(handle.as_raw_handle(), 1) != 0 })
}

pub fn detach(command: &mut Command) {
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
}

/// Call at single-threaded startup. Re-exec with an inherited ready pipe in
/// the unused stdin slot. Remove it before any further child can inherit it.
pub fn daemonize(log_path: &Path) -> Result<File> {
    const READY: &str = "HRC_SUPERVISOR_READY_PIPE";
    if let Some(marker) = env::var_os(READY) {
        // SAFETY: called before threads or stdin users exist.
        unsafe {
            env::remove_var(READY);
            let raw = GetStdHandle(STD_INPUT_HANDLE);
            ensure!(
                marker == (raw as usize).to_string().as_str(),
                "invalid supervisor ready pipe"
            );
            if SetStdHandle(STD_INPUT_HANDLE, null_mut()) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            let pipe = owned(raw)?;
            if SetHandleInformation(raw, HANDLE_FLAG_INHERIT, 0) == 0 {
                return Err(io::Error::last_os_error().into());
            }
            return Ok(pipe.into());
        }
    }
    let (mut reader, writer) = io::pipe()?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)?;
    let pid = detached::launch(writer, log, READY)
        .context("detached supervisor launch failed (job breakaway required)")?;
    let mut report = String::new();
    reader.read_to_string(&mut report)?;
    ensure!(
        report == format!("ready {pid}"),
        "supervisor startup failed: {report:?}"
    );
    println!("{pid}");
    process::exit(0)
}
