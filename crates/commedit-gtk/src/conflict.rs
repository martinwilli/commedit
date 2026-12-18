//! Conflict-resolution support. Two layers: the pure conflict-text helpers — the
//! combined conflict view's header/layout lines, the gutter "keep" resolve cues,
//! block-finding and resolution, and the buffer scanners that map a buffer line to
//! a file section / elision gap — and the conflict-mode UI wiring: the callback
//! builders (`build_*`, called by `build_ui` in dependency order) and `wire`,
//! which installs the abort/navigation events.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;

use commedit_engine::conflict::{ConflictedCommit, SaveOutcome};
use commedit_engine::diff::{classify_conflict_lines, reconstruct_conflict_file, ConflictLineKind};
use commedit_engine::graph::compute_graph;
use commedit_engine::history::history_limited_multi;
use gtk::prelude::*;

use crate::buffer_util::buffer_text;
use crate::diff_cues::{expand_color, GutterCue};
use crate::rows::{populate_history, populate_trash};
use crate::state::{
    first_commit_row, Callbacks, ConflictCtx, ConflictFileView, Data, DisplayRow, PaneMode,
    RestoreToWorktreeCallback, Side, Widgets, CONFLICT_ELISION_LINE, CONFLICT_STRUCTURAL_NOTICE,
    CONFLICT_WINDOW_MAX, HISTORY_PAGE, SAVE_HINT_CONFLICT, SAVE_HINT_DIFF,
};

/// The header line introducing one file's section in the combined conflict view,
/// e.g. `─── src/main.rs ───`.
pub(crate) fn conflict_header_line(path: &str) -> String {
    format!("\u{2500}\u{2500}\u{2500} {path} \u{2500}\u{2500}\u{2500}")
}

/// The path of a conflict-view file header line, or `None` if `line` isn't one.
pub(crate) fn conflict_header_path(line: &str) -> Option<&str> {
    line.strip_prefix("\u{2500}\u{2500}\u{2500} ")
        .and_then(|r| r.strip_suffix(" \u{2500}\u{2500}\u{2500}"))
}

/// The combined conflict view's `text` split into its per-file sections: the
/// lines below each file's header line, in file order.
pub(crate) fn conflict_sections(text: &str) -> Vec<Vec<&str>> {
    let mut sections: Vec<Vec<&str>> = Vec::new();
    for line in text.split('\n') {
        if conflict_header_path(line).is_some() {
            sections.push(Vec::new());
        } else if let Some(section) = sections.last_mut() {
            section.push(line);
        }
    }
    sections
}

/// The resolvable files of `view` the user edited in the combined conflict view
/// `text`: those whose section reconstructs to another text than they loaded
/// with. Expanding an elision keeps an edit, so this compares full texts rather
/// than the rendered snippets.
pub(crate) fn edited_conflict_files(text: &str, view: &[ConflictFileView]) -> Vec<String> {
    view.iter()
        .zip(conflict_sections(text))
        .filter(|(fv, section)| {
            fv.resolvable
                && reconstruct_conflict_file(section, &fv.pieces, CONFLICT_ELISION_LINE)
                    != fv.loaded
        })
        .map(|(fv, _)| fv.path.clone())
        .collect()
}

/// Whether `line` is a structural line of the combined conflict view's layout
/// (a file header, the elision cue, or the structural-conflict notice) that the
/// user must not edit, lest the snippet→full-file reconstruction lose its anchors.
pub(crate) fn is_conflict_protected_line(line: &str) -> bool {
    conflict_header_path(line).is_some()
        || line == CONFLICT_ELISION_LINE
        || line == CONFLICT_STRUCTURAL_NOTICE
}

/// The resolve action a conflict-marker line offers: keep our side (`<<<<<<<`),
/// both (`=======`), or their side (`>>>>>>>`). `None` for a content line.
pub(crate) fn side_for_marker(kind: ConflictLineKind) -> Option<Side> {
    match kind {
        ConflictLineKind::MarkerOurs => Some(Side::Ours),
        ConflictLineKind::MarkerSep => Some(Side::Both),
        ConflictLineKind::MarkerTheirs => Some(Side::Theirs),
        _ => None,
    }
}

