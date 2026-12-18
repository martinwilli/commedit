//! Proxy mode: with `COMMEDIT_UI_SOCKET` set, `commedit-mcp` opens no session
//! of its own but pipes its stdio to a comm(ed)it window's agent socket, where
//! the window serves its own session ([`crate::host::serve_socket`]). The
//! installed plugin thus reaches the window with no extra configuration.

use std::path::Path;

use anyhow::{Context, Result};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

/// Pipe `input` to the window at `socket` and its answers to `output`, until
/// the window closes the connection: once the client hung up (EOF on `input`)
/// and the window answered everything, or when the window itself goes away.
///
/// Fails when the window can't be reached. Never fall back to a session of
/// our own then: it would silently fork a second session behind the window.
pub async fn run<R, W>(socket: &Path, mut input: R, mut output: W) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut stream = UnixStream::connect(socket).await.with_context(|| {
        format!(
            "connecting to the comm(ed)it window at {} (COMMEDIT_UI_SOCKET)",
            socket.display()
        )
    })?;
    let (mut from_window, mut to_window) = stream.split();
    let upstream = async {
        tokio::io::copy(&mut input, &mut to_window).await?;
        to_window.shutdown().await
    };
    let downstream = async {
        tokio::io::copy(&mut from_window, &mut output).await?;
        output.flush().await
    };
    tokio::pin!(upstream, downstream);
    let mut hung_up = false;
    loop {
        tokio::select! {
            done = &mut upstream, if !hung_up => {
                done.context("forwarding to the comm(ed)it window")?;
                hung_up = true;
            }
            done = &mut downstream => {
                return done.context("forwarding from the comm(ed)it window");
            }
        }
    }
}
