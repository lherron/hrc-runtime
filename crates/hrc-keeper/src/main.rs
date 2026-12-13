// The scheduled action must never allocate a console on the interactive desktop.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod windows;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    windows::run()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("hrc-keeper requires Windows");
    std::process::exit(1);
}
