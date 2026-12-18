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
//! The terminal draws in GitHub's light colors, like the diff view, and claude
//! runs with its light theme whatever the user picked, as commedit has no dark
//! mode to follow. A right click opens a menu to copy the selection or paste
//! the clipboard, which Ctrl+Shift+C/V do as well.
//!
//! The pane sits outside the content stack, in a Paned of its own beside it,
//! so the Compare page replaces the editor without hiding the agent mid-chat.
//! Only its width is remembered (`window_state`), never whether it was open.
//!
//! The toggle is greyed out, its tooltip saying why, unless claude is on PATH
//! and the commedit plugin is installed, enabled and at least
//! [`AGENT_PLUGIN_MIN`]: an older plugin ignores COMMEDIT_UI_SOCKET and would
//! open a session of its own behind the window. The window probes at start
//! and on every Reload, asynchronously, asking `claude plugin list --json`.
//! For development, COMMEDIT_PLUGIN_DIR names a plugin checkout to run with
//! `claude --plugin-dir` instead, which replaces an installed plugin of the
//! same name for that session.

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, gio, glib, Align, Orientation};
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

/// The oldest commedit plugin release whose MCP server proxies to a window
/// and which ships the window's hooks. Bump it whenever the socket protocol
/// between the window and commedit-mcp changes.
pub(crate) const AGENT_PLUGIN_MIN: &str = "0.14.1";

const READY_TOOLTIP: &str =
    "Run Claude Code beside the history: its edits land in this window, undoable as usual";

/// How long `claude plugin list` may take before the probe gives up.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// What the probe's verdicts say to do once fixed, as Reload probes again.
const RETRY: &str = "then Reload";

/// Settings claude runs with on top of the user's own: its light theme, as
/// the terminal is light like the diff view, and a dark theme's colors are
/// meant for a dark background.
const CLAUDE_SETTINGS: &str = r#"{"theme":"light"}"#;

/// The terminal's text and background, GitHub's light palette (Primer
/// primitives 7) like the diff view's (see `highlight`).
const FOREGROUND: &str = "#24292f";
const BACKGROUND: &str = "#ffffff";

/// The 16 ANSI colors of the same palette: black, red, green, yellow, blue,
/// magenta, cyan and white, then their bright variants.
const PALETTE: [&str; 16] = [
    "#24292f", "#cf222e", "#116329", "#4d2d00", "#0969da", "#8250df", "#1b7c83", "#6e7781",
    "#57606a", "#a40e26", "#1a7f37", "#633c01", "#218bff", "#a475f9", "#3192aa", "#8c959f",
];

/// Where the terminal runs claude.
struct Launch {
    workdir: PathBuf,
    socket: PathBuf,
}

