//! Model-based fuzzing of the restack engine against real git.
//!
//! Each change owns one file, `<name>.txt`, holding its current version, and
//! the model records every commit made for it. Random sequences of new,
//! amend, trunk moves, merges, reorders (link/unlink/move/land) and scoped
//! restacks run against a real repository. After each full restack every
//! branch must hold exactly the files of itself, its physical ancestors and
//! what's merged, at the model's versions; its own commits must sit directly
//! on its parent; and restacking again must move nothing. Every seed also runs
//! with GH_DAGS_NO_REPLAY, so the `git rebase` path is held to the same model.
//!
//! Some changes are checked out in worktrees of their own, some of those with
//! an uncommitted edit. After every step each worktree is still on its change:
//! a clean one at the new tip with a clean status, a dirty one untouched. A
//! restack may skip only a dirty worktree's change that had to move, and then
//! nothing stacked on it moves either.
//!
//! On failure the seed and the action log are printed. Reproduce with
//! `FUZZ_SEED=<n> cargo test --test fuzz -- --nocapture`; run more with
//! `FUZZ_SEEDS=<count> cargo test --release --test fuzz -- --ignored`.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::Sandbox;
use gh_dags::layout;
use gh_dags::model::{Base, State};
use gh_dags::store::Repo;

/// The uncommitted edit a dirty worktree holds, to a file no change commits
/// to, so it lasts until it's undone.
const SCRATCH: &str = "uncommitted\n";
const SCRATCH_FILE: &str = "README";

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 33) as usize) % n.max(1)
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        (!items.is_empty()).then(|| &items[self.below(items.len())])
    }
    /// Up to `k` distinct items.
    fn sample<T: Clone>(&mut self, items: &[T], k: usize) -> Vec<T> {
        let mut items = items.to_vec();
        for i in (1..items.len()).rev() {
            items.swap(i, self.below(i + 1));
        }
        items.truncate(k);
        items
    }
}

#[derive(Default)]
struct Model {
    /// Current content version of each change's file (merged ones too).
    version: BTreeMap<String, u32>,
    /// Commit subjects of each tracked change, oldest first.
    own: BTreeMap<String, Vec<String>>,
    trunk: u32,
    merged: BTreeSet<String>,
}

/// How often the interesting cases came up, so a test can insist on them.
#[derive(Debug, Default, Clone, Copy)]
struct Coverage {
    parked_checked: usize,
    moved_down: usize,
    hoisted: usize,
    merges: usize,
    scoped: usize,
    full: usize,
    /// Changes moved under a clean worktree that has them checked out.
    carried: usize,
    /// Changes a restack skipped because a dirty worktree has them.
    held_back: usize,
}

impl std::ops::AddAssign for Coverage {
    fn add_assign(&mut self, o: Coverage) {
        self.parked_checked += o.parked_checked;
        self.moved_down += o.moved_down;
        self.hoisted += o.hoisted;
        self.merges += o.merges;
        self.scoped += o.scoped;
        self.full += o.full;
        self.carried += o.carried;
        self.held_back += o.held_back;
    }
}

struct World {
    sb: Sandbox,
    m: Model,
    rng: Rng,
    log: Vec<String>,
    next: usize,
    cov: Coverage,
    /// PRs live on the fake GitHub, so merges go through `land`, not git.
    github: bool,
    /// PR-less changes inserted under stacked PRs.
    cov_inserted: usize,
    /// Changes checked out in a worktree of their own.
    worktrees: BTreeMap<String, Sandbox>,
    /// Changes whose worktree has an uncommitted edit.
    dirty: BTreeSet<String>,
    next_wt: usize,
    /// What the last gh-dags command held back (see `held_back`).
    held: BTreeSet<String>,
    /// Conflicts that came up in another worktree.
    conflicts_elsewhere: usize,
    /// Landed branches given a commit that didn't land, which
    /// `--delete-merged` has to keep here.
    unlanded: BTreeSet<String>,
    /// Rolls for `--delete-merged`, apart from `rng` so the rest of the
    /// GitHub fuzz draws the same actions as ever.
    deletes: Rng,
    /// Rolls for changing a change with others on it before a land, apart
    /// from `rng` for the same reason.
    inner: Rng,
    /// Rolls for scoped submits, apart from `rng` for the same reason.
    scopes: Rng,
}

impl World {
    fn new(seed: u64, rebase: bool) -> World {
        let mut sb = Sandbox::new();
        if rebase {
            sb.env.push(("GH_DAGS_NO_REPLAY".into(), "1".into()));
        }
        World {
            sb,
            m: Model::default(),
            rng: Rng(seed ^ 0x9e37_79b9_7f4a_7c15),
            log: Vec::new(),
            next: 0,
            cov: Coverage::default(),
            github: false,
            cov_inserted: 0,
            worktrees: BTreeMap::new(),
            dirty: BTreeSet::new(),
            next_wt: 0,
            held: BTreeSet::new(),
            conflicts_elsewhere: 0,
            unlanded: BTreeSet::new(),
            deletes: Rng(seed ^ 0xd1b5_4a32_d192_ed03),
            inner: Rng(seed ^ 0x8cb9_2ba7_2f3d_8dd7),
            scopes: Rng(seed ^ 0x5851_f42d_4c95_7f2d),
        }
    }

    fn state(&self) -> State {
        Repo::open(&self.sb.work).unwrap().load().unwrap()
    }

    /// Run gh-dags. Whatever it was, it may have restacked, so check what
    /// it held back, and keep that for the caller in `held`. A layout
    /// command restacks only what it moved: those changes sit on their
    /// parents, and nothing else moved.
    fn dags(&mut self, args: &[&str]) -> (bool, String) {
        let was = self.state();
        let before = self.tips(&was);
        let (ok, out) = self.sb.dags(args);
        self.log.push(format!(
            "gh dags {} -> {}",
            args.join(" "),
            if ok { "ok" } else { "rejected" }
        ));
        let now = self.state();
        self.held = self.held_back(&now, &before, &out);
        // Wherever a change sits, held back or not yet restacked, it still
        // has exactly its own commits on top, starting at its fork point.
        if !self.sb.work.join(".git/gh-dags/restack.json").exists() {
            for n in now.changes.keys() {
                let Some(own) = self.m.own.get(n) else {
                    continue;
                };
                let k = own.len();
                let subjects =
                    self.sb
                        .git(&["log", "--reverse", "--format=%s", "-n", &k.to_string(), n]);
                let subjects: Vec<&str> = subjects.lines().collect();
                if subjects != own.iter().map(String::as_str).collect::<Vec<_>>() {
                    self.fail(&format!(
                        "after `gh dags {}`, {n}'s top commits are {subjects:?}, expected {own:?}",
                        args.join(" ")
                    ));
                }
                let below = self.sb.tip(&format!("{n}~{k}"));
                if now.changes[n].fork.as_deref() != Some(below.as_str()) {
                    self.fail(&format!(
                        "after `gh dags {}`, {n}'s fork point isn't where its commits start",
                        args.join(" ")
                    ));
                }
            }
        }
        let layout = matches!(args[0], "new" | "link" | "unlink" | "move")
            || (args[0] == "land" && args.contains(&"--local"));
        if ok && layout && !out.contains("weren't moved") {
            let moved: BTreeSet<String> = was
                .changes
                .keys()
                .filter(|c| now.has(c) && was.parent(c) != now.parent(c))
                .flat_map(|c| now.subtree(c))
                .filter(|c| was.has(c))
                .collect();
            let placed: Vec<String> = moved
                .iter()
                .filter(|n| !self.held.contains(*n))
                .cloned()
                .collect();
            for n in &placed {
                self.check_placement(&now, n);
            }
            for (n, tip) in &before {
                if now.has(n) && !moved.contains(n) && self.sb.tip(n) != *tip {
                    self.fail(&format!(
                        "{n} moved, though `gh dags {}` didn't move it",
                        args.join(" ")
                    ));
                }
            }
        }
        (ok, out)
    }

