use super::owned;
use std::{
    io,
    mem::size_of,
    os::windows::{
        io::{AsHandle, AsRawHandle, BorrowedHandle, OwnedHandle},
        process::CommandExt,
    },
    process::{Child, Command},
    ptr::null,
    sync::Mutex,
    time::Duration,
};
use windows_sys::Win32::System::{Diagnostics::ToolHelp::*, JobObjects::*, Threading::*};

// The waiter and shutdown path can race. Both close the same owner exactly once.
pub struct ProcessTree(Mutex<Option<OwnedHandle>>);

impl ProcessTree {
    pub fn kill(&self) {
        self.0.lock().unwrap().take();
    }

    pub fn kill_group(&self) {
        self.kill();
    }

    pub fn end(&self, _grace: Duration, _log: fn(&str)) {
        self.kill();
    }
}

pub fn prepare_tree(cmd: &mut Command) {
    cmd.creation_flags(CREATE_SUSPENDED);
}

pub fn spawn_tree(cmd: &mut Command) -> io::Result<(Child, ProcessTree)> {
    prepare_tree(cmd);
    let child = cmd.spawn()?;
    let tree = assign_suspended(child.as_handle())?;
    Ok((child, tree))
}

pub use spawn_tree as spawn_session;

/// Adopt a newly created suspended child. On every setup failure terminate
/// through the original process handle, including failures before assignment.
pub fn assign_suspended(child: BorrowedHandle<'_>) -> io::Result<ProcessTree> {
    let process = child.as_raw_handle();
    let result = (|| {
        // SAFETY: anonymous non-inheritable job, initialized limits, live child.
        unsafe {
            let job = owned(CreateJobObjectW(null(), null()))?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
                || AssignProcessToJobObject(job.as_raw_handle(), process) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let pid = GetProcessId(process);
            if pid == 0 {
                return Err(io::Error::last_os_error());
            }
            let thread = initial_thread(pid)?;
            if ResumeThread(thread.as_raw_handle()) != 1 {
                return Err(io::Error::other("failed to resume assigned child"));
            }
            Ok(ProcessTree(Mutex::new(Some(job))))
        }
    })();
    if result.is_err() {
        unsafe {
            TerminateProcess(process, 1);
        }
    }
    result
}

// Stable std::process::Child exposes only the process handle. Before first
// resume the suspended child has one thread. Check its owner on the handle.
fn initial_thread(pid: u32) -> io::Result<OwnedHandle> {
    let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        if entry.th32OwnerProcessID == pid {
            let thread = owned(unsafe {
                OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    0,
                    entry.th32ThreadID,
                )
            })?;
            if unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } == pid {
                return Ok(thread);
            }
        }
        found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
    }
    Err(io::Error::other("suspended child thread not found"))
}