/// Whether the toggle may open the pane.
pub(crate) enum Probe {
    Checking,
    /// claude runs with these arguments.
    Ready(Vec<String>),
    /// Why not, for the toggle's tooltip.
    Unavailable(String),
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
    restart: gtk::Button,
    /// The pane's width while hidden, as the root's width minus its position.
    width: Cell<i32>,
    /// The position `show` gave the root, to tell when the pane was resized.
    shown_at: Cell<i32>,
    /// How wide the history list in the content is now.
    list: Box<dyn Fn() -> i32>,
    /// A claude runs (or is about to) in the terminal.
    running: Cell<bool>,
    launch: RefCell<Option<Launch>>,
    probe: RefCell<Probe>,
    /// Counts probes, so only the latest one's verdict lands.
    probes: Cell<u64>,
    /// A plugin checkout to run instead of the installed plugin.
    plugin_dir: Option<PathBuf>,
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
        let rgba = |hex| gdk::RGBA::parse(hex).expect("valid colour");
        let palette = PALETTE.map(rgba);
        terminal.set_colors(
            Some(&rgba(FOREGROUND)),
            Some(&rgba(BACKGROUND)),
            &palette.each_ref(),
        );
        add_clipboard(&terminal);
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
            restart,
            width: Cell::new(width),
            shown_at: Cell::new(-1),
            list: Box::new(list),
            running: Cell::new(false),
            launch: RefCell::new(None),
            probe: RefCell::new(Probe::Checking),
            probes: Cell::new(0),
            plugin_dir: plugin_dir_from_env(),
        });

        let weak = Rc::downgrade(&this);
        this.toggle.connect_toggled(move |toggle| {
            if let Some(this) = weak.upgrade() {
                if toggle.is_active() {
                    this.show();
                } else {
                    this.hide();
                }
                this.sync();
            }
        });
        let weak = Rc::downgrade(&this);
        this.restart.connect_clicked(move |_| {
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
                this.sync();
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

    /// Have the pane run claude in `workdir` with the window's agent
    /// `socket`, once a probe found it can, or tell why it can't without one.
    pub(crate) fn start(self: &Rc<Self>, socket: Result<PathBuf, String>, workdir: &Path) {
        match socket {
            Ok(socket) => {
                *self.launch.borrow_mut() = Some(Launch {
                    workdir: workdir.to_path_buf(),
                    socket,
                });
                self.probe();
            }
            Err(err) => {
                *self.probe.borrow_mut() = Probe::Unavailable(format!(
                    "This window has no agent socket for Claude to reach it: {err}"
                ));
                self.sync();
            }
        }
    }

    /// Check (again) for claude and the commedit plugin. The toggle stays
    /// insensitive until the answer is in, unless the pane is in use.
    pub(crate) fn probe(self: &Rc<Self>) {
        let Some(workdir) = self.launch.borrow().as_ref().map(|l| l.workdir.clone()) else {
            return;
        };
        let generation = self.probes.get() + 1;
        self.probes.set(generation);
        *self.probe.borrow_mut() = Probe::Checking;
        self.sync();
        let plugin_dir = self.plugin_dir.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let probe = check(&workdir, plugin_dir.as_deref(), RETRY).await;
            if let Some(this) = weak.upgrade() {
                if this.probes.get() == generation {
                    *this.probe.borrow_mut() = probe;
                    this.sync();
                }
            }
        });
    }

    /// Light up the toggle and Restart as the probe says. A pane in use stays
    /// reachable whatever a later probe found.
    fn sync(&self) {
        let probe = self.probe.borrow();
        let (ready, tooltip) = match &*probe {
            Probe::Checking => (false, "Checking for Claude…".to_string()),
            Probe::Ready(argv) if argv.len() > 1 => {
                (true, format!("{READY_TOOLTIP}\nRuns {}", argv.join(" ")))
            }
            Probe::Ready(_) => (true, READY_TOOLTIP.to_string()),
            Probe::Unavailable(why) => (false, why.clone()),
        };
        self.toggle
            .set_sensitive(ready || self.toggle.is_active() || self.running.get());
        self.toggle.set_tooltip_text(Some(&tooltip));
        self.restart.set_sensitive(ready);
        self.restart
            .set_tooltip_text((!ready).then_some(tooltip.as_str()));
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
        let argv = match &*self.probe.borrow() {
            Probe::Ready(argv) => argv.clone(),
            Probe::Checking => {
                self.show_ended("Still checking for Claude.");
                return;
            }
            Probe::Unavailable(why) => {
                self.show_ended(why);
                return;
            }
        };
        let argv: Vec<&str> = argv
            .iter()
            .map(String::as_str)
            .chain(["--settings", CLAUDE_SETTINGS])
            .collect();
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
            &argv,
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
                    this.sync();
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

/// Let `terminal` copy its selection and paste the clipboard, from a context
/// menu or with Ctrl+Shift+C/V, as VTE shows a menu but brings no items or
/// keys for it. Copy is greyed out while nothing is selected.
fn add_clipboard(terminal: &vte4::Terminal) {
    let copy = gio::SimpleAction::new("copy", None);
    copy.set_enabled(false);
    let weak = terminal.downgrade();
    copy.connect_activate(move |_, _| {
        if let Some(terminal) = weak.upgrade() {
            terminal.copy_clipboard_format(vte4::Format::Text);
        }
    });
    let paste = gio::SimpleAction::new("paste", None);
    let weak = terminal.downgrade();
    paste.connect_activate(move |_, _| {
        if let Some(terminal) = weak.upgrade() {
            terminal.paste_clipboard();
        }
    });
    let actions = gio::SimpleActionGroup::new();
    actions.add_action(&copy);
    actions.add_action(&paste);
    terminal.insert_action_group("term", Some(&actions));
    terminal.connect_selection_changed(move |terminal| copy.set_enabled(terminal.has_selection()));

    // The shortcuts see the keys before VTE does, and keep them even with
    // nothing to copy, as VTE would pass them on to claude.
    let keys = gtk::ShortcutController::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let menu = gio::Menu::new();
    for (label, action, accel) in [
        ("_Copy", "term.copy", "<Control><Shift>c"),
        ("_Paste", "term.paste", "<Control><Shift>v"),
    ] {
        let item = gio::MenuItem::new(Some(label), Some(action));
        item.set_attribute_value("accel", Some(&accel.to_variant()));
        menu.append_item(&item);
        keys.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string(accel),
            Some(gtk::CallbackAction::new(move |widget, _| {
                let _ = widget.activate_action(action, None);
                glib::Propagation::Stop
            })),
        ));
    }
    terminal.add_controller(keys);
    terminal.set_context_menu_model(Some(&menu));
}

