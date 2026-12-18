//! The Claude pane: Claude Code in a terminal beside the window, editing the
//! window's own session. claude finds that session through the commedit
//! plugin, whose MCP server turns into a proxy to the window's agent socket
//! (see `agent_host`) when COMMEDIT_UI_SOCKET is in its environment.
//!
//! The pane is optional and off at every launch: nothing spawns until the user
//! turns the header's "Claude" toggle on. Turning it off only hides the pane,
//! so the same claude session is back when it comes on again. Once claude
//! exits, an overlay offers to restart it.
//!
//! The pane sits outside the content stack, in a Paned of its own beside it,
//! so the Compare page replaces the editor without hiding the agent mid-chat.
//! Only its width is remembered (`window_state`), never whether it was open.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use gtk::prelude::*;
use gtk::{gio, glib, Align, Orientation};
use vte4::prelude::*;

/// The pane's width on a fresh install, around 60 columns, where Claude
/// Code still reads well. The default window has room for it and for
/// [`EDITOR_MIN`] beside the default history list.
pub(crate) const DEFAULT_WIDTH: i32 = 520;

/// What the pane leaves the message and diff editor when it opens, unless
/// that would make it narrower than [`PANE_MIN`].
const EDITOR_MIN: i32 = 420;

/// The narrowest the pane opens for the editor's sake, on a small window.
const PANE_MIN: i32 = 360;

const READY_TOOLTIP: &str =
    "Run Claude Code beside the history: its edits land in this window, undoable as usual";

/// What the terminal runs and where.
struct Launch {
    workdir: PathBuf,
    socket: PathBuf,
}

pub(crate) struct AgentPane {
    toggle: gtk::ToggleButton,
    /// The window's content (start) beside the pane (end).
    root: gtk::Paned,
    pane: gtk::Overlay,
    terminal: vte4::Terminal,
    /// The overlay shown once claude is gone, with its Restart button.
    ended: gtk::Box,
    ended_label: gtk::Label,
    /// The pane's width while hidden, as the root's width minus its position.
    width: Cell<i32>,
    /// The position `show` gave the root, to tell when the pane was resized.
    shown_at: Cell<i32>,
    /// How wide the history list in the content is now.
    list: Box<dyn Fn() -> i32>,
    /// A claude runs (or is about to) in the terminal.
    running: Cell<bool>,
    launch: RefCell<Option<Launch>>,
}

impl AgentPane {
    /// Build the toggle and the pane beside `content`, `width` wide once open
    /// as long as that leaves the editor beside the history list, `list`
    /// wide then, a usable width. The toggle stays insensitive until
    /// [`Self::start`] says how to launch.
    pub(crate) fn new(
        content: &impl IsA<gtk::Widget>,
        width: i32,
        list: impl Fn() -> i32 + 'static,
    ) -> Rc<Self> {
        let toggle = gtk::ToggleButton::with_label("Claude");
        toggle.set_sensitive(false);

        let terminal = vte4::Terminal::new();
        terminal.set_hexpand(true);
        terminal.set_vexpand(true);
        terminal.set_scrollback_lines(10_000);
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .child(&terminal)
            .build();

        let ended_label = gtk::Label::new(None);
        ended_label.set_wrap(true);
        ended_label.set_margin_top(12);
        ended_label.set_margin_start(12);
        ended_label.set_margin_end(12);
        let restart = gtk::Button::with_label("Restart");
        restart.set_halign(Align::Center);
        restart.set_margin_bottom(12);
        let ended = gtk::Box::new(Orientation::Vertical, 12);
        ended.add_css_class("osd");
        ended.set_halign(Align::Center);
        ended.set_valign(Align::Center);
        ended.set_margin_start(24);
        ended.set_margin_end(24);
        ended.append(&ended_label);
        ended.append(&restart);
        ended.set_visible(false);

        let pane = gtk::Overlay::new();
        pane.set_child(Some(&scroll));
        pane.add_overlay(&ended);
        pane.set_visible(false);

        // Window resizes go to the content, the pane keeps its width. Like
        // the other Paneds, a wide handle grabs only its own space.
        let root = gtk::Paned::builder()
            .orientation(Orientation::Horizontal)
            .start_child(content)
            .end_child(&pane)
            .resize_end_child(false)
            .shrink_start_child(false)
            .wide_handle(true)
            .build();

        let this = Rc::new(Self {
            toggle,
            root,
            pane,
            terminal,
            ended,
            ended_label,
            width: Cell::new(width),
            shown_at: Cell::new(-1),
            list: Box::new(list),
            running: Cell::new(false),
            launch: RefCell::new(None),
        });

        let weak = Rc::downgrade(&this);
        this.toggle.connect_toggled(move |toggle| {
            if let Some(this) = weak.upgrade() {
                if toggle.is_active() {
                    this.show();
                } else {
                    this.hide();
                }
            }
        });
        let weak = Rc::downgrade(&this);
        restart.connect_clicked(move |_| {
            if let Some(this) = weak.upgrade() {
                this.terminal.reset(true, true);
                this.spawn();
            }
        });
        let weak: Weak<Self> = Rc::downgrade(&this);
        this.terminal.connect_child_exited(move |_, status| {
            if let Some(this) = weak.upgrade() {
                this.running.set(false);
                this.show_ended(&exit_note(status));
            }
        });
        this
    }

    /// The toggle, for the header bar.
    pub(crate) fn toggle(&self) -> &gtk::ToggleButton {
        &self.toggle
    }

    /// The content and the pane, to put where the content would go.
    pub(crate) fn root(&self) -> &gtk::Paned {
        &self.root
    }

