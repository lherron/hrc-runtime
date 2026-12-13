use hrc_platform_tokio::{LocalListener, LocalStream};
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

pub(super) struct Listener(pub LocalListener);
impl axum::serve::Listener for Listener {
    type Io = LocalStream;
    type Addr = ();
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok(pair) => return pair,
                Err(e) => {
                    super::stderr_json(
                        "warn",
                        "server",
                        "server.accept_failed",
                        serde_json::json!({"error":e.to_string()}),
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    }
    fn local_addr(&self) -> io::Result<()> {
        Ok(())
    }
}
