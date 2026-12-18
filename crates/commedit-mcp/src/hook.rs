//! The hook clients, `commedit-mcp --ui-context` and `--ui-refresh`: the
//! commedit plugin's Claude Code hooks run them to push what a comm(ed)it
//! window shows into every prompt, and to have the window catch up after each
//! edit. They talk to the window named by `COMMEDIT_UI_SOCKET` as an ordinary
//! MCP client, and stay silent whenever anything is amiss, so a stray hook
//! can never get in the way of the user's prompt.

use std::path::Path;
use std::time::Duration;

use rmcp::model::CallToolRequestParams;
use rmcp::ServiceExt;
use tokio::net::UnixStream;

use crate::dto::{UiContextResp, UiMode};

/// How long a hook may take before it gives up: a busy or wedged window must
/// never stall the user's prompt for long.
pub const TIMEOUT: Duration = Duration::from_secs(2);

/// The context block for a prompt is cut after this many bytes.
const BLOCK_CAP: usize = 1024;

/// What a hook client asks of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hook {
    /// Print what the window shows, as one compact block (`ui_context`).
    Context,
    /// Have the window catch up with the files on disk and with git
    /// (`ui_refresh`), printing nothing.
    Refresh,
}

impl Hook {
    /// The hook a command-line flag asks for, if any.
    pub fn from_arg(arg: &str) -> Option<Self> {
        match arg {
            "--ui-context" => Some(Self::Context),
            "--ui-refresh" => Some(Self::Refresh),
            _ => None,
        }
    }

    fn tool(self) -> &'static str {
        match self {
            Self::Context => "ui_context",
            Self::Refresh => "ui_refresh",
        }
    }
}

/// Run `hook` against the window at `socket` and return what to print, if
/// anything. `None` when the window can't be reached, refuses, doesn't answer
/// within `timeout`, or anything else fails.
pub async fn run(hook: Hook, socket: &Path, timeout: Duration) -> Option<String> {
    tokio::time::timeout(timeout, ask(hook, socket))
        .await
        .ok()
        .flatten()
}

async fn ask(hook: Hook, socket: &Path) -> Option<String> {
    let stream = UnixStream::connect(socket).await.ok()?;
    let client = ().serve(stream).await.ok()?;
    let result = client
        .call_tool(CallToolRequestParams::new(hook.tool()))
        .await
        .ok();
    let _ = client.cancel().await;
    let result = result.filter(|result| result.is_error != Some(true))?;
    match hook {
        Hook::Refresh => None,
        Hook::Context => {
            let yaml = &result.content.first()?.as_text()?.text;
            let context: UiContextResp = serde_yaml::from_str(yaml).ok()?;
            Some(compact(&context))
        }
    }
}

/// What the window shows as one compact block for a prompt, at most
/// [`BLOCK_CAP`] bytes, e.g. `[comm(ed)it window] session=main | selected=…`.
pub fn compact(context: &UiContextResp) -> String {
    let mut cut = false;
    let mut parts = vec![format!("[comm(ed)it window] session={}", context.session)];
    if context.editable_branches.len() > 1 {
        parts[0].push_str(&format!(
            " branches={}",
            context.editable_branches.join(",")
        ));
    }
    match context.mode {
        UiMode::Conflict => parts.push("resolving a conflicted rewrite".into()),
        UiMode::Review => parts.push("on the Compare page (all this session changed)".into()),
        UiMode::Diff | UiMode::WorkingCopy | UiMode::Multi => {}
    }
    if let Some(wc) = &context.working_copy {
        parts.push(format!(
            "selected=@ the uncommitted changes of {} (entry {})",
            wc.branch,
            wc.entry.get(..12).unwrap_or(&wc.entry)
        ));
    } else if context.selected.is_empty() {
        parts.push("nothing selected".into());
    } else {
        let mut shown: Vec<String> = context
            .selected
            .iter()
            .take(3)
            .map(|c| format!("{} {}", c.change_id, quoted(&c.subject, 80, &mut cut)))
            .collect();
        if context.selected.len() > 3 {
            shown.push(format!("+{} more", context.selected.len() - 3));
        }
        parts.push(format!("selected={}", shown.join(", ")));
    }
    if let Some(selection) = &context.message_selection {
        cut |= selection.truncated;
        parts.push(format!(
            "message L{} selected: {}",
            selection.lines,
            quoted(&selection.text, 240, &mut cut)
        ));
    }
    if let Some(selection) = &context.diff_selection {
        cut |= selection.truncated;
        let mut part = format!("diff selection {}", selection.file);
        if let Some(old) = &selection.old_lines {
            part.push_str(&format!(" old {old}"));
        }
        if let Some(new) = &selection.new_lines {
            part.push_str(&format!(" new {new}"));
        }
        part.push_str(&format!(": {}", quoted(&selection.text, 320, &mut cut)));
        parts.push(part);
    }
    let unsaved = &context.unsaved;
    let mut edits: Vec<&str> = Vec::new();
    if unsaved.message {
        edits.push("message");
    }
    if unsaved.identity {
        edits.push("author/committer");
    }
    edits.extend(unsaved.files.iter().take(5).map(String::as_str));
    if !edits.is_empty() {
        let more = unsaved.files.len().saturating_sub(5);
        let more = if more > 0 {
            format!(" +{more} more")
        } else {
            String::new()
        };
        parts.push(format!(
            "unsaved: {}{more} (mutations are refused until saved or discarded)",
            edits.join(", ")
        ));
    }
    let mut block = parts.join(" | ");
    if cut {
        block.push_str(" (ui_context has the whole text)");
    }
    if block.len() > BLOCK_CAP {
        let mut end = BLOCK_CAP - "…".len();
        while !block.is_char_boundary(end) {
            end -= 1;
        }
        block.truncate(end);
        block.push('…');
    }
    block
}