    fn commit(&mut self, change: &str) {
        let v = self.m.version.entry(change.to_string()).or_insert(0);
        *v += 1;
        let subject = format!("{change} v{v}");
        let (file, content) = (format!("{change}.txt"), format!("{subject}\n"));
        match self.worktrees.get(change) {
            Some(wt) => wt.commit_file(&file, &content, &subject),
            None => {
                self.sb.git(&["checkout", "-q", change]);
                self.sb.commit_file(&file, &content, &subject);
            }
        }
        self.m
            .own
            .entry(change.to_string())
            .or_default()
            .push(subject.clone());
        self.log.push(format!("commit {subject}"));
    }

    /// Rewrite `change`'s top commit with a new version of its file, as an
    /// amend would.
    fn amend(&mut self, change: &str) {
        let v = self.m.version.entry(change.to_string()).or_insert(0);
        *v += 1;
        let subject = format!("{change} v{v}");
        self.sb.git(&["checkout", "-q", change]);
        std::fs::write(
            self.sb.work.join(format!("{change}.txt")),
            format!("{subject}\n"),
        )
        .unwrap();
        self.sb
            .git(&["commit", "-q", "-a", "--amend", "-m", &subject]);
        let own = self.m.own.get_mut(change).unwrap();
        own.pop();
        own.push(subject.clone());
        self.log.push(format!("amend to {subject}"));
    }

    fn step(&mut self) {
        let st = self.state();
        let names: Vec<String> = st.changes.keys().cloned().collect();
        // Its own roll, so the GitHub fuzz (which has no worktrees) draws
        // the same actions as ever.
        if !self.github && !names.is_empty() && self.rng.below(6) == 0 {
            self.worktree_op(&names);
            self.check_worktrees();
            return;
        }
        let roll = self.rng.below(100);
        match roll {
            0..=19 if names.len() < 8 => self.new_change(&st, &names),
            0..=33 if !names.is_empty() => {
                let c = self.rng.pick(&names).unwrap().clone();
                self.commit(&c);
            }
            0..=38 => self.advance_trunk(),
            0..=44 if names.len() >= 2 => {
                let (c, d) = (
                    self.rng.pick(&names).unwrap().clone(),
                    self.rng.pick(&names).unwrap().clone(),
                );
                self.dags(&["link", &c, &d]);
            }
            0..=50 if !names.is_empty() => {
                let c = self.rng.pick(&names).unwrap().clone();
                let deps: Vec<String> = st.changes[&c].deps.iter().cloned().collect();
                if let Some(d) = self.rng.pick(&deps).cloned() {
                    self.dags(&["unlink", &c, &d]);
                }
            }
            // Down onto an ancestor (or trunk): the case that has to drop
            // commits. A leaf, minus the deps the target doesn't cover, always
            // fits there.
            0..=60 if !names.is_empty() => self.detach(&st, &names),
            0..=64 if !names.is_empty() => {
                let c = self.rng.pick(&names).unwrap().clone();
                let mut targets = names.clone();
                targets.push("main".into());
                let onto = self.rng.pick(&targets).unwrap().clone();
                self.dags(&["move", &c, "--onto", &onto]);
            }
            0..=73 if !names.is_empty() => {
                // Prefer a change that has something to hoist past.
                let falsely: Vec<String> = names
                    .iter()
                    .filter(|n| !st.false_deps(n).is_empty())
                    .cloned()
                    .collect();
                let c = self
                    .rng
                    .pick(if falsely.is_empty() { &names } else { &falsely })
                    .unwrap()
                    .clone();
                let (ok, out) = self.dags(&["land", &c, "--local"]);
                if ok && out.contains("layout:") {
                    self.cov.hoisted += 1;
                }
            }
            0..=77 if !self.github => self.merge(&st),
            0..=88 if !names.is_empty() => self.scoped_restack(&st, &names),
            _ => self.full_restack(),
        }
        self.check_worktrees();
    }

    fn advance_trunk(&mut self) {
        self.m.trunk += 1;
        let subject = format!("main v{}", self.m.trunk);
        self.sb.git(&["checkout", "-q", "main"]);
        self.sb
            .commit_file("main.txt", &format!("{subject}\n"), &subject);
        self.sb.git(&["push", "-q", "origin", "main"]);
        self.log.push(format!("trunk {subject}"));
    }

    /// Check a change out in a worktree of its own, or edit one without
    /// committing, undo that edit, or remove one.
    fn worktree_op(&mut self, names: &[String]) {
        let held: Vec<String> = self.worktrees.keys().cloned().collect();
        let clean: Vec<String> = held
            .iter()
            .filter(|c| !self.dirty.contains(*c))
            .cloned()
            .collect();
        let dirty: Vec<String> = self.dirty.iter().cloned().collect();
        // Edits outlive their undos, so restacks meet dirty worktrees.
        match self.rng.below(6) {
            2 | 3 if !clean.is_empty() => {
                let c = self.rng.pick(&clean).unwrap().clone();
                let path = self.worktrees[&c].work.join(SCRATCH_FILE);
                std::fs::write(path, SCRATCH).unwrap();
                self.dirty.insert(c.clone());
                self.log
                    .push(format!("edit {c}'s worktree without committing"));
            }
            4 if !dirty.is_empty() => {
                let c = self.rng.pick(&dirty).unwrap().clone();
                self.worktrees[&c].git(&["checkout", "--", SCRATCH_FILE]);
                self.dirty.remove(&c);
                self.log.push(format!("undo the edit in {c}'s worktree"));
            }
            5 if !held.is_empty() => {
                let c = self.rng.pick(&held).unwrap().clone();
                self.remove_worktree(&c);
            }
            _ => {
                let here = self.sb.branch();
                let free: Vec<String> = names
                    .iter()
                    .filter(|n| !self.worktrees.contains_key(*n) && **n != here)
                    .cloned()
                    .collect();
                if let Some(c) = self.rng.pick(&free).cloned() {
                    self.add_worktree(&c);
                }
            }
        }
    }

    fn add_worktree(&mut self, c: &str) {
        let wt = self.sb.worktree(&format!("wt{}", self.next_wt), c);
        self.next_wt += 1;
        self.worktrees.insert(c.to_string(), wt);
        self.log.push(format!("check {c} out in a worktree"));
    }

    fn remove_worktree(&mut self, c: &str) {
        if let Some(wt) = self.worktrees.remove(c) {
            self.sb
                .git(&["worktree", "remove", "--force", wt.work.to_str().unwrap()]);
            self.dirty.remove(c);
            self.log.push(format!("remove {c}'s worktree"));
        }
    }

    fn clean_worktrees(&mut self) {
        for c in std::mem::take(&mut self.dirty) {
            self.worktrees[&c].git(&["checkout", "--", SCRATCH_FILE]);
            self.log.push(format!("undo the edit in {c}'s worktree"));
        }
    }

    /// Every worktree is still on its change: a clean one has it checked out
    /// cleanly (so at its tip), a dirty one still has just its own edit.
    fn check_worktrees(&self) {
        for (c, wt) in &self.worktrees {
            let head = wt.git(&["rev-parse", "--abbrev-ref", "HEAD"]);
            if head != *c {
                self.fail(&format!("{c}'s worktree is on {head}"));
            }
            let dirty = self.dirty.contains(c);
            let want = if dirty {
                format!("M {SCRATCH_FILE}")
            } else {
                String::new()
            };
            let status = wt.status();
            if status != want {
                self.fail(&format!(
                    "{c}'s worktree has status {status:?}, expected {want:?}"
                ));
            }
            if dirty && std::fs::read_to_string(wt.work.join(SCRATCH_FILE)).unwrap() != SCRATCH {
                self.fail(&format!("{c}'s worktree lost its uncommitted edit"));
            }
        }
    }

