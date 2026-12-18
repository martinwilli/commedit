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
//! unsaved edits make that wait for a later job.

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

use commedit_engine::repo::Repo;
use commedit_engine::trash::Trash;
use commedit_mcp::error::invalid;
use commedit_mcp::host::{serve_socket, Access, SessionHost, SessionJob};
use gtk::glib;
use gtk::prelude::*;
use rmcp::ErrorData;
use tokio::sync::{mpsc, oneshot};

use crate::state::DirtyParts;

/// How often a job waiting out a gesture looks again.
const BUSY_POLL: Duration = Duration::from_millis(100);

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
    /// Bring the window up to date with a session a job changed.
    pub(crate) catch_up: Rc<dyn Fn()>,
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
        // Every change to the session is a jj operation: a rewrite, a
        // time-travel, a snapshot of new working-copy edits, a HEAD catch-up.
        let mark = |repo: &Repo| {
            (
                repo.repo.op_id().clone(),
                repo.op_cursor(),
                repo.is_pending(),
            )
        };
        let before = mark(&self.repo.borrow());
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
            changed: mark(&self.repo.borrow()) != before,
            touched,
        }
    }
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

/// Run the agents' jobs on the main thread, one at a time and in order, until
/// the socket stops.
async fn run_jobs(
    window: WindowSession,
    mut jobs: mpsc::UnboundedReceiver<(Access, SessionJob)>,
    stopped: Rc<Cell<bool>>,
) {
    // A read moves the session too, at times (a snapshot of new working-copy
    // edits, a `git commit` caught up with). While the user's edits keep the
    // window from catching up, the next job does.
    let mut behind = false;
    while let Some((access, job)) = jobs.recv().await {
        settle(&*window.busy).await;
        if stopped.get() {
            break;
        }
        let ran = window.run(access, job);
        behind |= ran.changed;
        if behind && (window.unsaved)().is_clean() {
            (window.catch_up)();
            behind = false;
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
    jobs: mpsc::UnboundedSender<(Access, SessionJob)>,
}

impl SessionHost for WindowHost {
    fn submit(&self, access: Access, job: SessionJob) -> Result<(), ErrorData> {
        self.jobs
            .send((access, job))
            .map_err(|_| ErrorData::internal_error("the comm(ed)it window is closed", None))
    }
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
/// closes every connection and exits, jobs still queued are dropped
/// unanswered, and the socket file goes away.
pub(crate) struct AgentSocket {
    path: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    stopped: Rc<Cell<bool>>,
}

impl AgentSocket {
    /// Serve `window`'s session on this process's socket below `runtime_dir`.
    pub(crate) fn start(window: WindowSession, runtime_dir: &Path) -> io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let path = socket_path(runtime_dir, std::process::id());
        let listener = bind(&path)?;
        let (jobs, queue) = mpsc::unbounded_channel();
        let host: Arc<dyn SessionHost> = Arc::new(WindowHost { jobs });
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
        let stopped = Rc::new(Cell::new(false));
        glib::spawn_future_local(run_jobs(window, queue, stopped.clone()));
        Ok(Self {
            path,
            stop: Some(stop),
            thread: Some(thread),
            stopped,
        })
    }

    /// Where agents reach this window, as `COMMEDIT_UI_SOCKET`.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AgentSocket {
    fn drop(&mut self) {
        self.stopped.set(true);
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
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

    /// The window side end to end, minus the widgets: jobs run on the thread
    /// iterating the main context, a write waits out a gesture and is refused
    /// while dirty, the window catches up after one and marks its operation,
    /// and dropping the socket stops it all and removes the file.
    #[test]
    fn a_window_serves_its_session_until_dropped() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("repo");
        std::fs::create_dir(&dir).unwrap();
        git(&dir, &["-c", "init.defaultBranch=main", "init", "-q"]);
        std::fs::write(dir.join("f.txt"), "a\n").unwrap();
        git(&dir, &["add", "f.txt"]);
        git(&dir, &["commit", "-q", "-m", "A"]);
        let head = git(&dir, &["rev-parse", "HEAD"]);

        let repo = Rc::new(RefCell::new(Repo::open(&dir).unwrap()));
        let busy = Arc::new(AtomicBool::new(false));
        let dirty = Arc::new(AtomicBool::new(true));
        let catch_ups = Rc::new(Cell::new(0));
        let agent_ops = Rc::new(RefCell::new(HashSet::new()));
        let flashed: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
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
            catch_up: {
                let catch_ups = catch_ups.clone();
                Rc::new(move || catch_ups.set(catch_ups.get() + 1))
            },
            agent_ops: agent_ops.clone(),
            flash: {
                let flashed = flashed.clone();
                Rc::new(move |changes: &[String]| flashed.borrow_mut().extend_from_slice(changes))
            },
        };

        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let socket = AgentSocket::start(window, &tmp.path().join("run")).unwrap();
                let path = socket.path().to_path_buf();
                let client = std::thread::spawn({
                    let (busy, dirty) = (busy.clone(), dirty.clone());
                    move || {
                        let mut client = Client::connect(&path);
                        let refused = client.reword(&head, "A (agent)");
                        assert!(refused.contains("(the commit message)"), "{refused}");
                        dirty.store(false, Ordering::SeqCst);
                        // A gesture holds the job back until it ends.
                        busy.store(true, Ordering::SeqCst);
                        let gesture = Duration::from_millis(300);
                        let start = std::time::Instant::now();
                        std::thread::spawn(move || {
                            std::thread::sleep(gesture);
                            busy.store(false, Ordering::SeqCst);
                        });
                        let landed = client.reword(&head, "A (agent)");
                        assert!(start.elapsed() >= gesture, "the job waited for the gesture");
                        assert!(landed.contains("status: clean"), "{landed}");
                    }
                });
                while !client.is_finished() {
                    context.iteration(false);
                    std::thread::sleep(Duration::from_millis(5));
                }
                client.join().unwrap();
                assert_eq!(catch_ups.get(), 1);
                // The reword is the agent's, and its commit is pointed at.
                let ops = repo.borrow().session_ops().to_vec();
                assert_eq!(ops.len(), 1);
                assert!(agent_ops.borrow().contains(&ops[0].id()));
                assert_eq!(*flashed.borrow(), ops[0].affected());

                let path = socket.path().to_path_buf();
                drop(socket);
                assert!(!path.exists());
                // With the socket thread gone the queue closes, and the job loop
                // lets go of the window.
                for _ in 0..100 {
                    context.iteration(false);
                }
                assert_eq!(Rc::strong_count(&repo), 1);
            })
            .unwrap();
        assert_eq!(git(&dir, &["log", "-1", "--format=%s"]), "A (agent)");
    }
}