/// The quick-resolve [`Side`] for the conflict marker on buffer `line`, or `None`
/// if that line isn't a marker. Drives the gutter resolve button's click.
pub(crate) fn conflict_side_at_line(text: &str, line: usize) -> Option<Side> {
    classify_conflict_lines(text)
        .get(line)
        .copied()
        .and_then(side_for_marker)
}

/// Per-buffer-line cue cells for the conflict gutter (`diff_cues`), as
/// `(col_old, col_new)` so they sit at the ours|theirs line-number level. col_old
/// carries an `↕` "expand hidden lines" button on each elision placeholder;
/// col_new a "keep" button on each conflict-marker line, its tooltip naming the
/// side kept. Every other line is `None`. The markers and the elided runs stay
/// plain in the text — the actions are gutter buttons, not inline cue text.
pub(crate) fn conflict_cue_cells(text: &str) -> (Vec<Option<GutterCue>>, Vec<Option<GutterCue>>) {
    let resolve = classify_conflict_lines(text)
        .into_iter()
        .map(|kind| {
            side_for_marker(kind).map(|side| GutterCue {
                glyph: "\u{2713}".to_string(), // ✓
                tooltip: match side {
                    Side::Ours => "Keep our side".to_string(),
                    Side::Both => "Keep both".to_string(),
                    Side::Theirs => "Keep their side".to_string(),
                },
                color: resolve_color(),
            })
        })
        .collect();
    let elision = text
        .split('\n')
        .map(|l| {
            (l == CONFLICT_ELISION_LINE).then(|| GutterCue {
                glyph: "\u{2195}".to_string(), // ↕
                tooltip: "Expand hidden lines".to_string(),
                color: expand_color(),
            })
        })
        .collect();
    (elision, resolve)
}

/// Accent for the conflict resolve "keep" button (a confident green).
pub(crate) fn resolve_color() -> gtk::gdk::RGBA {
    gtk::gdk::RGBA::parse("#1a7f37").expect("valid colour")
}

/// Buffer line indices of the conflict-block openers (`<<<<<<<`) in the
/// currently-materialized conflict file, in document order — the scroll anchors
/// the previous/next-conflict navigation jumps between.
pub(crate) fn conflict_block_lines(buffer: &sourceview5::Buffer) -> Vec<usize> {
    let text = buffer_text(buffer);
    classify_conflict_lines(&text)
        .into_iter()
        .enumerate()
        .filter(|(_, kind)| *kind == ConflictLineKind::MarkerOurs)
        .map(|(li, _)| li)
        .collect()
}

/// Scroll the view so that buffer `line` sits at the top of the viewport and
/// park the caret there. Used to anchor the conflict navigation on the opening
/// marker of a block.
pub(crate) fn scroll_to_line(view: &sourceview5::View, buffer: &sourceview5::Buffer, line: usize) {
    if let Some(iter) = buffer.iter_at_line(line as i32) {
        buffer.place_cursor(&iter);
        // use_align with yalign 0.0 pins the line to the top edge. scroll_to_mark
        // defers until layout is valid, so this is safe right after set_text.
        view.scroll_to_mark(&buffer.get_insert(), 0.0, true, 0.0, 0.0);
    }
}

/// Find the conflict block (the `<<<<<<< … >>>>>>>` region) containing
/// `caret_line` in `text`, and compute the replacement that keeps the chosen
/// side(s) and drops the markers. Returns `(start_line, end_line, replacement)`
/// where the block spans buffer lines `start_line..=end_line` and `replacement`
/// is the text to substitute for those lines (newline-terminated). `None` if the
/// caret is not inside a conflict block.
fn resolve_conflict_block(
    text: &str,
    caret_line: usize,
    side: Side,
) -> Option<(usize, usize, String)> {
    let kinds = classify_conflict_lines(text);
    let lines: Vec<&str> = text.split('\n').collect();
    if kinds.is_empty() {
        return None;
    }
    let line = caret_line.min(kinds.len() - 1);
    // The block's opening marker is the nearest `<<<<<<<` at or before the line,
    // its closing marker the next `>>>>>>>` after that. Anchoring on the opener
    // (rather than walking back and bailing on a closing marker) lets a click on
    // any line of the block resolve it — including the closing marker itself,
    // which carries the "use theirs" cue.
    let start = (0..=line)
        .rev()
        .find(|&i| kinds[i] == ConflictLineKind::MarkerOurs)?;
    let end = (start + 1..kinds.len()).find(|&i| kinds[i] == ConflictLineKind::MarkerTheirs)?;
    // Reject a line that sits past this block's close (i.e. between two blocks).
    if line > end {
        return None;
    }
    let mut ours = Vec::new();
    let mut theirs = Vec::new();
    for i in start + 1..end {
        match kinds[i] {
            ConflictLineKind::Ours => ours.push(lines[i]),
            ConflictLineKind::Theirs => theirs.push(lines[i]),
            _ => {}
        }
    }
    let chosen: Vec<&str> = match side {
        Side::Ours => ours,
        Side::Theirs => theirs,
        Side::Both => ours.into_iter().chain(theirs).collect(),
    };
    let mut replacement = String::new();
    for line in chosen {
        replacement.push_str(line);
        replacement.push('\n');
    }
    Some((start, end, replacement))
}

