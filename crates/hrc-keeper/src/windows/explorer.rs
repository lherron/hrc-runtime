//! Ask the signed-in desktop shell to launch the keeper. A direct launch
//! inherits Task Scheduler's job, which denies hrc-pty supervisor breakaway.
use super::*;
use windows::{
    Win32::{
        System::{Com::*, Environment::GetCommandLineW, Variant::VARIANT},
        UI::Shell::*,
    },
    core::{BSTR, Interface},
};

fn launch() -> Result<()> {
    let exe = env::current_exe()?;
    let cwd = env::current_dir()?;
    // SAFETY: The command line lives for the process lifetime. Both tokens
    // are present (executable and ensure). Keep all service quoting intact.
    let tail = unsafe { PathGetArgsW(PathGetArgsW(GetCommandLineW())).to_string()? };
    let args = format!("run {tail}");
    // SAFETY: All automation objects stay on this thread, within the COM
    // apartment. Request the desktop's dispatch, even with no folder open.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = (|| -> Result<()> {
            let windows: IShellWindows =
                CoCreateInstance(&ShellWindows, None, CLSCTX_LOCAL_SERVER)?;
            let empty = VARIANT::default();
            let desktop =
                windows.FindWindowSW(&empty, &empty, SWC_DESKTOP, &mut 0, SWFO_NEEDDISPATCH)?;
            let provider: IServiceProvider = desktop.cast()?;
            let browser: IShellBrowser = provider.QueryService(&SID_STopLevelBrowser)?;
            let background: IDispatch = browser
                .QueryActiveShellView()?
                .GetItemObject(SVGIO_BACKGROUND)?;
            let view: IShellFolderViewDual = background.cast()?;
            let shell: IShellDispatch2 = view.Application()?.cast()?;
            shell.ShellExecute(
                &BSTR::from(exe.to_str().context("invalid keeper path")?),
                &args.as_str().into(),
                &cwd.to_str().context("invalid working directory")?.into(),
                &"open".into(),
                &0i32.into(),
            )?;
            Ok(())
        })();
        CoUninitialize();
        result
    }
}

pub(super) fn ensure(config: &Config) -> Result<()> {
    // Serialize concurrent repair requests until run takes the lifetime lock.
    // A healthy minute tick needs only the lock probe, no COM or log writes.
    let serial = lock_file(&config.socket.with_extension("ensure"))?;
    serial.lock()?;
    let Some(probe) = acquire(&config.socket)? else {
        return Ok(());
    };
    drop(probe);
    launch()?;
    let since = Instant::now();
    while LocalStream::connect(&config.socket).is_err() {
        ensure!(
            since.elapsed() < Duration::from_secs(10),
            "Explorer launch did not open keeper socket"
        );
        thread::sleep(Duration::from_millis(50));
    }
    config.event("ensure", json!({}));
    Ok(())
}
