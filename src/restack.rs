//! The restack engine (DESIGN.md §5): rebase every change onto its physical
//! parent, replaying exactly `fork..branch`. The fast path is `git replay`
//! (in memory, no checkout). On a conflict it falls back to `git rebase` for
//! that branch and records a journal so `--continue` / `--abort` work.
//! A change checked out in another worktree is rewritten there, so that
//! worktree ends up on the new tip.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::git::{Git, Replay};
use crate::model::{Base, State};
use crate::store::Repo;
use crate::worktree::{self, same_path};

#[derive(Debug, Serialize, Deserialize)]
pub struct Journal {
    /// Changes still to restack; the front is next.
    pub queue: Vec<String>,
    pub original_tips: BTreeMap<String, String>,
    pub original_forks: BTreeMap<String, Option<String>>,
    /// The change `git rebase` is working on, and the commit it goes onto.
    pub pending: Option<Pending>,
    /// The worktree the restack started in. Changes not checked out anywhere
    /// else are rebased here.
    pub home: PathBuf,
    /// Branch (or commit) to check out in `home` when done.
    pub return_to: String,
    /// Changes left alone because a worktree has them checked out dirty.
    #[serde(default)]
    pub blocked: Vec<Blocked>,
    /// Leave changes that sit on a trunk commit there (`Scope::no_trunk`).
    #[serde(default)]
    pub keep_trunk: bool,
    /// `Scope::layout_before`, for `--abort`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_before: Option<State>,
    /// Worktrees detached from their change's branch while it moves, to put
    /// back on it: after a move, or when a stopped restack resumes or aborts.
    #[serde(default)]
    pub detached: Vec<(PathBuf, String)>,
}

/// A change that couldn't be rewritten under its worktree, and the changes
/// stacked on it, which were left alone with it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Blocked {
    pub change: String,
    pub above: Vec<String>,
    pub why: String,
}

