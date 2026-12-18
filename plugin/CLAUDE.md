# plugin

The Claude Code plugin that bundles `commedit-mcp` as an MCP server.

**Read [`plugin/README.md`](README.md) *Developing locally* first** — it has the
full build/install paths. This file is just the gotchas that bite when
dogfooding from inside Claude Code.

## Layout

- `agents/commedit-operator.md` — the bundled history-editing subagent.
- `skills/*/SKILL.md` — the bundled workflow skills (`commit-as-you-go`, `revise-commit`, `reorder-and-squash`, `insert-and-revert`, `resolve-conflicts`, `review-and-recover`, `work-in-worktree`).
- `hooks/` — `hooks.json` + `on-worktree-enter.sh` (reminds the agent to retarget on worktree entry), plus the two comm(ed)it window hooks: `ui-context.sh` (`UserPromptSubmit`) prints the window's context into each prompt, `ui-refresh.sh` (`PostToolUse` after `Edit`/`Write`/`MultiEdit`/`NotebookEdit`/`Bash`) has the window catch up with disk and git. Both run `launch.sh --ui-context` / `--ui-refresh` (the `commedit-mcp` hook clients, see `crates/commedit-mcp/CLAUDE.md`) and are no-ops without `COMMEDIT_UI_SOCKET`, which only a window's agent terminal sets; they always exit 0 and give up within 2 s, so they never block or hold up a prompt. An older binary takes the flag for a branch name and fails, which the scripts swallow, so a stale build just stays quiet.
- `bin/launch.sh` — runtime launcher; picks `commedit-mcp-<os>-<arch>`, forwarding the repository path or a hook client's `--ui-*` flag. The binaries themselves are git-ignored and injected by the release workflow (a source checkout has none).
- `.mcp.json` — declares the `commedit` MCP server. `.claude-plugin/plugin.json` is the manifest (note its `version`, below).
- **No `marketplace.json` is tracked here.** The release workflow generates it per tag from `plugin.json` plus the zip's digest and deploys it to GitHub Pages, where users register it (`https://martinwilli.github.io/commedit/marketplace.json`). It has to be Pages: Claude Code *clones* any `https://github.com/…` URL as a git repo instead of fetching it as a manifest, so the release asset can't serve as the marketplace. Details in the header comment of `.github/workflows/release.yml`.

## In a comm(ed)it window

The GTK app's Claude pane runs plain `claude` with `COMMEDIT_UI_SOCKET` in its environment, so this plugin carries everything else. **Proxy mode:** the same `.mcp.json` server opens no session of its own there, `commedit-mcp` pipes its stdio to the window's socket instead, so every tool, skill and the operator agent work on the window's session (mechanics in `crates/commedit-mcp/CLAUDE.md`). The two window hooks above add the window's context to each prompt and have it catch up after edits. Claude Code passes the variable on to the MCP server and to the hooks as is. Any terminal with the variable exported works the same.

**The plugin floor.** The window greys out its Claude toggle unless the installed plugin is at least `AGENT_PLUGIN_MIN` (`crates/commedit-gtk/src/agent_pane.rs`), the oldest release that speaks the window's protocol (proxy mode and the window hooks): an older one ignores `COMMEDIT_UI_SOCKET` and would open a standalone session behind the window. The plugin's version is the release tag (see `RELEASING.md`), so the floor names a release. **Bump it whenever the protocol between the window and the plugin changes** (the socket, the `ui_*` tools, the hook clients or the hooks themselves) in a way an older plugin can't speak, setting it to the release that will ship the change.

**Dev loop.** To run the pane against this checkout instead, start the window with `COMMEDIT_PLUGIN_DIR=<checkout>/plugin` (with a fresh binary in `bin/`, as below): it skips the installed-plugin check and runs `claude --plugin-dir <dir>`, which replaces the installed `commedit` plugin for that session (one MCP server, not two).

## Rebuild gotchas (dogfooding)

A source checkout has **no binaries** in `bin/` — build yours first:

```sh
cargo build --release -p commedit-mcp
rm -f plugin/bin/commedit-mcp-linux-x86_64        # rm BEFORE cp — see below
cp target/release/commedit-mcp plugin/bin/commedit-mcp-linux-x86_64
```

- **`rm` before `cp`.** A running dogfooded `commedit` server holds the old binary open, so a plain `cp` fails with `Text file busy`. Unlinking first lets the running process keep its old inode while the new build lands at a fresh one. The still-running server keeps serving the *previous* build until you restart.
- **`--plugin-dir plugin` is the quick loop.** It reads `plugin/` in place — no marketplace, no snapshot, no `version` dance — so each relaunch picks up your current source (rebuilt binary *or* an edited agent/skill/prompt `.md`).
- **A persistent install caches a snapshot.** `claude plugin update` keys off `plugin.json`'s `version`: when it's **unchanged** (the usual mid-development case) the update is a **silent no-op** — it reports success and copies nothing, so an agent-only edit stays invisible. To force a fresh snapshot of the *same* version, **uninstall + install** (or bump `version`), then **restart** Claude Code — a refreshed snapshot never reaches an already-running session.
