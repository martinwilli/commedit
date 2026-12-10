//! Diff/conflict syntax highlighting: the static TextTag palette and syntect
//! language colouring of diff and conflict text (with parser state reset at each
//! region boundary). The diff/conflict *affordances* are gutter buttons now
//! (`diff_cues`), so no inline "pill" painting lives here any more.

use commedit_engine::diff::{
    classify_conflict_lines, parse_diff_lines, ConflictLineKind, DiffLineKind,
};
use gtk::gdk::RGBA;
use gtk::prelude::*;
use gtk::TextTag;
use syntect::easy::HighlightLines;
use syntect::highlighting::{Style, Theme};
use syntect::parsing::SyntaxSet;

use crate::conflict::conflict_header_path;
use crate::state::{CONFLICT_ELISION_LINE, CONFLICT_STRUCTURAL_NOTICE};

/// Skip syntect coloring and intra-line emphasis on any diff line longer than
/// this many bytes. Pango lays out even a ~1 MB line in ~130 ms and scales
/// linearly, so the raw text renders fine; what freezes the UI is syntect's
/// regex pass over the line plus the char-offset span mapping in
/// [`apply_code_spans`] / [`apply_cols`], both super-linear in line length. So
/// a single minified line (a bundled `*.min.js` and the like) otherwise hangs
/// the diff view. Past the cap the line still gets its background tag and shows
/// as plain monospace text, the way vim's `synmaxcol` or VS Code's per-line
/// tokenizer limit bail out. Well above any hand-written source line.
const MAX_HIGHLIGHT_LINE_LEN: usize = 10_000;

/// The most transparent color that shows as `hex` (`#rrggbb`) over white. Its
/// alpha is just what the darkest channel needs at zero intensity; the other
/// channels follow from that.
fn tint(hex: &str) -> RGBA {
    let c = RGBA::parse(hex).expect("valid colour");
    let alpha = 1.0 - c.red().min(c.green()).min(c.blue());
    // Over white, a channel v at alpha shows as alpha * v + 1 - alpha.
    let channel = |t: f32| {
        if alpha > 0.0 {
            1.0 - (1.0 - t) / alpha
        } else {
            t
        }
    };
    RGBA::new(
        channel(c.red()),
        channel(c.green()),
        channel(c.blue()),
        alpha,
    )
}

/// Create the static, named tags used for diff line backgrounds and intra-line
/// emphasis (idempotent). Per-syntax foreground tags are created lazily in
/// [`fg_tag`]. Colors follow GitHub's light diff palette.
///
/// The line (paragraph) backgrounds are [`tint`]s rather than opaque: they look
/// the same on the light background, but GtkSourceView paints its right margin
/// beneath the text, and an opaque line would hide it. The character
/// backgrounds sit on top of a line tint and stay opaque to keep their color.
pub(crate) fn install_diff_tags(buffer: &sourceview5::Buffer) {
    let table = buffer.tag_table();
    let add = |name: &str, build: &dyn Fn(&TextTag)| {
        if table.lookup(name).is_none() {
            let tag = TextTag::new(Some(name));
            build(&tag);
            table.add(&tag);
        }
    };
    add("add-line", &|t| {
        t.set_paragraph_background_rgba(Some(&tint("#e6ffec")))
    });
    add("del-line", &|t| {
        t.set_paragraph_background_rgba(Some(&tint("#ffebe9")))
    });
    add("hunk", &|t| {
        t.set_paragraph_background_rgba(Some(&tint("#ddf4ff")));
        t.set_foreground(Some("#0550ae"));
    });
    add("meta", &|t| t.set_foreground(Some("#6e7781")));
    add("add-word", &|t| t.set_background(Some("#abf2bc")));
    add("del-word", &|t| t.set_background(Some("#ffc0bd")));
    // Trailing whitespace on added lines — a saturated red so the otherwise
    // invisible space/tab run reads as a block to fix. Added after the word
    // backgrounds so its character background outranks them (GTK tag priority
    // follows tag-table insertion order).
    add("trailing-ws", &|t| t.set_background(Some("#ff6b6b")));
    // Conflict-resolution pane: "our" side, "their" side, and the marker lines.
    add("ours-line", &|t| {
        t.set_paragraph_background_rgba(Some(&tint("#e6ffec")))
    });
    add("theirs-line", &|t| {
        t.set_paragraph_background_rgba(Some(&tint("#ddf4ff")))
    });
    add("base-line", &|t| {
        t.set_paragraph_background_rgba(Some(&tint("#fff8c5")))
    });
    add("conflict-marker", &|t| {
        t.set_paragraph_background_rgba(Some(&tint("#ffd7d5")));
        t.set_foreground(Some("#cf222e"));
        t.set_weight(700);
    });
    // Transient hover highlight on a `@@` header line when the pointer sits over
    // it, cueing that the line is a drag handle for relocating the hunk. A deeper
    // blue than the resting "hunk" background; added last so its paragraph
    // background outranks "hunk" (GTK tag priority follows insertion order),
    // replacing that tint rather than stacking on it.
    add("hunk-hover", &|t| {
        t.set_paragraph_background_rgba(Some(&tint("#b6e3ff")))
    });
}

