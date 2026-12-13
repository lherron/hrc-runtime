use super::{open, owned};
use crate::Probe;
use std::{
    io,
    mem::size_of,
    os::windows::{io::AsRawHandle, process::ExitStatusExt},
    process::{ExitStatus, Output},
};
use windows_sys::{
    Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation},
    Win32::{
        Foundation::{ERROR_NO_MORE_FILES, UNICODE_STRING},
        System::{Diagnostics::ToolHelp::*, Threading::PROCESS_QUERY_LIMITED_INFORMATION},
    },
};

fn command(pid: u32) -> io::Result<String> {
    let handle = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    // A UNICODE_STRING has a u16 byte count. Provide aligned storage for
    // the descriptor and the entire counted string in one query.
    let mut buf = vec![0usize; (65536 + size_of::<UNICODE_STRING>()) / size_of::<usize>()];
    let start = buf.as_mut_ptr().cast();
    let mut len = 0;
    let status = unsafe {
        NtQueryInformationProcess(
            handle.as_raw_handle(),
            ProcessCommandLineInformation,
            start,
            size_of_val(buf.as_slice()) as u32,
            &mut len,
        )
    };
    if status < 0 {
        return Err(io::Error::other(format!(
            "command line query failed: {status:#x}"
        )));
    }
    let text = unsafe { &*start.cast::<UNICODE_STRING>() };
    let base = start as usize;
    let offset = (text.Buffer as usize).wrapping_sub(base);
    let bytes = usize::from(text.Length);
    if !offset.is_multiple_of(2)
        || !bytes.is_multiple_of(2)
        || offset.saturating_add(bytes) > size_of_val(buf.as_slice())
    {
        return Err(io::Error::other("invalid command line descriptor"));
    }
    // SAFETY: counted, aligned slice entirely within the owned allocation.
    let units =
        unsafe { std::slice::from_raw_parts(start.cast::<u16>().add(offset / 2), bytes / 2) };
    Ok(String::from_utf16_lossy(units))
}

pub fn enumerate(probe: Probe) -> io::Result<Output> {
    let mut lines = String::new();
    if let Probe::Command(pid) = probe {
        lines = command(pid.try_into().map_err(io::Error::other)?)?;
    } else {
        let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) })?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
        while found != 0 {
            // Protected system processes and exited entries aren't readable.
            if let Ok(line) = command(entry.th32ProcessID) {
                lines.push_str(&line);
                lines.push('\n');
            }
            found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) || lines.is_empty() {
            return Err(error);
        }
    }
    Ok(Output {
        status: ExitStatus::from_raw(0),
        stdout: lines.into_bytes(),
        stderr: vec![],
    })
}