/// The plugin checkout COMMEDIT_PLUGIN_DIR names for development, made
/// absolute, as claude runs in the workspace root.
pub(crate) fn plugin_dir_from_env() -> Option<PathBuf> {
    std::env::var_os("COMMEDIT_PLUGIN_DIR")
        .filter(|dir| !dir.is_empty())
        .map(|dir| std::path::absolute(&dir).unwrap_or_else(|_| dir.into()))
}

/// Whether claude and a current commedit plugin are there. With `plugin_dir`,
/// claude runs that plugin checkout instead of the installed one. A verdict
/// against says how to fix it, and `retry` (such as "then Reload") how to
/// look again after that.
pub(crate) async fn check(workdir: &Path, plugin_dir: Option<&Path>, retry: &str) -> Probe {
    if glib::find_program_in_path("claude").is_none() {
        return Probe::Unavailable(format!(
            "claude is not on PATH. Install Claude Code, {retry}."
        ));
    }
    if let Some(dir) = plugin_dir {
        return if has_server_binary(dir) {
            let dir = dir.display().to_string();
            Probe::Ready(vec!["claude".into(), "--plugin-dir".into(), dir])
        } else {
            Probe::Unavailable(format!(
                "COMMEDIT_PLUGIN_DIR has no bin/commedit-mcp-* in {}. Build one as \
                 plugin/CLAUDE.md says, {retry}.",
                dir.display()
            ))
        };
    }
    match plugin_list(workdir).await {
        Ok(json) => match plugin_verdict(&json, AGENT_PLUGIN_MIN, retry) {
            Ok(()) => Probe::Ready(vec!["claude".into()]),
            Err(why) => Probe::Unavailable(why),
        },
        Err(why) => Probe::Unavailable(why),
    }
}

/// `claude plugin list --json`, run in `workdir`, as a project's settings
/// may enable or disable a plugin there.
async fn plugin_list(workdir: &Path) -> Result<String, String> {
    let launcher = gio::SubprocessLauncher::new(
        gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
    );
    launcher.set_cwd(workdir);
    let argv = ["claude", "plugin", "list", "--json"].map(OsStr::new);
    let process = launcher
        .spawn(&argv)
        .map_err(|err| format!("Couldn't run claude plugin list: {}", err.message()))?;
    let output = glib::future_with_timeout(PROBE_TIMEOUT, process.communicate_utf8_future(None));
    let (stdout, stderr) = match output.await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => return Err(format!("claude plugin list failed: {}", err.message())),
        Err(_) => {
            process.force_exit();
            return Err(format!(
                "claude plugin list didn't answer within {} s",
                PROBE_TIMEOUT.as_secs()
            ));
        }
    };
    if !process.is_successful() {
        let stderr = stderr.unwrap_or_default();
        let why = stderr.lines().next().unwrap_or("no reason given");
        return Err(format!("claude plugin list failed: {why}"));
    }
    Ok(stdout.map(String::from).unwrap_or_default())
}

/// Whether a plugin checkout has a commedit-mcp to run.
fn has_server_binary(dir: &Path) -> bool {
    std::fs::read_dir(dir.join("bin")).is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("commedit-mcp-")
        })
    })
}