/// Move the transient `hunk-hover` highlight onto buffer line `line` (removing it
/// from everywhere else), or clear it entirely when `None`. Drives the diff view's
/// "this `@@` line is a drag handle" hover affordance; applying a tag doesn't fire
/// the buffer's `changed` signal, so it never disturbs the gutter/blame recompute.
pub(crate) fn set_hunk_hover(buffer: &sourceview5::Buffer, line: Option<i32>) {
    let start = buffer.start_iter();
    let end = buffer.end_iter();
    buffer.remove_tag_by_name("hunk-hover", &start, &end);
    if let Some(li) = line {
        if let Some(s) = buffer.iter_at_line(li) {
            let e = buffer
                .iter_at_line(li + 1)
                .unwrap_or_else(|| buffer.end_iter());
            buffer.apply_tag_by_name("hunk-hover", &s, &e);
        }
    }
}

/// Look up (or lazily create and cache, via the buffer's tag table) a foreground
/// color tag for a `#rrggbb` value produced by syntect.
fn fg_tag(buffer: &sourceview5::Buffer, hex: &str) -> TextTag {
    let name = format!("fg{hex}");
    if let Some(tag) = buffer.tag_table().lookup(&name) {
        return tag;
    }
    let tag = TextTag::new(Some(&name));
    tag.set_foreground(Some(hex));
    buffer.tag_table().add(&tag);
    tag
}

