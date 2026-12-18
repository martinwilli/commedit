//! A server bound to a host that owns its one session, the way a comm(ed)it
//! window serves its own: the tool work travels to the host's thread as jobs.
//! A mutation lands; a write is refused while the host has unsaved edits but a
//! read (and a dry run) is not; a foreign session id and the lifecycle tools
//! are refused; the instructions name the window's session.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use commedit_engine::index_cache::IndexCache;
use commedit_engine::repo::Repo;
use commedit_engine::trash::Trash;
use commedit_mcp::dto::{
    AbsorbWorkingCopyReq, EditMessageReq, ListHistoryReq, OpenSessionReq, ReloadRepoReq,
};
use commedit_mcp::error::invalid;
use commedit_mcp::host::{Access, SessionHost, SessionJob};
use commedit_mcp::server::CommeditServer;
use common::{expect_err, git, git_log_subjects, init_repo, open_server, sel};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::{ErrorData, ServerHandler};
use tempfile::TempDir;

/// What the test host refuses a write with while `dirty`.
const UNSAVED: &str = "the window has unsaved edits (message)";

/// A stand-in for the window: owns the Repo and Trash on a dedicated thread
/// (the window's main thread) and runs the jobs there in order, refusing a
/// write while `dirty` is set.
struct TestHost {
    jobs: mpsc::Sender<(Access, SessionJob)>,
    dirty: Arc<AtomicBool>,
}

impl TestHost {
    fn spawn(mut repo: Repo) -> Arc<Self> {
        let (jobs, queue) = mpsc::channel::<(Access, SessionJob)>();
        let dirty = Arc::new(AtomicBool::new(false));
        let unsaved = dirty.clone();
        std::thread::spawn(move || {
            let mut trash = Trash::new();
            for (access, job) in queue {
                if access == Access::Write && unsaved.load(Ordering::SeqCst) {
                    job(Err(invalid(UNSAVED)));
                } else {
                    job(Ok((&mut repo, &mut trash)));
                }
            }
        });
        Arc::new(Self { jobs, dirty })
    }

    fn set_dirty(&self, dirty: bool) {
        self.dirty.store(dirty, Ordering::SeqCst);
    }
}

impl SessionHost for TestHost {
    fn submit(&self, access: Access, job: SessionJob) -> Result<(), ErrorData> {
        self.jobs
            .send((access, job))
            .map_err(|_| ErrorData::internal_error("the window is gone", None))
    }
}

/// A server hosted by a [`TestHost`] over the checked-out branch at `dir`.
async fn hosted(dir: &Path) -> (CommeditServer, Arc<TestHost>) {
    let host = TestHost::spawn(Repo::open(dir).expect("opening the scratch repo"));
    let server = CommeditServer::new_hosted(host.clone())
        .await
        .expect("the host is up");
    (server, host)
}

/// A (`main`) with block A, then B adding block B, both in `f.txt`.
fn two_commit_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    init_repo(
        tmp.path(),
        &[
            ("f.txt", "a1\nAAA\na2\n", "A"),
            ("f.txt", "a1\nAAA\na2\nb1\nBBB\nb2\n", "B"),
        ],
    );
    tmp
}

fn reword_head(dir: &Path, session: &str, message: &str) -> EditMessageReq {
    EditMessageReq {
        session: sel(session),
        commit: git(dir, &["rev-parse", "HEAD"]),
        message: message.into(),
    }
}

fn absorb(dry_run: bool) -> AbsorbWorkingCopyReq {
    AbsorbWorkingCopyReq {
        session: sel("main"),
        paths: None,
        dry_run,
    }
}

#[tokio::test]
async fn a_mutation_lands_through_the_host() {
    let tmp = two_commit_repo();
    let dir = tmp.path();
    let (server, _host) = hosted(dir).await;

    server
        .edit_message(Parameters(reword_head(dir, "main", "B (hosted)")))
        .await
        .expect("the reword lands");
    assert_eq!(git_log_subjects(dir), vec!["B (hosted)", "A"]);
}