/// Read `claude plugin list --json`: Ok when the commedit plugin is enabled
/// and at least `min`, else why not and how to fix it, `retry` saying how to
/// look again. Every enabled copy counts, as each one would load its own
/// server.
fn plugin_verdict(json: &str, min: &str, retry: &str) -> Result<(), String> {
    let plugins: Vec<serde_json::Value> = serde_json::from_str(json)
        .map_err(|err| format!("Couldn't read claude plugin list's answer: {err}"))?;
    let ours: Vec<&serde_json::Value> = plugins
        .iter()
        .filter(|p| {
            p["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("commedit@"))
        })
        .collect();
    let Some(first) = ours.first() else {
        return Err(format!(
            "The commedit plugin isn't installed. Install it, {retry}:\n\
             claude plugin marketplace add https://martinwilli.github.io/commedit/marketplace.json\n\
             claude plugin install commedit@commedit"
        ));
    };
    let id = |p: &serde_json::Value| p["id"].as_str().unwrap_or_default().to_string();
    let enabled: Vec<_> = ours.iter().filter(|p| p["enabled"] == true).collect();
    if enabled.is_empty() {
        return Err(format!(
            "The commedit plugin is disabled here. Enable it, {retry}:\n\
             claude plugin enable {}",
            id(first)
        ));
    }
    for plugin in enabled {
        let version = plugin["version"].as_str().unwrap_or("unknown");
        if !version_at_least(version, min) {
            return Err(format!(
                "The commedit plugin {version} is too old (needs ≥ {min}). Update it, \
                 {retry}:\nclaude plugin update {}",
                id(plugin)
            ));
        }
    }
    Ok(())
}

/// Whether `version` is `min` or later, comparing major.minor.patch. A
/// version that doesn't parse is too old.
fn version_at_least(version: &str, min: &str) -> bool {
    match (parse_version(version), parse_version(min)) {
        (Some(version), Some(min)) => version >= min,
        _ => false,
    }
}

/// Major, minor and patch of a version such as 0.14.0, v0.14 or 0.14.0-rc1.
fn parse_version(version: &str) -> Option<[u64; 3]> {
    let core = version.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let mut out = [0; 3];
    for (i, slot) in out.iter_mut().enumerate() {
        match parts.next() {
            Some(part) => *slot = part.parse().ok()?,
            None if i > 0 => break,
            None => return None,
        }
    }
    parts.next().is_none().then_some(out)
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

    #[test]
    fn versions_compare_by_number() {
        assert_eq!(parse_version("0.14.0"), Some([0, 14, 0]));
        assert_eq!(parse_version("v1.2"), Some([1, 2, 0]));
        assert_eq!(parse_version("0.14.0-rc1"), Some([0, 14, 0]));
        assert_eq!(parse_version("unknown"), None);
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("1.2.3.4"), None);
        assert!(version_at_least("0.14.0", "0.14.0"));
        assert!(version_at_least("0.14.1", "0.14.0"));
        assert!(version_at_least("1.0.0", "0.14.0"));
        assert!(!version_at_least("0.13.9", "0.14.0"));
        // Not a string compare: 0.9 is older than 0.14.
        assert!(!version_at_least("0.9.0", "0.14.0"));
        assert!(!version_at_least("unknown", "0.14.0"));
    }

    /// One plugin list entry as claude prints it, trimmed.
    fn entry(id: &str, version: &str, enabled: bool) -> String {
        let more = r#""scope": "user", "installPath": "/x", "projectEnabled": false"#;
        format!(r#"{{"id": "{id}", "version": "{version}", "enabled": {enabled}, {more}}}"#)
    }

    fn verdict(entries: &[String]) -> Result<(), String> {
        plugin_verdict(&format!("[{}]", entries.join(",")), "0.14.0", RETRY)
    }

    #[test]
    fn plugin_verdict_wants_an_enabled_current_commedit() {
        let other = entry("clangd-lsp@claude-plugins-official", "1.0.0", true);
        assert!(verdict(&[other.clone(), entry("commedit@commedit", "0.14.0", true)]).is_ok());
        assert!(verdict(&[entry("commedit@commedit", "0.15.2", true)]).is_ok());

        let why = verdict(std::slice::from_ref(&other)).unwrap_err();
        assert!(why.contains("isn't installed"), "{why}");
        assert!(
            why.contains("claude plugin install commedit@commedit"),
            "{why}"
        );

        let why = verdict(&[entry("commedit@commedit", "0.14.0", false)]).unwrap_err();
        assert!(
            why.contains("claude plugin enable commedit@commedit"),
            "{why}"
        );

        let why = verdict(&[entry("commedit@commedit", "0.11.1", true)]).unwrap_err();
        assert!(why.contains("0.11.1 is too old (needs ≥ 0.14.0)"), "{why}");
        assert!(
            why.contains("claude plugin update commedit@commedit"),
            "{why}"
        );
    }

    #[test]
    fn plugin_verdict_refuses_any_old_enabled_copy() {
        // A disabled old copy doesn't load, an enabled one would.
        let current = entry("commedit@commedit", "0.14.0", true);
        assert!(verdict(&[current.clone(), entry("commedit@mirror", "0.11.1", false)]).is_ok());
        let why = verdict(&[current, entry("commedit@mirror", "0.11.1", true)]).unwrap_err();
        assert!(
            why.contains("claude plugin update commedit@mirror"),
            "{why}"
        );
    }

    #[test]
    fn plugin_verdict_says_how_to_retry() {
        let old = format!("[{}]", entry("commedit@commedit", "0.11.1", true));
        let why = plugin_verdict(&old, "0.14.0", RETRY).unwrap_err();
        assert!(why.contains("Update it, then Reload:\n"), "{why}");
        let why = plugin_verdict(&old, "0.14.0", "then try again").unwrap_err();
        assert!(why.contains("Update it, then try again:\n"), "{why}");
    }

    #[test]
    fn plugin_verdict_reports_garbage() {
        let why = plugin_verdict("Error: no", "0.14.0", RETRY).unwrap_err();
        assert!(
            why.starts_with("Couldn't read claude plugin list's answer"),
            "{why}"
        );
    }

    #[test]
    fn plugin_dir_needs_a_server_binary() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_server_binary(dir.path()));
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        std::fs::write(dir.path().join("bin/launch.sh"), "").unwrap();
        assert!(!has_server_binary(dir.path()));
        std::fs::write(dir.path().join("bin/commedit-mcp-linux-x86_64"), "").unwrap();
        assert!(has_server_binary(dir.path()));
    }
}
