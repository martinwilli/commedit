//! Serving the window's own editing session to agents. A tokio runtime on a
//! thread of its own accepts MCP connections on a Unix socket in the user's
//! runtime dir (`commedit-mcp` proxies its stdio there when
//! `COMMEDIT_UI_SOCKET` names it), and every tool call's work comes back to the
//! GTK main thread as a job, run against the window's `Repo` and trash one at
//! a time, in order. The UI blocks for an agent's rewrite exactly as it does
//! for the user's own.
//!
//! The job rules: a job first waits out a gesture holding a plan over the rows
//! shown (a drag, a drop's picker popover); a write is refused while the user
//! has unsaved edits, naming them; and once a job changed the session, the
//! window catches up (refreshes, or enters or leaves conflict mode), unless
//! unsaved edits make that wait for a later job. An agent may also ask what
//! the window shows (`ui_context`), answered in turn with the jobs, and have
//! it catch up with the files on disk and with git (`ui_refresh`), which
//! follows the job rules but for the refusal. The git-dir watcher
//! (`git_watch`) queues the same catch-up whenever git moved something, so
//! the queue lives on without the socket.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use commedit_engine::repo::{HeadState, Repo};
use commedit_engine::trash::Trash;
use commedit_mcp::dto::{UiContextResp, UiDiffSelectionDto, UiMessageSelectionDto, UiRefreshResp};
use commedit_mcp::error::invalid;
use commedit_mcp::host::{head_refusal, serve_socket, Access, SessionHost, SessionJob, UiReply};
use gtk::glib;
use gtk::prelude::*;
use rmcp::ErrorData;
use tokio::sync::{mpsc, oneshot};

use crate::buffer_util::buffer_text;
use crate::conflict::conflict_header_path;
use crate::linenums::diff_line_numbers;
use crate::state::DirtyParts;

/// How often a job waiting out a gesture looks again.
const BUSY_POLL: Duration = Duration::from_millis(100);

/// Selected text an agent gets is cut after this many bytes.
pub(crate) const SELECTION_CAP: usize = 4 * 1024;

/// The editor's whole text an agent gets (`ui_context` with `full`) is cut
/// after this many bytes.
pub(crate) const DETAIL_CAP: usize = 64 * 1024;

/// The socket the window of process `pid` serves agents on, below the user's
/// `runtime_dir`.
pub(crate) fn socket_path(runtime_dir: &Path, pid: u32) -> PathBuf {
    runtime_dir.join("commedit").join(format!("{pid}.sock"))
}

/// The popover open on `parent`, if any: the drop pickers hang theirs off the
/// history list, the Edit history dropdown off its button. A popover unparents
/// itself once closed.
pub(crate) fn open_popover(parent: &impl IsA<gtk::Widget>) -> Option<gtk::Popover> {
    let mut child = parent.as_ref().first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Ok(popover) = widget.downcast::<gtk::Popover>() {
            if popover.is_visible() {
                return Some(popover);
            }
        }
    }
    None
}

/// The window's side of the session, all on the GTK main thread.
pub(crate) struct WindowSession {
    pub(crate) repo: Rc<RefCell<Repo>>,
    pub(crate) trash: Rc<RefCell<Trash>>,
    /// Whether a gesture holds a plan computed from the rows shown now. A
    /// rewrite under it would apply that plan to rows that changed meanwhile,
    /// and mutating mid-drag crashed GTK (see `dragdrop::run_post_drag`).
    pub(crate) busy: Rc<dyn Fn() -> bool>,
    /// The user's unsaved edits, as the Save button sees them.
    pub(crate) unsaved: Rc<dyn Fn() -> DirtyParts>,
    /// What the window shows, with the editor's whole text if asked to.
    pub(crate) context: Rc<dyn Fn(bool) -> UiContextResp>,
    /// Bring the window up to date with a session a job changed.
    pub(crate) catch_up: Rc<dyn Fn()>,
    /// Tell the user something in the status line.
    pub(crate) note: Rc<dyn Fn(&str)>,
    /// The ids of the operations agents recorded, for Edit history to mark.
    pub(crate) agent_ops: Rc<RefCell<HashSet<String>>>,
    /// Briefly highlight the rows of the given change ids, once caught up.
    pub(crate) flash: FlashRows,
}

/// Highlights the history rows of some change ids for a moment.
pub(crate) type FlashRows = Rc<dyn Fn(&[String])>;

/// What a job did to the session.
#[derive(Default)]
struct Ran {
    /// Whether the session changed at all.
    changed: bool,
    /// The change ids the operations it recorded touched.
    touched: Vec<String>,
}

