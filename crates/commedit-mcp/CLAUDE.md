# commedit-mcp

MCP stdio server over the engine (binary `commedit-mcp`). A **lib + thin bin**,
so tool handlers are integration-tested directly (`tests/*.rs`). Depends on
`commedit-engine`, `rmcp`, `serde_yaml`. The repository logic lives in the engine
(see `crates/commedit-engine/CLAUDE.md`); this crate is the agent-facing surface,
which is a **superset of the GTK app**. What only the binary needs (its logging,
the stdio transport and `proxy.rs`) sits behind the default `cli` feature,
which the bin and the proxy's tests require; the GTK app links the lib with
`default-features = false`.

```sh
cargo run -p commedit-mcp -- /path/to/repo   # MCP server on stdio (defaults to ".")
COMMEDIT_UI_SOCKET=$XDG_RUNTIME_DIR/commedit/<pid>.sock cargo run -p commedit-mcp   # proxy to a window
```

## Multi-tenant sessions (`session.rs`, `server.rs`)

The MCP server is **multi-tenant**: one server hosts several independent editing sessions over the *one* repository it launched against, addressable per tool call. Where they live is `CommeditServer`'s `Backend`: standalone it is `Backend::Registry`, a `SessionRegistry` (`Arc<Mutex<…>>`), while a server a comm(ed)it window hosts is `Backend::Hosted` (see *Window-hosted sessions* below). The registry holds a `root` (the launch worktree, for branch/worktree resolution) plus `slots: HashMap<id, Arc<SessionSlot>>`, where `SessionSlot { repo: Mutex<Repo>, trash: Mutex<Trash> }` (the engine's `trash::Trash`). The engine is already multi-tenant-safe (each `Repo` owns its `TempDir`/git-dir/settings; the shared ODB is append-only; distinct branches export to distinct refs; the index-cache `flock` degrades gracefully) — no engine locking changes.

> **Ref-export confinement is per-session, scoped to jj-tracked refs.** Several sessions share the *one* git common-dir, so its `refs/heads/*` are global to all of them. `protect_unrelated_heads` (the backstop that reverts a leaked bookmark move) must therefore look only at refs *this* session's jj actually imported (`view().git_refs()`): the scoped import (`import_some_refs`) means jj can only ever move a ref it tracks, so a branch another session owns — never imported here — must be left alone, not force-restored to this session's stale snapshot. Without that scoping, two concurrent sessions clobber each other's branch refs back to an earlier tip (a silent revert with a dirty worktree); `tests/refrace_repro.rs` is the regression guard. The editable-branch bridge (`bridge_branches_to_git`) is already race-safe via its per-branch compare-and-swap against `before`.

- **Three-tiered locking** (in `with_session`'s registry path, `run_registered`): the registry lock is held only to look up + `Arc::clone` the slot (short), the per-session repo mutex is held across the blocking jj work (single-writer-per-session, so different sessions run in parallel), git-level safety is the engine's. The one added rule: a (repo, branch) already live in a slot can't be opened twice (mirrors the engine's "branch checked out in another worktree" refusal). Never hold the registry lock while taking a repo lock (the deadlock-freedom invariant — `sessions_view` and `reload_repo` are written around it).
- **Read vs. write access.** A handler whose work may change the session (any rewrite, undo/redo/jump, resolving or aborting a conflict, committing, folding or discarding the working copy) runs it through `with_session_mut`, a read through `with_session`; a `dry_run` only reads, so those handlers route on the flag. Standalone both take the same path; the split is for a host that shares the session with a UI, which must hold writes back while the user has unsaved edits and refresh after one.
- **Branch-keyed addressing.** The session id *is* the edited branch's short-name (`session_id_for`); a detached/unborn HEAD reserves the id `"HEAD"`. `open_session(branch)` looks up `worktree_for_branch` and anchors the `Repo` at that worktree (worktree-bound) or at `root` (off-worktree) — git's branch→worktree mapping decides, never the caller. `reload_repo(session, …)` retargets one slot and **re-keys** it when the branch changes (refusing a collision). `close_session` refuses the last slot (the registry is never empty).
- **Required selector.** Every session-operating tool takes a required `session` via a flattened `SessionSel` DTO (the 9 argument-less tools use `Parameters<SessionSel>` directly); `list_sessions`/`open_session` need none. There is no implicit default, not even on a window-hosted server, which serves exactly one session.

## Window-hosted sessions (`host.rs`, `proxy.rs`)

