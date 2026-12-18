//! Proxy mode: `proxy::run` pipes an MCP client's stdio to a window's agent
//! socket, served by `host::serve_socket` over a [`TestHost`]. Tool calls
//! reach the window's session; the proxy ends when the client hangs up or the
//! window goes away, and fails (never serving a session of its own) when there
//! is no window.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use commedit_engine::repo::Repo;
use commedit_mcp::host::serve_socket;
use commedit_mcp::proxy;
use common::{git, git_log_subjects, init_repo, TestHost};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::net::UnixListener;
use tokio::task::JoinHandle;

/// The client end of a proxy: newline-delimited JSON-RPC, as over stdio.
struct Client {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Client {
    async fn send(&mut self, msg: Value) {
        let line = format!("{msg}\n");
        self.writer.write_all(line.as_bytes()).await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        self.reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    }

    /// Send request `id` and return its response.
    async fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let response = self.recv().await;
        assert_eq!(response["id"], id, "response: {response}");
        response
    }

    async fn initialize(&mut self) -> Value {
        let response = self
            .request(
                1,
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "proxy-test", "version": "0"},
                }),
            )
            .await;
        self.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        response
    }
}

/// A proxy to the socket at `path`, run as stdio would drive it.
fn spawn_proxy(path: PathBuf) -> (Client, JoinHandle<anyhow::Result<()>>) {
    let (client, stdio) = tokio::io::duplex(64 * 1024);
    let (reader, writer) = tokio::io::split(client);
    let (input, output) = tokio::io::split(stdio);
    let proxy = tokio::spawn(async move { proxy::run(&path, input, output).await });
    let client = Client {
        reader: BufReader::new(reader),
        writer,
    };
    (client, proxy)
}

/// Serve the checked-out branch at `dir` on a socket in `sockets`.
fn spawn_window(dir: &Path, sockets: &Path) -> PathBuf {
    let path = sockets.join("window.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let host = TestHost::spawn(Repo::open(dir).expect("opening the scratch repo"));
    tokio::spawn(serve_socket(listener, host));
    path
}

async fn finished(proxy: JoinHandle<anyhow::Result<()>>) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(10), proxy)
        .await
        .expect("the proxy finishes")
        .unwrap()
}

#[tokio::test]
async fn tool_calls_reach_the_window_session() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    init_repo(dir, &[("f.txt", "a\n", "A"), ("f.txt", "a\nb\n", "B")]);
    let sockets = TempDir::new().unwrap();
    let (mut client, proxy) = spawn_proxy(spawn_window(dir, sockets.path()));

    let init = client.initialize().await;
    let instructions = init["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("serves only that window's session, `main`"),
        "instructions: {instructions}"
    );

    let commit = git(dir, &["rev-parse", "HEAD"]);
    let response = client
        .request(
            2,
            "tools/call",
            json!({
                "name": "edit_message",
                "arguments": {"session": "main", "commit": commit, "message": "B (proxied)"},
            }),
        )
        .await;
    assert!(response.get("error").is_none(), "response: {response}");
    assert_eq!(git_log_subjects(dir), vec!["B (proxied)", "A"]);

    // The client hangs up: the proxy closes its side and finishes.
    drop(client);
    finished(proxy).await.expect("a clean shutdown");
}

#[tokio::test]
async fn the_proxy_ends_when_the_window_goes_away() {
    let sockets = TempDir::new().unwrap();
    let path = sockets.path().join("window.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (_client, proxy) = spawn_proxy(path);

    // The window accepts, then closes, while the client keeps its end open.
    drop(listener.accept().await.unwrap());
    finished(proxy).await.expect("a clean shutdown");
}

#[tokio::test]
async fn without_a_window_the_proxy_fails() {
    let sockets = TempDir::new().unwrap();
    let path = sockets.path().join("gone.sock");
    let (_client, proxy) = spawn_proxy(path.clone());

    let err = finished(proxy).await.expect_err("nothing to connect to");
    assert!(
        format!("{err:#}").contains(&path.display().to_string()),
        "error: {err:#}"
    );
}
