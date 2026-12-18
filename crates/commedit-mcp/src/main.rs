//! commedit-mcp — an MCP (Model Context Protocol) stdio server over the
//! commedit engine, exposing history editing to AI agents.
//!
//! Launched per repository: `commedit-mcp [path] [branch]` (path defaults to
//! `.`, resolved like the GTK app via the engine's `find_git_root`; an optional
//! branch edits a branch that need not be checked out — see
//! `commedit_engine::cli`). The MCP client owns the process lifecycle — one
//! server instance is one editing session.
//!
//! With `COMMEDIT_UI_SOCKET` set (a comm(ed)it window's agent socket) it opens
//! no session but proxies stdio to the window, which serves its own; the path
//! and branch arguments are then ignored (see `commedit_mcp::proxy`).
//!
//! `--ui-context` and `--ui-refresh` run a hook client against that window
//! instead (see `commedit_mcp::hook`): they print the window's context, or
//! nothing, and exit 0 whatever happens.

use std::path::Path;

use anyhow::{Context, Result};
use commedit_mcp::hook::{self, Hook};
use rmcp::transport::stdio;
use rmcp::ServiceExt;

/// The comm(ed)it window's agent socket, if `COMMEDIT_UI_SOCKET` names one.
fn ui_socket() -> Option<std::ffi::OsString> {
    std::env::var_os("COMMEDIT_UI_SOCKET").filter(|s| !s.is_empty())
}

#[tokio::main]
async fn main() -> Result<()> {
    // A hook client says nothing but its answer, not even on stderr, and never
    // fails: without a window to ask, a hook is just a no-op.
    if let Some(hook) = std::env::args().nth(1).as_deref().and_then(Hook::from_arg) {
        if let Some(socket) = ui_socket() {
            if let Some(text) = hook::run(hook, Path::new(&socket), hook::TIMEOUT).await {
                println!("{text}");
            }
        }
        std::process::exit(0);
    }

    // stdout is the JSON-RPC channel; all diagnostics go to stderr.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();

    if let Some(socket) = ui_socket() {
        let proxied =
            commedit_mcp::proxy::run(Path::new(&socket), tokio::io::stdin(), tokio::io::stdout())
                .await;
        // Exit right here: a read still blocked on stdin would otherwise hold
        // up the runtime's shutdown.
        if let Err(err) = proxied {
            eprintln!("Error: {err:#}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let (path, branch) = commedit_engine::cli::parse_repo_and_branch(&args);

    // Repo::open does blocking git/jj work; keep it off the async runtime. Use the
    // index cache so repeated launches against the same repo skip rebuilding jj's
    // commit index from scratch (see `commedit_engine::index_cache`).
    let repo = tokio::task::spawn_blocking(move || {
        commedit_engine::repo::Repo::open_branch(
            &path,
            commedit_engine::index_cache::IndexCache::Default,
            branch.as_deref(),
        )
    })
    .await
    .context("opening repository")??;
    tracing::info!(root = %repo.workspace_root().display(), "repository opened");

    let server = commedit_mcp::server::CommeditServer::new(repo);
    // Grab the registry handle before `serve` consumes the server, so every
    // session's index cache can be flushed at clean shutdown (the engine's `Drop`
    // is the backstop).
    let sessions = server
        .sessions_handle()
        .expect("a standalone server keeps a session registry");
    let service = server.serve(stdio()).await.context("starting MCP server")?;
    service.waiting().await.context("serving MCP")?;

    // Persist each session's (now up-to-date) jj index back to the cache. Blocking
    // file IO, so keep it off the async runtime.
    tokio::task::spawn_blocking(move || {
        sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flush_all_caches();
    })
    .await
    .ok();
    Ok(())
}
