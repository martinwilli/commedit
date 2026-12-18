//! The window of a window-hosted server: what it shows the user, and telling
//! it to catch up with changes made behind its back. Routed only on a server
//! `new_hosted` built (see `server.rs`).

use rmcp::handler::server::wrapper::Parameters;
use rmcp::{tool, tool_router, ErrorData};

use crate::dto::{UiContextReq, UiContextResp, UiRefreshResp};
use crate::host::{self, no_window};
use crate::server::{Backend, CommeditServer};
use crate::wrapper::Yaml;

#[tool_router(router = router_ui, vis = "pub")]
impl CommeditServer {
    #[tool(
        description = "What the comm(ed)it window shows the user right now: its session, the selected commits (or working-copy entry), the text the user selected in the commit message or the diff (with file and line numbers), and the unsaved edits that block your mutations. full=true adds the editor's whole message and diff text, unsaved edits included. Read it when the user refers to what they see or selected."
    )]
    pub async fn ui_context(
        &self,
        Parameters(req): Parameters<UiContextReq>,
    ) -> Result<Yaml<UiContextResp>, ErrorData> {
        match &self.backend {
            Backend::Hosted(host) => host::ask(|reply| host.ui_context(req.full, reply))
                .await
                .map(Yaml),
            Backend::Registry(_) => Err(no_window()),
        }
    }

    #[tool(
        description = "Make the comm(ed)it window catch up with the files on disk and with git: call it after editing files or running plain git (a commit on top of HEAD), so the user sees the change (in Claude Code the commedit plugin does this after each edit). Reports whether anything changed, and whether the window holds the change back until the user saved or discarded their unsaved edits. History rewritten behind the window's back (an amend, a rebase, a reset) can't be caught up: the user has to Reload the window."
    )]
    pub async fn ui_refresh(&self) -> Result<Yaml<UiRefreshResp>, ErrorData> {
        match &self.backend {
            Backend::Hosted(host) => host::ask(|reply| host.ui_refresh(reply)).await.map(Yaml),
            Backend::Registry(_) => Err(no_window()),
        }
    }
}