/// Re-apply all diff highlighting tags to `buffer` for the unified diff it
/// currently holds: line backgrounds by kind, syntect language coloring of the
/// code portion (keeping separate parser state for the removed/added sides so
/// multi-line constructs stay correct), and intra-line change emphasis.
pub(crate) fn highlight_diff(
    buffer: &sourceview5::Buffer,
    path: Option<&str>,
    ps: &SyntaxSet,
    theme: &Theme,
) {
    let start = buffer.start_iter();
    let end = buffer.end_iter();
    let text = buffer.text(&start, &end, false).to_string();
    buffer.remove_all_tags(&start, &end);

    let raw_lines: Vec<&str> = text.split('\n').collect();
    let parsed = parse_diff_lines(&text);

    // Pick a syntect syntax from a file extension, falling back to plain text.
    let pick = |p: &str| {
        std::path::Path::new(p)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(|ext| ps.find_syntax_by_extension(ext))
            .unwrap_or_else(|| ps.find_syntax_plain_text())
    };
    // The combined buffer holds several files; `path` is only the fallback. The
    // per-section language is re-derived from each `--- a/PATH` header below.
    let mut syntax = path
        .map(pick)
        .unwrap_or_else(|| ps.find_syntax_plain_text());
    let mut old_hl = HighlightLines::new(syntax, theme);
    let mut new_hl = HighlightLines::new(syntax, theme);

    for (li, line) in parsed.iter().enumerate() {
        let raw = raw_lines[li];
        if let Some(name) = line_bg_tag(line.kind) {
            apply_line_tag(buffer, li as i32, name);
        }
        match line.kind {
            // Hunk boundary: reset both parser states (the shown regions are
            // discontiguous, so state must not leak across the gap).
            DiffLineKind::Hunk => {
                old_hl = HighlightLines::new(syntax, theme);
                new_hl = HighlightLines::new(syntax, theme);
                // Expand / revert actions for this hunk live in the gutter (see
                // `diff_cues`), so the `@@` header itself needs no inline painting.
                continue;
            }
            DiffLineKind::Header => {
                // A new file section starts at `--- a/PATH`: switch language and
                // reset the parser state so the previous file doesn't bleed in.
                if let Some(p) = raw.strip_prefix("--- a/") {
                    syntax = pick(p);
                    old_hl = HighlightLines::new(syntax, theme);
                    new_hl = HighlightLines::new(syntax, theme);
                }
                continue;
            }
            DiffLineKind::Meta => continue,
            _ => {}
        }

        // Degenerate long line (minified bundle, huge data row): the background
        // tag above is enough; skip the super-linear syntect + span-mapping work
        // that would otherwise freeze the view. See MAX_HIGHLIGHT_LINE_LEN.
        if raw.len() > MAX_HIGHLIGHT_LINE_LEN {
            continue;
        }

        let prefix = if raw.is_empty() { 0 } else { 1 };
        let code = &raw[prefix..];
        let owned = format!("{code}\n");
        let spans = match line.kind {
            DiffLineKind::Removed => old_hl.highlight_line(&owned, ps),
            DiffLineKind::Added => new_hl.highlight_line(&owned, ps),
            // Context advances both sides; color from the (identical) new side.
            DiffLineKind::Context => {
                let _ = old_hl.highlight_line(&owned, ps);
                new_hl.highlight_line(&owned, ps)
            }
            _ => continue,
        };
        if let Ok(spans) = spans {
            apply_code_spans(buffer, li as i32, prefix, code, &spans);
        }

        if !line.intra.is_empty() {
            let word_tag = if line.kind == DiffLineKind::Added {
                "add-word"
            } else {
                "del-word"
            };
            if let Some(tag) = buffer.tag_table().lookup(word_tag) {
                for &(s, e) in &line.intra {
                    let cs = prefix + code[..s].chars().count();
                    let ce = prefix + code[..e].chars().count();
                    apply_cols(buffer, li as i32, cs as i32, ce as i32, &tag);
                }
            }
        }

        if line.kind == DiffLineKind::Added {
            apply_trailing_ws(buffer, li as i32, prefix, code);
        }
    }
}

/// Re-highlight a single diff line in place — its background, a fresh
/// single-line syntect pass, and the trailing-whitespace flag — leaving the rest
/// of the buffer's tags untouched. This is the instant-feedback path for an
/// in-place edit to an existing line (the `EditPlan::Allow` keystroke the
/// firewall lets through, which otherwise only repaints via the debounced full
/// [`highlight_diff`] and so trails the typing). It deliberately skips the
/// removed/added intra-line word diff (needs the paired line) and uses fresh
/// per-line parser state (no multi-line constructs); the debounced full pass
/// then corrects both. `path` only picks the syntect language — the viewport's
/// file, close enough for one line.
pub(crate) fn highlight_diff_line(
    buffer: &sourceview5::Buffer,
    li: i32,
    path: Option<&str>,
    ps: &SyntaxSet,
    theme: &Theme,
) {
    let Some(start) = buffer.iter_at_line(li) else {
        return;
    };
    let end = buffer
        .iter_at_line(li + 1)
        .unwrap_or_else(|| buffer.end_iter());
    let line = buffer.text(&start, &end, false).to_string();
    let raw = line.strip_suffix('\n').unwrap_or(&line);
    buffer.remove_all_tags(&start, &end);

    let kind = parse_diff_lines(raw)
        .first()
        .map_or(DiffLineKind::Context, |l| l.kind);
    if let Some(name) = line_bg_tag(kind) {
        apply_line_tag(buffer, li, name);
    }
    match kind {
        DiffLineKind::Hunk | DiffLineKind::Meta | DiffLineKind::Header => return,
        _ => {}
    }
    // Same cap as the full pass: don't run syntect / span mapping on a
    // degenerate long line. See MAX_HIGHLIGHT_LINE_LEN.
    if raw.len() > MAX_HIGHLIGHT_LINE_LEN {
        return;
    }

    let syntax = path
        .and_then(|p| {
            std::path::Path::new(p)
                .extension()
                .and_then(|e| e.to_str())
                .and_then(|ext| ps.find_syntax_by_extension(ext))
        })
        .unwrap_or_else(|| ps.find_syntax_plain_text());
    let prefix = if raw.is_empty() { 0 } else { 1 };
    let code = &raw[prefix..];
    let owned = format!("{code}\n");
    if let Ok(spans) = HighlightLines::new(syntax, theme).highlight_line(&owned, ps) {
        apply_code_spans(buffer, li, prefix, code, &spans);
    }
    if kind == DiffLineKind::Added {
        apply_trailing_ws(buffer, li, prefix, code);
    }
}

