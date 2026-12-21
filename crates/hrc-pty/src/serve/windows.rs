//! ConPTY owns the terminal. The separate job owns every process in the seat.
use super::*;
use std::{
    ffi::CStr,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
        process::ExitStatusExt,
    },
    path::PathBuf,
    process::ExitStatus,
    ptr::{null, null_mut},
    sync::OnceLock,
};
use windows_sys::{
    Win32::{
        Foundation::*,
        System::{Console::*, LibraryLoader::*, Threading::*},
    },
    core::HRESULT,
};

type CreatePseudoConsoleFn =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type ResizePseudoConsoleFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type ClosePseudoConsoleFn = unsafe extern "system" fn(HPCON);

struct ConPtyApi {
    create: CreatePseudoConsoleFn,
    resize: ResizePseudoConsoleFn,
    close: ClosePseudoConsoleFn,
    provider: ConPtyProvider,
}

enum ConPtyProvider {
    Bundled(PathBuf),
    Inbox,
}

impl ConPtyApi {
    fn inbox() -> Self {
        Self {
            create: CreatePseudoConsole,
            resize: ResizePseudoConsole,
            close: ClosePseudoConsole,
            provider: ConPtyProvider::Inbox,
        }
    }
}

static CONPTY: OnceLock<ConPtyApi> = OnceLock::new();

pub(super) fn init_conpty() -> anyhow::Result<()> {
    let api = load_conpty()?;
    match &api.provider {
        ConPtyProvider::Bundled(path) => {
            log(&format!("conpty provider bundled {}", path.display()));
        }
        ConPtyProvider::Inbox => {
            log("conpty provider inbox");
        }
    }
    let _ = CONPTY.set(api);
    Ok(())
}

fn conpty() -> &'static ConPtyApi {
    CONPTY.get_or_init(|| load_conpty().expect("ConPTY provider initialized at serve start"))
}

fn load_conpty() -> anyhow::Result<ConPtyApi> {
    let exe = std::env::current_exe().context("resolve current_exe for bundled conpty.dll")?;
    let Some(dir) = exe.parent() else {
        return Ok(ConPtyApi::inbox());
    };
    let dll_path = dir.join("conpty.dll");
    match fs::metadata(&dll_path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => bail!("conpty.dll at {} is not a regular file", dll_path.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ConPtyApi::inbox()),
        Err(e) => return Err(e).with_context(|| format!("stat {}", dll_path.display())),
    }
    anyhow::ensure!(
        dll_path.is_absolute(),
        "conpty.dll path is not absolute: {}",
        dll_path.display()
    );
    let wide: Vec<u16> = dll_path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `wide` is a NUL-terminated UTF-16 absolute path.
    // LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32 loads the
    // DLL strictly by full path and resolves its dependencies only from its
    // directory and System32, never via DLL search order.
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            null_mut(),
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        let err = io::Error::last_os_error();
        return Err(err).with_context(|| format!("LoadLibraryExW {}", dll_path.display()));
    }
    let loaded = (|| -> anyhow::Result<ConPtyApi> {
        // SAFETY: `module` is a valid HMODULE for conpty.dll; the three symbol
        // names are exported with the Win32 ConPTY `extern "system"` ABI.
        unsafe {
            let create: CreatePseudoConsoleFn =
                std::mem::transmute(proc_addr(module, c"CreatePseudoConsole")?);
            let resize: ResizePseudoConsoleFn =
                std::mem::transmute(proc_addr(module, c"ResizePseudoConsole")?);
            let close: ClosePseudoConsoleFn =
                std::mem::transmute(proc_addr(module, c"ClosePseudoConsole")?);
            Ok(ConPtyApi {
                create,
                resize,
                close,
                provider: ConPtyProvider::Bundled(dll_path.clone()),
            })
        }
    })();
    if loaded.is_err() {
        // SAFETY: `module` was returned by LoadLibraryExW above and is not kept.
        unsafe {
            FreeLibrary(module);
        }
    }
    loaded
}

