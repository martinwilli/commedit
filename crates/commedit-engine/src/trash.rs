//! The session trash: commits dropped from history, restorable until the
//! session ends, plus the trash change a held-back rewrite is waiting on.
//!
//! Both front ends keep one [`Trash`] beside their [`crate::repo::Repo`]. It is
//! deliberately not part of the `Repo`: a host that runs work against a session
//! hands out the repo and its trash as two separate borrows.
//!
//! A drop, restore or squash-from-trash must not change the trash while its
//! rewrite is held back conflicted, since git still shows the old history. So
//! the trash change is *staged* first and lands only once the rewrite settles
//! clean ([`Trash::settle`]); an abort drops it ([`Trash::discard_staged`]).

use anyhow::Result;
use jj_lib::backend::CommitId;

use crate::conflict::SaveOutcome;
use crate::history::CommitInfo;

/// One dropped commit and the branch it was dropped from.
#[derive(Debug, Clone)]
pub struct TrashEntry {
    pub info: CommitInfo,
    /// Short name of the editable branch the commit was dropped from, so a
    /// restore to the working tree lands in that branch's worktree. `None` when
    /// the front end didn't record one (restore then targets the launch
    /// worktree).
    pub origin: Option<String>,
}

impl TrashEntry {
    pub fn new(info: CommitInfo, origin: Option<String>) -> Self {
        Self { info, origin }
    }
}

/// A trash change waiting for its rewrite to settle clean.
#[derive(Debug, Clone)]
pub enum TrashOp {
    /// A drop: push the dropped commit(s), oldest drop first.
    Push(Vec<TrashEntry>),
    /// A restore or squash-from-trash: remove the re-used commit.
    Remove(CommitId),
}

/// The dropped commits of one editing session, newest drop last, plus the
/// [`TrashOp`] staged by an in-flight mutation.
#[derive(Debug, Default)]
pub struct Trash {
    entries: Vec<TrashEntry>,
    staged: Option<TrashOp>,
}

impl Trash {
    pub fn new() -> Self {
        Self::default()
    }

    /// The trashed commits, newest drop last.
    pub fn entries(&self) -> &[TrashEntry] {
        &self.entries
    }

    /// Stage `op` for the mutation about to run, replacing any earlier one.
    pub fn stage(&mut self, op: TrashOp) {
        self.staged = Some(op);
    }

    /// Apply the staged op if `outcome` landed clean; keep it staged while
    /// conflicts hold the rewrite back, for a later `settle` after resolution.
    pub fn settle(&mut self, outcome: &SaveOutcome) {
        if matches!(outcome, SaveOutcome::Conflicts { .. }) {
            return;
        }
        match self.staged.take() {
            Some(TrashOp::Push(entries)) => self.entries.extend(entries),
            Some(TrashOp::Remove(id)) => self.entries.retain(|e| e.info.id != id),
            None => {}
        }
    }

    /// Forget the staged op: its held-back rewrite was aborted.
    pub fn discard_staged(&mut self) {
        self.staged = None;
    }