impl WindowSession {
    /// Run `job`, unless it is a write the user's unsaved edits refuse.
    fn run(&self, access: Access, job: SessionJob) -> Ran {
        if access == Access::Write {
            let unsaved = (self.unsaved)();
            if !unsaved.is_clean() {
                job(Err(invalid(refusal(&unsaved))));
                return Ran::default();
            }
        }
        let before = fingerprint(&self.repo.borrow());
        let known: HashSet<String> = self
            .repo
            .borrow()
            .session_ops()
            .iter()
            .map(|op| op.id())
            .collect();
        let ran = {
            let mut repo = self.repo.borrow_mut();
            let mut trash = self.trash.borrow_mut();
            // A panic would otherwise unwind into the main loop and abort the
            // window, unsaved edits and all; the agent gets an error instead.
            std::panic::catch_unwind(AssertUnwindSafe(|| {
                job(Ok((&mut *repo, &mut *trash)));
            }))
        };
        if ran.is_err() {
            eprintln!("commedit: an agent's request panicked");
        }
        let mut touched = Vec::new();
        for op in self.repo.borrow().session_ops() {
            if !known.contains(&op.id()) {
                self.agent_ops.borrow_mut().insert(op.id());
                touched.extend_from_slice(op.affected());
            }
        }
        Ran {
            changed: fingerprint(&self.repo.borrow()) != before,
            touched,
        }
    }

    /// Catch the session up with git and the files on disk, as an agent asks
    /// after editing files or running plain git: absorb the commits made on
    /// HEAD, then snapshot every worktree's uncommitted changes. Whether that
    /// changed the session, or why it can't, for the user and for the agent.
    /// When git wrote no more than the window's `own` rewrite did, the disk
    /// already is what the session shows, so the snapshot (the step that costs
    /// on a big worktree) waits for HEAD to have moved after all.
    fn refresh_from_disk(&self, own: bool) -> Result<bool, (String, String)> {
        let mut repo = self.repo.borrow_mut();
        // Git is frozen while a rewrite is held; the conflict view shows that.
        if repo.is_pending() {
            return Ok(false);
        }
        if let Some(refused) = head_notes(&repo.head_state()) {
            return Err(refused);
        }
        let before = fingerprint(&repo);
        repo.sync_to_git_head()
            .and_then(|synced| {
                if synced || !own {
                    repo.snapshot_working_copy()
                } else {
                    Ok(())
                }
            })
            .map_err(|err| {
                (
                    format!("Catching up with git failed: {err:#}"),
                    format!("the window can't catch up with git: {err:#}"),
                )
            })?;
        Ok(fingerprint(&repo) != before)
    }
}

/// What the window tells the user, and an agent asking it to catch up, while
/// git HEAD stands where `head` says; None where the window follows it. A
/// detached HEAD is likely a rebase or a bisect running, which the window
/// waits out; HEAD on another branch or the branch rewritten takes a Reload.
fn head_notes(head: &HeadState) -> Option<(String, String)> {
    let note = match head {
        HeadState::Followed => return None,
        HeadState::Detached(branch) => {
            format!("HEAD detached from {branch}; waiting until it's back, or Reload")
        }
        HeadState::OtherBranch(branch) => {
            format!("Branch {branch} is checked out now; Reload to edit it")
        }
        HeadState::Rewritten => {
            "The branch was rewritten outside comm(ed)it; Reload to pick that up".to_string()
        }
    };
    Some((note, head_refusal(head)?))
}

/// What tells whether the session changed: every change is a jj operation (a
/// rewrite, a time-travel, a snapshot of new working-copy edits, a HEAD
/// catch-up), or moves the cursor over them, or holds a rewrite back.
fn fingerprint(repo: &Repo) -> impl PartialEq {
    (
        repo.repo.op_id().clone(),
        repo.op_cursor(),
        repo.is_pending(),
    )
}

/// Why a write is refused while the user holds `unsaved` edits: names them,
/// so the agent can ask the user to settle them.
fn refusal(unsaved: &DirtyParts) -> String {
    let mut parts = Vec::new();
    if unsaved.message {
        parts.push("the commit message".to_string());
    }
    if unsaved.identity {
        parts.push("the author/committer fields".to_string());
    }
    parts.extend(unsaved.files.iter().cloned());
    format!(
        "the user has unsaved edits in the comm(ed)it window ({}): ask them to Save or \
         discard those, then retry",
        parts.join(", ")
    )
}

/// What an agent's connection, or the git-dir watcher, asks of the window's
/// main thread.
enum Job {
    /// Tool work against the session.
    Session(Access, SessionJob),
    /// What the window shows (`ui_context`).
    Context(bool, UiReply<UiContextResp>),
    /// Catch up with the files on disk and with git: an agent's `ui_refresh`,
    /// answered, or the watcher's, telling whether git wrote no more than the
    /// window's `own` rewrite did.
    Refresh {
        own: bool,
        reply: Option<UiReply<UiRefreshResp>>,
    },
}

/// The window's session work, run on the main thread one job at a time and in
/// order: what agents ask over the socket, and the catch-ups the git-dir
/// watcher asks for. Cloning it gives another way in to the same queue.
#[derive(Clone)]
pub(crate) struct JobQueue {
    jobs: mpsc::UnboundedSender<Job>,
    stopped: Rc<Cell<bool>>,
}