/// Paint a `highlight_line` result as syntect foreground-color tags over the
/// code portion (`code`, past the `prefix`-wide diff marker) of buffer line `li`.
/// Shared by the full and single-line diff highlighters.
fn apply_code_spans(
    buffer: &sourceview5::Buffer,
    li: i32,
    prefix: usize,
    code: &str,
    spans: &[(Style, &str)],
) {
    let mut byte = 0usize;
    for (style, piece) in spans {
        if byte >= code.len() {
            break;
        }
        let plen = piece.len().min(code.len() - byte); // clip the trailing '\n'
        if plen > 0 {
            let cs = prefix + code[..byte].chars().count();
            let ce = prefix + code[..byte + plen].chars().count();
            let fg = style.foreground;
            let hex = format!("#{:02x}{:02x}{:02x}", fg.r, fg.g, fg.b);
            apply_cols(buffer, li, cs as i32, ce as i32, &fg_tag(buffer, &hex));
        }
        byte += plen;
    }
}

/// Flag the trailing space/tab run on an added line's `code` (past the
/// `prefix`-wide marker), if any — like `git diff --check`, only `+` lines (the
/// content actually written) get this, so the invisible characters surface.
fn apply_trailing_ws(buffer: &sourceview5::Buffer, li: i32, prefix: usize, code: &str) {
    let trimmed = code.trim_end_matches([' ', '\t']);
    if trimmed.len() < code.len() {
        if let Some(tag) = buffer.tag_table().lookup("trailing-ws") {
            let cs = prefix + trimmed.chars().count();
            let ce = prefix + code.chars().count();
            apply_cols(buffer, li, cs as i32, ce as i32, &tag);
        }
    }
}

/// Highlight a *conflicted* file (whole-file content with 2-way markers) in
/// `buffer`: a colored background per region (ours/theirs/base), the marker lines
/// emphasized, and syntect language coloring of the code, with the parser state
/// reset at each marker so the discontiguous regions don't bleed into each other.
pub(crate) fn highlight_conflict(
    buffer: &sourceview5::Buffer,
    path: Option<&str>,
    ps: &SyntaxSet,
    theme: &Theme,
) {
    let start = buffer.start_iter();
    let end = buffer.end_iter();
    let text = buffer.text(&start, &end, false).to_string();
    buffer.remove_all_tags(&start, &end);

    let raw_lines: Vec<&str> = text.split('\n').collect();
    let kinds = classify_conflict_lines(&text);

    let pick = |p: &str| {
        std::path::Path::new(p)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(|ext| ps.find_syntax_by_extension(ext))
            .unwrap_or_else(|| ps.find_syntax_plain_text())
    };
    // `path` is only the fallback; the combined buffer holds several files and the
    // per-section language is re-derived from each `─── PATH ───` header.
    let mut syntax = path
        .map(pick)
        .unwrap_or_else(|| ps.find_syntax_plain_text());
    let mut hl = HighlightLines::new(syntax, theme);

    for (li, &kind) in kinds.iter().enumerate() {
        let raw = raw_lines.get(li).copied().unwrap_or("");
        // A file header starts a new section: switch language, reset state, paint
        // it as a header, and skip the content coloring.
        if let Some(p) = conflict_header_path(raw) {
            syntax = pick(p);
            hl = HighlightLines::new(syntax, theme);
            apply_line_tag(buffer, li as i32, "hunk");
            continue;
        }
        // The elision placeholder stands in for a hidden run; the gutter draws its
        // `↕` expand button. Paint it faint so it reads as a fold, not content.
        if raw == CONFLICT_ELISION_LINE {
            apply_line_tag(buffer, li as i32, "meta");
            continue;
        }
        if raw == CONFLICT_STRUCTURAL_NOTICE {
            apply_line_tag(buffer, li as i32, "meta");
            continue;
        }
        if let Some(name) = conflict_bg_tag(kind) {
            apply_line_tag(buffer, li as i32, name);
        }
        if kind.is_marker() {
            // A marker line is structural; reset the syntax parser so the next
            // region starts clean, and don't language-color the marker itself. The
            // resolve action is a gutter button (`conflict_cue_cells`), so the
            // marker line stays a plain git-style marker.
            hl = HighlightLines::new(syntax, theme);
            continue;
        }
        // Unlike a unified diff, conflict lines carry no prefix char — column 0
        // is real content.
        let owned = format!("{raw}\n");
        if let Ok(spans) = hl.highlight_line(&owned, ps) {
            let mut byte = 0usize;
            for (style, piece) in spans {
                if byte >= raw.len() {
                    break;
                }
                let plen = piece.len().min(raw.len() - byte);
                if plen > 0 {
                    let cs = raw[..byte].chars().count();
                    let ce = raw[..byte + plen].chars().count();
                    let fg = style.foreground;
                    let hex = format!("#{:02x}{:02x}{:02x}", fg.r, fg.g, fg.b);
                    apply_cols(
                        buffer,
                        li as i32,
                        cs as i32,
                        ce as i32,
                        &fg_tag(buffer, &hex),
                    );
                }
                byte += plen;
            }
        }
    }
}