    /// Empty the trash and drop any staged op, for a session that restarts or
    /// travels back past its drops.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.staged = None;
    }

    /// Run `mutate` with `op` staged: settle it on success. A failed mutation
    /// never happened, so it leaves the trash as it was, an op staged before
    /// included.
    pub fn run_staged<F>(&mut self, op: TrashOp, mutate: F) -> Result<SaveOutcome>
    where
        F: FnOnce() -> Result<SaveOutcome>,
    {
        let before = self.staged.replace(op);
        match mutate() {
            Ok(outcome) => {
                self.settle(&outcome);
                Ok(outcome)
            }
            Err(e) => {
                self.staged = before;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jj_lib::backend::ChangeId;
    use jj_lib::object_id::ObjectId as _;

    fn ci(id: u8) -> CommitInfo {
        CommitInfo {
            id: CommitId::new(vec![id]),
            change_id: ChangeId::new(vec![id]),
            subject: format!("commit {id}"),
            description: String::new(),
            author_name: String::new(),
            author_email: String::new(),
            committer_name: String::new(),
            committer_email: String::new(),
            author_time: String::new(),
            committer_time: String::new(),
            parents: Vec::new(),
        }
    }

    fn entry(id: u8, origin: Option<&str>) -> TrashEntry {
        TrashEntry::new(ci(id), origin.map(str::to_string))
    }

    fn conflicts() -> SaveOutcome {
        SaveOutcome::Conflicts {
            commits: Vec::new(),
        }
    }

    fn ids(trash: &Trash) -> Vec<u8> {
        trash
            .entries()
            .iter()
            .map(|e| e.info.id.as_bytes()[0])
            .collect()
    }

    #[test]
    fn a_clean_push_lands_with_its_origins() {
        let mut trash = Trash::new();
        trash.stage(TrashOp::Push(vec![
            entry(1, Some("main")),
            entry(2, Some("feature")),
            entry(3, None),
        ]));
        trash.settle(&SaveOutcome::Clean);
        assert_eq!(ids(&trash), vec![1, 2, 3]);
        let origins: Vec<_> = trash
            .entries()
            .iter()
            .map(|e| e.origin.as_deref())
            .collect();
        assert_eq!(origins, vec![Some("main"), Some("feature"), None]);
        assert!(trash.staged.is_none());
    }

    #[test]
    fn conflicts_keep_the_op_staged_until_a_clean_settle() {
        let mut trash = Trash::new();
        trash.stage(TrashOp::Push(vec![entry(1, Some("main"))]));
        trash.settle(&conflicts());
        assert!(trash.entries().is_empty());
        // A partial resolution still conflicts: nothing lands yet.
        trash.settle(&conflicts());
        assert!(trash.entries().is_empty());
        trash.settle(&SaveOutcome::Clean);
        assert_eq!(ids(&trash), vec![1]);
        assert_eq!(trash.entries()[0].origin.as_deref(), Some("main"));
        // Settled once: a later clean outcome has nothing left to apply.
        trash.settle(&SaveOutcome::Clean);
        assert_eq!(ids(&trash), vec![1]);
    }

    #[test]
    fn a_clean_remove_drops_only_that_commit() {
        let mut trash = Trash::new();
        trash.stage(TrashOp::Push(vec![entry(1, None), entry(2, Some("side"))]));
        trash.settle(&SaveOutcome::Clean);
        trash.stage(TrashOp::Remove(CommitId::new(vec![1])));
        trash.settle(&conflicts());
        assert_eq!(ids(&trash), vec![1, 2]);
        trash.settle(&SaveOutcome::Clean);
        assert_eq!(ids(&trash), vec![2]);
        assert_eq!(trash.entries()[0].origin.as_deref(), Some("side"));
    }

    #[test]
    fn discarding_the_staged_op_leaves_the_trash_as_it_was() {
        let mut trash = Trash::new();
        trash.stage(TrashOp::Push(vec![entry(1, None)]));
        trash.settle(&SaveOutcome::Clean);
        trash.stage(TrashOp::Remove(CommitId::new(vec![1])));
        trash.settle(&conflicts());
        trash.discard_staged();
        trash.settle(&SaveOutcome::Clean);
        assert_eq!(ids(&trash), vec![1]);
    }

    #[test]
    fn clear_empties_the_entries_and_the_staged_op() {
        let mut trash = Trash::new();
        trash.stage(TrashOp::Push(vec![entry(1, None)]));
        trash.settle(&SaveOutcome::Clean);
        trash.stage(TrashOp::Push(vec![entry(2, None)]));
        trash.settle(&conflicts());
        trash.clear();
        assert!(trash.entries().is_empty());
        trash.settle(&SaveOutcome::Clean);
        assert!(trash.entries().is_empty());
    }

    #[test]
    fn a_failed_run_staged_keeps_an_op_staged_before() {
        let mut trash = Trash::new();
        let outcome = trash.run_staged(TrashOp::Push(vec![entry(1, Some("main"))]), || {
            Ok(conflicts())
        });
        assert!(matches!(outcome, Ok(SaveOutcome::Conflicts { .. })));
        let outcome = trash.run_staged(TrashOp::Push(vec![entry(2, None)]), || {
            Err(anyhow::anyhow!("refused while pending"))
        });
        assert!(outcome.is_err());
        // Resolving the first drop still lands it, and only it.
        trash.settle(&SaveOutcome::Clean);
        assert_eq!(ids(&trash), vec![1]);
        assert_eq!(trash.entries()[0].origin.as_deref(), Some("main"));
    }

    #[test]
    fn run_staged_settles_on_success_and_discards_on_error() {
        let mut trash = Trash::new();
        let outcome = trash.run_staged(TrashOp::Push(vec![entry(1, None)]), || {
            Ok(SaveOutcome::Clean)
        });
        assert!(matches!(outcome, Ok(SaveOutcome::Clean)));
        assert_eq!(ids(&trash), vec![1]);

        let outcome = trash.run_staged(TrashOp::Push(vec![entry(2, None)]), || {
            Err(anyhow::anyhow!("boom"))
        });
        assert!(outcome.is_err());
        assert!(trash.staged.is_none());
        assert_eq!(ids(&trash), vec![1]);

        let outcome = trash.run_staged(TrashOp::Remove(CommitId::new(vec![1])), || Ok(conflicts()));
        assert!(matches!(outcome, Ok(SaveOutcome::Conflicts { .. })));
        assert_eq!(ids(&trash), vec![1]);
        trash.settle(&SaveOutcome::Clean);
        assert!(trash.entries().is_empty());
    }
}