/// Resolve the conflict block containing buffer `line` by keeping `side` and
/// dropping its markers, as one undo step. Returns `false` (a no-op) if the line
/// is not inside a conflict block.
/// The `editing` guard marks the edit as our own so the conflict pane's free-form
/// editing path lets it through; `highlight` recolors the now-shrunk buffer.
pub(crate) fn resolve_conflict_at(
    buffer: &sourceview5::Buffer,
    editing: &Rc<Cell<bool>>,
    line: usize,
    side: Side,
    highlight: &dyn Fn(),
) -> bool {
    let text = buffer_text(buffer);
    let Some((start, end, replacement)) = resolve_conflict_block(&text, line, side) else {
        return false;
    };
    editing.set(true);
    buffer.begin_user_action();
    let mut s = buffer
        .iter_at_line(start as i32)
        .unwrap_or_else(|| buffer.start_iter());
    let mut e = buffer
        .iter_at_line(end as i32 + 1)
        .unwrap_or_else(|| buffer.end_iter());
    buffer.delete(&mut s, &mut e);
    let mut at = buffer
        .iter_at_line(start as i32)
        .unwrap_or_else(|| buffer.end_iter());
    buffer.insert(&mut at, &replacement);
    buffer.end_user_action();
    editing.set(false);
    highlight();
    true
}

/// Index (in file order) of the conflict-view section containing buffer `line` —
/// the count of file headers at or before it, minus one. Scans the live buffer so
/// it survives edits. The conflict analogue of [`diff_file_index_at_line`].
pub(crate) fn conflict_file_index_at_line(buffer: &sourceview5::Buffer, line: usize) -> usize {
    let text = buffer_text(buffer);
    let mut idx = 0;
    let mut seen = 0usize;
    for (i, l) in text.split('\n').enumerate() {
        if i > line {
            break;
        }
        if conflict_header_path(l).is_some() {
            idx = seen;
            seen += 1;
        }
    }
    idx
}

/// Buffer line of the `idx`-th file header in the combined conflict view.
pub(crate) fn conflict_file_header_line(buffer: &sourceview5::Buffer, idx: usize) -> Option<usize> {
    let text = buffer_text(buffer);
    text.split('\n')
        .enumerate()
        .filter(|(_, l)| conflict_header_path(l).is_some())
        .nth(idx)
        .map(|(i, _)| i)
}

/// For a click on the elision cue at buffer `line`, the `(file index, gap index)`
/// it addresses: which file section it falls in, and which cue within that
/// section it is (0-based, document order, matching the recorded gaps). `None` if
/// `line` is not an elision cue.
pub(crate) fn conflict_cue_gap_at(
    buffer: &sourceview5::Buffer,
    line: usize,
) -> Option<(usize, usize)> {
    let text = buffer_text(buffer);
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.get(line).copied() != Some(CONFLICT_ELISION_LINE) {
        return None;
    }
    let mut file_idx = 0usize;
    let mut seen_files = 0usize;
    let mut k = 0usize;
    for l in &lines[..line] {
        if conflict_header_path(l).is_some() {
            file_idx = seen_files;
            seen_files += 1;
            k = 0;
        } else if *l == CONFLICT_ELISION_LINE {
            k += 1;
        }
    }
    Some((file_idx, k))
}