/// The jobs a [`JobQueue`] holds until [`QueuedJobs::serve`] starts on them.
pub(crate) struct QueuedJobs {
    queue: mpsc::UnboundedReceiver<Job>,
    jobs: JobQueue,
}

impl JobQueue {
    /// An empty queue, and what runs it once the window's side is built.
    pub(crate) fn new() -> (Self, QueuedJobs) {
        let (jobs, queue) = mpsc::unbounded_channel();
        let jobs = Self {
            jobs,
            stopped: Rc::new(Cell::new(false)),
        };
        let queued = QueuedJobs {
            queue,
            jobs: jobs.clone(),
        };
        (jobs, queued)
    }

    /// Catch the window up with git, as the watcher asks once git wrote
    /// something; `own` if that was no more than the window's own rewrite.
    pub(crate) fn catch_up_with_git(&self, own: bool) {
        let _ = self.jobs.send(Job::Refresh { own, reply: None });
    }

    /// Run no more jobs: those queued or still to come are dropped, an
    /// agent's unanswered.
    pub(crate) fn stop(&self) {
        self.stopped.set(true);
    }
}

impl QueuedJobs {
    /// Run the jobs against `window`'s session, until stopped or every way in
    /// to the queue is gone, and serve the session to agents on this
    /// process's socket below `runtime_dir`. The jobs run even if the socket
    /// fails.
    pub(crate) fn serve(
        self,
        window: WindowSession,
        runtime_dir: &Path,
    ) -> io::Result<AgentSocket> {
        glib::spawn_future_local(run_jobs(window, self.queue, self.jobs.stopped.clone()));
        AgentSocket::start(&self.jobs, runtime_dir)
    }
}

/// Run the jobs on the main thread, one at a time and in order, until stopped.
async fn run_jobs(
    window: WindowSession,
    mut jobs: mpsc::UnboundedReceiver<Job>,
    stopped: Rc<Cell<bool>>,
) {
    // A read moves the session too, at times (a snapshot of new working-copy
    // edits, a `git commit` caught up with). While the user's edits keep the
    // window from catching up, the next job does.
    let mut behind = false;
    // The note last shown for HEAD the window can't follow, with the session
    // it was shown for. A rebase moves HEAD for every commit it picks, so the
    // note shows once for as long as git and the session stay that way.
    let mut noted = None;
    while let Some(job) = jobs.recv().await {
        if stopped.get() {
            break;
        }
        // Reading the widgets needs no gesture to end.
        if let Job::Context(full, reply) = job {
            let _ = reply.send(Ok((window.context)(full)));
            continue;
        }
        settle(&*window.busy).await;
        if stopped.get() {
            break;
        }
        let mut refreshed = None;
        let ran = match job {
            Job::Session(access, job) => window.run(access, job),
            Job::Refresh { own, reply } => match window.refresh_from_disk(own) {
                Ok(changed) => {
                    noted = None;
                    refreshed = reply;
                    Ran {
                        changed,
                        touched: Vec::new(),
                    }
                }
                Err((note, refusal)) => {
                    let now = (fingerprint(&window.repo.borrow()), note);
                    if noted.as_ref() != Some(&now) {
                        (window.note)(&now.1);
                        noted = Some(now);
                    }
                    if let Some(reply) = reply {
                        let _ = reply.send(Err(invalid(refusal)));
                    }
                    continue;
                }
            },
            Job::Context(..) => continue,
        };
        behind |= ran.changed;
        if behind && (window.unsaved)().is_clean() {
            (window.catch_up)();
            behind = false;
        }
        if let Some(reply) = refreshed {
            let _ = reply.send(Ok(UiRefreshResp {
                changed: ran.changed,
                deferred: behind,
            }));
        }
        if !ran.touched.is_empty() {
            (window.flash)(&ran.touched);
        }
    }
}

/// Wait until no gesture is `busy`. Yields at low priority first, so the idle
/// work a finished gesture queued (a drop's rewrite, a picked lane) runs before
/// the job does.
async fn settle(busy: &dyn Fn() -> bool) {
    loop {
        glib::timeout_future_with_priority(glib::Priority::LOW, Duration::ZERO).await;
        if !busy() {
            return;
        }
        glib::timeout_future(BUSY_POLL).await;
    }
}

/// A host handing each job to the main thread's queue.
struct WindowHost {
    jobs: mpsc::UnboundedSender<Job>,
}

impl WindowHost {
    fn queue(&self, job: Job) -> Result<(), ErrorData> {
        self.jobs
            .send(job)
            .map_err(|_| ErrorData::internal_error("the comm(ed)it window is closed", None))
    }
}

impl SessionHost for WindowHost {
    fn submit(&self, access: Access, job: SessionJob) -> Result<(), ErrorData> {
        self.queue(Job::Session(access, job))
    }

