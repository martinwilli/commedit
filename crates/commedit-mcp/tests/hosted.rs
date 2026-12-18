//! A server bound to a host that owns its one session, the way a comm(ed)it
//! window serves its own: the tool work travels to the host's thread as jobs.
//! A mutation lands; a write is refused while the host has unsaved edits but a
//! read (and a dry run) is not; a foreign session id and the lifecycle tools
//! are refused, and so is HEAD off the window's branch or its history
//! rewritten behind the window's back; the instructions name the window's
//! session. Only a hosted server has the
//! window tools: what it shows, and catching it up.

mod common;

use std::path::Path;
use std::sync::Arc;

use commedit_engine::index_cache::IndexCache;
use commedit_engine::repo::Repo;
use commedit_mcp::dto::{
    AbsorbWorkingCopyReq, EditMessageReq, ListHistoryReq, OpenSessionReq, ReloadRepoReq,
    UiContextReq,
};
use commedit_mcp::server::CommeditServer;
use common::{expect_err, git, git_log_subjects, init_repo, open_server, sel, TestHost, UNSAVED};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::ServerHandler;
use tempfile::TempDir;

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

#[tokio::test]
async fn history_rewritten_behind_the_window_is_refused() {
    let tmp = two_commit_repo();
    let dir = tmp.path();
    let (server, _host) = hosted(dir).await;

    git(dir, &["commit", "-q", "--amend", "-m", "B amended"]);
    let err = expect_err(
        server
            .list_history(Parameters(ListHistoryReq {
                session: sel("main"),
                limit: None,
                offset: None,
                fields: None,
                working_copy: None,
            }))
            .await,
    );
    assert!(
        err.message.contains("Reload the window"),
        "message: {}",
        err.message
    );
    let err = expect_err(
        server
            .edit_message(Parameters(reword_head(dir, "main", "B again")))
            .await,
    );
    assert!(
        err.message.contains("Reload the window"),
        "message: {}",
        err.message
    );
    assert_eq!(git_log_subjects(dir), vec!["B amended", "A"]);
}

#[tokio::test]
async fn head_off_the_window_branch_is_refused() {
    let tmp = two_commit_repo();
    let dir = tmp.path();
    let (server, _host) = hosted(dir).await;
    let list = || ListHistoryReq {
        session: sel("main"),
        limit: None,
        offset: None,
        fields: None,
        working_copy: None,
    };

    // A rebase running: the window waits for HEAD to come back.
    git(dir, &["checkout", "-q", "--detach", "HEAD~1"]);
    let err = expect_err(server.list_history(Parameters(list())).await);
    assert!(
        err.message.contains("detached from branch 'main'") && err.message.contains("retry"),
        "message: {}",
        err.message
    );
    git(dir, &["checkout", "-q", "main"]);
    server.list_history(Parameters(list())).await.unwrap();

    // Another branch only a Reload picks up.
    git(dir, &["checkout", "-q", "-b", "other"]);
    let err = expect_err(server.list_history(Parameters(list())).await);
    assert!(
        err.message.contains("branch 'other'") && err.message.contains("Reload the window"),
        "message: {}",
        err.message
    );
    assert!(!err.message.contains("Some("), "message: {}", err.message);
}

#[tokio::test]
async fn the_window_tells_what_it_shows() {
    let tmp = two_commit_repo();
    let dir = tmp.path();
    let (server, host) = hosted(dir).await;
    assert!(server.get_tool("ui_context").is_some());
    assert!(server.get_tool("ui_refresh").is_some());

    let shown = server
        .ui_context(Parameters(UiContextReq::default()))
        .await
        .expect("ui_context")
        .0;
    assert_eq!(shown.session, "main");
    assert_eq!(shown.editable_branches, vec!["main"]);
    assert_eq!(shown.selected.len(), 1);
    assert_eq!(shown.selected[0].subject, "B");
    assert!(shown.detail.is_none());
    assert!(!shown.unsaved.message);

    // Unsaved edits are reported, and full adds the editor's text.
    host.set_dirty(true);
    let shown = server
        .ui_context(Parameters(UiContextReq { full: true }))
        .await
        .expect("ui_context")
        .0;
    assert!(shown.unsaved.message);
    assert_eq!(shown.detail.expect("full").message_text, "B\n");
}

#[tokio::test]
async fn the_window_catches_up_with_git_and_disk() {
    let tmp = two_commit_repo();
    let dir = tmp.path();
    let (server, _host) = hosted(dir).await;

    let refreshed = server.ui_refresh().await.expect("ui_refresh").0;
    assert!(
        !refreshed.changed,
        "nothing happened behind the window's back"
    );

    // A commit made with plain git, then an edit on disk.
    std::fs::write(dir.join("g.txt"), "g\n").unwrap();
    git(dir, &["add", "g.txt"]);
    git(dir, &["commit", "-q", "-m", "C"]);
    std::fs::write(dir.join("f.txt"), "a1\nXA\na2\nb1\nBBB\nb2\n").unwrap();
    let refreshed = server.ui_refresh().await.expect("ui_refresh").0;
    assert!(refreshed.changed);
    assert!(!refreshed.deferred);
    let shown = server
        .ui_context(Parameters(UiContextReq::default()))
        .await
        .expect("ui_context")
        .0;
    assert_eq!(shown.selected[0].subject, "C");

    assert!(!server.ui_refresh().await.expect("ui_refresh").0.changed);
}

#[tokio::test]
async fn a_standalone_server_has_no_window() {
    let tmp = two_commit_repo();
    let server = open_server(tmp.path());
    assert!(server.get_tool("ui_context").is_none());
    assert!(server.get_tool("ui_refresh").is_none());

    let err = expect_err(server.ui_context(Parameters(UiContextReq::default())).await);
    assert!(
        err.message.contains("not attached"),
        "message: {}",
        err.message
    );
}