unsafe fn proc_addr(
    module: HMODULE,
    name: &CStr,
) -> anyhow::Result<unsafe extern "system" fn() -> isize> {
    // SAFETY: caller passes a valid HMODULE and NUL-terminated ASCII symbol name.
    let proc = unsafe { GetProcAddress(module, name.as_ptr().cast()) };
    proc.ok_or_else(|| {
        let err = io::Error::last_os_error();
        anyhow::anyhow!("GetProcAddress {}: {err}", name.to_string_lossy())
    })
}

pub(super) struct Terminal {
    console: Option<Console>,
    job: hrc_platform::ProcessTree,
}

struct Console(HPCON);
impl Drop for Console {
    fn drop(&mut self) {
        // Close can wait on output. Keep the reader and shutdown deadline free.
        let handle = self.0;
        let close = conpty().close;
        std::thread::spawn(move || unsafe { close(handle) });
    }
}

pub(super) struct Child(OwnedHandle, u32);
impl Child {
    pub(super) fn id(&self) -> u32 {
        self.1
    }
    pub(super) fn wait(&mut self) -> io::Result<ExitStatus> {
        let mut code = 0;
        let handle = self.0.as_raw_handle();
        // SAFETY: the original process handle stays open through both calls.
        unsafe {
            if WaitForSingleObject(handle, INFINITE) != WAIT_OBJECT_0
                || GetExitCodeProcess(handle, &mut code) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(ExitStatus::from_raw(code))
    }
}

pub(super) fn exit(s: ExitStatus) -> (Option<i32>, Option<i32>) {
    (s.code(), None)
}
pub(super) fn prepare_broker(_: &mut Command) {}
pub(super) fn random_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub(super) enum Signal {
    Close,
    Kill,
    Interrupt,
}
pub(super) use Signal::{Close as TERM, Kill as KILL};
pub(super) fn signal(name: &str) -> anyhow::Result<Signal> {
    Ok(match name {
        "TERM" | "HUP" => TERM,
        "KILL" => KILL,
        "INT" => Signal::Interrupt,
        _ => bail!("bad_request: unsupported signal {name:?}"),
    })
}
pub(super) fn signal_child(shared: &Shared, signal: Signal) -> bool {
    let mut state = shared.state.lock().unwrap();
    let Some(terminal) = state.terminal.as_mut() else {
        return false;
    };
    match signal {
        TERM => drop(terminal.console.take()),
        KILL => terminal.job.kill(),
        Signal::Interrupt => {
            drop(state);
            return shared.write_master(&[3]);
        }
    }
    true
}

fn size(cols: u16, rows: u16) -> COORD {
    COORD {
        X: cols as i16,
        Y: rows as i16,
    }
}
pub(super) fn set_winsize(
    terminal: &Terminal,
    cols: u16,
    rows: u16,
    _: u32,
    _: u32,
) -> anyhow::Result<()> {
    if let Some(console) = &terminal.console {
        // SAFETY: state lock keeps the console alive.
        let hr = unsafe { (conpty().resize)(console.0, size(cols, rows)) };
        anyhow::ensure!(hr >= 0, "resize_failed: ResizePseudoConsole {hr:#x}");
    }
    Ok(())
}

// Quote every argument for the Windows CRT. Runs of backslashes double
// before a closing quote and double plus one before a literal quote.
fn command_line(argv: &[String]) -> anyhow::Result<Vec<u16>> {
    let mut line = String::new();
    for arg in argv {
        anyhow::ensure!(!arg.contains('\0'), "bad_request: NUL in argv");
        if !line.is_empty() {
            line.push(' ');
        }
        line.push('"');
        let mut slashes = 0;
        for ch in arg.chars() {
            if ch == '\\' {
                slashes += 1;
                continue;
            }
            line.extend(std::iter::repeat_n(
                '\\',
                if ch == '"' { 2 * slashes + 1 } else { slashes },
            ));
            line.push(ch);
            slashes = 0;
        }
        line.extend(std::iter::repeat_n('\\', 2 * slashes));
        line.push('"');
    }
    Ok(line.encode_utf16().chain([0]).collect())
}

pub(super) fn environment(shared: &Shared, params: &Value) -> anyhow::Result<Vec<u16>> {
    let mut vars = std::collections::BTreeMap::new();
    if let Some(map) = params["env"].as_object() {
        for (key, value) in map {
            let value = value
                .as_str()
                .context("bad_request: expected string env value")?;
            anyhow::ensure!(
                !key.is_empty() && !key.contains(['=', '\0']) && !value.contains('\0'),
                "bad_request: invalid environment entry"
            );
            vars.insert(key.to_uppercase(), format!("{key}={value}"));
        }
    } else {
        anyhow::ensure!(params["env"].is_null(), "bad_request: expected env object");
        for (key, value) in std::env::vars() {
            vars.insert(key.to_uppercase(), format!("{key}={value}"));
        }
    }
    vars.insert(
        "HRC_PTY_SOCKET".into(),
        format!("HRC_PTY_SOCKET={}", shared.socket.display()),
    );
    let mut block = Vec::new();
    for entry in vars.values() {
        block.extend(entry.encode_utf16().chain([0]));
    }
    block.push(0);
    Ok(block)
}

pub(super) fn launch(
    env: Vec<u16>,
    params: &Value,
    argv: &[String],
    cols: u16,
    rows: u16,
) -> anyhow::Result<(Child, Terminal, File, File)> {
    let exe = Path::new(&argv[0]);
    anyhow::ensure!(
        exe.is_absolute()
            && exe
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe")),
        "bad_request: argv[0] must be an absolute .exe path"
    );
    let mut line = command_line(argv)?;
    let app: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();

    let cwd = params["cwd"]
        .as_str()
        .map(|dir| dir.encode_utf16().chain([0]).collect::<Vec<_>>());
    anyhow::ensure!(
        !params["cwd"].as_str().is_some_and(|s| s.contains('\0')),
        "bad_request: NUL in cwd"
    );
    let (input, writer) = io::pipe()?;
    let (reader, output) = io::pipe()?;
    let mut handle = 0;
    // SAFETY: ConPTY takes references to the two synchronous pipe ends.
    let hr = unsafe {
        (conpty().create)(
            size(cols, rows),
            input.as_raw_handle(),
            output.as_raw_handle(),
            0,
            &mut handle,
        )
    };
    anyhow::ensure!(hr >= 0, "pty_failed: CreatePseudoConsole {hr:#x}");
    let console = Console(handle);
    drop((input, output));
    let mut info = STARTUPINFOEXW::default();
    info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // As in portable-pty, prevent a detached parent’s redirected log
    // handles from overriding ConPTY’s standard streams.
    info.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    info.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    info.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    info.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: pointer-aligned attribute storage and all buffers outlive the
    // call. PSEUDOCONSOLE takes HPCON itself as lpValue. No inherited handles.
    unsafe {
        let mut bytes = 0;
        InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage.as_mut_ptr().cast();
        if InitializeProcThreadAttributeList(list, 1, 0, &mut bytes) == 0 {
            return Err(io::Error::last_os_error().into());
        }
        info.lpAttributeList = list;
        let ok = UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            handle as *const _,
            size_of::<HPCON>(),
            null_mut(),
            null(),
        ) != 0
            && CreateProcessW(
                app.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
                env.as_ptr().cast(),
                cwd.as_ref().map_or(null(), |d| d.as_ptr()),
                &info.StartupInfo,
                &mut pi,
            ) != 0;
        let error = io::Error::last_os_error();
        DeleteProcThreadAttributeList(list);
        if !ok {
            return Err(error).context("spawn_failed: ConPTY process");
        }
        CloseHandle(pi.hThread);
    }
    // SAFETY: successful CreateProcessW transfers this handle to us.
    let child = Child(
        unsafe { OwnedHandle::from_raw_handle(pi.hProcess) },
        pi.dwProcessId,
    );
    let job = hrc_platform::assign_suspended(child.0.as_handle())?;
    log(&format!("spawned child pid {}: {argv:?}", child.id()));
    Ok((
        child,
        Terminal {
            console: Some(console),
            job,
        },
        File::from(OwnedHandle::from(reader)),
        File::from(OwnedHandle::from(writer)),
    ))
}