/// `text` quoted on one line (newlines escaped), cut after `max` characters,
/// setting `cut` if it was.
fn quoted(text: &str, max: usize, cut: &mut bool) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => {
            *cut = true;
            format!("{:?}…", &text[..end])
        }
        None => format!("{text:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{
        UiCommitDto, UiDiffSelectionDto, UiMessageSelectionDto, UiUnsavedDto, UiWorkingCopyDto,
    };

    fn commit(change_id: &str, subject: &str) -> UiCommitDto {
        UiCommitDto {
            change_id: change_id.into(),
            sha: "0123abcd".into(),
            subject: subject.into(),
        }
    }

    #[test]
    fn a_quiet_window_is_one_short_line() {
        let block = compact(&UiContextResp {
            session: "main".into(),
            editable_branches: vec!["main".into()],
            ..UiContextResp::default()
        });
        assert_eq!(block, "[comm(ed)it window] session=main | nothing selected");
    }

    #[test]
    fn the_block_names_selections_and_unsaved_edits() {
        let block = compact(&UiContextResp {
            session: "main".into(),
            editable_branches: vec!["main".into(), "topic".into()],
            selected: vec![commit("abcd1234", "Fix the \"frob\"")],
            message_selection: Some(UiMessageSelectionDto {
                lines: "3-4".into(),
                text: "first\nsecond".into(),
                truncated: false,
            }),
            diff_selection: Some(UiDiffSelectionDto {
                file: "foo.c".into(),
                old_lines: None,
                new_lines: Some("10-20".into()),
                text: "+int x;".into(),
                truncated: false,
            }),
            unsaved: UiUnsavedDto {
                message: true,
                identity: false,
                files: vec!["foo.c".into()],
            },
            ..UiContextResp::default()
        });
        assert_eq!(
            block,
            "[comm(ed)it window] session=main branches=main,topic \
             | selected=abcd1234 \"Fix the \\\"frob\\\"\" \
             | message L3-4 selected: \"first\\nsecond\" \
             | diff selection foo.c new 10-20: \"+int x;\" \
             | unsaved: message, foo.c (mutations are refused until saved or discarded)"
        );
    }

    #[test]
    fn a_big_context_stays_small() {
        let block = compact(&UiContextResp {
            session: "main".into(),
            mode: UiMode::Multi,
            selected: (0..10)
                .map(|i| commit(&format!("id{i}"), &"s".repeat(200)))
                .collect(),
            diff_selection: Some(UiDiffSelectionDto {
                file: "big.rs".into(),
                text: "+é\n".repeat(2000),
                truncated: true,
                ..UiDiffSelectionDto::default()
            }),
            unsaved: UiUnsavedDto {
                files: (0..9).map(|i| format!("f{i}.c")).collect(),
                ..UiUnsavedDto::default()
            },
            ..UiContextResp::default()
        });
        assert!(block.len() <= BLOCK_CAP, "{} bytes: {block}", block.len());
        assert!(block.contains("+7 more"), "{block}");
        assert!(block.contains("f4.c +4 more"), "{block}");
        assert!(
            block.ends_with("(ui_context has the whole text)"),
            "{block}"
        );
    }

    #[test]
    fn a_working_copy_entry_is_named_by_its_branch() {
        let block = compact(&UiContextResp {
            session: "main".into(),
            mode: UiMode::WorkingCopy,
            working_copy: Some(UiWorkingCopyDto {
                branch: "main".into(),
                entry: "7655d11bd68dda1b5ee658275331c452".into(),
            }),
            ..UiContextResp::default()
        });
        assert!(
            block.ends_with("selected=@ the uncommitted changes of main (entry 7655d11bd68d)"),
            "{block}"
        );
    }

    #[test]
    fn only_the_hook_flags_are_hooks() {
        assert_eq!(Hook::from_arg("--ui-context"), Some(Hook::Context));
        assert_eq!(Hook::from_arg("--ui-refresh"), Some(Hook::Refresh));
        assert_eq!(Hook::from_arg("."), None);
    }
}