A comm(ed)it window serves its *own* session to agents, so their edits land live in the window and stay undoable from it. The window's `Repo` never leaves the GTK main thread, so the work travels to the Repo instead: `CommeditServer::new_hosted(host)` builds a server over a `SessionHost`, and `with_session[_mut]` wrap each tool call's closure (plus the `sync_to_git_head()` pre-step, a check that the requested id is the window's current `session_id_for`, and a refusal while `Repo::head_state()` finds HEAD off the window's branch, where the pre-step fails, or the branch rewritten, which it would import though the window can't follow; `host::head_refusal` words that, for the window's `ui_refresh` too) into a `SessionJob` the host calls once, with the session or with its refusal. The result comes back over a oneshot, so a refusal (the user's unsaved edits) is an ordinary tool error. `Access` tells a read from a write, so the host can refuse writes and refresh after them.

- **Lifecycle refusals.** `list_sessions` lists the one session; `open_session`, `close_session` and `reload_repo` are refused (the window owns its session; the user reloads with the window's Reload button).
- **Instructions.** `new_hosted` runs one read job before serving to build that connection's instructions: the `INSTRUCTIONS` plus a paragraph naming the window's session, the unsaved-edit refusal, the window tools, and (off-worktree) that the files on disk belong to another branch. So the host's job consumer must already be running.
- **Window tools** (`tools/ui.rs`, `router_ui`, routed only by `new_hosted`). `ui_context` reports what the window shows (`UiContextResp`: session, editable branches, `mode`, the selected commits or working-copy entry, the text selected in the message editor or a diff with its file and line ranges, the unsaved edits, and with `full` the editor's whole text); `ui_refresh` has the window catch up with the files on disk and with git (`UiRefreshResp { changed, deferred }`). Both go to the host as `SessionHost::ui_context` / `ui_refresh`, answered over a `UiReply` oneshot in order with the jobs; the defaults refuse, for a host without a window. The window builds the DTOs itself, so their caps (4 KiB of selected text, 64 KiB of `detail`) are its to honour.
- **The socket.** `host::serve_socket(listener, host)` accepts on a `UnixListener` and serves each connection in a task of its own (`new_hosted` waits on the host, which must not stall the next accept). The agent, its subagents and hook clients all funnel into the host's one queue, so they serialize. The GTK side is `crates/commedit-gtk/src/agent_host.rs`.
- **Proxy mode.** With `COMMEDIT_UI_SOCKET` set (non-empty), `main` opens no session: `proxy::run(socket, stdin, stdout)` pipes stdio to the window's socket until the window closes the connection (after the client hung up, or because the window went away), ignoring the path/branch arguments. An unreachable socket is an error (exit 1), never a fallback to a standalone session, which would silently fork a second session behind the window. This is how the installed plugin reaches a window with no extra configuration.

## DTO boundary & tools

- **DTO boundary** — `dto.rs`/`convert.rs`: no jj-lib types cross the MCP boundary; engine types are converted to plain serializable DTOs. Results are YAML-wrapped in `wrapper.rs`.
- **Tools** live in `tools/{read,mutate,workcopy,conflict,ops,ui}.rs` (`tools/mod.rs` ties them together); the router and `#[tool]` dispatch are in `server.rs`. `error.rs` is the shared error type.
- The MCP surface is a **superset of the GTK app** — it exposes everything the UI can do plus the `PartialSelection`-based partial commit/squash that has no GTK counterpart.
- **`squash_working_copy` previews and echoes.** `dry_run` builds the fold and throws it away; `dest_changes` reports the destination's tree before vs after, on every dry run and on any real fold that used the `patches` tier (the one tier whose result can differ from its intent — see the engine guide's *A fold is a 3-way merge*). Because the mutation outcome is `#[serde(flatten)]`ed into `SquashWorkingCopyResp`, it is an `Option` that simply omits `status` on a preview; `tests/workcopy.rs` asserts that wire form.

## Tests

`tests/*.rs` exercise the tool handlers directly (lib, not over stdio), with scratch repos via `tests/common/mod.rs`. Each file is its own binary (`cargo test --test <name>`): e.g. `tests/handlers.rs`, `tests/sessions.rs`, `tests/workcopy.rs`, `tests/conflict_loop.rs`, `tests/retarget.rs`, `tests/off_worktree.rs`, and the cross-session `tests/refrace_repro.rs` race guard. `tests/hosted.rs` drives a hosted server over `common::TestHost` (a Repo on a thread of its own, standing in for the window, whose window shows the branch tip selected and catches up like the real one), and `tests/proxy.rs` runs `proxy::run` against such a host behind `serve_socket` on a temp socket, speaking raw JSON-RPC.

## See also

- `plugin/CLAUDE.md` — the Claude Code plugin that bundles this server.
- `dogfood/CLAUDE.md` — the teacher↔student tournament that stress-tests this MCP surface and the bundled operator agent / skills.