impl Blocked {
    pub fn describe(&self) -> String {
        if self.above.is_empty() {
            format!("skipped {}: {}", self.change, self.why)
        } else {
            format!(
                "skipped {} (and {} on top of it): {}",
                self.change,
                self.above.join(", "),
                self.why
            )
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub change: String,
    pub onto: String,
    /// The worktree the rebase runs in.
    pub worktree: PathBuf,
    /// The change's tip before the rebase. The rebase runs on a detached
    /// HEAD, and the branch moves only once it's done. (Missing in journals
    /// from before, whose rebase ran on the branch itself.)
    #[serde(default)]
    pub tip: Option<String>,
    /// The branch `worktree` had, when the change isn't checked out there
    /// and it was borrowed for the rebase.
    #[serde(default)]
    pub borrowed: Option<String>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub moved: Vec<String>,
    pub unchanged: usize,
    pub blocked: Vec<Blocked>,
    /// Moved changes checked out in other worktrees, which moved with them.
    pub followed: Vec<(String, PathBuf)>,
}

pub enum Outcome {
    Done(Report),
    /// `git rebase` stopped on a conflict in this change. `worktree` is where,
    /// when that isn't the worktree we're running in.
    /// `borrowed`: the change isn't checked out anywhere, so the rebase
    /// runs in a worktree that had this branch, which it gets back.
    Conflict {
        change: String,
        worktree: Option<PathBuf>,
        borrowed: Option<String>,
    },
}

impl Outcome {
    fn conflict(git: &Git, p: &Pending) -> Outcome {
        let here = git.toplevel().is_ok_and(|t| same_path(&t, &p.worktree));
        Outcome::Conflict {
            change: p.change.clone(),
            worktree: (!here).then(|| p.worktree.clone()),
            borrowed: p.borrowed.clone(),
        }
    }
}

/// `"x"`, or `"x" (checked out in /path)` for a conflict in another worktree,
/// and which branch a borrowed worktree gets back.
pub fn conflict_place(
    change: &str,
    worktree: &Option<PathBuf>,
    borrowed: &Option<String>,
) -> String {
    let place = match worktree {
        Some(p) => format!("{change:?} (checked out in {})", p.display()),
        None => format!("{change:?}"),
    };
    match borrowed {
        Some(b) => {
            let there = match worktree {
                Some(p) => format!("{}", p.display()),
                None => "this worktree".into(),
            };
            format!(
                "{place}, which isn't checked out anywhere, so the rebase is in {there} \
                 ({b} is checked out there again after `--continue` or `--abort`)"
            )
        }
        None => place,
    }
}

/// The commit trunk-based stacks sit on: the remote-tracking trunk when there
/// is one (so PR diffs match GitHub), else the local trunk.
pub fn trunk_tip(git: &Git, st: &State) -> Result<String> {
    git.resolve(&format!("refs/remotes/{}/{}", st.remote, st.trunk))
        .or_else(|| git.resolve(&format!("refs/heads/{}", st.trunk)))
        .with_context(|| format!("trunk branch {:?} doesn't exist", st.trunk))
}

/// The commit a change should sit on right now.
pub fn parent_tip(git: &Git, st: &State, name: &str) -> Result<String> {
    onto(git, st, name)?.map_err(|why| anyhow!("{why}"))
}

/// Where a change should sit right now, or why it can't sit anywhere yet:
/// the sum it's parked on can't be built.
fn onto(git: &Git, st: &State, name: &str) -> Result<Result<String, String>> {
    match st
        .parent(name)
        .with_context(|| format!("{name:?} isn't in any stack"))?
    {
        Base::Trunk => trunk_tip(git, st).map(Ok),
        Base::Change(p) => git.branch_tip(&p).map(Ok),
        Base::Sum(ms) => sum_commit(git, &ms),
    }
}

/// The synthetic merge of several changes that a parked stack sits on. It's
/// deterministic, so unchanged inputs give the same commit and nothing moves.
/// If the members conflict, it says where, and how to stack them instead.
pub fn sum_commit(git: &Git, members: &[String]) -> Result<Result<String, String>> {
    let tips = members
        .iter()
        .map(|m| git.branch_tip(m))
        .collect::<Result<Vec<_>>>()?;
    let mut time = 0;
    for t in &tips {
        time = time.max(git.committer_time(t)?);
    }
    let msg = format!("gh-dags sum: {}", members.join(" ⊕ "));
    let mut acc = tips[0].clone();
    let mut tree = String::new();
    for (i, t) in tips.iter().enumerate().skip(1) {
        tree = match git.merge_tree(&acc, t)? {
            Ok(tree) => tree,
            Err(paths) => {
                return Ok(Err(format!(
                    "can't build the sum {}: {} conflicts with {} in {}, so they aren't \
                     independent. Stack them instead (`gh dags move {} --onto {}`) and resolve \
                     that once",
                    members.join(" ⊕ "),
                    members[i],
                    members[..i].join(", "),
                    paths.join(", "),
                    members[i],
                    members[i - 1]
                )));
            }
        };
        acc = git.commit_tree(&tree, &[acc.clone(), t.clone()], &msg, time)?;
    }
    if tips.len() == 2 {
        return Ok(Ok(acc));
    }
    git.commit_tree(&tree, &tips, &msg, time).map(Ok)
}

/// Restack every change.
/// Which changes a restack touches.
#[derive(Debug, Default)]
pub struct Scope {
    /// Only these changes; all of them when `None`.
    pub only: Option<BTreeSet<String>>,
    /// Don't catch up to a newer trunk: a change on trunk whose commits start
    /// on a trunk commit stays there, so only changes move relative to each
    /// other. (One that sits on something else, say after a move, still
    /// moves onto trunk.)
    pub no_trunk: bool,
    /// The layout before the command that's restacking changed it, which
    /// `--abort` puts back along with the branches.
    pub layout_before: Option<State>,
}

/// Restack the changes in `scope`, each onto its parent's current tip.
pub fn start(repo: &Repo, st: &mut State, scope: &Scope) -> Result<Outcome> {
    let git = &repo.git;
    if repo.has_journal() {
        bail!("a restack is already in progress; run `gh dags restack --continue` or `--abort`");
    }
    if git.rebase_in_progress() {
        bail!("a git rebase is in progress; finish or abort it first");
    }
    if !git.is_clean()? {
        bail!("you have uncommitted changes; commit or stash them first");
    }
    let mut queue: Vec<String> = st
        .topo_order()?
        .into_iter()
        .filter(|n| scope.only.as_ref().is_none_or(|only| only.contains(n)))
        .collect();
    trunk_tip(git, st)?;

    // A change whose parent is outside the scope goes onto that parent as it
    // is. If the parent (or something under it) hasn't been restacked since
    // the layout changed, it can still hold some of the change's own
    // commits, and replaying those onto it would drop them. Hold those back.
    let mut blocked = Vec::new();
    for name in queue.clone() {
        if !queue.contains(&name) {
            continue;
        }
        let name = &name;
        let bases = match st.parent(name) {
            Some(Base::Change(p)) => vec![p],
            Some(Base::Sum(ms)) => ms,
            _ => continue,
        };
        let outside: Vec<String> = bases.into_iter().filter(|b| !queue.contains(b)).collect();
        if outside.is_empty() {
            continue;
        }
        let Some(fork) = st.changes[name]
            .fork
            .clone()
            .filter(|f| git.resolve(f).is_some())
        else {
            continue;
        };
        // A sum that can't be built is held back by the restack itself.
        let Ok(onto) = onto(git, st, name)? else {
            continue;
        };
        let tip = git.branch_tip(name)?;
        // The parent has the change's own commits: the same ones (below the
        // merge base), or copies of them from before the change was restacked.
        if !in_place(git, &onto, &tip, Some(&fork)) && holds_own(git, &onto, &fork, &tip)? {
            let why = format!(
                "{name} can't go on {stale} yet: it still has {name}'s commits from before the \
                 layout changed; restack what's below {name} first \
                 (`gh dags restack {name} --downstack`)",
                stale = outside.join(", ")
            );
            let held = st.subtree(name);
            let above = queue
                .iter()
                .filter(|n| *n != name && held.contains(*n))
                .cloned()
                .collect();
            queue.retain(|n| !held.contains(n));
            blocked.push(Blocked {
                change: name.clone(),
                above,
                why,
            });
        }
    }

    let mut original_tips = BTreeMap::new();
    for name in &queue {
        original_tips.insert(name.clone(), git.branch_tip(name)?);
    }
    let journal = Journal {
        original_forks: queue
            .iter()
            .map(|n| (n.clone(), st.changes[n].fork.clone()))
            .collect(),
        queue,
        original_tips,
        pending: None,
        home: git.toplevel()?,
        return_to: git.head()?,
        blocked,
        keep_trunk: scope.no_trunk,
        layout_before: scope.layout_before.clone(),
        detached: Vec::new(),
    };
    if journal.queue.contains(&journal.return_to) {
        // Rewriting the checked-out branch under the worktree; step off it.
        git.run(&["checkout", "--quiet", "--detach"])?;
    }
    repo.save_journal(&journal)?;
    run_queue(repo, st, journal, Report::default())
}

/// `restack --continue`: finish the interrupted rebase, then the rest.
pub fn resume(repo: &Repo, st: &mut State) -> Result<Outcome> {
    let git = &repo.git;
    let mut journal: Journal = repo.load_journal()?.context("no restack is in progress")?;
    let mut report = Report::default();
    if let Some(p) = journal.pending.take() {
        let wt = Git::new(&p.worktree);
        if wt.rebase_in_progress() {
            // Picking onto a branch would move that branch: a rebase started
            // before gh-dags detached HEAD, or one moved by hand.
            if let Some(b) = wt.current_branch().filter(|b| *b != p.change) {
                bail!(
                    "the stopped rebase of {:?} in {} is on branch {b}, so continuing it would \
                     commit onto {b}; run `gh dags restack --abort` to undo the restack",
                    p.change,
                    p.worktree.display()
                );
            }
            let ok = wt.run_visible(&["rebase", "--continue"], &[("GIT_EDITOR", "true")])?;
            if !ok {
                let outcome = Outcome::conflict(git, &p);
                journal.pending = Some(p);
                repo.save_journal(&journal)?;
                return Ok(outcome);
            }
        }
        if finish_rebase(git, &p)? {
            st.change_mut(&p.change)?.fork = Some(p.onto);
            journal.queue.retain(|n| *n != p.change);
            report.moved.push(p.change);
        }
        // Otherwise it stopped before rebasing anything; the change is still
        // queued, so it starts over.
        reattach(&mut journal)?;
        repo.save(st)?;
        repo.save_journal(&journal)?;
    }
    reattach(&mut journal)?;
    run_queue(repo, st, journal, report)
}

/// After the rebase for `p` ran on a detached HEAD in its worktree, move the
/// change's branch to the result. False if it never got past the start, so
/// the branch stays where it was.
fn finish_rebase(git: &Git, p: &Pending) -> Result<bool> {
    let wt = Git::new(&p.worktree);
    let tip = git.branch_tip(&p.change)?;
    let Some(old) = &p.tip else {
        // From before rebases ran detached: the rebase moved the branch.
        if !git.is_ancestor(&p.onto, &tip) {
            bail!(
                "the rebase of {:?} didn't finish; run `gh dags restack --abort` to undo the restack",
                p.change
            );
        }
        return Ok(true);
    };
    if wt.current_branch().is_some() || tip != *old {
        // Moved already (and maybe checked out again); stopped after that.
        return Ok(git.is_ancestor(&p.onto, &tip));
    }
    let head = wt
        .resolve("HEAD")
        .context("HEAD doesn't point at a commit")?;
    if head == *old || !git.is_ancestor(&p.onto, &head) {
        return Ok(false);
    }
    git.update_branch(&p.change, &head, old)?;
    Ok(true)
}

/// Put worktrees detached during a move back on their branches.
fn reattach(journal: &mut Journal) -> Result<()> {
    for (path, branch) in std::mem::take(&mut journal.detached) {
        let wt = Git::new(&path);
        if wt.current_branch().is_none() {
            wt.run(&["checkout", "--quiet", &branch])?;
        }
    }
    Ok(())
}

/// `restack --abort`: put every branch and fork point back.
pub fn abort(repo: &Repo, st: &mut State) -> Result<()> {
    let git = &repo.git;
    let journal: Journal = repo.load_journal()?.context("no restack is in progress")?;
    // Undo the stopped rebase first: until then its worktree is mid-rebase,
    // whatever branch it's on.
    if let Some(p) = &journal.pending {
        let wt = Git::new(&p.worktree);
        if wt.rebase_in_progress() {
            wt.run(&["rebase", "--abort"])?;
        }
    }
    let mut moved = Vec::new();
    for (name, orig) in &journal.original_tips {
        if let Ok(cur) = git.branch_tip(name)
            && cur != *orig
        {
            moved.push((name, orig, cur));
        }
    }
    // Check every worktree that has to follow its branch back before
    // touching any of them.
    for (name, _, _) in &moved {
        if let Some(path) = worktree::checkout_of(git, name)?
            && let Some(why) = worktree::blocker(git, name, &path)
        {
            bail!("can't abort yet: {why}");
        }
    }
    for (name, orig, cur) in moved {
        worktree::move_branch(git, name, orig, &cur)?;
    }
    let mut journal = journal;
    reattach(&mut journal)?;
    match journal.layout_before.take() {
        // The layout as it was before the command, forks and all.
        Some(before) => *st = before,
        None => {
            for (name, fork) in std::mem::take(&mut journal.original_forks) {
                if let Ok(c) = st.change_mut(&name) {
                    c.fork = fork;
                }
            }
        }
    }
    repo.save(st)?;
    Git::new(&journal.home).run(&["checkout", "--quiet", &journal.return_to])?;
    repo.clear_journal()
}

/// Whether any change isn't sitting on its parent's current tip, counting
/// parked changes only when `parked` (a sum that can't be built counts as
/// needing a restack, which then says so).
pub fn needs_restack(git: &Git, st: &State, scope: &Scope, parked: bool) -> Result<bool> {
    for name in st.topo_order()? {
        if !parked && st.is_parked(&name) {
            continue;
        }
        if scope
            .only
            .as_ref()
            .is_some_and(|only| !only.contains(&name))
        {
            continue;
        }
        let Ok(onto) = onto(git, st, &name)? else {
            return Ok(true);
        };
        let tip = git.branch_tip(&name)?;
        let fork = st
            .change(&name)?
            .fork
            .clone()
            .filter(|f| git.resolve(f).is_some());
        let onto = stays_on_trunk(git, st, scope.no_trunk, &name, &onto, &tip, fork.as_deref())
            .unwrap_or(onto);
        if !in_place(git, &onto, &tip, fork.as_deref()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Not catching up to trunk (`keep`): the trunk commit a change on trunk
/// already sits on, where it stays.
fn stays_on_trunk(
    git: &Git,
    st: &State,
    keep: bool,
    name: &str,
    trunk: &str,
    tip: &str,
    fork: Option<&str>,
) -> Option<String> {
    let f = fork?;
    (keep
        && st.parent(name) == Some(Base::Trunk)
        && git.is_ancestor(f, trunk)
        && git.is_ancestor(f, tip))
    .then(|| f.to_string())
}

/// Whether `onto` already has some of `fork..tip`, the change's own commits:
/// the same ones (below their merge base), or copies of them. Something under
/// the change's new parent hasn't been restacked since the layout changed,
/// and replaying onto it would drop those commits or conflict with them.
fn holds_own(git: &Git, onto: &str, fork: &str, tip: &str) -> Result<bool> {
    if let Some(mb) = git.merge_base(tip, onto)
        && mb != fork
        && git.is_ancestor(fork, &mb)
    {
        return Ok(true);
    }
    Ok(!git.copies_in(onto, fork, tip)?.is_empty())
}

/// Whether the branch's own commits already sit directly on `onto`. Having
/// `onto` in its history isn't enough: a change moved down (off `a`, onto
/// trunk) still has trunk in its history, but also `a`'s commits, which it
/// must drop. Those show up as a fork point that is in the branch's history
/// but not below `onto`.
pub(crate) fn in_place(git: &Git, onto: &str, tip: &str, fork: Option<&str>) -> bool {
    if !git.is_ancestor(onto, tip) {
        return false;
    }
    match fork {
        None => true,
        // A fork no longer in the history means the branch was rebased by hand.
        Some(f) => !git.is_ancestor(f, tip) || git.is_ancestor(f, onto),
    }
}

/// Whether `commit` was ever the trunk's tip, here or as last fetched.
fn was_trunk_tip(git: &Git, st: &State, commit: &str) -> bool {
    [
        format!("refs/remotes/{}/{}", st.remote, st.trunk),
        format!("refs/heads/{}", st.trunk),
    ]
    .iter()
    .any(|r| git.reflog(r).iter().any(|c| c == commit))
}

/// The trunk ref restacks build on, as the user would name it.
fn trunk_label(git: &Git, st: &State) -> String {
    let remote = format!("{}/{}", st.remote, st.trunk);
    if git.resolve(&format!("refs/remotes/{remote}")).is_some() {
        remote
    } else {
        st.trunk.clone()
    }
}

/// Leave a change, and what's stacked on it, for a later restack.
fn hold_back(journal: &mut Journal, st: &State, name: String, why: String) {
    let held = st.subtree(&name);
    let above = journal.queue[1..]
        .iter()
        .filter(|n| held.contains(*n))
        .cloned()
        .collect();
    journal.queue.retain(|n| !held.contains(n));
    journal.blocked.push(Blocked {
        change: name,
        above,
        why,
    });
}

fn run_queue(
    repo: &Repo,
    st: &mut State,
    mut journal: Journal,
    mut report: Report,
) -> Result<Outcome> {
    let git = &repo.git;
    let home = Git::new(&journal.home);
    while let Some(name) = journal.queue.first().cloned() {
        let onto = match onto(git, st, &name)? {
            Ok(onto) => onto,
            Err(why) => {
                hold_back(&mut journal, st, name, why);
                repo.save_journal(&journal)?;
                continue;
            }
        };
        let tip = git.branch_tip(&name)?;
        let fork = st
            .change(&name)?
            .fork
            .clone()
            .filter(|f| git.resolve(f).is_some());
        let onto = stays_on_trunk(
            git,
            st,
            journal.keep_trunk,
            &name,
            &onto,
            &tip,
            fork.as_deref(),
        )
        .unwrap_or(onto);
        if in_place(git, &onto, &tip, fork.as_deref()) {
            report.unchanged += 1;
        } else {
            let holder = worktree::checkout_of(git, &name)?;
            if let Some(why) = holder
                .as_ref()
                .and_then(|p| worktree::blocker(git, &name, p))
            {
                hold_back(&mut journal, st, name, why);
                repo.save_journal(&journal)?;
                continue;
            }
            // A trunk tip older than where the change already sits (a stale
            // remote-tracking ref) would move it backwards; leave it.
            if st.parent(&name) == Some(Base::Trunk)
                && let Some(f) = &fork
                && *f != onto
                && git.is_ancestor(&onto, f)
                && was_trunk_tip(git, st, f)
            {
                let why = format!(
                    "{} is behind where {name} sits; fetch it (`git fetch {}`), then restack",
                    trunk_label(git, st),
                    st.remote
                );
                hold_back(&mut journal, st, name, why);
                repo.save_journal(&journal)?;
                continue;
            }
            // Something under the new parent wasn't restacked (a dirty
            // worktree held it back, or it's outside the scope) and still has
            // this change's commits from before the layout changed.
            if let Some(f) = &fork
                && holds_own(git, &onto, f, &tip)?
            {
                let parent = match st.parent(&name) {
                    Some(Base::Change(p)) => p,
                    Some(Base::Sum(ms)) => ms.join(" + "),
                    _ => st.trunk.clone(),
                };
                let why = format!(
                    "{name} can't go on {parent} yet: what's under {parent} still has {name}'s \
                     commits from before the layout changed; restack that first"
                );
                hold_back(&mut journal, st, name, why);
                repo.save_journal(&journal)?;
                continue;
            }
            let followed = holder.clone().filter(|p| !same_path(p, &journal.home));
            let fork = match fork {
                Some(f) => f,
                None => git.merge_base(&tip, &onto).with_context(|| {
                    format!("{name:?} has no history in common with its parent")
                })?,
            };
            // Gits older than the replay we test against take the `git
            // rebase` path, and GH_DAGS_NO_REPLAY forces it: for testing it
            // against replay, and for gits whose replay misbehaves.
            let replayed =
                if std::env::var_os("GH_DAGS_NO_REPLAY").is_some() || !crate::git::can_replay() {
                    Replay::Failed
                } else {
                    git.replay(&onto, &fork, &name)?
                };
            // A worktree that has the change checked out steps off it while
            // it moves; the journal says to put it back if this stops.
            if let Some(path) = &holder {
                journal.detached.push((path.clone(), name.clone()));
                repo.save_journal(&journal)?;
            }
            match replayed {
                Replay::Done(new) => worktree::move_branch(git, &name, &new, &tip)?,
                Replay::Empty => worktree::move_branch(git, &name, &onto, &tip)?,
                Replay::Failed => {
                    // Rebase where the change is checked out, so that
                    // worktree ends up on the result; anything else, at home.
                    // It picks on a detached HEAD, never on a branch, so
                    // stopping part-way can't commit onto another change.
                    let borrowed = holder.is_none().then(|| journal.return_to.clone());
                    let borrowed =
                        borrowed.filter(|b| *b != name && git.resolve(b) != Some(b.clone()));
                    let dir = holder.unwrap_or_else(|| journal.home.clone());
                    let p = Pending {
                        change: name.clone(),
                        onto: onto.clone(),
                        worktree: dir.clone(),
                        tip: Some(tip.clone()),
                        borrowed,
                    };
                    journal.pending = Some(p.clone());
                    repo.save(st)?;
                    repo.save_journal(&journal)?;
                    let wt = Git::new(&dir);
                    wt.run(&["checkout", "--quiet", "--detach", &tip])?;
                    if !wt.run_visible(&["rebase", "--onto", &onto, &fork], &[])? {
                        return Ok(Outcome::conflict(git, &p));
                    }
                    finish_rebase(git, &p)?;
                    journal.pending = None;
                }
            }
            reattach(&mut journal)?;
            report.moved.push(name.clone());
            if let Some(path) = followed {
                report.followed.push((name.clone(), path));
            }
        }
        st.change_mut(&name)?.fork = Some(onto);
        journal.queue.remove(0);
        repo.save(st)?;
        repo.save_journal(&journal)?;
    }
    home.run(&["checkout", "--quiet", &journal.return_to])?;
    repo.clear_journal()?;
    report.blocked = journal.blocked;
    Ok(Outcome::Done(report))
}
