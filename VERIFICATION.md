# Verification

Ordering mistakes can break gh-dags in three places, and each gets its own
check. Every check runs on the real code. Mutation testing (§4) confirms each
one fails when a bug is planted.

| Layer | What could go wrong | How it's checked |
|---|---|---|
| Layout operations | An operation breaks the invariant, does the wrong thing, or refuses something legal | Exhaustive search of every small state |
| Restack | Wrong replay order or fork point, a commit dropped or duplicated, a bad sum, a broken abort, a worktree left behind its branch | Model-based fuzzing against real git |
| GitHub sequencing | Implicit merges, retargeting while stacked, stale stacks, missed merges | Model-based fuzzing against a fake GitHub |

## 1. Exhaustive bounded checking (`src/layout/exhaustive.rs`)

The search starts from an empty state and visits **every distinct state**
reachable within a bound. States are deduplicated up to creation order, so it
covers the space, not just paths through it. From each state it applies every
operation:

- `new` with every subset of deps, both linearized and parked;
- `link` and `unlink` for every pair;
- `move` onto every target;
- `land` (hoist), `absorb` (merge), and `untrack` for every change.

Each transition is then checked against exact properties, not just the
invariant:

- **Rejected operations change nothing.**
- **Legal operations aren't rejected.** For example: `land` of any unparked
  change, absorbing any trunk stack's bottom, or `new` whenever its deps don't
  need fan-in.
- **The result is valid and canonical.** It passes `validate()`, is already
  normalized, and the topological order respects every physical ancestor.
- **`new`:**
  - deps are recorded reduced, and no other change's deps change;
  - no existing change loses a physical ancestor;
  - without fan-in, nothing else moves, and the new change gets no false
    dependencies beyond its parent's;
  - `--park` sits exactly on the sum of the independent deps.
- **`link` / `unlink`:**
  - `link` makes the dep a physical ancestor;
  - `unlink` leaves the layout byte-for-byte unchanged.
- **`move`** puts the change exactly on the target.
- **`land` (hoist):**
  - afterwards, the change's physical ancestors are *exactly* its logical
    ancestors;
  - they form a prefix of a trunk stack;
  - it reports a change exactly when the layout changed;
  - running it again changes nothing.
- **Absorbing a merge:** every other change's ancestry loses exactly the merged
  change, and nothing else.
- **Trees never get false dependencies**, checked separately for up to 5
  changes.
- **`import` gets the layout back.** For every state, project what `submit`
  would show GitHub (PR bases, metadata, stacks), rebuild from it, and require
  the same layout, deps, and creation order. Without GitHub's stacks, require
  the same parents (`src/import.rs`).

| Run | States | Transitions |
|---|---|---|
| default: ≤3 changes, depth 8 | 750 | 13,336 |
| default: ≤4 changes, depth 6 | 4,272 | 35,644 |
| long: ≤4 changes, depth 12 | 290,757 | 8,370,795 |

## 2. Restack against real git (`tests/fuzz.rs`)

Each change owns one file, `<name>.txt`, which holds its current version. A
model records every commit made for each change. Random sequences then run
against a real repository with a bare `origin`:

- new changes (fan-in, parking, spurs);
- amends;
- trunk moving on;
- squash merges plus absorbing;
- `link`, `unlink`, `move` (including move-downs that must drop commits);
- `land` (hoist);
- scoped and full restacks;
- worktrees: checking a change out in one of its own, leaving an uncommitted
  edit there, undoing it, and removing the worktree.

After every full restack, **every branch** must satisfy:

- **Exact contents.** It holds the files of itself, its physical ancestors, and
  everything merged, each at the model's current version, and nothing else.
- **Exact placement.** Its top *k* commits are exactly its own *k*. Directly
  below them is its parent's tip, or for a parked change, a merge commit whose
  parents are the sum's tips in order.
- **A correct fork point.** The recorded fork point is exactly where its
  commits start.
- **Stability.** Restacking again moves nothing.

After *every* command (outside a stopped restack), every change still has
exactly its own commits on top, starting at its recorded fork point, wherever
it sits: restacked, held back, or waiting for a restack.

After a scoped restack (`restack <c>` for its line, or with `--upstack` or
`--downstack`, half the time with `--trunk`), branches outside the scope must
not have moved, and everything inside it must be placed correctly. Without
`--trunk`, a change on trunk that sat on a trunk commit must not have moved,
and every change on trunk only has to end on some trunk commit, its own
commits on top. Full restacks run as `restack --all`. A scoped restack may
hold back a change whose parent outside the scope still has the change's
commits. Then that parent, or something under it, must really be out of place.

