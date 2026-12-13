use std::io;
use tokio::signal::windows::*;

pub(super) fn shutdown_signal() -> io::Result<impl Future<Output = String>> {
    let mut interrupt = ctrl_c()?;
    let mut close = ctrl_close()?;
    let mut logoff = ctrl_logoff()?;
    let mut shutdown = ctrl_shutdown()?;
    let mut brk = ctrl_break()?;
    Ok(async move {
        tokio::select! {
            _=interrupt.recv()=>"CTRL_C".into(),
            _=close.recv()=>"CTRL_CLOSE".into(),
            _=logoff.recv()=>"CTRL_LOGOFF".into(),
            _=shutdown.recv()=>"CTRL_SHUTDOWN".into(),
            _=brk.recv()=>"CTRL_BREAK".into(),
        }
    })
}