// --- Conflict-mode UI wiring -------------------------------------------------
//
// The conflict-mode callbacks are built in `build_ui` in strict dependency order
// (`refresh_conflict` -> `exit_conflict_mode` -> `enter_conflict_mode` ->
// `resolve_current`) and bundled into `Callbacks`; `wire` then installs the
// conflict-mode events. Each builder re-binds the handles it needs out of the
// borrowed bundles, so the moved closures are otherwise verbatim.

/// Build the `refresh_conflict` callback: rebuild the history list from jj's
/// pending (not-yet-exported) head while a conflicted rewrite is being resolved,
/// badging the still-conflicted commits and updating the banner's progress text.
/// Selecting a row cascades through `row-selected` -> `load_conflict_files`.
pub(crate) fn build_refresh_conflict(w: &Widgets, d: &Data) -> Rc<dyn Fn()> {
    let repo = d.repo.clone();
    let commits = d.commits.clone();
    let graph = d.graph.clone();
    let display = d.display.clone();
    let draw_graph = d.draw_graph.clone();
    let hollow = d.hollow.clone();
    let commit_rows = d.commit_rows.clone();
    let list = w.list.clone();
    let pane_mode = d.pane_mode.clone();
    let conflict_label = w.conflict_label.clone();
    let selected_change = d.selected_change.clone();
    Rc::new(move || {
        // Conflict metadata up front: which commits are still conflicted (badges)
        // and the totals shown in the banner.
        let (badges, n_files, n_commits) = {
            let mode = pane_mode.borrow();
            if let PaneMode::Conflict(ctx) = &*mode {
                let badges = ctx.conflicted_changes();
                let files: usize = ctx.commits.iter().map(|c| c.files.len()).sum();
                let n_commits = badges.len();
                (badges, files, n_commits)
            } else {
                (HashSet::new(), 0, 0)
            }
        };
        // The working-copy entries resolve inline among the conflicted commits;
        // gather every editable worktree's (the launch `@` chain plus each sibling
        // worktree's `@`) and the change ids they cover, so the history walk below
        // can exclude them from what it must reach — and a conflicted *sibling* `@`
        // is reachable as an inline row, not just the launch one's.
        //
        // The exclusion keys on the chain's change ids, not on the entries: a
        // *clean* `@` inherits the rewritten tip's conflict, so it carries a badge
        // while having no entry (and no row) of its own. Left in, that badge sits on
        // no editable head's ancestry and the window loop below never covers it.
        let wc_chain = repo.borrow().worktree_chain_entries();
        let wc_changes: HashSet<String> = repo
            .borrow()
            .worktree_chain_change_ids()
            .into_iter()
            .collect();
        let branch_conflicts: Vec<String> = badges
            .iter()
            .filter(|ch| !wc_changes.contains(*ch))
            .cloned()
            .collect();

        // Load only as much of the (possibly huge) ancestor history as needed to
        // show every conflicted branch commit, growing the window geometrically.
        // Conflicts live on the rewritten range near the tip, so this is normally
        // a single small page. Walking the *whole* history here instead built one
        // GTK row per ancestor and froze the UI on deep repositories.
        let loaded = {
            let r = repo.borrow();
            // Seed from *every* editable head's jj-pending tip, not just the primary.
            // A conflict lives on any editable branch (collect_conflicts scans them
            // all), and one on a sibling branch is unreachable from the primary tip,
            // so a single-head walk never locates its badge and the loop below keeps
            // doubling the window until it has loaded the whole ancestry — one GTK row
            // per ancestor, which froze the UI on a deep repo. The union makes every
            // badge reachable, so the window stops as soon as it covers them (normally
            // the first page).
            let heads = r.jj_editable_heads();
            if heads.is_empty() {
                Vec::new()
            } else {
                let mut limit = HISTORY_PAGE;
                loop {
                    let (page, has_more) =
                        history_limited_multi(&r.repo, &heads, 0, limit).unwrap_or_default();
                    let shown: HashSet<String> = page.iter().map(|c| c.change_id_hex()).collect();
                    if !has_more || branch_conflicts.iter().all(|ch| shown.contains(ch)) {
                        break page;
                    }
                    // A badge we can't locate at all must not cost the whole
                    // ancestry: stop at the ceiling and render what we have. The
                    // commit simply gets no row, the same graceful degradation the
                    // engine's spurious auto-resolve falls back to.
                    if limit >= CONFLICT_WINDOW_MAX {
                        break page;
                    }
                    limit = limit.saturating_mul(2);
                }
            }
        };
        *commits.borrow_mut() = loaded;
        // The working-copy chain resolves inline among the conflicted commits, so
        // prepend each conflicted entry to the chain. Insert oldest-first (the chain
        // is newest-first) so the newest entry lands at the top, above the branch
        // tip. In conflict mode these `@` entries are treated as ordinary commit rows
        // (resolved one at a time), so they go into `commits` directly — there are no
        // separate hollow `@` nodes while resolving.
        for entry in wc_chain.into_iter().rev() {
            if badges.contains(&entry.info.change_id_hex()) {
                commits.borrow_mut().insert(0, entry.info);
            }
        }
        // Recompute the ancestry graph over the pending chain, prepended
        // working-copy entries included — they stack above the tip, so they lay
        // out as a plain continuation of its lane.
        {
            let root = repo.borrow().root_commit_id();
            *graph.borrow_mut() = compute_graph(&commits.borrow(), &root);
        }
        // Conflict mode shows a flat commit list (no hollow `@` nodes), so the
        // display is a 1:1 mirror of `commits` and the draw graph is the plan graph.
        {
            let n = commits.borrow().len();
            *display.borrow_mut() = (0..n).map(DisplayRow::Commit).collect();
            *commit_rows.borrow_mut() = (0..n).collect();
            *hollow.borrow_mut() = vec![false; n];
            *draw_graph.borrow_mut() = graph.borrow().clone();
        }
        // Ref pills still resolve against the user's git refs: the rewrite is
        // held back, so they keep decorating the untouched ancestors below it
        // (the rewritten commits' pending ids match no ref, correctly).
        let refs = repo.borrow().commit_refs();
        // No revert / merge-out button while resolving conflicts: the rows reuse
        // the buttons built by the normal refresh, and each callback's conflict-mode
        // guard refuses the action until the pending rewrite settles. No lint badge
        // either (`None` style) — message style is irrelevant mid-resolution.
        populate_history(
            &list,
            &display.borrow(),
            &commits.borrow(),
            &draw_graph,
            &hollow,
            &badges,
            &refs,
            None,
            None,
            None,
            None,
        );
        conflict_label.set_text(&format!(
            "Conflicts from the rewrite must be resolved before it applies to git — \
             {n_files} file(s) across {n_commits} commit(s) remaining."
        ));
        // Re-select the previously selected commit if it's still in the chain,
        // else the oldest remaining conflicted one — the lowest in the
        // newest-first list, the next to resolve in bottom-up order. Unselect
        // first so the signal always fires (the file list may have changed even
        // for the same row).
        let target = selected_change
            .borrow()
            .clone()
            .filter(|ch| badges.contains(ch))
            .or_else(|| {
                commits
                    .borrow()
                    .iter()
                    .rev()
                    .map(|c| c.change_id_hex())
                    .find(|ch| badges.contains(ch))
            });
        let idx = target.and_then(|ch| {
            commits
                .borrow()
                .iter()
                .position(|c| c.change_id_hex() == ch)
        });
        list.unselect_all();
        if let Some(idx) = idx {
            if let Some(row) = list.row_at_index(idx as i32) {
                list.select_row(Some(&row));
            }
        }
    })
}