    /// What a restack held back: each change it says it skipped, and what's
    /// stacked on it. Only a dirty worktree may hold a change back, only when
    /// it had to move, and then none of those move at all. A change never
    /// moves under a dirty worktree.
    fn held_back(
        &mut self,
        st: &State,
        before: &BTreeMap<String, String>,
        out: &str,
    ) -> BTreeSet<String> {
        let mut held = BTreeSet::new();
        for line in out.lines() {
            let Some(rest) = line.strip_prefix("skipped ") else {
                continue;
            };
            let d = rest.split([' ', ':']).next().unwrap().to_string();
            // Or it sat on a parent outside the scope that still has its
            // commits (a skip left it, or something under it, stale). Then
            // that really is out of place.
            if let Some(after) = rest.split(" can't go on ").nth(1)
                && let Some((stale, _)) = after.split_once(" yet:")
            {
                for p in stale.split(", ") {
                    let below = st.phys_ancestors(p);
                    let out_of_place = std::iter::once(p)
                        .chain(below.iter().map(String::as_str))
                        .any(|a| self.misplaced(st, a).is_some());
                    if !out_of_place {
                        self.fail(&format!(
                            "{d} was skipped over {p}, which is in place:\n{out}"
                        ));
                    }
                }
            } else if !self.dirty.contains(&d) {
                self.fail(&format!(
                    "{d} was skipped, but no dirty worktree has it:\n{out}"
                ));
            }
            if self.misplaced(st, &d).is_none() {
                self.fail(&format!("{d} was skipped, but it was already in place"));
            }
            self.cov.held_back += 1;
            held.extend(st.subtree(&d));
        }
        // A change `new` just made isn't in `before`, and hasn't moved.
        for n in held.iter().chain(&self.dirty) {
            if before.get(n).is_some_and(|b| self.sb.tip(n) != *b) {
                self.fail(&format!("{n} moved, though a dirty worktree holds it back"));
            }
        }
        for n in self.worktrees.keys() {
            if !self.dirty.contains(n) && before.get(n).is_some_and(|b| self.sb.tip(n) != *b) {
                self.cov.carried += 1;
            }
        }
        held
    }

    /// A new change on 0-3 deps; half the time the deps are stack tops,
    /// which are often independent, so fan-in (and parking) actually happens.
    fn new_change(&mut self, st: &State, names: &[String]) {
        let name = format!("c{}", self.next);
        self.next += 1;
        let k = match self.rng.below(10) {
            0..=2 => 0,
            3..=5 => 1,
            6..=8 => 2,
            _ => 3,
        };
        // Fan-in from the tops of different stacks, which are independent;
        // otherwise any changes at all.
        let tops: Vec<String> = st
            .stacks
            .iter()
            .map(|s| s.changes.last().unwrap().clone())
            .collect();
        // With one stack there's nothing independent to fan in from yet:
        // start another stack instead.
        let k = if k >= 2 && tops.len() < 2 { 0 } else { k };
        // One dep on a change that isn't a stack top starts a spur.
        let inner: Vec<String> = names
            .iter()
            .filter(|n| !tops.contains(*n))
            .cloned()
            .collect();
        let pool = if k >= 2 {
            tops
        } else if k == 1 && !inner.is_empty() && self.rng.below(2) == 0 {
            inner
        } else {
            names.to_vec()
        };
        let mut deps = self.rng.sample(&pool, k);
        deps.sort();
        let on = if deps.is_empty() {
            "main".to_string()
        } else {
            deps.join(",")
        };
        let mut args = vec!["new", name.as_str(), "--on", on.as_str()];
        if deps.len() >= 2 && self.rng.below(2) == 0 {
            args.push("--park");
        }
        if self.dags(&args).0 {
            self.commit(&name);
        }
    }

    fn detach(&mut self, st: &State, names: &[String]) {
        let leaves: Vec<String> = names
            .iter()
            .filter(|n| st.children(n).is_empty())
            .cloned()
            .collect();
        let Some(c) = self.rng.pick(&leaves).cloned() else {
            return;
        };
        let parent = st.parent(&c);
        let mut targets: Vec<Option<String>> = st
            .phys_ancestors(&c)
            .into_iter()
            .filter(|a| parent != Some(Base::Change(a.clone())))
            .map(Some)
            .collect();
        if parent != Some(Base::Trunk) {
            targets.push(None);
        }
        let Some(target) = self.rng.pick(&targets).cloned() else {
            return;
        };
        let keep = match &target {
            Some(t) => {
                let mut k = st.phys_ancestors(t);
                k.insert(t.clone());
                k
            }
            None => BTreeSet::new(),
        };
        for d in st.changes[&c].deps.iter().filter(|d| !keep.contains(*d)) {
            self.dags(&["unlink", &c, d]);
        }
        let onto = target.unwrap_or_else(|| "main".into());
        let (ok, out) = self.dags(&["move", &c, "--onto", &onto]);
        if !ok {
            self.fail(&format!("detaching {c} onto {onto} was rejected:\n{out}"));
        }
        self.cov.moved_down += 1;
    }

    /// What GitHub does when the bottom of a stack lands: squash it into
    /// trunk. Then gh-dags absorbs it (as `sync` would).
    fn merge(&mut self, st: &State) {
        let bottoms: Vec<String> = st
            .stacks
            .iter()
            .filter(|s| s.base == Base::Trunk)
            .map(|s| s.changes[0].clone())
            .collect();
        let Some(m) = self.rng.pick(&bottoms).cloned() else {
            return;
        };
        // Like `land`, merge only what's restacked: never a change a dirty
        // worktree held back, which can still have other changes' commits.
        self.full_restack();
        if self.held.contains(&m) {
            return;
        }
        self.sb.git(&["checkout", "-q", "main"]);
        let tree = self.sb.git(&["merge-tree", "--write-tree", "main", &m]);
        let tree = tree.lines().next().unwrap();
        let commit = self.sb.git(&[
            "commit-tree",
            tree,
            "-p",
            "main",
            "-m",
            &format!("{m} (squash)"),
        ]);
        self.sb.git(&["reset", "-q", "--hard", &commit]);
        self.sb.git(&["push", "-q", "origin", "main"]);
        let repo = Repo::open(&self.sb.work).unwrap();
        let mut st = repo.load().unwrap();
        layout::absorb_merged(&mut st, &m)
            .unwrap_or_else(|e| self.fail(&format!("absorbing {m}: {e:#}")));
        repo.save(&st).unwrap();
        self.cov.merges += 1;
        self.m.merged.insert(m.clone());
        self.m.own.remove(&m);
        self.log.push(format!("merged {m}"));
        self.remove_worktree(&m);
    }

    fn tips(&self, st: &State) -> BTreeMap<String, String> {
        st.changes
            .keys()
            .map(|n| (n.clone(), self.sb.tip(n)))
            .collect()
    }