After a layout command (`new`, `link`, `unlink`, `move`, `land --local`), every
change whose parent it changed, and what's stacked on those, must be placed
correctly, and nothing else may have moved.

**Worktrees.** After every step, each worktree is still on its change. A clean
one has a clean status, so its files are the new tip's. A dirty one still has
exactly its uncommitted edit. After every gh-dags command, nothing in a dirty
worktree has moved. Each change a restack says it skipped must be in a dirty
worktree and must have needed to move, and nothing stacked on it may have
moved either. Everything else gets the full checks above.

**Conflicts.** A descendant edits a change's file, then the change is amended
so the replay conflicts. Restack must stop on the conflict. After `--abort`,
every branch tip, the state file *byte for byte*, and HEAD are exactly as they
were. After resolving and running `--continue` (possibly through several
conflicts), everything is placed correctly, the resolution sticks, and HEAD is
back where it started. Most changes are checked out in worktrees of their own,
and half the time trunk moves too, so branches move before the conflict stops
the restack. The message has to say which worktree the conflict is in, it's
resolved there, and `--continue` or `--abort` runs from either worktree. After
both, every worktree is on its change with a clean status.

Every seed runs on both rebase paths: `git replay`, and the `git rebase`
fallback (forced with `GH_DAGS_NO_REPLAY`). Both are held to the same model.

**Interrupts** (`tests/cli.rs`). `GH_DAGS_DIE_AT=k` makes gh-dags exit, as
Ctrl-C would, instead of running its k-th git command. A restack that moves a
three-change stack onto a newer trunk, with one change checked out in another
worktree, is stopped before each of its git commands in turn, on both rebase
paths. After each stop, `--continue` (or, when it stopped before starting, a
new `restack`) has to end exactly where an uninterrupted run does, or, for
every other k, `--abort` has to put every branch and worktree back. Each path
stops mid-restack at least 20 times. A separate test leaves a stopped rebase
with another change's branch checked out (the state from #51), and
`--continue` has to refuse without moving it.

**Coverage floors.** Each test counts the hard cases (parked changes checked,
move-downs, reordering hoists, merges, scoped restacks, changes moved under
clean worktrees, changes held back by dirty ones, conflicts in other
worktrees) and fails if too few came up. This matters. The first version of
the fuzz passed while two planted bugs went uncaught, because random choices
almost never built parked changes or legal move-downs (§4).

| Run | Full checks | Scoped | Parked | Move-downs | Hoists | Merges | Moved in worktrees | Held back |
|---|---|---|---|---|---|---|---|---|
| default (10 seeds × 60 steps) | 93 | 36 | 33 | 21 | 14 | 15 | 71 | 32 |
| long (40 seeds × 80 steps) | 460 | 255 | 116 | 142 | 153 | 72 | 403 | 531 |

Conflicts: 12 seeds by default (5 aborted, 5 continued, 5 in other
worktrees); 80 in the long run (32 aborted, 44 continued, 31 in other
worktrees).

## 3. The GitHub flow against a fake GitHub (`tests/fake-gh/gh`)

The fake `gh` keeps PRs and stacks in a JSON file and merges into the bare
`origin`. It enforces every GitHub rule gh-dags relies on. Each rule was
**checked against real GitHub** first (DESIGN.md §10):

- implicit merges (a PR whose base contains its head counts as merged);
- no retargeting while stacked;
- a stack needs at least two PRs, chained base to head, and what's added
  chains onto its last PR, even a closed one;
- no merging drafts, with the async merge API's failure shape;
- a stack merge squashes each PR in a prefix, leaves the upper ones based on
  the PR below, then rebases the rest of the stack onto trunk and retargets it;
- merged PRs report their merge commit, and keep the head they merged at;
- deleting a branch closes the open PRs based on it or from it.

The fuzz drives `submit`, `land` (real merges), and `sync` through random
layouts, reorders, fan-in across stacks, and growing spurs. After every
`submit` it checks:

- **No PR was ever implicitly merged**, and none was closed by a branch
  deletion.
- **Every PR is right:** each submittable change has an open PR with the right
  head, its physical parent as base, and dependency metadata matching the
  state.
- **The remote is right:** every remote branch equals the local one.
- **The stacks are right:** every layout stack of two or more PRs exists as an
  open GitHub stack with the same PRs, in the same order, on the same base, and
  no stale stacks remain.