/// Build the `exit_conflict_mode` callback: back to the normal diff pane, banner
/// hidden.
pub(crate) fn build_exit_conflict_mode(w: &Widgets, d: &Data) -> Rc<dyn Fn()> {
    let pane_mode = d.pane_mode.clone();
    let conflict_banner = w.conflict_banner.clone();
    let prev_conflict_button = w.prev_conflict_button.clone();
    let next_conflict_button = w.next_conflict_button.clone();
    let save_button = w.save_button.clone();
    Rc::new(move || {
        *pane_mode.borrow_mut() = PaneMode::Diff;
        conflict_banner.set_visible(false);
        prev_conflict_button.set_visible(false);
        next_conflict_button.set_visible(false);
        save_button.set_tooltip_text(Some(SAVE_HINT_DIFF));
    })
}

/// Build the `enter_conflict_mode` callback: show the banner, select the oldest
/// conflicted commit, and render the pending chain. The quick-resolve affordances
/// are the gutter "keep" buttons on each marker line (see `conflict_cue_cells`).
pub(crate) fn build_enter_conflict_mode(
    w: &Widgets,
    d: &Data,
    refresh_conflict: Rc<dyn Fn()>,
) -> Rc<dyn Fn(Vec<ConflictedCommit>)> {
    let pane_mode = d.pane_mode.clone();
    let conflict_banner = w.conflict_banner.clone();
    let selected_change = d.selected_change.clone();
    let prev_conflict_button = w.prev_conflict_button.clone();
    let next_conflict_button = w.next_conflict_button.clone();
    let save_button = w.save_button.clone();
    Rc::new(move |commits: Vec<ConflictedCommit>| {
        let first = commits
            .iter()
            .find(|c| !c.files.is_empty())
            .map(|c| c.change_id_hex());
        *pane_mode.borrow_mut() = PaneMode::Conflict(ConflictCtx { commits });
        conflict_banner.set_visible(true);
        prev_conflict_button.set_visible(true);
        next_conflict_button.set_visible(true);
        save_button.set_tooltip_text(Some(SAVE_HINT_CONFLICT));
        if let Some(ch) = first {
            *selected_change.borrow_mut() = Some(ch);
        }
        refresh_conflict();
    })
}