    /// `restack <c>` with `--upstack`, `--downstack`, or neither (its whole
    /// line), and sometimes `--trunk`. Without it, what sits on trunk stays.
    fn scoped_restack(&mut self, st: &State, names: &[String]) {
        let c = self.rng.pick(names).unwrap().clone();
        let (scope, flag): (BTreeSet<String>, &str) = match self.rng.below(3) {
            0 => (st.subtree(&c), "--upstack"),
            1 => {
                let mut s = st.phys_ancestors(&c);
                s.insert(c.clone());
                (s, "--downstack")
            }
            _ => (st.line(&c), ""),
        };
        let trunk = self.rng.below(2) == 0;
        let before = self.tips(st);
        self.cov.scoped += 1;
        let mut args = vec!["restack", c.as_str()];
        args.extend(
            [flag, if trunk { "--trunk" } else { "" }]
                .iter()
                .filter(|a| !a.is_empty()),
        );
        let (ok, out) = self.dags(&args);
        if !ok {
            self.fail(&format!("scoped restack failed:\n{out}"));
        }
        let after = self.tips(st);
        let on_trunk = |n: &String| st.parent(n) == Some(Base::Trunk);
        // Without --trunk, a change on trunk that already sat on a trunk
        // commit stays there.
        let stays =
            |w: &World, n: &String| !trunk && on_trunk(n) && w.on_a_trunk_commit(n, &before[n]);
        for (n, tip) in &before {
            if (!scope.contains(n) || stays(self, n)) && after[n] != *tip {
                self.fail(&format!(
                    "{n} moved though it's outside the {args:?} scope of {c}"
                ));
            }
        }
        // In the scope, each change sits on its parent's current tip, except
        // that without --trunk, one on trunk only has to sit on a trunk commit.
        let now = self.state();
        let held = std::mem::take(&mut self.held);
        for n in now
            .topo_order()
            .unwrap()
            .iter()
            .filter(|n| scope.contains(*n) && !held.contains(*n))
        {
            if !trunk && on_trunk(n) {
                if !self.on_a_trunk_commit(n, &after[n]) {
                    self.fail(&format!("{n} isn't on a trunk commit after {args:?}"));
                }
            } else {
                self.check_placement(&now, n);
            }
        }
    }

    fn full_restack(&mut self) {
        self.cov.full += 1;
        let (ok, out) = self.dags(&["restack", "--all"]);
        if !ok {
            self.fail(&format!("restack failed:\n{out}"));
        }
        let st = self.state();
        let held = std::mem::take(&mut self.held);
        for n in st.changes.keys().filter(|n| !held.contains(*n)) {
            self.check_placement(&st, n);
            self.check_contents(&st, n);
        }
        let (_, out) = self.dags(&["restack", "--all"]);
        if out.contains("restacked") || (held.is_empty() && !out.contains("already in place")) {
            self.fail(&format!("a second restack moved something:\n{out}"));
        }
    }

    /// Whether `tip`'s top commits are `n`'s own, the fork recorded right
    /// below them, on a commit trunk has.
    fn on_a_trunk_commit(&self, n: &str, tip: &str) -> bool {
        let own = &self.m.own[n];
        let k = own.len();
        let subjects = self
            .sb
            .git(&["log", "--reverse", "--format=%s", "-n", &k.to_string(), tip]);
        let below = self.sb.tip(&format!("{tip}~{k}"));
        subjects.lines().eq(own.iter().map(String::as_str))
            && self
                .sb
                .git_ok(&["merge-base", "--is-ancestor", &below, "origin/main"])
            && (tip != self.sb.tip(n) || self.state().changes[n].fork.as_deref() == Some(&below))
    }

    fn check_placement(&mut self, st: &State, n: &str) {
        if matches!(st.parent(n), Some(Base::Sum(_))) {
            self.cov.parked_checked += 1;
        }
        if let Some(why) = self.misplaced(st, n) {
            self.fail(&why);
        }
    }

    /// Why `n` isn't in place, if it isn't. In place, its top commits are
    /// exactly its own, and below them is its parent's tip (for a parked
    /// change: a merge of the sum's tips).
    fn misplaced(&self, st: &State, n: &str) -> Option<String> {
        let own = &self.m.own[n];
        let k = own.len();
        let subjects = self
            .sb
            .git(&["log", "--reverse", "--format=%s", "-n", &k.to_string(), n]);
        let subjects: Vec<&str> = subjects.lines().collect();
        if subjects != own.iter().map(String::as_str).collect::<Vec<_>>() {
            return Some(format!(
                "{n}'s top commits are {subjects:?}, expected {own:?}"
            ));
        }
        let below = self.sb.tip(&format!("{n}~{k}"));
        // The recorded fork point has to be exactly where its commits start,
        // or a later restack would replay the wrong range.
        if st.changes[n].fork.as_deref() != Some(below.as_str()) {
            return Some(format!(
                "{n}'s recorded fork point isn't where its commits start"
            ));
        }
        match st.parent(n).unwrap() {
            Base::Trunk => {
                if below != self.sb.tip("origin/main") {
                    return Some(format!("{n} doesn't sit on origin/main"));
                }
            }
            Base::Change(p) => {
                if below != self.sb.tip(&p) {
                    return Some(format!("{n} doesn't sit on {p}'s tip"));
                }
            }
            Base::Sum(ms) => {
                let line = self.sb.git(&["rev-list", "--parents", "-n1", &below]);
                let parents: Vec<&str> = line.split(' ').skip(1).collect();
                let want: Vec<String> = ms.iter().map(|m| self.sb.tip(m)).collect();
                if parents != want.iter().map(String::as_str).collect::<Vec<_>>() {
                    return Some(format!("{n} doesn't sit on the sum of {ms:?}"));
                }
            }
        }
        None
    }

    /// `n` holds exactly the files of itself, its physical ancestors, and
    /// what's merged, each at its current version.
    fn check_contents(&self, st: &State, n: &str) {
        let mut want = BTreeMap::new();
        let owners = st
            .phys_ancestors(n)
            .into_iter()
            .chain([n.to_string()])
            .chain(self.m.merged.iter().cloned());
        for o in owners {
            want.insert(format!("{o}.txt"), format!("{o} v{}", self.m.version[&o]));
        }
        if self.m.trunk > 0 {
            want.insert("main.txt".into(), format!("main v{}", self.m.trunk));
        }
        let files = self.sb.git(&["ls-tree", "-r", "--name-only", n]);
        let mut got = BTreeMap::new();
        for f in files.lines().filter(|f| f.ends_with(".txt")) {
            got.insert(f.to_string(), self.sb.show(n, f));
        }
        if got != want {
            self.fail(&format!("{n} holds {got:?}\nexpected {want:?}"));
        }
    }

    fn fail(&self, msg: &str) -> ! {
        let tail: Vec<&String> = self
            .log
            .iter()
            .rev()
            .take(40)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let view = self.sb.dags(&["view"]).1;
        panic!(
            "{msg}\n\n{}\nlayout:\n{view}\nlast actions:\n  {}",
            self.log.first().map_or("", String::as_str),
            tail.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join("\n  ")
        );
    }
}

fn run(seed: u64, steps: usize, rebase: bool) -> Coverage {
    let mut w = World::new(seed, rebase);
    w.log.push(format!("seed {seed}, rebase path: {rebase}"));
    for _ in 0..steps {
        w.step();
    }
    w.clean_worktrees();
    w.full_restack();
    if std::env::var_os("FUZZ_LOG").is_some() {
        eprintln!("{}", w.log.join("\n"));
    }
    w.cov
}