    /// The pane's width, to remember for the next launch. A pane that a
    /// narrow window squeezed but nobody resized keeps its width.
    pub(crate) fn width(&self) -> i32 {
        let position = self.root.position();
        if !self.pane.is_visible() || position == self.shown_at.get() {
            return self.width.get();
        }
        (self.root.width() - position).max(1)
    }

    /// Let the toggle open the pane, running claude in `workdir` with the
    /// window's agent `socket`, or tell why it can't without one.
    pub(crate) fn start(&self, socket: Result<PathBuf, String>, workdir: &Path) {
        match socket {
            Ok(socket) => {
                *self.launch.borrow_mut() = Some(Launch {
                    workdir: workdir.to_path_buf(),
                    socket,
                });
                self.toggle.set_sensitive(true);
                self.toggle.set_tooltip_text(Some(READY_TOOLTIP));
            }
            Err(err) => {
                self.toggle.set_sensitive(false);
                self.toggle.set_tooltip_text(Some(&format!(
                    "This window has no agent socket for Claude to reach it: {err}"
                )));
            }
        }
    }

    fn show(self: &Rc<Self>) {
        let total = self.root.width();
        self.shown_at
            .set(total - open_width(self.width.get(), total, (self.list)()));
        self.root.set_position(self.shown_at.get());
        self.pane.set_visible(true);
        // The Paned moves a position set while the pane was hidden by as much
        // as the window grew or shrank since it last laid out both children.
        // So set it again once a frame laid them out.
        let frames = Cell::new(0);
        let weak = Rc::downgrade(self);
        self.root.add_tick_callback(move |root, _| {
            frames.set(frames.get() + 1);
            if frames.get() < 2 {
                return glib::ControlFlow::Continue;
            }
            if let Some(this) = weak.upgrade() {
                if this.pane.is_visible() {
                    root.set_position(this.shown_at.get());
                }
            }
            glib::ControlFlow::Break
        });
        if !self.running.get() && !self.ended.is_visible() {
            self.spawn();
        }
        self.terminal.grab_focus();
    }

    fn hide(&self) {
        self.width.set(self.width());
        self.pane.set_visible(false);
    }

    /// Run claude in the terminal, with the window's socket in its
    /// environment on top of the window's own.
    fn spawn(self: &Rc<Self>) {
        let launch = self.launch.borrow();
        let Some(launch) = launch.as_ref() else {
            return;
        };
        let Some(workdir) = launch.workdir.to_str() else {
            self.show_ended("Can't start claude in a directory whose name isn't UTF-8.");
            return;
        };
        let env = format!("COMMEDIT_UI_SOCKET={}", launch.socket.display());
        self.ended.set_visible(false);
        self.running.set(true);
        let weak = Rc::downgrade(self);
        self.terminal.spawn_async(
            vte4::PtyFlags::DEFAULT,
            Some(workdir),
            &["claude"],
            &[&env],
            glib::SpawnFlags::SEARCH_PATH,
            || {},
            -1,
            None::<&gio::Cancellable>,
            move |result| {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                if let Err(err) = result {
                    this.running.set(false);
                    this.show_ended(&format!("Couldn't start claude: {}", err.message()));
                }
            },
        );
        self.terminal.grab_focus();
    }

    fn show_ended(&self, note: &str) {
        self.ended_label.set_text(note);
        self.ended.set_visible(true);
    }
}

/// How wide the pane opens in a window `total` wide: its `width`, unless
/// that leaves the editor less than [`EDITOR_MIN`], but not narrower than
/// [`PANE_MIN`] for that. The history list, `list` wide now, and the editor
/// shrink alike as the pane opens, so the editor keeps its share.
fn open_width(width: i32, total: i32, list: i32) -> i32 {
    let editor = (total - list).max(1);
    let content = EDITOR_MIN * total / editor;
    width.min((total - content).max(PANE_MIN))
}

/// What the pane says once claude is gone, from its wait status.
fn exit_note(status: i32) -> String {
    match status & 0x7f {
        0 => match (status >> 8) & 0xff {
            0 => "Claude exited.".to_string(),
            code => format!("Claude exited with status {code}."),
        },
        signal => format!("Claude was killed by signal {signal}."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pane_opens_leaving_the_editor_room() {
        // The default window fits the default width.
        let d = crate::window_state::WindowState::default();
        assert_eq!(
            open_width(d.agent_width, d.width, d.list_width),
            DEFAULT_WIDTH
        );
        // A wide window takes the width as saved, a narrower one less, which
        // leaves the editor 420 of the 600 it shares with the list.
        assert_eq!(open_width(1200, 2560, 480), 1200);
        assert_eq!(open_width(1200, 1600, 480), 1000);
        // A small window, or a wide list, keeps a usable pane; a narrow saved
        // width stays.
        assert_eq!(open_width(DEFAULT_WIDTH, 1024, 480), PANE_MIN);
        assert_eq!(open_width(DEFAULT_WIDTH, 1400, 1000), PANE_MIN);
        assert_eq!(open_width(300, 1024, 480), 300);
    }

    #[test]
    fn exit_note_reads_the_wait_status() {
        assert_eq!(exit_note(0), "Claude exited.");
        assert_eq!(exit_note(1 << 8), "Claude exited with status 1.");
        assert_eq!(exit_note(9), "Claude was killed by signal 9.");
        // A core dump sets bit 7 on top of the signal.
        assert_eq!(exit_note(0x80 | 11), "Claude was killed by signal 11.");
    }
}
