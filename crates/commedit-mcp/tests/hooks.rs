//! The hook clients against a window's socket, served by `host::serve_socket`
//! over a [`TestHost`]: `--ui-context` prints the window's context as one
//! line, `--ui-refresh` has it catch up and prints nothing, and both stay
//! silent and succeed when there is no window to ask, or it doesn't answer.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use commedit_engine::repo::Repo;
use commedit_mcp::hook::{self, Hook};
use commedit_mcp::host::serve_socket;
use common::{git, init_repo, TestHost};
use tempfile::TempDir;
use tokio::net::UnixListener;

/// Serve the checked-out branch at `dir` on a socket in `sockets`.
fn spawn_window(dir: &Path, sockets: &Path) -> PathBuf {
    let path = sockets.join("window.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let host = TestHost::spawn(Repo::open(dir).expect("opening the scratch repo"));
    tokio::spawn(serve_socket(listener, host));
    path
}

/// Run the `commedit-mcp` binary with `arg`, and `socket` as the window.
async fn run_bin(arg: &str, socket: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_commedit-mcp"));
    command.arg(arg).env_remove("COMMEDIT_UI_SOCKET");
    if let Some(socket) = socket {
        command.env("COMMEDIT_UI_SOCKET", socket);
    }
    tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn the_hooks_tell_and_refresh_the_window() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    init_repo(dir, &[("f.txt", "a\n", "A"), ("f.txt", "a\nb\n", "B")]);
    let sockets = TempDir::new().unwrap();
    let socket = spawn_window(dir, sockets.path());

    let context = hook::run(Hook::Context, &socket, hook::TIMEOUT).await;
    let context = context.expect("the window answers");
    assert!(
        context.starts_with("[comm(ed)it window] session=main | selected="),
        "{context}"
    );
    assert!(context.ends_with(" \"B\""), "{context}");

    // A commit with plain git shows once the window caught up.
    std::fs::write(dir.join("g.txt"), "g\n").unwrap();
    git(dir, &["add", "g.txt"]);
    git(dir, &["commit", "-q", "-m", "C"]);
    assert_eq!(hook::run(Hook::Refresh, &socket, hook::TIMEOUT).await, None);
    let context = hook::run(Hook::Context, &socket, hook::TIMEOUT).await;
    assert!(context.expect("an answer").ends_with(" \"C\""));

    // The binary prints the line, and nothing else.
    let output = run_bin("--ui-context", Some(&socket)).await;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.starts_with("[comm(ed)it window] session=main"),
        "{stdout}"
    );
    assert!(stdout.ends_with("\"C\"\n"), "{stdout}");
    assert!(output.stderr.is_empty());
    let output = run_bin("--ui-refresh", Some(&socket)).await;
    assert!(output.status.success());
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
}

#[tokio::test]
async fn without_a_window_the_hooks_are_silent_no_ops() {
    let sockets = TempDir::new().unwrap();
    let gone = sockets.path().join("gone.sock");
    for arg in ["--ui-context", "--ui-refresh"] {
        for socket in [None, Some(gone.as_path())] {
            let output = run_bin(arg, socket).await;
            assert!(output.status.success(), "{arg} {socket:?}");
            assert!(output.stdout.is_empty(), "{arg} {socket:?}");
            assert!(output.stderr.is_empty(), "{arg} {socket:?}");
        }
    }
}

#[tokio::test]
async fn a_window_that_doesnt_answer_is_given_up_on() {
    let sockets = TempDir::new().unwrap();
    let path = sockets.path().join("wedged.sock");
    // Accepts, then never says a word.
    let listener = UnixListener::bind(&path).unwrap();
    let wedged = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        std::future::pending::<()>().await;
    });

    let start = Instant::now();
    let timeout = Duration::from_millis(300);
    assert_eq!(hook::run(Hook::Context, &path, timeout).await, None);
    assert!(start.elapsed() < Duration::from_secs(2));
    wedged.abort();
}