/// Run the seeds, and insist the interesting cases actually came up.
fn fuzz(seeds: Vec<u64>, steps: usize, floor: usize, rebase: impl Fn(u64) -> bool) {
    let mut cov = Coverage::default();
    let results: Vec<Coverage> = std::thread::scope(|scope| {
        let handles: Vec<_> = seeds
            .iter()
            .map(|&seed| {
                let rebase = rebase(seed);
                scope.spawn(move || run(seed, steps, rebase))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    for c in results {
        cov += c;
    }
    eprintln!("coverage: {cov:?}");
    if std::env::var("FUZZ_SEED").is_err() {
        assert!(
            cov.parked_checked >= floor,
            "too few parked changes checked: {cov:?}"
        );
        assert!(
            cov.moved_down >= floor,
            "too few successful move-downs: {cov:?}"
        );
        assert!(
            cov.hoisted >= floor,
            "too few hoists that reordered: {cov:?}"
        );
        assert!(cov.merges >= floor && cov.scoped >= floor, "{cov:?}");
        assert!(
            cov.carried >= floor && cov.held_back >= floor,
            "too few changes moved under, or held back by, worktrees: {cov:?}"
        );
    }
}

fn seeds(default: std::ops::Range<u64>) -> Vec<u64> {
    if let Ok(s) = std::env::var("FUZZ_SEED") {
        return vec![s.parse().unwrap()];
    }
    match std::env::var("FUZZ_SEEDS") {
        Ok(n) => (0..n.parse().unwrap()).collect(),
        Err(_) => default.collect(),
    }
}

#[test]
fn restack_matches_the_model_via_replay() {
    fuzz(seeds(0..5), 60, 2, |_| false);
}

#[test]
fn restack_matches_the_model_via_rebase() {
    fuzz(seeds(100..105), 60, 2, |_| true);
}

#[test]
#[ignore]
fn restack_fuzz_long() {
    fuzz(seeds(1000..1040), 80, 40, |seed| seed % 2 == 0);
}

/// Make `descendant` edit `owner`'s file, then amend `owner` so replaying
/// that edit conflicts. Restack must stop; then either `--abort` restores
/// everything exactly, or resolving and `--continue` finishes the job.
/// Returns whether it aborted, and whether the conflict was in another
/// worktree.
fn conflict_case(seed: u64, rebase: bool) -> Option<(bool, bool)> {
    let mut w = World::new(seed, rebase);
    for _ in 0..3 + w.rng.below(4) {
        let st = w.state();
        let names: Vec<String> = st.changes.keys().cloned().collect();
        w.new_change(&st, &names);
    }
    w.full_restack();
    let st = w.state();
    let pairs: Vec<(String, String)> = st
        .changes
        .keys()
        .flat_map(|x| {
            st.subtree(x)
                .into_iter()
                .filter(move |y| y != x)
                .map(move |y| (x.clone(), y))
        })
        .collect();
    let (x, y) = w.rng.pick(&pairs)?.clone();

    w.sb.git(&["checkout", "-q", &y]);
    let edit = format!("{y} edits {x}");
    w.sb.commit_file(&format!("{x}.txt"), &format!("{edit}\n"), &edit);
    w.m.own.get_mut(&y).unwrap().push(edit);
    w.commit(&x);
    // Half the time trunk moves too, so branches move before the conflict
    // stops the restack, and an abort has to put them back.
    if w.rng.below(2) == 0 {
        w.advance_trunk();
    }
    let names: Vec<String> = st.changes.keys().cloned().collect();
    let start = w.rng.pick(&names).unwrap().clone();
    w.sb.git(&["checkout", "-q", &start]);
    w.log.push(format!(
        "conflict: {y} edits {x}.txt, then {x} amends it; on {start}"
    ));
    // Check most of the rest out in worktrees of their own, so conflicts
    // come up, and get undone, where the change is checked out.
    for n in names.iter().filter(|n| **n != start) {
        if w.rng.below(3) != 0 {
            w.add_worktree(n);
        }
    }

    let state_file = w.sb.work.join(".git/gh-dags/state.json");
    let journal = w.sb.work.join(".git/gh-dags/restack.json");
    let before_state = std::fs::read_to_string(&state_file).unwrap();
    let before_tips = w.tips(&st);
    let (ok, mut out) = w.dags(&["restack", "--all"]);
    if ok || !out.contains("conflict") {
        w.fail(&format!("expected a conflict:\n{out}"));
    }

    let abort = w.rng.below(2) == 0;
    if abort {
        let (ok, out) = w.finish(&out, "--abort");
        if !ok {
            w.fail(&format!("abort failed:\n{out}"));
        }
        if w.tips(&st) != before_tips {
            w.fail("abort didn't restore every branch");
        }
        if std::fs::read_to_string(&state_file).unwrap() != before_state {
            w.fail("abort didn't restore the state file exactly");
        }
        if w.sb.branch() != start || journal.exists() {
            w.fail("abort left HEAD or the journal behind");
        }
    } else {
        for _ in 0..10 {
            let z = conflicted(&out);
            w.worktrees
                .get(&z)
                .unwrap_or(&w.sb)
                .commit_file_staged_only(&format!("{x}.txt"), "resolved\n");
            let (ok, next) = w.finish(&out, "--continue");
            if ok {
                break;
            }
            if !next.contains("conflict") {
                w.fail(&format!("--continue failed:\n{next}"));
            }
            out = next;
        }
        let st = w.state();
        for n in st.changes.keys() {
            w.check_placement(&st, n);
        }
        if w.sb.show(&y, &format!("{x}.txt")) != "resolved" {
            w.fail("the resolution didn't stick");
        }
        if !w.dags(&["restack", "--all"]).1.contains("already in place") || w.sb.branch() != start {
            w.fail("after --continue, things weren't in place, or HEAD moved");
        }
    }
    w.check_worktrees();
    Some((abort, w.conflicts_elsewhere > 0))
}

/// The change a restack says it stopped on.
fn conflicted(out: &str) -> String {
    out.split("conflict in \"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap_or_default()
        .to_string()
}

impl World {
    /// `restack --continue` or `--abort`, from this worktree or (half the
    /// time) from the one the conflict is in. The conflict message has to
    /// say which worktree that is.
    fn finish(&mut self, out: &str, how: &str) -> (bool, String) {
        let z = conflicted(out);
        let there = self.worktrees.get(&z);
        if there.is_some() != out.contains("(checked out in ") {
            self.fail(&format!(
                "the conflict doesn't say where {z} is checked out:\n{out}"
            ));
        }
        if there.is_some() {
            self.conflicts_elsewhere += 1;
        }
        let from_there = self.rng.below(2) == 0;
        let (ok, next) = match there {
            Some(wt) if from_there => wt.dags(&["restack", how]),
            _ => self.sb.dags(&["restack", how]),
        };
        self.log.push(format!(
            "gh dags restack {how}{} -> {}",
            if from_there && there.is_some() {
                format!(" (from {z}'s worktree)")
            } else {
                String::new()
            },
            if ok { "ok" } else { "rejected" }
        ));
        (ok, next)
    }
}

fn conflicts(seeds: Vec<u64>, rebase: bool) {
    let (mut aborted, mut continued, mut elsewhere) = (0, 0, 0);
    for seed in seeds {
        let Some((abort, there)) = conflict_case(seed, rebase) else {
            continue;
        };
        if abort {
            aborted += 1;
        } else {
            continued += 1;
        }
        elsewhere += usize::from(there);
    }
    eprintln!(
        "conflicts: {aborted} aborted, {continued} continued, {elsewhere} in other worktrees"
    );
    if std::env::var("FUZZ_SEED").is_err() {
        assert!(
            aborted >= 1 && continued >= 1 && elsewhere >= 1,
            "{aborted} aborted, {continued} continued, {elsewhere} in other worktrees"
        );
    }
}

#[test]
fn conflicts_abort_or_continue_cleanly() {
    conflicts(seeds(200..206), false);
}

#[test]
fn conflicts_abort_or_continue_cleanly_via_rebase() {
    conflicts(seeds(300..306), true);
}

#[derive(Debug, Default)]
struct GithubCoverage {
    submits: usize,
    rebuilt: usize,
    spur_stacks: usize,
    merged: usize,
    /// Lands that merged several PRs at once (a stack prefix).
    multi: usize,
    /// PR-less changes inserted under stacked PRs.
    inserted: usize,
    /// Branches changed here while GitHub rebased them after a merge, whose
    /// local work sync had to keep.
    kept: usize,
    /// Landed branches `--delete-merged` deleted, and ones it kept here
    /// because they had commits that didn't land.
    deleted: usize,
    kept_unlanded: usize,
    /// Scoped submits checked, and ones refused because they'd rebuild a
    /// GitHub stack with PRs outside the scope.
    scoped: usize,
    scoped_refused: usize,
    /// Changes with others on them, changed and restacked here (not pushed)
    /// before a land, so sync meets GitHub's rebases of what's on them.
    restacked_above: usize,
    /// Flagged lands where an open PR outside the merged PRs' GitHub stack
    /// was based on a branch that landed, so sync had to retarget it before
    /// the branch went.
    based_on_deleted: usize,
}

impl World {
    fn base_branch(st: &State, n: &str) -> String {
        match st.parent(n) {
            Some(Base::Change(p)) => p,
            _ => "main".into(),
        }
    }

    /// GitHub agrees with the layout, and no PR was ever implicitly merged.
    /// `strict` (after `submit`): every submittable change has a PR. After
    /// `sync`, a change that just unparked may not have one yet.
    /// With `scope`, only what's in it (and the stacks holding it): what a
    /// scoped submit has to get right.
    fn check_github(
        &self,
        cov: &mut GithubCoverage,
        strict: bool,
        scope: Option<&BTreeSet<String>>,
    ) {
        let covers = |n: &String| scope.is_none_or(|s| s.contains(n));
        let gh = self.sb.github();
        let st = self.state();
        if let Some(prs) = gh.get("implicitly_merged") {
            self.fail(&format!(
                "GitHub implicitly merged {prs}: a base came to contain its head"
            ));
        }
        if let Some(prs) = gh.get("closed_by_deletion") {
            self.fail(&format!("deleting a branch closed {prs}"));
        }
        let mut layout_stacks: Vec<(String, Vec<u64>)> = Vec::new();
        // A stack only partly in scope stays as it was on GitHub.
        for s in &st.stacks {
            if st.is_parked(&s.changes[0]) || !s.changes.iter().all(covers) {
                continue;
            }
            // Like submit: a stack on GitHub runs up to the first change without a PR.
            let prs: Vec<u64> = s.changes.iter().map_while(|c| st.changes[c].pr).collect();
            layout_stacks.push((Self::base_branch(&st, &s.changes[0]), prs));
        }
        for (name, c) in &st.changes {
            if st.is_parked(name) || !covers(name) {
                continue;
            }
            let remote = self
                .sb
                .git(&["ls-remote", "origin", &format!("refs/heads/{name}")]);
            if remote.split('\t').next() != Some(self.sb.tip(name).as_str()) {
                self.fail(&format!("origin/{name} isn't the local {name}"));
            }
            let Some(n) = c.pr else {
                if strict {
                    self.fail(&format!("{name} has no PR"));
                }
                continue;
            };
            let pr = &gh["prs"][n.to_string()];
            if pr["state"] != "open" || pr["head"] != name.as_str() {
                self.fail(&format!(
                    "#{n} for {name} isn't open with head {name}: {pr}"
                ));
            }
            let base = Self::base_branch(&st, name);
            if pr["base"] != base.as_str() {
                self.fail(&format!("#{n} ({name}) targets {}, not {base}", pr["base"]));
            }
            let body = pr["body"].as_str().unwrap_or_default();
            let meta = body
                .split("<!-- gh-dags:meta ")
                .nth(1)
                .and_then(|m| m.split(" -->").next())
                .and_then(|m| serde_json::from_str::<serde_json::Value>(m).ok());
            let want: Vec<&str> = c.deps.iter().map(String::as_str).collect();
            if meta.as_ref().map(|m| m["deps"].clone()) != Some(serde_json::json!(want)) {
                self.fail(&format!(
                    "#{n} ({name})'s annotation has deps {meta:?}, expected {want:?}"
                ));
            }
        }
        let open: Vec<(String, Vec<u64>)> = gh["stacks"]
            .as_object()
            .unwrap()
            .values()
            .filter(|s| s["open"] == true)
            .map(|s| {
                let prs = s["prs"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_u64().unwrap())
                    .filter(|n| gh["prs"][n.to_string()]["state"] == "open")
                    .collect();
                (s["base"].as_str().unwrap().to_string(), prs)
            })
            .collect();
        for (base, prs) in &layout_stacks {
            if prs.len() >= 2 && !open.contains(&(base.clone(), prs.clone())) {
                self.fail(&format!(
                    "no open GitHub stack {prs:?} on {base}; open: {open:?}"
                ));
            }
            if prs.len() >= 2 && base != "main" {
                cov.spur_stacks += 1;
            }
        }
        for (base, prs) in open.iter().filter(|_| scope.is_none()) {
            if !prs.is_empty() && !layout_stacks.contains(&(base.clone(), prs.clone())) {
                self.fail(&format!("GitHub has a stale stack {prs:?} on {base}"));
            }
        }
    }

    /// `submit <c>` for its line, or with `--upstack` or `--downstack`: what's
    /// in the scope matches GitHub, and nothing outside it moved, here or on
    /// origin.
    fn submit_scoped(&mut self, cov: &mut GithubCoverage) {
        let st = self.state();
        let names: Vec<String> = st.changes.keys().cloned().collect();
        let Some(c) = self.scopes.pick(&names).cloned() else {
            return;
        };
        // --upstack brings what the change sits on too: its PR needs it.
        let (scope, flag): (BTreeSet<String>, &str) = match self.scopes.below(3) {
            0 => (st.line(&c), "--upstack"),
            1 => {
                let mut s = st.phys_ancestors(&c);
                s.insert(c.clone());
                (s, "--downstack")
            }
            _ => (st.line(&c), ""),
        };
        let remote = |w: &World| -> BTreeMap<String, String> {
            names
                .iter()
                .map(|n| {
                    let r =
                        w.sb.git(&["ls-remote", "origin", &format!("refs/heads/{n}")]);
                    (n.clone(), r)
                })
                .collect()
        };
        let (here, there) = (self.tips(&st), remote(self));
        let mut args = vec!["submit", c.as_str()];
        if !flag.is_empty() {
            args.push(flag);
        }
        let (ok, out) = self.dags(&args);
        // A reorder that rebuilds a GitHub stack with PRs outside the scope
        // has to be submitted together. Then it may have restacked the scope
        // here, but pushed nothing.
        let refused = !ok && out.contains("submit them together");
        if !ok && !refused {
            self.fail(&format!("{args:?} failed:\n{out}"));
        }
        let (here_now, there_now) = (self.tips(&st), remote(self));
        for n in &names {
            let outside = !scope.contains(n);
            if (outside && here_now[n] != here[n])
                || ((outside || refused) && there_now[n] != there[n])
            {
                self.fail(&format!("{n} moved though it's outside {args:?}"));
            }
        }
        if refused {
            cov.scoped_refused += 1;
            return;
        }
        self.check_github(cov, false, Some(&scope));
        cov.scoped += 1;
    }

    fn insert_under(&mut self) {
        let st = self.state();
        let stacked: Vec<String> = st
            .stacks
            .iter()
            .filter(|s| s.base == Base::Trunk && s.changes.len() >= 2)
            .map(|s| s.changes[0].clone())
            .filter(|c| st.changes[c].pr.is_some())
            .collect();
        let Some(m) = self.rng.pick(&stacked).cloned() else {
            return;
        };
        let name = format!("c{}", self.next);
        self.next += 1;
        if self.dags(&["new", &name, "--on", "main"]).0 {
            self.commit(&name);
            self.dags(&["link", &m, &name]);
            self.cov_inserted += 1;
        }
    }

    /// Add a change on a spur's top, or start a spur off an inner change.
    fn grow_spur(&mut self) {
        let st = self.state();
        let spur_tops: Vec<String> = st
            .stacks
            .iter()
            .filter(|s| matches!(s.base, Base::Change(_)))
            .map(|s| s.changes.last().unwrap().clone())
            .collect();
        let inner: Vec<String> = st
            .changes
            .keys()
            .filter(|n| !st.is_top(n))
            .cloned()
            .collect();
        let Some(on) = self
            .rng
            .pick(if spur_tops.is_empty() {
                &inner
            } else {
                &spur_tops
            })
            .cloned()
        else {
            return;
        };
        // A new spur gets two changes, so it's a stack on GitHub right away.
        let mut on = on;
        for _ in 0..if spur_tops.is_empty() { 2 } else { 1 } {
            let name = format!("c{}", self.next);
            self.next += 1;
            if !self.dags(&["new", &name, "--on", &on]).0 {
                return;
            }
            self.commit(&name);
            on = name;
        }
    }

    fn land_for_real(&mut self, cov: &mut GithubCoverage) {
        // Land something that needs other changes, so a prefix of several
        // PRs merges at once; make one if there's none.
        let deep = |st: &State| -> Vec<String> {
            st.changes
                .iter()
                .filter(|(n, c)| {
                    c.pr.is_some() && !st.is_parked(n) && !st.logical_ancestors(n).is_empty()
                })
                .map(|(n, _)| n.clone())
                .collect()
        };
        let mut st = self.state();
        if deep(&st).is_empty() {
            let on: Vec<String> = st
                .changes
                .iter()
                .filter(|(n, c)| c.pr.is_some() && !st.is_parked(n))
                .map(|(n, _)| n.clone())
                .collect();
            let Some(on) = self.rng.pick(&on).cloned() else {
                return;
            };
            let name = format!("c{}", self.next);
            self.next += 1;
            if !self.dags(&["new", &name, "--on", &on]).0 {
                return;
            }
            self.commit(&name);
            let (ok, out) = self.dags(&["submit", "--all"]);
            if !ok {
                self.fail(&format!("submit failed:\n{out}"));
            }
            st = self.state();
        }
        // Sometimes a branch above `c` changes here after its last push, so
        // it changes on both sides when GitHub rebases it after the merge:
        // sync has to keep the local work. Then prefer a `c` with something
        // above it.
        let both_sides = self.rng.below(2) == 0;
        let candidates = deep(&st);
        let covered: Vec<String> = candidates
            .iter()
            .filter(|n| !st.is_top(n))
            .cloned()
            .collect();
        let pool = if both_sides && !covered.is_empty() {
            &covered
        } else {
            &candidates
        };
        // With --delete-merged, prefer a land that leaves a spur PR on a
        // branch that lands, which sync has to retarget before the branch can
        // go. Where the spurs end up is the layout after land's hoist.
        let delete = self.deletes.below(2) == 0;
        let spurred: Vec<String> = pool
            .iter()
            .filter(|n| {
                let mut lands = st.logical_ancestors(n);
                lands.insert(n.to_string());
                let mut hoisted = st.clone();
                layout::hoist(&mut hoisted, n).is_ok()
                    && hoisted.stacks.iter().any(|s| {
                        matches!(&s.base, Base::Change(b) if lands.contains(b))
                            && !lands.contains(&s.changes[0])
                            && st.changes[&s.changes[0]].pr.is_some()
                    })
            })
            .cloned()
            .collect();
        let pool = if delete && !spurred.is_empty() {
            &spurred
        } else {
            pool
        };
        let Some(c) = self.rng.pick(pool).cloned() else {
            return;
        };
        let before: BTreeSet<String> = st.changes.keys().cloned().collect();
        // Hoist and push first, so the land merges without pushing the
        // change made above.
        if both_sides {
            self.dags(&["land", &c, "--local"]);
            let (ok, out) = self.dags(&["submit", "--all"]);
            if !ok {
                self.fail(&format!("submit failed:\n{out}"));
            }
            let st = self.state();
            let (si, pos) = st.locate(&c).unwrap();
            // Usually a change with others on it, when there is one, which
            // are then restacked here: GitHub's rebases of those meet local
            // ones on a parent GitHub hasn't seen (#50).
            let inner = self.inner.below(4) != 0;
            let with_pr: Vec<String> = st.stacks[si].changes[pos + 1..]
                .iter()
                .filter(|n| st.changes[*n].pr.is_some())
                .cloned()
                .collect();
            let (inners, leaves): (Vec<String>, Vec<String>) = with_pr
                .into_iter()
                .partition(|n| !st.children(n).is_empty());
            let above = if inner && !inners.is_empty() {
                inners
            } else {
                leaves
            };
            if let Some(leaf) = self.rng.pick(&above).cloned() {
                if self.rng.below(2) == 0 && !self.m.own[&leaf].is_empty() {
                    self.amend(&leaf);
                } else {
                    self.commit(&leaf);
                }
                if !self.state().children(&leaf).is_empty() {
                    let (ok, out) = self.dags(&["restack"]);
                    if !ok {
                        self.fail(&format!("restack failed:\n{out}"));
                    }
                    cov.restacked_above += 1;
                }
            }
        }
        // Open PRs based on `base` that aren't in its PR's GitHub stack,
        // which GitHub retargets by itself.
        let spurs_on = |gh: &serde_json::Value, base: &str, pr: u64| -> Vec<u64> {
            let stacked: Vec<u64> = gh["stacks"]
                .as_object()
                .unwrap()
                .values()
                .filter(|s| s["open"] == true)
                .map(|s| s["prs"].as_array().unwrap())
                .find(|prs| prs.contains(&serde_json::json!(pr)))
                .map(|prs| prs.iter().map(|v| v.as_u64().unwrap()).collect())
                .unwrap_or_default();
            gh["prs"]
                .as_object()
                .unwrap()
                .values()
                .filter(|p| p["state"] == "open" && p["base"] == base)
                .map(|p| p["number"].as_u64().unwrap())
                .filter(|n| !stacked.contains(n))
                .collect()
        };
        // GitHub as the merging run found it: an earlier run may push first.
        let mut gh_before = serde_json::Value::Null;
        let mut prs_before = BTreeMap::new();
        for _ in 0..3 {
            // land brings only c's line up to date; other lines wait.
            let line = self.state().line(&c);
            gh_before = self.sb.github();
            prs_before = self
                .state()
                .changes
                .into_iter()
                .filter_map(|(n, c)| Some((n, c.pr?)))
                .collect::<BTreeMap<String, u64>>();
            let mut args = vec!["land", c.as_str(), "--method", "squash"];
            if delete {
                args.push("--delete-merged");
            }
            let (ok, out) = self.dags(&args);
            if !ok {
                self.fail(&format!("land {c} failed:\n{out}"));
            }
            self.check_github(cov, false, Some(&line));
            if out.contains("so yours is kept") {
                cov.kept += 1;
            }
            if out.contains("merged #") {
                break;
            }
        }
        let after: BTreeSet<String> = self.state().changes.keys().cloned().collect();
        let gone: Vec<&String> = before.difference(&after).collect();
        if gone.len() >= 2 {
            cov.multi += 1;
        }
        for m in &gone {
            self.m.merged.insert(m.to_string());
            self.m.own.remove(*m);
            cov.merged += 1;
            if !delete && !(self.has_branch(m) && self.on_origin(m)) {
                self.fail(&format!(
                    "{m} landed, and its branch went without --delete-merged"
                ));
            }
        }
        if delete {
            self.check_deleted(cov);
            let gh = self.sb.github();
            let still_open = |n: &u64| gh["prs"][n.to_string()]["state"] == "open";
            if gone.iter().any(|m| {
                prs_before
                    .get(*m)
                    .is_some_and(|&pr| spurs_on(&gh_before, m, pr).iter().any(still_open))
            }) {
                cov.based_on_deleted += 1;
            }
        }
        self.full_restack();
    }

    fn has_branch(&self, b: &str) -> bool {
        !self.sb.git(&["branch", "--list", b]).is_empty()
    }

    fn on_origin(&self, b: &str) -> bool {
        !self
            .sb
            .git(&["ls-remote", "origin", &format!("refs/heads/{b}")])
            .is_empty()
    }

    /// After `--delete-merged`: every landed branch is gone, here and on
    /// origin, except that one with commits that didn't land stays here, and
    /// one an open PR is still based on (in a line not synced yet) stays on
    /// origin.
    fn check_deleted(&self, cov: &mut GithubCoverage) {
        let gh = self.sb.github();
        for m in &self.m.merged {
            let here = self.has_branch(m);
            let based_on = gh["prs"]
                .as_object()
                .unwrap()
                .values()
                .any(|p| p["state"] == "open" && p["base"] == m.as_str());
            if here != self.unlanded.contains(m) || (self.on_origin(m) && !based_on) {
                self.fail(&format!(
                    "after --delete-merged, landed {m} is {} here and {} on origin",
                    if here { "still" } else { "gone" },
                    if self.on_origin(m) { "still" } else { "gone" },
                ));
            }
        }
        cov.deleted = self.m.merged.len() - self.unlanded.len();
        cov.kept_unlanded = self.unlanded.len();
    }

    /// Commit on a landed branch that's still here, then `sync
    /// --delete-merged`: it has to keep that branch here and delete the rest.
    fn commit_on_landed(&mut self, cov: &mut GithubCoverage) {
        let left: Vec<String> = self
            .m
            .merged
            .iter()
            .filter(|m| !self.unlanded.contains(*m) && self.has_branch(m))
            .cloned()
            .collect();
        let Some(m) = self.deletes.pick(&left).cloned() else {
            return;
        };
        let tree = self.sb.git(&["rev-parse", &format!("{m}^{{tree}}")]);
        let commit = self
            .sb
            .git(&["commit-tree", &tree, "-p", &m, "-m", "didn't land"]);
        self.sb
            .git(&["update-ref", &format!("refs/heads/{m}"), &commit]);
        self.unlanded.insert(m.clone());
        self.log.push(format!("committed on landed {m}"));
        let (ok, out) = self.dags(&["sync", "--all", "--delete-merged"]);
        if !ok || !out.contains(&format!("kept {m}: it has commits that didn't land")) {
            self.fail(&format!(
                "sync --delete-merged after a commit on {m}:\n{out}"
            ));
        }
        self.check_github(cov, false, None);
        self.check_deleted(cov);
    }
}

fn github_case(seed: u64, rounds: usize) -> GithubCoverage {
    let mut cov = GithubCoverage::default();
    let mut w = World::new(seed, false);
    w.github = true;
    w.log.push(format!("seed {seed}, against the fake GitHub"));
    for _ in 0..rounds {
        for _ in 0..2 + w.rng.below(4) {
            w.step();
        }
        if w.rng.below(2) == 0 {
            w.grow_spur();
        }
        // A change without a PR yet, slipped in under a stacked PR.
        if w.rng.below(3) == 0 {
            w.insert_under();
        }
        // Fan in across two stacks already on GitHub: linearizing puts one
        // on the other, so the next submit has to rebuild both.
        if w.rng.below(2) == 0 {
            let st = w.state();
            let tops: Vec<String> = st
                .stacks
                .iter()
                .filter(|s| !st.is_parked(&s.changes[0]))
                .map(|s| s.changes.last().unwrap().clone())
                .filter(|t| st.changes[t].pr.is_some())
                .collect();
            let pair = w.rng.sample(&tops, 2);
            if pair.len() == 2 {
                let name = format!("c{}", w.next);
                w.next += 1;
                if w.dags(&["new", &name, "--on", &pair.join(",")]).0 {
                    w.commit(&name);
                }
            }
        }
        // Reorder before submitting, so stacks on GitHub have to be rebuilt.
        if w.rng.below(2) == 0 {
            let st = w.state();
            // Something already on GitHub with something to hoist past.
            let falsely: Vec<String> = st
                .changes
                .iter()
                .filter(|(n, c)| c.pr.is_some() && !st.false_deps(n).is_empty())
                .map(|(n, _)| n.clone())
                .collect();
            if let Some(c) = w.rng.pick(&falsely).cloned() {
                w.dags(&["land", &c, "--local"]);
            }
        }
        if w.scopes.below(2) == 0 {
            w.submit_scoped(&mut cov);
        }
        let (ok, out) = w.dags(&["submit", "--all"]);
        if !ok {
            w.fail(&format!("submit failed:\n{out}"));
        }
        cov.submits += 1;
        if out.contains("dissolved") {
            cov.rebuilt += 1;
        }
        w.check_github(&mut cov, true, None);
        if w.rng.below(2) == 0 {
            w.land_for_real(&mut cov);
        }
        if w.deletes.below(3) == 0 {
            w.commit_on_landed(&mut cov);
        }
    }
    if std::env::var_os("FUZZ_LOG").is_some() {
        eprintln!("{}", w.log.join("\n"));
    }
    cov.inserted = w.cov_inserted;
    cov
}

fn github(seeds: Vec<u64>, rounds: usize) {
    let results: Vec<GithubCoverage> = std::thread::scope(|scope| {
        let handles: Vec<_> = seeds
            .iter()
            .map(|&s| scope.spawn(move || github_case(s, rounds)))
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    let total = results.iter().fold(GithubCoverage::default(), |mut t, c| {
        t.submits += c.submits;
        t.rebuilt += c.rebuilt;
        t.spur_stacks += c.spur_stacks;
        t.merged += c.merged;
        t.multi += c.multi;
        t.inserted += c.inserted;
        t.kept += c.kept;
        t.deleted += c.deleted;
        t.kept_unlanded += c.kept_unlanded;
        t.based_on_deleted += c.based_on_deleted;
        t.restacked_above += c.restacked_above;
        t.scoped += c.scoped;
        t.scoped_refused += c.scoped_refused;
        t
    });
    eprintln!("github coverage: {total:?}");
    if std::env::var("FUZZ_SEED").is_err() {
        assert!(
            total.rebuilt >= 1 && total.multi >= 1 && total.spur_stacks >= 1,
            "{total:?}"
        );
        assert!(total.inserted >= 1 && total.kept >= 1, "{total:?}");
        assert!(total.deleted >= 1 && total.kept_unlanded >= 1, "{total:?}");
        assert!(total.restacked_above >= 1 && total.scoped >= 1, "{total:?}");
    }
}

#[test]
fn submit_land_and_sync_keep_github_consistent() {
    github(seeds(400..403), 6);
}

#[test]
#[ignore]
fn github_fuzz_long() {
    github(seeds(4000..4012), 12);
}

#[test]
#[ignore]
fn conflicts_long() {
    conflicts(seeds(2000..2040), false);
    conflicts(seeds(3000..3040), true);
}