/// The line-background tag name for a conflict line kind (`None` = plain content).
fn conflict_bg_tag(kind: ConflictLineKind) -> Option<&'static str> {
    match kind {
        ConflictLineKind::Ours => Some("ours-line"),
        ConflictLineKind::Theirs => Some("theirs-line"),
        ConflictLineKind::Base => Some("base-line"),
        ConflictLineKind::MarkerOurs
        | ConflictLineKind::MarkerBase
        | ConflictLineKind::MarkerSep
        | ConflictLineKind::MarkerTheirs => Some("conflict-marker"),
        ConflictLineKind::Plain => None,
    }
}

/// The line-background tag name for a diff line kind (`None` = context, no bg).
fn line_bg_tag(kind: DiffLineKind) -> Option<&'static str> {
    match kind {
        DiffLineKind::Added => Some("add-line"),
        DiffLineKind::Removed => Some("del-line"),
        DiffLineKind::Hunk => Some("hunk"),
        DiffLineKind::Header | DiffLineKind::Meta => Some("meta"),
        DiffLineKind::Context => None,
    }
}

/// Apply a named tag across the whole of buffer line `li` (including its newline,
/// so paragraph backgrounds fill the row).
fn apply_line_tag(buffer: &sourceview5::Buffer, li: i32, name: &str) {
    let Some(tag) = buffer.tag_table().lookup(name) else {
        return;
    };
    let Some(s) = buffer.iter_at_line(li) else {
        return;
    };
    let e = buffer
        .iter_at_line(li + 1)
        .unwrap_or_else(|| buffer.end_iter());
    buffer.apply_tag(&tag, &s, &e);
}

/// Apply `tag` over the character-column range `[cs, ce)` of buffer line `li`.
fn apply_cols(buffer: &sourceview5::Buffer, li: i32, cs: i32, ce: i32, tag: &TextTag) {
    if let (Some(s), Some(e)) = (
        buffer.iter_at_line_offset(li, cs),
        buffer.iter_at_line_offset(li, ce),
    ) {
        buffer.apply_tag(tag, &s, &e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 8-bit value a channel lands on.
    fn byte(v: f32) -> u8 {
        (v * 255.0).round() as u8
    }

    #[test]
    fn tint_shows_as_its_color_over_white() {
        // The palette's line backgrounds.
        for hex in [
            "#e6ffec", "#ffebe9", "#ddf4ff", "#fff8c5", "#ffd7d5", "#b6e3ff",
        ] {
            let want = RGBA::parse(hex).unwrap();
            let tint = tint(hex);
            let a = tint.alpha();
            assert!(a > 0.0 && a < 1.0, "{hex} has alpha {a}");
            let over_white = |v: f32| a * v + 1.0 - a;
            for (got, want) in [
                (tint.red(), want.red()),
                (tint.green(), want.green()),
                (tint.blue(), want.blue()),
            ] {
                assert!((0.0..=1.0).contains(&got), "{hex} has channel {got}");
                assert_eq!(byte(over_white(got)), byte(want), "{hex}");
            }
        }
    }

    #[test]
    fn white_tints_to_transparent() {
        assert_eq!(tint("#ffffff").alpha(), 0.0);
    }
}
