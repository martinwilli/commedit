//! Serving the one session of a host that owns its [`Repo`], such as a
//! comm(ed)it window: the window's `Repo` never leaves the GTK main thread, so
//! instead of locking it here, each tool call's work travels to the host as a
//! [`SessionJob`] and its result comes back over a oneshot channel.

use commedit_engine::repo::Repo;
use commedit_engine::trash::Trash;
use rmcp::ErrorData;
use tokio::sync::oneshot;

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

/// A host that owns one editing session and runs the tool work against it on
/// its own terms (a GTK window on its main thread, in order). Lets a
/// [`crate::server::CommeditServer`] built by `new_hosted` serve that session
/// instead of its own registry.
pub trait SessionHost: Send + Sync + 'static {
    /// Queue `job`, to be called once the host can run it. Err only when the
    /// host is gone (the window closed), with `job` dropped uncalled.
    fn submit(&self, access: Access, job: SessionJob) -> Result<(), ErrorData>;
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