/// Build the `resolve_current` callback: resolve the conflicted file currently in
/// the buffer. The engine re-checks the whole chain: when the last conflict clears
/// it exports the rewrite and we return to the normal view, otherwise the
/// remaining conflicts are re-shown.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_resolve_current(
    w: &Widgets,
    d: &Data,
    refresh: Rc<dyn Fn()>,
    refresh_conflict: Rc<dyn Fn()>,
    exit_conflict_mode: Rc<dyn Fn()>,
    show_status: Rc<dyn Fn(&str)>,
    sync_conflict_from_buffer: Rc<dyn Fn()>,
    on_restore: RestoreToWorktreeCallback,
) -> Rc<dyn Fn()> {
    let repo = d.repo.clone();
    // Off-worktree there is no working copy, so the trash "restore to working
    // tree" button is omitted (the engine refuses the operation too).
    let on_restore = repo.borrow().is_worktree_bound().then_some(on_restore);
    let pane_mode = d.pane_mode.clone();
    let selected_change = d.selected_change.clone();
    let conflict_view = d.conflict_view.clone();
    let trash = d.trash.clone();
    let trash_list = w.trash_list.clone();
    let trash_scroll = w.trash_scroll.clone();
    Rc::new(move || {
        if !pane_mode.borrow().is_conflict() {
            return;
        }
        let Some(change_hex) = selected_change.borrow().clone() else {
            show_status("Select a conflicted commit to resolve");
            return;
        };
        // Capture buffer edits into each file's full text, then reconstruct the
        // (path, full_text, marker_len) list for this commit's resolvable files.
        sync_conflict_from_buffer();
        let files: Option<Vec<(String, String, usize)>> = {
            let view = conflict_view.borrow();
            let mut out = Vec::new();
            let mut unresolved = false;
            for fv in view.iter().filter(|fv| fv.resolvable) {
                if classify_conflict_lines(&fv.full_text)
                    .iter()
                    .any(|k| k.is_marker())
                {
                    unresolved = true;
                    break;
                }
                out.push((fv.path.clone(), fv.full_text.clone(), fv.marker_len));
            }
            if unresolved {
                None
            } else {
                Some(out)
            }
        };
        let Some(files) = files else {
            show_status("Resolve all conflict markers before saving");
            return;
        };
        if files.is_empty() {
            show_status("No text-resolvable conflicts here — use “Abort rewrite” to discard");
            return;
        }
        let outcome = repo.borrow_mut().resolve_conflicts(&change_hex, &files);
        match outcome {
            Ok(SaveOutcome::Clean) => {
                // The held-back rewrite is now exported, so apply the trash change
                // that was waiting on it (the dropped commit lands in the trash, or
                // the restored one leaves it).
                trash.borrow_mut().settle(&SaveOutcome::Clean);
                populate_trash(
                    &trash_list,
                    &trash_scroll,
                    &trash.borrow(),
                    on_restore.as_ref(),
                );
                exit_conflict_mode();
                refresh();
                show_status("Conflicts resolved — rewrite applied.");
            }
            Ok(SaveOutcome::Conflicts { commits }) => {
                if let PaneMode::Conflict(ctx) = &mut *pane_mode.borrow_mut() {
                    ctx.commits = commits;
                }
                refresh_conflict();
                show_status("Resolved — more conflicts remain.");
            }
            Err(err) => show_status(&format!("Resolve failed: {err}")),
        }
    })
}

