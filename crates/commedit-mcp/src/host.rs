//! Serving the one session of a host that owns its [`Repo`], such as a
//! comm(ed)it window: the window's `Repo` never leaves the GTK main thread, so
//! instead of locking it here, each tool call's work travels to the host as a
//! [`SessionJob`] and its result comes back over a oneshot channel.

use std::sync::Arc;

use commedit_engine::repo::{HeadState, Repo};
use commedit_engine::trash::Trash;
use rmcp::{ErrorData, ServiceExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::oneshot;

use crate::dto::{UiContextResp, UiRefreshResp};
use crate::error::invalid;
use crate::server::CommeditServer;

/// What a tool call's work may do to the session, so a host can gate it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Reads history. It may still move the session: every job first absorbs
    /// an out-of-band commit on HEAD (`Repo::sync_to_git_head`), and the
    /// working-copy reads snapshot the worktree into `@`.
    Read,
    /// May change the session: a rewrite, a time-travel, a working-copy
    /// commit, fold or discard, or a conflict resolution. A window refuses it
    /// while the user has unsaved edits, and refreshes after it.
    Write,
}

/// One tool call's work against the hosted session. Called exactly once:
/// with the session, or with the host's refusal, which reaches the agent as
/// an ordinary tool error. The job checks the session id itself and runs
/// `sync_to_git_head()` before the tool's work, so the host just hands it the
/// session. Dropping it uncalled is a host bug, reported as an internal error.
pub type SessionJob = Box<dyn FnOnce(Result<(&mut Repo, &mut Trash), ErrorData>) + Send>;

/// Where a host's window answers a request about itself, once.
pub type UiReply<T> = oneshot::Sender<Result<T, ErrorData>>;

/// A host that owns one editing session and runs the tool work against it on
/// its own terms (a GTK window on its main thread, in order). Lets a
/// [`crate::server::CommeditServer`] built by `new_hosted` serve that session
/// instead of its own registry.
pub trait SessionHost: Send + Sync + 'static {
    /// Queue `job`, to be called once the host can run it. Err only when the
    /// host is gone (the window closed), with `job` dropped uncalled.
    fn submit(&self, access: Access, job: SessionJob) -> Result<(), ErrorData>;

    /// Queue a request for what the host's window shows (`ui_context`), with
    /// the editor's whole text if `full`. Answered in order with the jobs. A
    /// host without a window refuses.
    fn ui_context(&self, full: bool, reply: UiReply<UiContextResp>) -> Result<(), ErrorData> {
        let _ = (full, reply);
        Err(no_window())
    }

    /// Queue an order for the host's window to catch up with the files on
    /// disk and with git (`ui_refresh`). Answered in order with the jobs. A
    /// host without a window refuses.
    fn ui_refresh(&self, reply: UiReply<UiRefreshResp>) -> Result<(), ErrorData> {
        let _ = reply;
        Err(no_window())
    }
}

/// The refusal of a host (or a standalone server) that has no window.
pub(crate) fn no_window() -> ErrorData {
    invalid("this server is not attached to a comm(ed)it window, so there is no window to ask")
}

/// Why a window's session takes no tool work while git HEAD stands where
/// `head` says, in an agent's terms; None where the window follows HEAD. The
/// window's own catch-up (`ui_refresh`) refuses with the same words.
pub fn head_refusal(head: &HeadState) -> Option<String> {
    Some(match head {
        HeadState::Followed => return None,
        HeadState::Detached(branch) => format!(
            "HEAD is detached from branch '{branch}', likely a rebase or a bisect in progress, \
             and the comm(ed)it window waits for it to return: retry once git is done there, \
             or ask the user to Reload the window"
        ),
        HeadState::OtherBranch(branch) => format!(
            "branch '{branch}' is checked out now, not what the comm(ed)it window edits: ask \
             the user to Reload the window to edit it, then retry"
        ),
        HeadState::Rewritten => String::from(
            "the branch was rewritten behind the comm(ed)it window's back (an amend, a \
             rebase or a reset), which it can't follow: ask the user to Reload the window, \
             then retry. Rewrite history with the commedit tools instead.",
        ),
    })
}

/// Send a request to a host's window with `submit` and await its answer.
pub(crate) async fn ask<T>(
    submit: impl FnOnce(UiReply<T>) -> Result<(), ErrorData>,
) -> Result<T, ErrorData> {
    let (tx, rx) = oneshot::channel();
    submit(tx)?;
    rx.await.map_err(|_| {
        ErrorData::internal_error("the comm(ed)it window dropped the request unanswered", None)
    })?
}

/// Run `f` as a job on `host` and await its result: `f`'s own, or the host's
/// refusal.
pub(crate) async fn run<T, F>(host: &dyn SessionHost, access: Access, f: F) -> Result<T, ErrorData>
where
    F: FnOnce(&mut Repo, &mut Trash) -> Result<T, ErrorData> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    host.submit(
        access,
        Box::new(move |session| {
            // The tool call may have been cancelled meanwhile; nobody to tell.
            let _ = tx.send(session.and_then(|(repo, trash)| f(repo, trash)));
        }),
    )?;
    rx.await.map_err(|_| {
        ErrorData::internal_error("the session host dropped the request unanswered", None)
    })?
}

/// Serve `host`'s session to every client that connects to `listener`, each
/// over an MCP connection of its own (a comm(ed)it window's agent socket, which
/// [`crate::proxy::run`] connects stdio to). Returns only when accepting fails.
/// Every connection funnels its work into the host's one queue, so the agent,
/// its subagents and any hook clients serialize.
pub async fn serve_socket(
    listener: UnixListener,
    host: Arc<dyn SessionHost>,
) -> std::io::Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        // new_hosted() waits for the host to answer a first job, which must not
        // hold up the next client.
        tokio::spawn(serve_connection(stream, host.clone()));
    }
}

async fn serve_connection(stream: UnixStream, host: Arc<dyn SessionHost>) {
    let server = match CommeditServer::new_hosted(host).await {
        Ok(server) => server,
        Err(err) => {
            tracing::warn!(error = %err.message, "the session host refused a connection");
            return;
        }
    };
    match server.serve(stream).await {
        Ok(service) => {
            let _ = service.waiting().await;
        }
        Err(err) => tracing::warn!(error = %err, "starting an MCP connection"),
    }
}