After each merge, the full git oracle from §2 runs too. A `land` brings only
the landed change's line up to date, so the checks after it cover that line;
the next `submit --all` checks everything again. After `--delete-merged`, a
landed branch may stay on origin only while an open PR is based on it.

Before half the lands, the fuzz also commits to or amends a branch above the
landing change after its last push. GitHub's rebase after the merge then meets
a local change, and `sync` has to keep that local work. These count as "kept"
(3 by default, 11 in the long run), and every run needs at least one. Half of
those times it prefers a change with others on it, and restacks them here
first, so `sync` meets GitHub's rebases of changes whose parent changed here
and isn't pushed (#50): 1 by default, 3 in the long run, and every run needs
one. The checks after every command (each change's top commits are its own,
and its fork is right under them) catch a fork that reaches too far back.

Before half the submits, the fuzz first submits one change's line (or with
`--upstack` or `--downstack`). Then every change in scope has to match GitHub
(remote tip, PR, base, annotation, and the GitHub stack when its whole layout
stack is in scope), and nothing outside the scope may have moved, here or on
origin. A submit refused because it would take apart a GitHub stack with PRs
outside the scope must not have pushed anything. 58 scoped submits checked
and 4 refused in the long run. The rest of the run uses `submit --all`.

Half the lands pass `--delete-merged`, preferring one that leaves a spur PR
based on a branch that lands, so `sync` has to retarget that PR before the
branch goes. After each, every landed branch has to be gone here and on
origin, except one the fuzz gave a commit after it landed, which has to stay
here. Those commits come at random between rounds, each followed by
`sync --delete-merged`. Without the flag, a land keeps its branches. Deleted
branches: 10 by default, 144 in the long run; kept for commits that didn't
land: 2 and 17; lands that retargeted a spur PR off a landing branch first:
0 and 12, so only the long run and an end-to-end test cover that.

| Run | Submits | Stack rebuilds | Spur stacks | Merged | Multi-PR merges | PR-less inserts under a stack |
|---|---|---|---|---|---|---|
| default (3 seeds × 6 rounds) | 18 | 3 | 3 | 14 | 6 | 2 |
| long (12 seeds × 12 rounds) | 144 | 35 | 35 | 175 | 65 | 20 |

## 4. Does it catch bugs?

Each mutant is a deliberately planted bug (two of them are real bugs I hit
earlier, put back).

| Planted bug | Caught by | How it showed |
|---|---|---|
| `land` skips re-anchoring spurs | §1, needs 4 changes | `"c" depends on "a", but isn't stacked on it` |
| `land` refuses changes on spurs (the old behavior) | §1 | completeness: a legal hoist was rejected |
| Restack ignores the fork point (the old move-down bug) | §2 | `c3's top commits are ["c0 v2", "c3 v2"]` |
| Restack misses the fork-below-parent case | §2 | a second restack moved something |
| Sum commit parents in the wrong order | §2 | doesn't sit on the sum |
| Sum commits not deterministic | §2 | a second restack moved something |
| Restack doesn't record the new fork point | §2 | restack failed |
| `--abort` doesn't restore fork points | §2 conflicts | the state file isn't restored exactly |
| `--continue` doesn't record the fork point | §2 conflicts, after the fork-point check was added | recorded fork point isn't where its commits start |
| No retarget-to-trunk before pushing (the real-GitHub bug) | §3 | `GitHub implicitly merged [1]` |
| Absorb only PRs based on trunk | §3, after multi-PR merges were added | a merged change still tracked, holding others' files |
| Unstack only what the plan rebuilds | §3, after PR-less inserts under stacks were added | GitHub's 422: a stacked PR's base can't change |
| `sync` calls every branch changed on both sides diverged (the bug from real use) | §3, after branches above a land were changed locally | `land c1 failed: … changed both here and on GitHub` |
| `--delete-merged` deletes before `sync` retargets, and doesn't check for PRs based on the branch | §3 long run, and an end-to-end test (the default fuzz never lands under a spur with the flag) | `deleting a branch closed [6]` |
| `--delete-merged` deletes a branch with commits that didn't land | §3 | `sync --delete-merged after a commit on c7` |
| A worktree's branch moves without the worktree following | §2 | `c1's worktree has status "D  c0.txt"` |
| A dirty worktree's branch is moved anyway | §2 | `c1 moved, though a dirty worktree holds it back` |
| Clean worktrees are treated as dirty | §2 | `c1 was skipped, but no dirty worktree has it` |
| A dirty change is skipped, but not what's stacked on it | §2 | `c3 moved, though a dirty worktree holds it back` |
| Layout commands restack every change again (the old behavior) | §2 | `c0 moved, though gh dags new c4 --on c0,c1 didn't move it` |
| A scoped restack checks only ancestry, not copies of the change's commits in its parent (the bug the long run found) | §2 long run (seed 1019), then an end-to-end test | `after gh dags restack c4 --upstack, c4's top commits are ["c6 v3", "c4 v2", "c4 v3"]` |
| A conflict rebase runs at home, not in the change's worktree | §2, rebase path | restack failed: git won't check out a branch another worktree has |
| `--abort` moves refs back without their worktrees following | §2 conflicts, after trunk moves were added | `c0's worktree has status "A  main.txt"` |
| Only a parent outside the scope is checked for the change's old commits (0.1.4) | §2 long run (seed 1025), then an end-to-end test | `land c7 --local` stops on `CONFLICT (add/add)`, and `c1's worktree is on HEAD` |
| `restack` as of 0.1.3 (rebase with the branch checked out, no record of detached worktrees) | §2 interrupts | `--continue` fails: `the rebase of "a" didn't finish` |
| `sync` sets an adopted change's fork with a merge base (0.1.3) | §3, after inner changes were restacked before lands | `land c5 failed: … CONFLICT` |
| `--continue` resumes the rebase in the wrong worktree | §2 conflicts | `--continue` failed |