    fn ui_context(&self, full: bool, reply: UiReply<UiContextResp>) -> Result<(), ErrorData> {
        self.queue(Job::Context(full, reply))
    }

    fn ui_refresh(&self, reply: UiReply<UiRefreshResp>) -> Result<(), ErrorData> {
        self.queue(Job::Refresh {
            own: false,
            reply: Some(reply),
        })
    }
}

/// `text` cut after `max` bytes (at a character boundary), and whether it was.
pub(crate) fn capped(mut text: String, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
}

/// The 1-based line span `first..=last`: `3`, or `3-5`.
fn span(first: u32, last: u32) -> String {
    if first == last {
        first.to_string()
    } else {
        format!("{first}-{last}")
    }
}

/// The lines (0-based) the selection in `buffer` covers and its text, if any
/// is selected. A last line the selection only touches at its start doesn't
/// count, as when whole lines are selected.
fn selection(buffer: &sourceview5::Buffer) -> Option<(usize, usize, String)> {
    let (start, end) = buffer.selection_bounds()?;
    let first = start.line() as usize;
    let mut last = end.line() as usize;
    if last > first && end.starts_line() {
        last -= 1;
    }
    Some((first, last, buffer.text(&start, &end, false).to_string()))
}

/// The text selected in the message editor `buffer`.
pub(crate) fn message_selection(buffer: &sourceview5::Buffer) -> Option<UiMessageSelectionDto> {
    let (first, last, text) = selection(buffer)?;
    let (text, truncated) = capped(text, SELECTION_CAP);
    Some(UiMessageSelectionDto {
        lines: span(first as u32 + 1, last as u32 + 1),
        text,
        truncated,
    })
}

/// The text selected in a diff `buffer`, a combined unified diff or (when
/// `conflict`) the conflict view, with the file it starts in.
pub(crate) fn diff_selection(
    buffer: &sourceview5::Buffer,
    conflict: bool,
) -> Option<UiDiffSelectionDto> {
    let (first, last, text) = selection(buffer)?;
    let all = buffer_text(buffer);
    let (file, old_lines, new_lines) = if conflict {
        // The conflict view's numbers are ours/theirs, not old/new.
        let file = all
            .split('\n')
            .take(first + 1)
            .filter_map(conflict_header_path)
            .last();
        (file.map(str::to_string), None, None)
    } else {
        diff_span(&all, first, last)
    };
    let (text, truncated) = capped(text, SELECTION_CAP);
    Some(UiDiffSelectionDto {
        file: file.unwrap_or_default(),
        old_lines,
        new_lines,
        text,
        truncated,
    })
}

/// What lines `first..=last` (0-based) of the combined diff `text` cover: the
/// file they start in, and the old- and new-side lines of that file among them.
fn diff_span(
    text: &str,
    first: usize,
    last: usize,
) -> (Option<String>, Option<String>, Option<String>) {
    let lines: Vec<&str> = text.split('\n').collect();
    let numbers = diff_line_numbers(text);
    let file = lines[..=first.min(lines.len() - 1)]
        .iter()
        .rev()
        .find_map(|line| diff_header_path(line));
    let (mut old, mut new) = (None::<(u32, u32)>, None::<(u32, u32)>);
    let widen = |range: &mut Option<(u32, u32)>, n: u32| {
        *range = Some(range.map_or((n, n), |(lo, hi)| (lo.min(n), hi.max(n))));
    };
    for i in first..=last.min(lines.len() - 1) {
        // The selection's file ends where the next one starts.
        if i > first && lines[i].starts_with("diff --git ") {
            break;
        }
        if let Some(n) = numbers[i].old {
            widen(&mut old, n);
        }
        if let Some(n) = numbers[i].new {
            widen(&mut new, n);
        }
    }
    let span = |range: Option<(u32, u32)>| range.map(|(lo, hi)| span(lo, hi));
    (file.map(str::to_string), span(old), span(new))
}

/// The path of a `diff --git a/<path> b/<path>` header line, both paths the
/// same as the diff renderer writes them.
fn diff_header_path(line: &str) -> Option<&str> {
    let paths = line.strip_prefix("diff --git a/")?;
    let half = paths.len().checked_sub(3)? / 2;
    let (a, b) = (paths.get(..half)?, paths.get(half..)?);
    (b.strip_prefix(" b/") == Some(a)).then_some(a)
}

