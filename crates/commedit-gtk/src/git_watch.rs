//! Noticing git move a branch outside the window. A `git commit`, an amend
//! or a reset typed in a terminal rewrites a few files in the git dir: the
//! branch's ref (or `packed-refs`) and, for the checked-out branch, `HEAD` and
//! the index. GIO monitors on exactly those, never on the worktree (that would
//! take a watch per directory), ask the window to catch up with git, once git
//! left them alone for a moment.
//!
//! The window's own rewrites write the same files as they land. To tell those
//! apart without asking git, `follow` stamps the watched files whenever the
//! window refreshed from the session, and a burst that leaves them as stamped
//! was the window's own: its catch-up skips snapshotting the working copy,
//! the one step that costs on a big worktree.

use std::cell::{Cell, RefCell};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use commedit_engine::transparency::git_path;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

/// How long the watched files must stay alone before the window looks: one
/// git command writes several of them, each through a lock file and a rename.
const DEBOUNCE: Duration = Duration::from_millis(300);

/// Where git keeps what the watcher looks at, for one worktree.
struct GitFiles {
    /// The worktree's own `HEAD` and index.
    head: PathBuf,
    index: PathBuf,
    /// The loose and packed branch refs, which all worktrees share.
    heads: PathBuf,
    packed_refs: PathBuf,
}

impl GitFiles {
    fn resolve(root: &Path) -> Option<Self> {
        Some(Self {
            head: git_path(root, "HEAD")?,
            index: git_path(root, "index")?,
            heads: git_path(root, "refs/heads")?,
            packed_refs: git_path(root, "packed-refs")?,
        })
    }

    /// The files git writes as it moves one of `branches` (short names), and
    /// those it writes as it commits on the worktree's checkout when the
    /// session is `bound` to it (off the worktree they belong to another
    /// branch).
    fn watched(&self, bound: bool, branches: &[String]) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = branches.iter().map(|b| self.heads.join(b)).collect();
        paths.push(self.packed_refs.clone());
        if bound {
            paths.push(self.head.clone());
            paths.push(self.index.clone());
        }
        paths
    }
}

/// What a write by git changes about a file: a rename over it the inode, a
/// write in place the size or mtime. `None` while it's missing.
type Stamp = Option<(u64, u64, i64, i64)>;

fn stamps(paths: &[PathBuf]) -> Vec<Stamp> {
    paths
        .iter()
        .map(|path| {
            let meta = std::fs::metadata(path).ok()?;
            Some((meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec()))
        })
        .collect()
}

/// Watches a worktree's git dir for git moving the window's branches. A
/// clone watches with the same monitors.
#[derive(Clone)]
pub(crate) struct GitWatch(Rc<Watch>);

struct Watch {
    /// `None` if git couldn't say where they are: nothing is watched then.
    files: Option<GitFiles>,
    /// Called with whether the burst was the window's own.
    on_change: Box<dyn Fn(bool)>,
    paths: RefCell<Vec<PathBuf>>,
    monitors: RefCell<Vec<gio::FileMonitor>>,
    /// The watched files as the window last saw them.
    seen: RefCell<Vec<Stamp>>,
    /// Counts the changes, so only the last of a burst fires.
    changes: Cell<u64>,
    stopped: Cell<bool>,
}

impl GitWatch {
    /// A watcher on the git dir of the worktree at `root`. Once git wrote a
    /// watched file and then left them all alone for a moment, it calls
    /// `on_change` with whether the files are as the window last saw them.
    /// Watches nothing until `follow` says what.
    pub(crate) fn new(root: &Path, on_change: impl Fn(bool) + 'static) -> Self {
        Self(Rc::new(Watch {
            files: GitFiles::resolve(root),
            on_change: Box::new(on_change),
            paths: RefCell::default(),
            monitors: RefCell::default(),
            seen: RefCell::default(),
            changes: Cell::new(0),
            stopped: Cell::new(false),
        }))
    }

    /// Watch git move `branches`, the session's editable ones (short names),
    /// and, when the session is `bound` to the worktree, its checkout; then
    /// take the watched files as they are now for what the window shows. Call
    /// it whenever the window refreshed from the session: right after it
    /// rewrote something, that marks its own writes.
    pub(crate) fn follow(&self, bound: bool, branches: &[String]) {
        let watch = &self.0;
        let Some(files) = &watch.files else {
            return;
        };
        if watch.stopped.get() {
            return;
        }
        let paths = files.watched(bound, branches);
        if *watch.paths.borrow() != paths {
            let monitors = paths
                .iter()
                .filter_map(|path| watch.monitor(path))
                .collect();
            for monitor in watch.monitors.replace(monitors) {
                monitor.cancel();
            }
            *watch.paths.borrow_mut() = paths;
        }
        *watch.seen.borrow_mut() = stamps(&watch.paths.borrow());
    }

    /// Stop watching for good.
    pub(crate) fn stop(&self) {
        self.0.stopped.set(true);
        for monitor in self.0.monitors.take() {
            monitor.cancel();
        }
    }
}

impl Watch {
    fn monitor(self: &Rc<Self>, path: &Path) -> Option<gio::FileMonitor> {
        // A file monitor watches the directory, so it sees git rename a lock
        // file over the ref, and a ref that's missing until git writes it.
        let monitor = gio::File::for_path(path)
            .monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
            .ok()?;
        let watch = Rc::downgrade(self);
        monitor.connect_changed(move |_, _, _, event| {
            // A hint trailing a change already counted.
            if event == gio::FileMonitorEvent::ChangesDoneHint {
                return;
            }
            if let Some(watch) = watch.upgrade() {
                watch.changed();
            }
        });
        Some(monitor)
    }

