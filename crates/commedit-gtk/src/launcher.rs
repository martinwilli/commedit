//! `commedit --claude [PATH] [BRANCH] [-- CLAUDE_ARGS...]`: the window, with
//! its agent in the terminal that launched it. From a console, commedit
//! blocks the terminal until the window closes; with `--claude` the window
//! runs detached instead, and the terminal becomes a claude session on the
//! window's agent socket, like the Claude pane's but in the user's own
//! terminal and theme.
//!
//! The launcher never initializes GTK. It starts itself again without the
//! flag as the window, in a process group of its own so the terminal's ^C, ^Z
//! and hangup never reach it, its output going to a log beside its socket
//! (`<runtime dir>/commedit/<pid>.log`). While the window loads, it runs the
//! pane's probe for claude and the plugin, then waits for the window's socket
//! to show up and execs claude on it, in the workspace root. That makes
//! claude the shell's job, so suspending it and its exit status work as with
//! plain claude.
//!
//! From then on the two live apart: closing the window leaves claude running
//! without its commedit tools, quitting claude leaves the window open. After
//! the exec the window is claude's child, so a window closed first lingers as
//! a zombie until claude exits.

use std::convert::Infallible;
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use gtk::glib;

use crate::agent_host;
use crate::agent_pane::{self, Probe};

/// What the probe's verdicts say to do once fixed.
const RETRY: &str = "then run commedit --claude again";

/// How often the launcher looks for the window's socket.
const POLL: Duration = Duration::from_millis(50);

/// How long the launcher waits for the socket before it says so, and where
/// the window's log is, should the window never get there.
const PATIENCE: Duration = Duration::from_secs(2);

/// The commedit and the claude arguments of a `--claude` launch, or None
/// without the flag. Everything after a first `--` goes to claude, so
/// `--claude` counts only before it.
pub(crate) fn split_args(args: &[String]) -> Option<(Vec<String>, Vec<String>)> {
    let end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let (ours, theirs) = args.split_at(end);
    if !ours.iter().any(|arg| arg == "--claude") {
        return None;
    }
    let commedit = ours.iter().filter(|arg| *arg != "--claude").cloned();
    Some((commedit.collect(), theirs.iter().skip(1).cloned().collect()))
}

/// Start the window for `commedit_args`, then turn this process into claude,
/// run with `claude_args` on the window's socket. Says why on failure and
/// exits with 1, leaving a window that runs as it is.
pub(crate) fn run(commedit_args: &[String], claude_args: &[String]) -> ! {
    let Err(why) = launch(commedit_args, claude_args);
    eprintln!("commedit: {why}");
    std::process::exit(1);
}

fn launch(commedit_args: &[String], claude_args: &[String]) -> Result<Infallible, String> {
    // The workspace root the window will open, where claude runs too.
    let (repo_path, _) = commedit_engine::cli::parse_repo_and_branch(commedit_args);
    let root =
        commedit_engine::repo::find_git_root(&repo_path).map_err(|err| format!("{err:#}"))?;

    let runtime_dir = glib::user_runtime_dir();
    let (mut window, log) = spawn_window(commedit_args, &runtime_dir)
        .map_err(|err| format!("couldn't start the window: {err}"))?;

    let plugin_dir = agent_pane::plugin_dir_from_env();
    let probe =
        glib::MainContext::new().block_on(agent_pane::check(&root, plugin_dir.as_deref(), RETRY));
    let argv = match probe {
        Probe::Ready(argv) => argv,
        Probe::Unavailable(why) => {
            return Err(format!(
                "{why}\nThe window runs on, without Claude in this terminal."
            ))
        }
        Probe::Checking => unreachable!("the probe always comes to a verdict"),
    };
    let (program, args) = argv.split_first().expect("the probe names a program");

    let socket = agent_host::socket_path(&runtime_dir, window.id());
    wait_for(&socket, &mut window, &log)?;

    let err = Command::new(program)
        .args(args)
        .args(claude_args)
        .current_dir(&root)
        .env("COMMEDIT_UI_SOCKET", &socket)
        .exec();
    Err(format!("couldn't run claude: {err}"))
}

/// Start this binary again for `args` as the window, without a terminal: in
/// a process group of its own, its output going to `<pid>.log` beside its
/// socket below `runtime_dir`. Returns the window and the log.
fn spawn_window(args: &[String], runtime_dir: &Path) -> io::Result<(Child, PathBuf)> {
    let dir = runtime_dir.join("commedit");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    // The window's pid is known only once it runs, so the log gets its name
    // after that.
    let launching = dir.join(format!("launch-{}.log", std::process::id()));
    let log = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&launching)?;
    let window = Command::new(std::env::current_exe()?)
        .args(args)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()?;
    let path = dir.join(format!("{}.log", window.id()));
    match std::fs::rename(&launching, &path) {
        Ok(()) => Ok((window, path)),
        Err(_) => Ok((window, launching)),
    }
}

/// Wait until `window` serves agents on `socket`. Fails with what its `log`
/// says should it exit first.
fn wait_for(socket: &Path, window: &mut Child, log: &Path) -> Result<(), String> {
    let start = Instant::now();
    let mut told = false;
    loop {
        if std::fs::metadata(socket).is_ok_and(|meta| meta.file_type().is_socket()) {
            return Ok(());
        }
        match window.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => {
                let said = std::fs::read_to_string(log).unwrap_or_default();
                let said = said.trim_end();
                let why = format!("the window exited ({status}) before Claude could reach it");
                return Err(if said.is_empty() {
                    why
                } else {
                    format!("{why}:\n{said}")
                });
            }
            Err(err) => return Err(format!("couldn't wait for the window: {err}")),
        }
        if !told && start.elapsed() >= PATIENCE {
            eprintln!("commedit: waiting for the window (log: {})", log.display());
            told = true;
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    fn split(args: &[&str]) -> Option<(Vec<String>, Vec<String>)> {
        split_args(&v(args))
    }

    #[test]
    fn without_the_flag_the_args_stay_commedits() {
        assert_eq!(split(&[]), None);
        assert_eq!(split(&["/repo", "feature"]), None);
        // After `--` the flag is claude's.
        assert_eq!(split(&["/repo", "--", "--claude"]), None);
    }

    #[test]
    fn the_flag_goes_anywhere_before_the_claude_args() {
        assert_eq!(split(&["--claude"]), Some((v(&[]), v(&[]))));
        assert_eq!(
            split(&["--claude", "/repo", "feature"]),
            Some((v(&["/repo", "feature"]), v(&[])))
        );
        assert_eq!(
            split(&["/repo", "--claude", "feature"]),
            Some((v(&["/repo", "feature"]), v(&[])))
        );
    }

    #[test]
    fn claude_gets_everything_after_the_first_separator() {
        assert_eq!(
            split(&["--claude", "/repo", "--", "--continue", "--model", "opus"]),
            Some((v(&["/repo"]), v(&["--continue", "--model", "opus"])))
        );
        assert_eq!(
            split(&["--claude", "--", "-p", "--", "x"]),
            Some((v(&[]), v(&["-p", "--", "x"])))
        );
        assert_eq!(split(&["--claude", "--"]), Some((v(&[]), v(&[]))));
    }
}