Two of these needed the checks themselves fixed first:

- The `--continue` mutant was "self-healing": the next full restack repaired the
  stale fork point. A scoped restack could still have hit it later, so the fork
  point is now checked directly.
- The fuzz caught the trunk-based absorb mutant only once it was steered into
  merging several PRs at once.
- The `--abort` worktree mutant survived until conflict cases also moved
  trunk. Before that, no branch in a worktree had moved by the time the
  conflict stopped the restack, so abort had nothing to put back.

### What this found in the real code

- **A real bug in `sync`.** Landing a change with dependencies below it merges
  several PRs at once. GitHub leaves the upper ones based on the PR below them,
  and `sync` only absorbed PRs based on trunk. So it dropped their PR numbers
  and kept tracking changes that had already landed. A two-PR merge on real
  GitHub confirmed GitHub's behavior. `sync` now decides "landed" by whether
  the merge commit is in trunk.
- **Scoped restacks could drop a change's commits.** Suppose the layout changed
  but wasn't restacked yet, because a worktree was dirty. `restack x --upstack`
  then put `x` on a parent that still had `x`'s commits, and the replay dropped
  them as already applied. The worktree fuzz found it, and it reproduced on
  `main` with a dirty home worktree. A scoped restack now refuses that case.
- **A scoped restack could still drop a commit.** The fix above compared
  ancestry only. A parent held back by a dirty worktree can keep an *old copy*
  of a change's commit after the change itself was restacked: a different
  commit with the same patch. Replaying onto it dropped the commit as already
  applied. The long fuzz found it once layout commands stopped restacking
  everything (seed 1019). A scoped restack now also holds back a change whose
  parent has copies of its commits (`git rev-list --cherry-mark`).
- **An interrupted restack could commit onto another change's branch** (#51,
  from real use). `git rebase --onto <onto> <fork> <change>` records the
  rebase before it switches to `<change>`, so Ctrl-C in between left a rebase
  pending on whatever branch the worktree had, and `--continue` picked onto
  it. The interrupt test first passed vacuously, because its trunk commit
  wasn't pushed and nothing moved; it now asserts the restack moves the stack.
- **`sync` could rebuild a change on old copies of its parent** (#50, from real
  use). Taking GitHub's rebase of a change whose parent was amended here set
  its fork with a merge base, which reached back past the merged PR, and the
  next restack replayed the parent's old commits onto the amended ones. The
  GitHub fuzz only ever changed leaves before a land, so it never built this.