    fn changed(self: &Rc<Self>) {
        let change = self.changes.get().wrapping_add(1);
        self.changes.set(change);
        let watch = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            glib::timeout_future(DEBOUNCE).await;
            let Some(watch) = watch.upgrade() else {
                return;
            };
            if watch.changes.get() == change && !watch.stopped.get() {
                let own = stamps(&watch.paths.borrow()) == *watch.seen.borrow();
                (watch.on_change)(own);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> GitFiles {
        GitFiles {
            head: "/wt/.git/worktrees/wt/HEAD".into(),
            index: "/wt/.git/worktrees/wt/index".into(),
            heads: "/repo/.git/refs/heads".into(),
            packed_refs: "/repo/.git/packed-refs".into(),
        }
    }

    #[test]
    fn a_bound_session_watches_its_checkout_too() {
        let branches = ["main".to_string(), "topic/x".to_string()];
        let paths: Vec<PathBuf> = [
            "/repo/.git/refs/heads/main",
            "/repo/.git/refs/heads/topic/x",
            "/repo/.git/packed-refs",
            "/wt/.git/worktrees/wt/HEAD",
            "/wt/.git/worktrees/wt/index",
        ]
        .map(PathBuf::from)
        .into();
        assert_eq!(files().watched(true, &branches), paths);
        // Off the worktree, HEAD and the index belong to another branch.
        assert_eq!(files().watched(false, &branches), paths[..3]);
        // No branch at all (all unticked) still notices a repack.
        assert_eq!(files().watched(false, &[]), paths[2..3]);
    }

    #[test]
    fn a_linked_worktree_has_its_own_head_and_index_but_shares_the_refs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("repo");
        std::fs::create_dir(&dir).unwrap();
        git(&dir, &["init", "-q"]);
        git(&dir, &["commit", "-q", "--allow-empty", "-m", "A"]);
        git(&dir, &["worktree", "add", "-q", "-b", "topic", "../wt"]);
        let files = GitFiles::resolve(&tmp.path().join("wt")).unwrap();
        let git_dir = dir.join(".git").canonicalize().unwrap();
        let canonical = |path: &Path| path.canonicalize().unwrap();
        assert_eq!(canonical(&files.head), git_dir.join("worktrees/wt/HEAD"));
        assert_eq!(
            canonical(files.index.parent().unwrap()),
            git_dir.join("worktrees/wt")
        );
        assert_eq!(canonical(&files.heads), git_dir.join("refs/heads"));
        assert_eq!(canonical(files.packed_refs.parent().unwrap()), git_dir);
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=T", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    }

    /// Iterate `context` until `fired` holds `n` calls, or for at most `max`.
    fn wait_for(context: &glib::MainContext, fired: &RefCell<Vec<bool>>, n: usize, max: Duration) {
        let start = std::time::Instant::now();
        while fired.borrow().len() < n && start.elapsed() < max {
            while context.iteration(false) {}
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// GIO end to end: git's lock-and-rename writes are seen, a burst fires
    /// once, the window's own writes are told apart, the index counts only
    /// on the worktree, and a stopped watcher is quiet.
    #[test]
    fn git_moving_a_branch_fires_once_per_burst() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path();
        git(dir, &["-c", "init.defaultBranch=main", "init", "-q"]);
        std::fs::write(dir.join("f.txt"), "a\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-q", "-m", "A"]);
        let main = ["main".to_string()];
        let long = Duration::from_secs(5);
        // Enough for a burst that would fire to have fired.
        let short = DEBOUNCE * 4;

        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let fired = Rc::new(RefCell::new(Vec::new()));
                let watch = GitWatch::new(dir, {
                    let fired = fired.clone();
                    move |own| fired.borrow_mut().push(own)
                });
                watch.follow(true, &main);

                // A commit writes the index, the ref and its log: one call.
                std::fs::write(dir.join("f.txt"), "b\n").unwrap();
                git(dir, &["commit", "-q", "-am", "B"]);
                wait_for(&context, &fired, 1, long);
                wait_for(&context, &fired, 2, short);
                assert_eq!(*fired.borrow(), [false]);

                // Followed right after (as the window refreshes after its
                // own rewrite), the same kind of write is the window's own.
                git(dir, &["commit", "-q", "--amend", "-m", "B'"]);
                watch.follow(true, &main);
                wait_for(&context, &fired, 2, long);
                assert_eq!(*fired.borrow(), [false, true]);

                // Off the worktree, staging is somebody else's business.
                watch.follow(false, &main);
                std::fs::write(dir.join("f.txt"), "c\n").unwrap();
                git(dir, &["add", "f.txt"]);
                wait_for(&context, &fired, 3, short);
                assert_eq!(fired.borrow().len(), 2);
                // On it, the index counts.
                watch.follow(true, &main);
                std::fs::write(dir.join("f.txt"), "d\n").unwrap();
                git(dir, &["add", "f.txt"]);
                wait_for(&context, &fired, 3, long);
                assert_eq!(*fired.borrow(), [false, true, false]);

                watch.stop();
                git(dir, &["commit", "-q", "-m", "C"]);
                wait_for(&context, &fired, 4, short);
                assert_eq!(fired.borrow().len(), 3);
            })
            .unwrap();
    }
}