/// Bind the socket at `path` in a directory only the user may enter, which is
/// all the authentication it needs. Replaces a socket a crashed process with
/// our pid left behind, and sweeps those of other windows that are gone.
fn bind(path: &Path) -> io::Result<UnixListener> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("the socket path has no directory"))?;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    remove_stale_sockets(dir);
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Remove the `<pid>.sock` files in `dir` whose window died without removing
/// its own (killed, or crashed): those of a pid with no process any more.
fn remove_stale_sockets(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.strip_suffix(".sock"))
            .and_then(|pid| pid.parse::<u32>().ok());
        if let Some(pid) = pid {
            if !Path::new("/proc").join(pid.to_string()).exists() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// The window's agent socket. Dropping it stops serving: the socket thread
/// closes every connection and exits, and the socket file goes away.
pub(crate) struct AgentSocket {
    path: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl AgentSocket {
    /// Serve the session `jobs` runs on this process's socket below
    /// `runtime_dir`.
    fn start(jobs: &JobQueue, runtime_dir: &Path) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let path = socket_path(runtime_dir, std::process::id());
        let listener = bind(&path)?;
        let host: Arc<dyn SessionHost> = Arc::new(WindowHost {
            jobs: jobs.jobs.clone(),
        });
        let (stop, stopping) = oneshot::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("agent-socket".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let listener = match tokio::net::UnixListener::from_std(listener) {
                        Ok(listener) => listener,
                        Err(err) => {
                            eprintln!("commedit: the agent socket failed: {err}");
                            return;
                        }
                    };
                    tokio::select! {
                        _ = stopping => {}
                        Err(err) = serve_socket(listener, host) => {
                            eprintln!("commedit: the agent socket stopped: {err}");
                        }
                    }
                });
                // Dropping the runtime cancels the connections still open.
            });
        let thread = match thread {
            Ok(thread) => thread,
            Err(err) => {
                let _ = std::fs::remove_file(&path);
                return Err(err);
            }
        };
        Ok(Self {
            path,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    /// Where agents reach this window, as `COMMEDIT_UI_SOCKET`.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AgentSocket {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn the_socket_lives_in_a_private_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = socket_path(tmp.path(), 4242);
        assert_eq!(path, tmp.path().join("commedit/4242.sock"));

        // A directory left too open is closed up, a stale socket replaced.
        let dir = path.parent().unwrap();
        std::fs::create_dir(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&path, "stale").unwrap();
        let listener = bind(&path).unwrap();
        let mode = std::fs::metadata(dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());
        drop(listener);
    }

    #[test]
    fn a_fresh_socket_directory_is_private() {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = socket_path(&tmp.path().join("run"), 1);
        bind(&path).unwrap();
        let mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn binding_sweeps_the_sockets_of_dead_windows() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("commedit");
        std::fs::create_dir(&dir).unwrap();
        // Above any pid_max, so surely no process; and this test's parent,
        // alive for sure.
        let dead = dir.join("4294967295.sock");
        let alive = socket_path(tmp.path(), std::os::unix::process::parent_id());
        let other = dir.join("notes.txt");
        for path in [&dead, &alive, &other] {
            std::fs::write(path, "").unwrap();
        }

        bind(&socket_path(tmp.path(), std::process::id())).unwrap();
        assert!(!dead.exists());
        assert!(alive.exists());
        assert!(other.exists());
    }

    #[test]
    fn selected_text_is_capped_at_a_character_boundary() {
        assert_eq!(capped("abc".into(), 3), ("abc".into(), false));
        assert_eq!(capped("abcd".into(), 3), ("abc".into(), true));
        // A two-byte character straddling the cap is left out whole.
        assert_eq!(capped("abé".into(), 3), ("ab".into(), true));
    }

    const DIFF: &str = "\
diff --git a/one.c b/one.c
--- a/one.c
+++ b/one.c
@@ -10,3 +10,3 @@
 ten
-eleven
+ELEVEN
 twelve
diff --git a/dir/two words.h b/dir/two words.h
--- a/dir/two words.h
+++ b/dir/two words.h
@@ -1,0 +1,2 @@
+new one
+new two";

    #[test]
    fn a_diff_selection_names_its_file_and_lines() {
        // From the removed line to the trailing context.
        assert_eq!(
            diff_span(DIFF, 5, 7),
            (
                Some("one.c".into()),
                Some("11-12".into()),
                Some("11-12".into())
            )
        );
        // Only the removed line: no new side.
        assert_eq!(
            diff_span(DIFF, 5, 5),
            (Some("one.c".into()), Some("11".into()), None)
        );
        // Into the next file: the lines stop where the selection's file ends.
        assert_eq!(
            diff_span(DIFF, 6, 13),
            (
                Some("one.c".into()),
                Some("12".into()),
                Some("11-12".into())
            )
        );
        // Added lines only, in a path with a space.
        assert_eq!(
            diff_span(DIFF, 12, 13),
            (Some("dir/two words.h".into()), None, Some("1-2".into()))
        );
        assert_eq!(diff_header_path("diff --git a/x b/y"), None);
        assert_eq!(diff_header_path("+diff --git a/x b/x"), None);
    }

    #[test]
    fn head_off_the_branch_gets_one_hint() {
        assert!(head_notes(&HeadState::Followed).is_none());
        let (note, refusal) = head_notes(&HeadState::Detached("main".into())).unwrap();
        assert!(note.starts_with("HEAD detached from main"), "{note}");
        assert!(note.contains("waiting until it's back"), "{note}");
        assert!(refusal.contains("retry once git is done"), "{refusal}");
        let (note, refusal) = head_notes(&HeadState::OtherBranch("other".into())).unwrap();
        assert_eq!(note, "Branch other is checked out now; Reload to edit it");
        assert!(refusal.contains("branch 'other'"), "{refusal}");
        for head in [
            HeadState::Detached("main".into()),
            HeadState::OtherBranch("other".into()),
            HeadState::Rewritten,
        ] {
            let (note, refusal) = head_notes(&head).unwrap();
            assert_eq!(note.matches("Reload").count(), 1, "{note}");
            assert!(refusal.contains("Reload the window"), "{refusal}");
            assert!(!note.contains("Some(") && !refusal.contains("Some("));
        }
    }

    #[test]
    fn a_refusal_names_the_unsaved_edits() {
        let text = refusal(&DirtyParts {
            message: true,
            identity: false,
            files: vec!["src/a.c".into(), "b.h".into()],
        });
        assert!(
            text.contains("(the commit message, src/a.c, b.h)"),
            "{text}"
        );
        assert!(text.contains("Save or discard"), "{text}");
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// One MCP client on the socket, newline-delimited JSON-RPC.
    struct Client {
        reader: std::io::BufReader<std::os::unix::net::UnixStream>,
        writer: std::os::unix::net::UnixStream,
        id: u64,
    }

    impl Client {
        fn connect(path: &Path) -> Self {
            let writer = std::os::unix::net::UnixStream::connect(path).unwrap();
            let reader = std::io::BufReader::new(writer.try_clone().unwrap());
            let mut client = Self {
                reader,
                writer,
                id: 0,
            };
            client.request(
                "initialize",
                r#"{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}"#,
            );
            client.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
            client
        }

        fn send(&mut self, line: &str) {
            use std::io::Write;
            writeln!(self.writer, "{line}").unwrap();
        }

        fn request(&mut self, method: &str, params: &str) -> String {
            use std::io::BufRead;
            self.id += 1;
            let id = self.id;
            self.send(&format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#
            ));
            let mut line = String::new();
            self.reader.read_line(&mut line).unwrap();
            line
        }

        fn reword(&mut self, commit: &str, message: &str) -> String {
            self.request(
                "tools/call",
                &format!(
                    r#"{{"name":"edit_message","arguments":{{"session":"main","commit":"{commit}","message":"{message}"}}}}"#
                ),
            )
        }
    }

    /// A repository with one commit, `A`, in `tmp`.
    fn scratch_repo(tmp: &tempfile::TempDir) -> PathBuf {
        let dir = tmp.path().join("repo");
        std::fs::create_dir(&dir).unwrap();
        git(&dir, &["-c", "init.defaultBranch=main", "init", "-q"]);
        std::fs::write(dir.join("f.txt"), "a\n").unwrap();
        git(&dir, &["add", "f.txt"]);
        git(&dir, &["commit", "-q", "-m", "A"]);
        dir
    }

    /// What a test window was asked to do.
    #[derive(Default)]
    struct Probe {
        catch_ups: Cell<u32>,
        notes: RefCell<Vec<String>>,
        flashed: RefCell<Vec<String>>,
        agent_ops: Rc<RefCell<HashSet<String>>>,
    }

    /// A window over `repo` without widgets, as `busy` and `dirty` as those
    /// say, and what it was asked to do.
    fn test_window(
        repo: &Rc<RefCell<Repo>>,
        busy: &Arc<AtomicBool>,
        dirty: &Arc<AtomicBool>,
    ) -> (WindowSession, Rc<Probe>) {
        let probe = Rc::new(Probe::default());
        let window = WindowSession {
            repo: repo.clone(),
            trash: Rc::new(RefCell::new(Trash::new())),
            busy: {
                let busy = busy.clone();
                Rc::new(move || busy.load(Ordering::SeqCst))
            },
            unsaved: {
                let dirty = dirty.clone();
                Rc::new(move || DirtyParts {
                    message: dirty.load(Ordering::SeqCst),
                    ..DirtyParts::default()
                })
            },
            context: Rc::new(|full| UiContextResp {
                session: "main".into(),
                detail: full.then(Default::default),
                ..UiContextResp::default()
            }),
            catch_up: {
                let probe = probe.clone();
                Rc::new(move || probe.catch_ups.set(probe.catch_ups.get() + 1))
            },
            note: {
                let probe = probe.clone();
                Rc::new(move |note: &str| probe.notes.borrow_mut().push(note.to_string()))
            },
            agent_ops: probe.agent_ops.clone(),
            flash: {
                let probe = probe.clone();
                Rc::new(move |changes: &[String]| {
                    probe.flashed.borrow_mut().extend_from_slice(changes)
                })
            },
        };
        (window, probe)
    }

    /// Iterate `context` until nothing is left to do for a while.
    fn drain(context: &glib::MainContext) {
        for _ in 0..20 {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The window side end to end, minus the widgets: jobs run on the thread
    /// iterating the main context, a write waits out a gesture and is refused
    /// while dirty, the window catches up after one and marks its operation,
    /// and after a refresh unless dirty or rewritten. Dropping the socket stops
    /// serving and removes the file, and with the queue gone too the job loop
    /// lets go of the window.
    #[test]
    fn a_window_serves_its_session_until_dropped() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = scratch_repo(&tmp);
        let head = git(&dir, &["rev-parse", "HEAD"]);

        let repo = Rc::new(RefCell::new(Repo::open(&dir).unwrap()));
        let busy = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(true));
        let (window, probe) = test_window(&repo, &busy, &dirty);

        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let (jobs, queued) = JobQueue::new();
                let socket = queued.serve(window, &tmp.path().join("run")).unwrap();
                let path = socket.path().to_path_buf();
                let client = std::thread::spawn({
                    let (busy, dirty) = (busy.clone(), dirty.clone());
                    let dir = dir.clone();
                    move || {
                        let mut client = Client::connect(&path);
                        let refused = client.reword(&head, "A (agent)");
                        assert!(refused.contains("(the commit message)"), "{refused}");
                        dirty.store(false, Ordering::SeqCst);
                        // A gesture holds the job back until it ends, but not a
                        // question about what the window shows.
                        busy.store(true, Ordering::SeqCst);
                        let gesture = Duration::from_millis(300);
                        let start = std::time::Instant::now();
                        std::thread::spawn(move || {
                            std::thread::sleep(gesture);
                            busy.store(false, Ordering::SeqCst);
                        });
                        let shown = client.request(
                            "tools/call",
                            r#"{"name":"ui_context","arguments":{"full":true}}"#,
                        );
                        assert!(start.elapsed() < gesture, "the question didn't wait");
                        assert!(shown.contains("session: main"), "{shown}");
                        assert!(shown.contains("detail:"), "{shown}");
                        let landed = client.reword(&head, "A (agent)");
                        assert!(start.elapsed() >= gesture, "the job waited for the gesture");
                        assert!(landed.contains("status: clean"), "{landed}");

                        // A commit with plain git and an edit on disk get caught
                        // up with, once.
                        std::fs::write(dir.join("g.txt"), "g\n").unwrap();
                        git(&dir, &["add", "g.txt"]);
                        git(&dir, &["commit", "-q", "-m", "B"]);
                        std::fs::write(dir.join("f.txt"), "b\n").unwrap();
                        let refresh = r#"{"name":"ui_refresh","arguments":{}}"#;
                        let refreshed = client.request("tools/call", refresh);
                        assert!(refreshed.contains("changed: true"), "{refreshed}");
                        assert!(!refreshed.contains("deferred"), "{refreshed}");
                        let refreshed = client.request("tools/call", refresh);
                        assert!(refreshed.contains("changed: false"), "{refreshed}");
                        // Unsaved edits hold the window back.
                        dirty.store(true, Ordering::SeqCst);
                        std::fs::write(dir.join("f.txt"), "c\n").unwrap();
                        let refreshed = client.request("tools/call", refresh);
                        assert!(refreshed.contains("deferred: true"), "{refreshed}");
                        // A rewrite can't be followed.
                        git(&dir, &["commit", "-q", "--amend", "-m", "B amended"]);
                        let refused = client.request("tools/call", refresh);
                        assert!(refused.contains("Reload the window"), "{refused}");
                    }
                });
                while !client.is_finished() {
                    context.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
                client.join().unwrap();
                // The reword and the first refresh.
                assert_eq!(probe.catch_ups.get(), 2);
                assert_eq!(probe.notes.borrow().len(), 1);
                assert!(probe.notes.borrow()[0].contains("Reload"));
                // The reword is the agent's, and its commit is pointed at.
                let ops = repo.borrow().session_ops().to_vec();
                assert_eq!(ops.len(), 1);
                assert!(probe.agent_ops.borrow().contains(&ops[0].id()));
                assert_eq!(*probe.flashed.borrow(), ops[0].affected());

                let path = socket.path().to_path_buf();
                drop(socket);
                assert!(!path.exists());
                drop(jobs);
                drain(&context);
                assert_eq!(Rc::strong_count(&repo), 1);
            })
            .unwrap();
        assert_eq!(git(&dir, &["log", "--format=%s"]), "B amended\nA (agent)");
    }

    /// The git watcher's catch-up, with no socket to serve: a commit on HEAD
    /// is caught up with even in a burst taken for the window's own, an edit
    /// on disk only in one that isn't, a detached HEAD gets a note saying the
    /// window waits and a rewrite the Reload note, each once however often git
    /// moves, and a stopped queue runs nothing more.
    #[test]
    fn the_watcher_catches_the_window_up_with_git() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = scratch_repo(&tmp);
        let repo = Rc::new(RefCell::new(Repo::open(&dir).unwrap()));
        let idle = Arc::new(AtomicBool::new(false));
        let (window, probe) = test_window(&repo, &idle, &idle);

        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let (jobs, queued) = JobQueue::new();
                // A file where the socket's directory should go.
                let blocked = tmp.path().join("blocked");
                std::fs::write(&blocked, "").unwrap();
                assert!(queued.serve(window, &blocked).is_err());

                std::fs::write(dir.join("g.txt"), "g\n").unwrap();
                git(&dir, &["add", "g.txt"]);
                git(&dir, &["commit", "-q", "-m", "B"]);
                jobs.catch_up_with_git(true);
                drain(&context);
                assert_eq!(probe.catch_ups.get(), 1);

                std::fs::write(dir.join("f.txt"), "b\n").unwrap();
                jobs.catch_up_with_git(true);
                drain(&context);
                assert_eq!(probe.catch_ups.get(), 1);
                jobs.catch_up_with_git(false);
                drain(&context);
                assert_eq!(probe.catch_ups.get(), 2);
                assert!(probe.notes.borrow().is_empty());

                // A rebase detaches HEAD while it runs, and moves it for every
                // commit; the window waits, saying so once.
                git(&dir, &["checkout", "-q", "--detach"]);
                jobs.catch_up_with_git(false);
                jobs.catch_up_with_git(false);
                drain(&context);
                assert_eq!(probe.notes.borrow().len(), 1);
                assert!(probe.notes.borrow()[0].contains("waiting"));
                git(&dir, &["checkout", "-q", "main"]);
                jobs.catch_up_with_git(false);
                drain(&context);
                assert_eq!(probe.catch_ups.get(), 2);

                git(&dir, &["commit", "-q", "--amend", "-m", "B amended"]);
                jobs.catch_up_with_git(false);
                jobs.catch_up_with_git(false);
                drain(&context);
                assert_eq!(probe.catch_ups.get(), 2);
                assert_eq!(probe.notes.borrow().len(), 2);
                assert!(probe.notes.borrow()[1].contains("Reload"));

                jobs.stop();
                jobs.catch_up_with_git(false);
                drain(&context);
                assert_eq!(probe.notes.borrow().len(), 2);
                assert_eq!(Rc::strong_count(&repo), 1);
            })
            .unwrap();
    }

    /// No loop: a rewrite the window lands writes the branch's ref and the
    /// index, which fires the watcher once; its catch-up writes nothing to
    /// git, so nothing fires again. Taken for the window's own (followed
    /// right after, as a refresh does), it skips the snapshot; left
    /// unfollowed, the snapshot finds nothing new.
    #[test]
    fn the_window_s_own_rewrite_fires_the_watcher_once() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = scratch_repo(&tmp);
        let repo = Rc::new(RefCell::new(Repo::open(&dir).unwrap()));
        let idle = Arc::new(AtomicBool::new(false));
        let (window, probe) = test_window(&repo, &idle, &idle);
        let main = ["main".to_string()];

        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let (jobs, queued) = JobQueue::new();
                let blocked = tmp.path().join("blocked");
                std::fs::write(&blocked, "").unwrap();
                assert!(queued.serve(window, &blocked).is_err());
                let fired = Rc::new(RefCell::new(Vec::new()));
                let watch = crate::git_watch::GitWatch::new(&dir, {
                    let fired = fired.clone();
                    let jobs = jobs.clone();
                    move |own| {
                        fired.borrow_mut().push(own);
                        jobs.catch_up_with_git(own);
                    }
                });
                watch.follow(true, &main);
                // Uncommitted edits ride along and get written back.
                std::fs::write(dir.join("f.txt"), "b\n").unwrap();
                let settle = |n: usize| {
                    let start = std::time::Instant::now();
                    while fired.borrow().len() < n && start.elapsed() < Duration::from_secs(5) {
                        drain(&context);
                    }
                    // Long enough for anything a catch-up wrote to fire.
                    let start = std::time::Instant::now();
                    while start.elapsed() < Duration::from_millis(1500) {
                        drain(&context);
                    }
                };

                let reword = |message: &str| {
                    let mut repo = repo.borrow_mut();
                    let head = repo.head_commit_id().unwrap();
                    repo.rewrite_message(&head, message).unwrap();
                };
                reword("A, reworded");
                watch.follow(true, &main);
                settle(1);
                assert_eq!(*fired.borrow(), [true]);
                assert_eq!(probe.catch_ups.get(), 0);

                reword("A, reworded again");
                settle(2);
                assert_eq!(*fired.borrow(), [true, false]);
                assert_eq!(probe.catch_ups.get(), 0);
                watch.stop();
            })
            .unwrap();
        assert_eq!(git(&dir, &["log", "--format=%s"]), "A, reworded again");
        assert_eq!(std::fs::read_to_string(dir.join("f.txt")).unwrap(), "b\n");
    }
}
