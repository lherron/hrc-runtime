//! An ordinary Command with redirected stdio can still inherit other SSH
//! handles. Only the ready writer and log are allowed across this boundary.
use std::{
    env,
    fs::File,
    io::{self, PipeWriter},
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::*,
    System::{Environment::GetCommandLineW, Threading::*},
};

pub(super) fn launch(writer: PipeWriter, log: File, marker: &str) -> io::Result<u32> {
    let mut handles = [writer.as_raw_handle(), log.as_raw_handle()];
    let exe: Vec<_> = env::current_exe()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    // SAFETY: Windows supplies a terminated command line. CreateProcessW
    // requires a private writable copy, preserving all original quoting.
    let mut command = Vec::new();
    unsafe {
        let mut ptr = GetCommandLineW();
        while *ptr != 0 {
            command.push(*ptr);
            ptr = ptr.add(1);
        }
    }
    command.push(0);
    // SAFETY: both handles are owned for this entire call, the attribute
    // list is pointer-aligned and lives until CreateProcessW has returned.
    unsafe {
        for handle in handles {
            if SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let mut bytes = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(list, 1, 0, &mut bytes) == 0 {
            return Err(io::Error::last_os_error());
        }
        if UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_mut_ptr().cast(),
            size_of_val(&handles),
            null_mut(),
            null(),
        ) == 0
        {
            let error = io::Error::last_os_error();
            DeleteProcThreadAttributeList(list);
            return Err(error);
        }
        let mut info = STARTUPINFOEXW::default();
        info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        info.StartupInfo.hStdInput = handles[0];
        info.StartupInfo.hStdOutput = handles[1];
        info.StartupInfo.hStdError = handles[1];
        info.lpAttributeList = list;
        let mut child = PROCESS_INFORMATION::default();
        // Single-threaded launcher. The supervisor consumes this before spawning.
        env::set_var(marker, (handles[0] as usize).to_string());
        let ok = CreateProcessW(
            exe.as_ptr(),
            command.as_mut_ptr(),
            null(),
            null(),
            1,
            EXTENDED_STARTUPINFO_PRESENT
                | DETACHED_PROCESS
                | CREATE_NEW_PROCESS_GROUP
                | CREATE_BREAKAWAY_FROM_JOB,
            null(),
            null(),
            &info.StartupInfo,
            &mut child,
        );
        let error = io::Error::last_os_error();
        env::remove_var(marker);
        DeleteProcThreadAttributeList(list);
        if ok == 0 {
            return Err(error);
        }
        CloseHandle(child.hThread);
        CloseHandle(child.hProcess);
        Ok(child.dwProcessId)
    }
}