#[tokio::test]
async fn a_write_is_refused_while_dirty_but_a_read_is_not() {
    let tmp = two_commit_repo();
    let dir = tmp.path();
    let (server, host) = hosted(dir).await;
    std::fs::write(dir.join("f.txt"), "a1\nXA\na2\nb1\nBBB\nb2\n").unwrap();
    host.set_dirty(true);

    // Writes come back with the host's refusal, and change nothing.
    let err = expect_err(
        server
            .edit_message(Parameters(reword_head(dir, "main", "B (hosted)")))
            .await,
    );
    assert_eq!(err.message, UNSAVED);
    let err = expect_err(server.absorb_working_copy(Parameters(absorb(false))).await);
    assert_eq!(err.message, UNSAVED);
    assert_eq!(git_log_subjects(dir), vec!["B", "A"]);
    assert_eq!(git(dir, &["status", "--porcelain"]), "M f.txt");

    // Reads, and a dry run, go through.
    let history = server
        .list_history(Parameters(ListHistoryReq {
            session: sel("main"),
            limit: None,
            offset: None,
            fields: None,
            working_copy: None,
        }))
        .await
        .expect("a read is never refused");
    assert_eq!(history.0.commits.len(), 2);
    let preview = server
        .absorb_working_copy(Parameters(absorb(true)))
        .await
        .expect("a dry run only reads")
        .0;
    assert_eq!(preview.plan.len(), 1);
    assert_eq!(preview.plan[0].subject, "A");

    // Once the user saved, the same write lands.
    host.set_dirty(false);
    server
        .absorb_working_copy(Parameters(absorb(false)))
        .await
        .expect("the absorb lands");
    assert_eq!(git(dir, &["show", "main~1:f.txt"]), "a1\nXA\na2");
    assert_eq!(git(dir, &["status", "--porcelain"]), "");
}

#[tokio::test]
async fn a_foreign_session_id_is_refused() {
    let tmp = two_commit_repo();
    let dir = tmp.path();
    let (server, _host) = hosted(dir).await;

    let err = expect_err(
        server
            .edit_message(Parameters(reword_head(dir, "feature", "B (hosted)")))
            .await,
    );
    assert!(
        err.message.contains("'feature'") && err.message.contains("session 'main'"),
        "message: {}",
        err.message
    );
    assert_eq!(git_log_subjects(dir), vec!["B", "A"]);
}

#[tokio::test]
async fn the_session_lifecycle_belongs_to_the_window() {
    let tmp = two_commit_repo();
    let dir = tmp.path();
    git(dir, &["branch", "feature"]);
    let (server, _host) = hosted(dir).await;

    let listed = server.list_sessions().await.expect("list_sessions").0;
    assert_eq!(listed.sessions.len(), 1);
    assert_eq!(listed.sessions[0].session, "main");
    assert!(listed.sessions[0].worktree_bound);

    let refusals = [
        expect_err(
            server
                .open_session(Parameters(OpenSessionReq {
                    branch: "feature".into(),
                }))
                .await,
        ),
        expect_err(server.close_session(Parameters(sel("main"))).await),
        expect_err(
            server
                .reload_repo(Parameters(ReloadRepoReq {
                    session: sel("main"),
                    path: None,
                    branch: None,
                }))
                .await,
        ),
    ];
    for err in refusals {
        assert!(
            err.message.contains("bound to a comm(ed)it window"),
            "message: {}",
            err.message
        );
    }
}

#[tokio::test]
async fn the_instructions_name_the_window_session() {
    let tmp = two_commit_repo();
    let dir = tmp.path();
    git(dir, &["branch", "feature"]);

    let (server, _host) = hosted(dir).await;
    let text = server.get_info().instructions.unwrap_or_default();
    assert!(text.contains("serves only that window's session, `main`"));
    assert!(!text.contains("off-worktree, so"));

    // Off-worktree, the files on disk belong to another branch.
    let repo = Repo::open_branch(dir, IndexCache::Disabled, Some("feature")).unwrap();
    let server = CommeditServer::new_hosted(TestHost::spawn(repo))
        .await
        .expect("the host is up");
    let text = server.get_info().instructions.unwrap_or_default();
    assert!(text.contains("`feature` off-worktree"));

    // A standalone server says nothing about a window.
    let text = open_server(dir).get_info().instructions.unwrap_or_default();
    assert!(!text.contains("Window session"));
}