/// Install the conflict-mode events: the Abort button, the previous/next-conflict
/// navigation buttons, and the cursor-driven nav-button enabler.
pub(crate) fn wire(w: &Widgets, d: &Data, cb: &Callbacks) {
    let repo = d.repo.clone();
    let pane_mode = d.pane_mode.clone();
    let list = w.list.clone();
    let abort_button = w.abort_button.clone();
    let file_buffer = w.file_buffer.clone();
    let file_view = w.file_view.clone();
    let prev_conflict_button = w.prev_conflict_button.clone();
    let next_conflict_button = w.next_conflict_button.clone();
    let refresh = cb.refresh.clone();
    let show_status = cb.show_status.clone();
    let exit_conflict_mode = cb.exit_conflict_mode.clone();

    abort_button.connect_clicked({
        let repo = repo.clone();
        let exit_conflict_mode = exit_conflict_mode.clone();
        let refresh = refresh.clone();
        let show_status = show_status.clone();
        let list = list.clone();
        let display = d.display.clone();
        let trash = d.trash.clone();
        move |_| {
            if let Err(err) = repo.borrow_mut().abort() {
                show_status(&format!("Abort failed: {err}"));
                return;
            }
            // The rewrite is rolled back, so drop any trash change it was waiting
            // on — leaving the trash as it was before the drop/restore. (The trash
            // was never optimistically changed, so nothing to repopulate.)
            trash.borrow_mut().discard_staged();
            exit_conflict_mode();
            // `refresh` re-selects the aborted commit by change id and unconditionally
            // re-renders the pane (it drives the pane router itself), so the diff
            // reloads onto the now-conflict-free commit without a manual reselect.
            refresh();
            // The conflict may have been on a commit that abort removed from
            // history — a commit restored from trash that abort sends back to the
            // trash, say — so the reselect matched no row and the pane would keep
            // the conflict markers. Fall back to the newest *commit* row (skipping a
            // leading working-copy `@` node) so the diff reloads onto a live commit.
            if list.selected_rows().is_empty() {
                if let Some(row) =
                    first_commit_row(&display.borrow()).and_then(|di| list.row_at_index(di as i32))
                {
                    list.select_row(Some(&row));
                }
            }
            show_status("Rewrite aborted — history unchanged.");
        }
    });

    // ◀ / ▶ jump the view to the previous/next conflict block, anchored on the
    // caret line (which scroll_to_line parks on each block's opening marker, so
    // repeated presses step through the file).
    let goto_conflict: Rc<dyn Fn(bool)> = {
        let file_buffer = file_buffer.clone();
        let file_view = file_view.clone();
        let pane_mode = pane_mode.clone();
        Rc::new(move |forward: bool| {
            if !pane_mode.borrow().is_conflict() {
                return;
            }
            let blocks = conflict_block_lines(&file_buffer);
            let caret = file_buffer.iter_at_mark(&file_buffer.get_insert()).line() as usize;
            let target = if forward {
                blocks.iter().find(|&&l| l > caret).copied()
            } else {
                blocks.iter().rev().find(|&&l| l < caret).copied()
            };
            if let Some(line) = target {
                scroll_to_line(&file_view, &file_buffer, line);
            }
        })
    };
    prev_conflict_button.connect_clicked({
        let goto_conflict = goto_conflict.clone();
        move |_| goto_conflict(false)
    });
    next_conflict_button.connect_clicked({
        let goto_conflict = goto_conflict.clone();
        move |_| goto_conflict(true)
    });

    // Keep the nav buttons enabled only while there's a conflict to jump to,
    // relative to the caret. Driven off the cursor-position property, which the
    // buffer fires on every caret move — clicks, typing, set_text (which resets
    // the caret), and scroll_to_line's place_cursor — so this stays in sync as
    // the file is navigated and conflicts get resolved away.
    file_buffer.connect_cursor_position_notify({
        let pane_mode = pane_mode.clone();
        let prev_conflict_button = prev_conflict_button.clone();
        let next_conflict_button = next_conflict_button.clone();
        move |buffer| {
            if !pane_mode.borrow().is_conflict() {
                return;
            }
            let blocks = conflict_block_lines(buffer);
            let caret = buffer.iter_at_mark(&buffer.get_insert()).line() as usize;
            prev_conflict_button.set_sensitive(blocks.iter().any(|&l| l < caret));
            next_conflict_button.set_sensitive(blocks.iter().any(|&l| l > caret));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFLICT: &str = "ctx\n<<<<<<<\nour\n=======\ntheir\n>>>>>>>\nend";

    #[test]
    fn side_for_marker_maps_each_marker() {
        assert_eq!(
            side_for_marker(ConflictLineKind::MarkerOurs),
            Some(Side::Ours)
        );
        assert_eq!(
            side_for_marker(ConflictLineKind::MarkerSep),
            Some(Side::Both)
        );
        assert_eq!(
            side_for_marker(ConflictLineKind::MarkerTheirs),
            Some(Side::Theirs)
        );
        assert_eq!(side_for_marker(ConflictLineKind::Ours), None);
        assert_eq!(side_for_marker(ConflictLineKind::Plain), None);
    }

    #[test]
    fn conflict_side_at_line_targets_only_markers() {
        assert_eq!(conflict_side_at_line(CONFLICT, 1), Some(Side::Ours)); // <<<<<<<
        assert_eq!(conflict_side_at_line(CONFLICT, 3), Some(Side::Both)); // =======
        assert_eq!(conflict_side_at_line(CONFLICT, 5), Some(Side::Theirs)); // >>>>>>>
        assert_eq!(conflict_side_at_line(CONFLICT, 0), None); // ctx
        assert_eq!(conflict_side_at_line(CONFLICT, 2), None); // our
    }

    #[test]
    fn conflict_cue_cells_button_on_each_marker() {
        let (elision, resolve) = conflict_cue_cells(CONFLICT);
        assert_eq!(resolve.len(), 7);
        assert_eq!(
            resolve[1].as_ref().map(|c| c.tooltip.as_str()),
            Some("Keep our side")
        );
        assert_eq!(
            resolve[3].as_ref().map(|c| c.tooltip.as_str()),
            Some("Keep both")
        );
        assert_eq!(
            resolve[5].as_ref().map(|c| c.tooltip.as_str()),
            Some("Keep their side")
        );
        // Content lines carry no button, and there are no elided runs here.
        for i in [0usize, 2, 4, 6] {
            assert!(resolve[i].is_none(), "line {i} should have no resolve cue");
        }
        assert!(elision.iter().all(Option::is_none), "no elision here");
    }

    #[test]
    fn edited_conflict_files_names_the_edited_files() {
        let file = |path: &str| {
            let full = format!("{}\n{CONFLICT}\n{}", "a\n".repeat(9), "z\n".repeat(9));
            let snip = commedit_engine::diff::render_conflict_snippets(
                &full,
                &Default::default(),
                CONFLICT_ELISION_LINE,
            );
            let view = ConflictFileView {
                path: path.into(),
                resolvable: true,
                marker_len: 7,
                full_text: full.clone(),
                loaded: full,
                exp: Default::default(),
                pieces: snip.pieces,
                gaps: Vec::new(),
            };
            (
                format!("{}\n{}", conflict_header_line(path), snip.text),
                view,
            )
        };
        let (a, a_view) = file("a.c");
        let (b, b_view) = file("b.c");
        let view = [a_view, b_view];
        let text = format!("{a}\n{b}");
        assert!(edited_conflict_files(&text, &view).is_empty());
        let edited = format!("{a}\n{}", b.replace("their\n", "mine\n"));
        assert_eq!(edited_conflict_files(&edited, &view), vec!["b.c"]);
    }

    #[test]
    fn conflict_cue_cells_expand_button_on_elision() {
        let text = format!("ctx\n{CONFLICT_ELISION_LINE}\nmore");
        let (elision, resolve) = conflict_cue_cells(&text);
        assert!(elision[1].is_some(), "expand button on the elision line");
        assert!(
            elision[0].is_none() && elision[2].is_none(),
            "only the elision line carries the expand cue"
        );
        assert!(
            resolve.iter().all(Option::is_none),
            "no markers, so no resolve cues"
        );
    }
}