- **A restack could replay a change onto its own old commits** further down.
  A dirty worktree had left `c0` on `c1`'s commits after a reorder; `land
  --local` then put `c1` on top of `c7`, which sits on `c0`. The check for a
  parent that still has the change's commits only looked at a direct parent
  outside the scope, so `c1` was replayed onto its own older commits and
  conflicted. The long fuzz found it (seed 1025) once scoped restacks changed
  its path. The check now runs right before every replay.
- **Scoped submits had to keep whole GitHub stacks in mind.** The long fuzz
  found three ways a submit of part of the graph went wrong before it was
  right: `--upstack` opened a PR on a base it hadn't pushed; a stack only
  partly in scope got PRs appended on top of stale bases (`#7 must be based on
  c7, not main`); and rebuilding a stack took apart PRs outside the scope.
- **`--park` was silently ignored** when the deps were already in one line. It
  now says so.
- **`sync` said nothing** when a merge unparked a change that has no PR yet. It
  now points at `submit`.

## 5. Proofs (`proofs/`)

Two claims are proven in Lean 4 for layouts of any size, with no `sorry` and
only Lean's standard axioms ([proofs/README.md](proofs/README.md)):

- **Hoisting (`land`) is correct.** For any layout satisfying the invariant,
  and any re-anchoring that follows the rule:
  - the result satisfies the invariant;
  - the change's physical ancestors are exactly its logical ones;
  - every change still reaches trunk, so there are no cycles.
- **`submit` never triggers an implicit merge.** Retargeting to trunk, pushing
  atomically, then retargeting is safe at every intermediate moment. Concrete
  counterexamples show both naive orders aren't. One of them is the real PR #2
  incident.

The proofs are about models, so the exhaustive search (§1) also checks every
hoist it visits against the Lean model: the code's result must be exactly the
model's new layout. On all 8.37 million transitions with up to 4 changes it is,
so the theorems hold of the code there, and of its algorithm beyond.

Formalizing found two more bugs:

- **`submit` could retarget a PR that was still stacked.** I found this while
  stating the protocol's precondition. The pre-push plan stopped at a stack's
  first change without a PR, so a new change linked in under a stacked PR left
  that PR stacked, and GitHub refused the retarget.
- **`land` over-anchored next to parked changes.** The model check found this.
  The code counted a parked change's needs as its branch's own, even though the
  parked change gets some of them from its sum's other member, and let anchors
  land above the change. So `land` with nothing to hoist still moved things and
  unparked a change.

Both are fixed, with regression tests. The fuzz now builds the first shape on
purpose (the mutant above).

## Running it

```bash
cargo test
```

That's the default suite: everything above at the "default" size, about two
minutes. CI runs it on Linux and macOS, and against Debian's git 2.39, which
predates the `git replay` gh-dags uses, so every restack takes the `git rebase`
path there. A release tag also runs it before building.

```bash
cargo test --release -- --ignored
```

That's the long runs, about 15 minutes. `cd proofs && lake build` checks the
proofs. Reproduce one seed with `FUZZ_SEED=<n>`, print its action log with
`FUZZ_LOG=1`, and scale up with `FUZZ_SEEDS=<count>`.

**The Claude skill** (`plugin/skills/gh-dags/`) is checked two ways:

- In `cargo test`: every `gh dags` command and flag it mentions has to exist
  in the CLI, and the plugin's version has to be the crate's.
- With `claude plugin eval`: `plugin/evals/` has cases for stacking two
  changes, resolving a stopped restack, and moving a change to the bottom of
  its stack without merging. Each case
  installs this build as `gh dags` in a fresh home and repository, with no
  GitHub. The runs use your Claude account, so they aren't in `cargo test` or
  CI:

  ```bash
  claude plugin eval ./plugin --scaffold --trust-plugin --allow-tools Bash Write Edit
  ```

  On macOS this needs a git other than `/usr/bin/git`, such as Homebrew's.
  The eval's sandbox can't run that one, which is a shim into Xcode, so each
  case points the run at a script calling the other git directly.

## Limits

- **Bounded.** The exhaustive search covers up to 4 changes; the fuzz goes up
  to about 8. A bug that needs more changes to show could still hide. The
  "re-anchoring needs 4 changes" mutant shows such bugs exist.
- **The fake GitHub is a model.** It's calibrated against real GitHub for every
  rule listed. Merge queues, required checks, and repos that auto-delete head
  branches aren't modeled or tested.
- **Not covered:** other tools changing branches while gh-dags runs (gh-dags
  commands themselves take a lock, and a test runs them in pairs), and zsh
  completion (syntax-checked only). The GitHub fuzz runs without worktrees, so `sync`'s
  handling of them has end-to-end tests only.
- **Proofs remove the size bound only for the two core claims.** See §5.
  Everything else is tested, not proven.
