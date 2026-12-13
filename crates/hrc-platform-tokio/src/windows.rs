use std::{
    io,
    os::windows::io::{FromRawSocket, IntoRawSocket},
    path::Path,
    pin::Pin,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, Interest, ReadBuf},
    net::TcpStream,
};

/// Tokio's Winsock registration handles byte streams regardless of address family.
/// Never use TCP options or IP address decoding on these handles.
fn register(socket: impl IntoRawSocket) -> io::Result<TcpStream> {
    // SAFETY: transfer sole ownership of a nonblocking Winsock stream socket.
    TcpStream::from_std(unsafe { std::net::TcpStream::from_raw_socket(socket.into_raw_socket()) })
}

pub struct LocalListener {
    socket: hrc_platform::LocalListener,
    readiness: TcpStream,
}

impl LocalListener {
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        check_path(path.as_ref())?;
        let socket = hrc_platform::LocalListener::bind(path)?;
        socket.set_nonblocking(true)?;
        let readiness = register(socket.try_clone()?)?;
        Ok(Self { socket, readiness })
    }

    pub async fn accept(&self) -> io::Result<(LocalStream, ())> {
        let (socket, _) = self
            .readiness
            .async_io(Interest::READABLE, || self.socket.accept())
            .await?;
        Ok((LocalStream::from_socket(socket)?, ()))
    }
}

#[derive(Debug)]
pub struct LocalStream(TcpStream);

impl LocalStream {
    fn from_socket(socket: hrc_platform::LocalStream) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        register(socket).map(Self)
    }

    pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        check_path(path.as_ref())?;
        let path = path.as_ref().to_owned();
        let socket =
            tokio::task::spawn_blocking(move || hrc_platform::LocalStream::connect(path)).await??;
        Self::from_socket(socket)
    }

    pub fn into_split(
        self,
    ) -> (
        tokio::net::tcp::OwnedReadHalf,
        tokio::net::tcp::OwnedWriteHalf,
    ) {
        self.0.into_split()
    }
}

impl AsyncRead for LocalStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for LocalStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

fn check_path(path: &Path) -> io::Result<()> {
    hrc_platform::check_socket_path(path)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}
