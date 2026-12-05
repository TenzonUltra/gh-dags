# gh-dags: dependency DAGs on top of GitHub Stacks

`gh dags` is a `gh` extension. You describe your work as a DAG of changes
("login-ui needs auth and theme"). It keeps the branches physically arranged
so GitHub can show them as ordinary **Stacks**, and it keeps the arrangement
up to date as you edit, reorder, and land.

## 1. Constraints we have to live with

| Layer | What it supports |
|---|---|
| git | A commit can have several parents. A *branch* has one tip, and "based on" means one chain of history. |
| GitHub Stacks | Linear chains only. Each PR's base must equal the head of the PR below it. All branches live in one repo. A merge lands a prefix of the stack. The stack API can only create, append, or dissolve ("unstack"), never reorder. |
| Merging | A PR can merge only if every PR below it meets branch protection too. |

So the DAG cannot reach GitHub as-is. It has to be *projected* onto chains,
and the projection should be as faithful, and as stable, as possible.

## 2. Three layers

```
logical DAG        (you author this)       login-ui ← auth, theme
     │
physical layout    (gh-dags maintains)      main ← auth ← theme ← login-ui
     │
GitHub projection  (gh-dags pushes)         stack #41: #12 ← #13 ← #14
```

**Change.** A branch that becomes one PR. Its name is the branch name.

**Deps.** The logical parents of a change, i.e. the edges of the DAG. Trunk
(`main`) is the implicit root, so a change with no deps depends only on trunk.

**Stack.** An ordered chain of changes. Each change is physically based on the
one below it. The bottom change is based on the stack's **base**, which is one of:

| Base | Name | GitHub projection |
|---|---|---|
| `trunk` | stack | A GitHub Stack targeting `main` |
| another change `a` | **spur** | PRs based on `a`'s branch (a Stack if GitHub accepts the base, plain PRs otherwise; see §10) |
| a *sum* `a ⊕ b ⊕ …` | **parked** | Not submitted. Local only. |

A change's **physical parent** is its predecessor in its stack, or else the
stack's base. Its **physical ancestors** are everything reachable by following
physical parents.

### The invariant

> Every dependency of a change is one of its physical ancestors.

This is the only rule. It guarantees that every branch contains everything it
needs, and that every PR's diff (head vs. its base branch) shows only its own
change. Every layout operation is checked against it before anything is
written to disk.

A physical ancestor that is *not* a logical ancestor is a **false dependency**.
It is the price of linearizing. gh-dags tries to keep false dependencies few,
shows them in `view`, and writes the real deps into each PR's description.

## 3. From DAG to layout

**Fan-out (trees) costs nothing.** If `B` and `C` both depend only on `A`, then
`C` becomes a spur on `A`:

```
DAG                 layout                      GitHub
main ─ A ─ B        main ← A ← B                stack: A ← B
         └ C               └── C  (spur on A)   C's PR targets A's branch
```

`B` and `C` are reviewed and landed independently. Nothing is falsely ordered.

**Fan-in has to pick one of two strategies.** `C` needs both `A` and `B`, which are
independent of each other. One branch cannot have two bases, so either:

1. **Linearize (default).** Stack one side on the other, `main ← A ← B ← C`.
   This gives `B` a false dependency on `A`, but everything is a normal GitHub
   Stack, and `land B` (§4) can reorder later.
2. **Park (`--park`).** Base `C` on a *sum*: a synthetic local merge commit of
   `A` and `B`. This is the "direct sum of two independent things", made
   concrete. `A` and `B` stay in separate stacks and are reviewed in parallel.
   You develop `C` with both present. `C` isn't submitted while parked. Once
   all but one of its sum members has landed, `sync` unparks it onto the
   remaining one automatically. If `A` and `B` conflict textually, the sum
   can't be built, which tells you they aren't really independent. A restack
   then holds `C` back (with what's on it), names the conflicting files, and
   suggests stacking `B` on `A` to resolve the conflict once. `submit` and
   `sync` carry on without it, since it isn't submitted, and `submit` says
   which changes it keeps local.

The sum commit is built without touching the worktree:
`git merge-tree --write-tree A B` followed by `git commit-tree -p A -p B`. Its
author, committer, and date are fixed, so identical tips always produce the
identical commit. That means no caching and no churn.

**Choosing which side moves when linearizing.** Take deps `x` and `y` that are
not on one path, with lowest common physical ancestor `c`. Let `X` and `Y` be
the first nodes after `c` on the way to `x` and `y`. There are two minimal
moves: re-parent `Y` onto `x`, or re-parent `X` onto `y`. Each one is a single
parent-pointer change, and each one only *adds* ancestors, so the invariant
still holds. We pick the move that creates fewer false dependencies (size of
the moved subtree × length of the segment it lands on). Ties go to moving the
newer work on top. You can override this with `move`.

### Stability

A reorder rewrites every branch above the moved point. That means
force-pushes, CI reruns, and possibly stale approvals. So **the layout is
persistent state, not a function recomputed from the DAG.** It changes only
through explicit operations:

| Operation | Layout effect |
|---|---|
| `new X --on D…` | Append to a stack if the deepest dep is a stack top. Otherwise start a spur. For fan-in, linearize or park. |
| `link X D` | Record the edge. If `D` isn't already below `X`, re-parent minimally, as above. |
| `unlink X D` | Record only. The layout stays put, and `D` becomes a false dependency. |
| `move X --onto T` | Re-parent `X`'s subtree onto `T`. Rejected if it would break the invariant. |
| `land X` | Hoist `X` and its logical ancestors to the bottom of `X`'s stack, keeping their relative order (see §4). |
| merged upstream | Remove the change. Its children re-root onto its parent, and sums shrink (possibly unparking). |

After each operation one normalization runs. A spur hanging off the top of a
stack, when it's the only one hanging there, is folded into that stack. This
is the same physical layout with one fewer GitHub stack.

## 4. `land X`

GitHub merges only a prefix of *one* stack. So `land X` works on `X`'s whole
root path, which can run through spurs:

1. Let `path` be the chain from trunk to `X`. Let
   `required = {X} ∪ (logical ancestors of X)`.
2. The path becomes a single trunk stack: `required` (in current order), then
   the rest of the path (in current order), then whatever sat above `X`. Every
   non-required node only gains ancestors. Every required node only loses
   non-ancestors. So the invariant holds.
3. Whatever a stack had beyond the path stays attached to the path node it sat
   on. Spurs anchored on a moved node are re-anchored onto the highest node they
   actually need, so they don't lose a dependency.
4. If the layout changed: restack, push, and rebuild the GitHub stack. Then
   stop, because CI has to run on the new heads. Re-running `land X` is
   idempotent. Once nothing needs to move, it marks the prefix's PRs ready for
   review (GitHub won't merge drafts) and merges the prefix through GitHub's
   stack-merge endpoint. Then it runs `sync`.

This covers two spur cases. If `theme` was linearized onto `auth` only for
ordering, it moves down to trunk and doesn't wait for `auth`. If a spur's
change really needs its anchor, it joins the anchor's stack, and the anchor's
other children become the spur. Nothing moves physically in that case, but the
GitHub stack has to change.

## 5. Restack engine

Each change records its **fork point**: the commit of its physical parent at
the last successful restack. Restacking change `v` onto parent tip `P` is

```
git replay --ref-action=print --onto P  fork(v)..v     # fast path: no checkout
git rebase --onto P fork(v) v                         # slow path: on conflict
```

The fork point is what makes this correct under amends, squash merges, and
re-roots. The replay moves exactly `v`'s own commits, whatever happened to the
parent.

- Changes are processed in physical topological order: bases first, then
  bottom to top. A stack bottom on `trunk` uses `<remote>/<trunk>` when it
  exists, so PR diffs match GitHub.
- **Fast path:** `git replay` computes new commits in memory. Ref updates are
  applied with `git update-ref --stdin`, with old-value checks. The worktree
  isn't touched, except that a checked-out current branch is re-synced at the
  end, and that requires a clean tree.
- **Slow path:** on a conflict we fall back to a real `git rebase` for that one
  branch. A journal (`restack.json`) records the queue and every branch's
  original tip. `restack --continue` resumes. `restack --abort` restores every
  ref, and when a layout command (or `land`'s reordering) started the
  restack, the layout from before it too.
- **Interrupts.** The rebase picks on a detached HEAD at the change's tip, and
  the branch moves (with an old-value check) only once it's done, so a rebase
  stopped part-way never has a branch checked out to commit onto. The journal
  also records each worktree stepped off its branch while the branch moves.
  Wherever gh-dags stops, `--continue` finishes the move or starts that change
  over, and `--abort` puts every branch and worktree back. `--continue` refuses
  a stopped rebase that has a branch checked out other than its own change's.
- **Stale commits further down.** Right before replaying a change, the
  restack checks that its new parent doesn't already have the change's own
  commits (the same ones, or copies). That happens when something under the
  parent wasn't restacked since the layout changed: a dirty worktree held it
  back, or it's outside the scope. Then the change waits, with what's on it,
  and says so. Replaying would drop its commits or conflict with them.
- **Borrowed worktrees.** A change not checked out anywhere is rebased in the
  worktree the restack started in. When that worktree had another branch, a
  conflict says so and names it: `--continue` and `--abort` check it out
  there again.
- **Layout commands restack only what they moved.** `new`, `track`, `link`,
  `unlink`, `move`, and `land --local` restack the changes whose parent they
  changed, and what's stacked on those. Other stacks stay where they are, even
  behind trunk; `sync` and `restack --all` catch them up. `--no-restack`
  records the layout change and moves nothing.
- **`restack` acts on a line** (#54, #55): by default the current change's,
  meaning what it sits on, the change, and what's stacked on it. `--upstack`
  and `--downstack` take half of that, `--all` takes every change, and on a
  branch that isn't a change (the trunk) it's every change too, said out loud.
  A line doesn't catch up to a newer trunk unless `--trunk`: a change on trunk
  whose commits start on some trunk commit stays there. One that sits on
  something else (after a `move` onto trunk that wasn't restacked yet) still
  goes onto trunk. `--all` catches up unless `--no-trunk`.
- **Other worktrees.** A change checked out in another worktree is rewritten
  there. On the fast path that worktree steps off the branch, the ref moves,
  and it steps back on, so its files follow. On a conflict, `git rebase` runs
  in that worktree and the journal records which one, so `--continue` and
  `--abort` work from any worktree. A worktree with uncommitted changes (or a
  git operation in progress) holds back only its own change and what's
  stacked on it: those are skipped and named, and the rest restacks. `submit`,
  `sync` and `land` need every change they push in place, so they stop there.

## 6. GitHub projection

**Local changes** (#53). `gh dags local <change>` marks work in progress: it
gets no PR and is never pushed, and neither is anything stacked on it (its PR
would need that branch as its base), like a parked change. It still restacks
with its line, but when it can't (a dirty worktree), nothing that pushes
waits for it. `land` refuses a change that needs a local one, and a change
with a PR can't be marked local until the PR is closed, so nothing is left
behind on GitHub.

**What `submit` covers** (#53, #55). By default the current change's line,
with `--downstack` the change and what it sits on, with `--all` everything.
What the changes sit on always comes along, since a PR needs its base on
GitHub. It restacks only that, without catching up to trunk, and only that
can stop it. GitHub stacks get planned only when their whole layout stack is
in scope; one only partly in scope stays as it is on GitHub, its other PRs
untouched. If a PR in scope has to move to another base, its GitHub stack has
to be rebuilt, and when that stack also holds PRs outside the scope, `submit`
stops and says to submit them together rather than take them apart.

`submit` skips parked stacks. The order of its steps matters, because of one
GitHub rule: **a PR is marked merged the moment its base branch contains its
head.** Push a reordered stack (`a b` → `b a`) while #b still targets `a`, and
the new `a` contains `b`, so GitHub "merges" #b into `a`. That PR is then gone
for good. We hit this on real GitHub. Trunk never contains unmerged work, so
it's always a safe temporary base:

1. **Plan the stacks.** For each layout stack, compare the open PRs of its
   remote stack with the desired order. If they're equal, keep it. If the
   remote is a prefix, append to it. Otherwise it has to be rebuilt. Only real
   reorders (`land`, `move`, `link`) take this expensive path.
2. **Free the PRs that move.** A stacked PR's base can't change, so unstack the
   stacks being rebuilt *and* any stack holding a PR whose base changes. Then
   retarget every such PR to trunk.
3. **Push** every branch in one `git push --atomic`, with a per-branch
   `--force-with-lease=<branch>:<last pushed sha>`. A remote tip that the
   local branch already contains is pushed over as is. A branch that's on the
   remote but that gh-dags never pushed (someone else's) is refused unless
   named in `--take-over`, which leases on its current tip and adopts its open
   PR.
4. **PRs.** Open any that are missing, with base = physical parent branch, draft
   by default, and title from the first commit. A change with no commits gets
   no PR, since GitHub refuses one. Then give the moved PRs their real bases.
   Each head is now strictly ahead of its base.
5. **Stacks.** Create or append.
6. **Annotations.** Each PR body gets a managed block between markers that
   gh-dags owns. The rest of the body is left alone.

PRs whose base doesn't change are safe throughout, since their new tip is
their parent's new tip plus their own commits.

   ```md
   <!-- gh-dags:start -->
   **Depends on** #12, #13 · stacked on #13 · *#13 is ordering-only (independent)*
   <!-- gh-dags:meta {"v":1,"change":"login-ui","deps":["auth","theme"]} -->
   <!-- gh-dags:end -->
   ```

   This puts the DAG in front of reviewers, who would otherwise see only the
   stack map. The `meta` line also lets `gh dags import` rebuild the DAG on
   another machine: deps come from the meta lines, each change's parent from
   its PR's base, and the grouping into stacks from GitHub's stacks.

All API calls go through `gh api`, so auth, hosts (GHES), and `{owner}/{repo}`
resolution come from `gh` itself.

## 7. Sync protocol

`sync` does the following:

1. Runs `git fetch --prune`.
2. Reads PR and stack state.
3. Removes the changes that **landed**: their PR's merge commit is reachable
   from the remote trunk. It doesn't look at the PR's base, because a stack
   merge leaves the upper PRs based on the branch below them (§10). A PR merged
   anywhere else, usually an implicit merge, is forgotten so the change gets a
   new one.
4. Restacks.
5. Pushes and updates PRs and stacks. It never opens new PRs; it says when an
   unparked change needs `submit`.
6. With `--delete-merged` (or `gh-dags.deleteMerged` in git config), deletes
   the branches of landed changes, here and on the remote.

Like `submit`, `sync` acts on the current change's line by default (#55),
`--downstack` and `--all` as there. Steps 1 to 3 cover everything, since they
change only gh-dags' records, and so does fixing the annotations of PRs whose
deps a merge removed (only PR text). Taking GitHub's rewrites, restacking
(here onto the new trunk: that's what `sync` is for) and pushing cover the
scope. A branch in another line that changed on GitHub is named and left for
that line's sync. A landed branch that a PR in another line is still based on
stays on the remote until that line's sync retargets the PR. `land` brings the
landed change's line up to date the same way.

Deleting is last because deleting a PR's base branch closes that PR (§10), so
every PR based on a landed branch has to be retargeted first. Then a branch
goes only if nothing that didn't land goes with it:

- **Here**, when its tip is (an ancestor of) the head its PR merged at, and no
  worktree has it checked out.
- **On the remote**, when its tip is (an ancestor of) that head, and no open
  PR is based on it, including PRs gh-dags doesn't manage. The push leases on
  the tip it saw.

Otherwise it's kept, and `sync` says why. gh-dags remembers each landed branch
with its merged head (`landed` in the state) until the branch is gone, so a
later `--delete-merged` deletes it once it's no longer checked out or based
on, and a sync that stopped early still gets to it. A branch kept for commits
that didn't land is reported once, then left alone.

When the bottom of a stack merges, GitHub's automatic rebase can **rewrite
remote branches**. For each change we track `pushed` (the last sha we pushed):

| local vs `pushed` | remote vs `pushed` | Action |
|---|---|---|
| same | same | Nothing. |
| changed | same | Normal case. Push. |
| same | changed | Remote moved (GitHub rebase or a collaborator). Adopt the remote tip and recompute the fork point. |
| changed | changed | Compare what each side holds (below). |

When both sides changed, `sync` compares the commits, not just the hashes:

- **Local contains the remote tip** (you built on GitHub's version): record the
  remote as pushed, and push yours over it.
- **The same commits** (equal patch-ids and messages) on different bases: take
  GitHub's.
- **GitHub only moved what was pushed** (its rebase after a merge, so its
  commits are the pushed tip's top commits on a new base): keep yours, restack
  it, and push it.
- **Otherwise** each side has something the other lacks. Stop, and say how
  many commits are on each side, and how to put yours on GitHub's.

When `sync` takes GitHub's version, the change's fork moves to where its own
commits start there: on the parent's tip here if GitHub's version sits on it,
otherwise below as many commits as the change has here, provided they're the
same patches. A merge base with the parent would be wrong when the parent
changed here and GitHub hasn't seen it (an amend not pushed yet): it reaches
back past the merged PR and the parent's old commits, and the next restack
replays them onto their replacements (#50).

Adopting a tip, and fast-forwarding the local trunk, happen in whichever
worktree has that branch checked out, the same way restack moves it (§5). A
worktree with uncommitted changes keeps its branch: an adoption then stops
`sync` before it restacks, and the trunk just isn't fast-forwarded, since
restacks build on the remote trunk anyway.

## 8. UX

```
$ gh dags
main
├─ auth             #12  approved
│  ├─ theme         #13  review    ⚠ ordered after auth (independent)
│  │  └─ login-ui   #14  draft     ← auth, theme
│  └─ auth-tests    #15  review    spur
└─ docs             #16  draft
   ⊕ search         local          parked on docs ⊕ theme
```

This is the physical layout rendered as a tree from trunk outward. A
continuation in the same stack is the first child, and spurs branch off. Each
line shows the logical deps when they say more than the parent does, false
dependencies are flagged, and parked changes are marked `⊕`. A change checked
out in another worktree shows `in <path>`, with `(uncommitted)` when that
worktree is dirty. `needs restack` marks a change whose parent moved under it,
and `behind origin/<trunk>` one that only trunk has moved past. `--json` gives
the full state for scripts, with each change's `head` (branch tip),
`needs_restack` (a restack of its line would move it, counting what's below it),
`after` (the change it's only ordered after), and `worktree` and `dirty`.

`view` runs often, so this costs little: every tip comes from one
`for-each-ref`, a fork point equal to its parent's tip settles a change
without an ancestry check, and other worktrees are looked at only when the
repository has any, with their `git status` calls run in parallel.

| Command | What it does |
|---|---|
| `init [--trunk main] [--remote origin]` | Start tracking in this repo. Enables `rerere`. |
| `new <name> [--on a,b] [--park] [-m msg]` | Create and check out a change. Defaults to `--on <current branch>`. |
| `track <branch> [--on a,b]` / `untrack <change>` | Adopt an existing branch, or forget one. Without `--on`, the deps are the newest tracked changes in its history, one at its own tip included. If several share a commit the layout doesn't order, it asks for `--on`. |
| `link <change> <dep>…` / `unlink …` | Edit DAG edges. |
| `move <change> --onto <target>` | Manual layout control. Validated against the invariant. |
| `view` (default) | Tree view, as above. |
| `restack [<change>] [--upstack\|--downstack] [--no-trunk]` | Rebase every change onto its physical parent, or only a change's subtree (`--upstack`) or ancestors (`--downstack`). `--no-trunk` leaves trunk-based changes in place. A scoped restack holds back a change whose parent outside the scope still holds the change's own commits (it wasn't restacked after a layout change). A trunk-based change is never moved onto a trunk tip older than where it sits (a stale `origin/<trunk>`); it's held back with a hint to fetch. Also `--continue` / `--abort`. |
| `up/down [n]`, `top`, `bottom`, `trunk`, `switch [<change>]` | Navigation (see below). |
| `completion <shell>` | Tab-completion hook (see below). |
| `submit [--ready]` | Push, create or update PRs, update stacks and annotations. |
| `sync` | Absorb merges, restack, update GitHub. |
| `land <change>` | Hoist, then merge the prefix when it's ready. |
| `import [<pr>…] [--all]` / `checkout <pr>` | Rebuild a submitted DAG from its PRs, e.g. on a fresh clone. |

**Navigation** follows the physical forest, not just one stack:

- `up` takes the stack successor. At a fork it names the spurs it passed. With
  no successor and several spurs, it stops and lists them.
- `down` follows the physical parent, so it crosses from a spur into its
  anchor. A parked change is ambiguous, because it sits on a sum.
- `top` and `bottom` stay within the current stack, which is the unit GitHub
  shows.
- `switch` with no name numbers the tree's rows and reads a choice.
- `new --worktree <path>` checks the new change out in a new worktree and
  leaves this one where it is; if `git worktree add` fails, the branch goes
  too.
- A change checked out in another worktree isn't switched to here; the
  command says where it is. With `--print-path` it prints that worktree's
  path instead (or this one's, after switching), for
  `cd "$(gh dags up --print-path)"`.

**Completion.** `gh` registers extensions with no completion hook, so
`gh dags completion <shell>` prints a snippet that takes over when the second
word is `dags`. It calls the hidden `gh dags __complete <words…>`, which
answers from local state only (about 50 ms through `gh`). gh's fish script
erases every `gh` rule when it loads, so for fish the snippet ships *with*
gh's script, as fish's `gh.fish`.

Every mutating command prints a one-line layout diff when the layout moves, so
nothing is reordered silently. For example: `layout: theme now sits on auth
(ordering only)`.

## 9. Storage and architecture

State lives in `<git-common-dir>/gh-dags/state.json`, so it isn't committed
and is shared across worktrees. It is written atomically (temp file plus
rename). `restack.json` is the in-progress journal.

Every command but `view` reads the state and writes it back, so commands run
one at a time. Each takes an OS file lock on `gh-dags/lock`, which the OS
releases if the process dies, and writes what it is into the file. Another
command, from any worktree, waits up to 30 seconds (`GH_DAGS_LOCK_WAIT`) and
says what it's waiting for, then gives up.

```
src/
  model.rs     State, Change, Stack, Base; graph queries and validate()
  layout.rs    the operations in §3/§4 (pure; every op ends in validate())
  git.rs       thin wrapper over the git CLI
  restack.rs   engine and journal (§5)
  github.rs    `gh api` client
  submit.rs    submit / sync / land (§6–7); the stack planner is pure
  render.rs    tree view
  cli.rs       clap commands
tests/
  cli.rs       end-to-end: the binary against throwaway repos
  fake-gh/gh   a stand-in `gh` (PRs and stacks in a JSON file)
```

Dependencies: `clap`, `serde`/`serde_json`, `anyhow`, and `tempfile` for tests.
How the code is verified (exhaustive checking of the layout, model-based
fuzzing of restack and of the GitHub flow, and mutation testing of both) is in
[VERIFICATION.md](VERIFICATION.md).

## 10. GitHub facts we rely on

Checked against real GitHub (Oct 2026, a private sandbox repo, default API
version):

- **A stack's base can be another stacked PR's head branch.** So spurs show up
  as real Stacks. When the anchor merges, `sync` dissolves the spur's stack,
  retargets its bottom PR to trunk, and recreates it.
- **A stacked PR's base can't be changed** ("Cannot change the base branch
  because the pull request is part of a stack"). Unstack first.
- **A stack needs at least two PRs** (from the `gh stack` source). A one-change
  stack stays a plain PR.
- **A closed PR stays in its stack, and a PR added to a stack must be based on
  the head of its last PR**, closed or not (found in real use, Nov 2026). So a
  stack whose top was closed can't grow; `submit` rebuilds it instead.
- **Implicit merges.** A PR whose base comes to contain its head is marked
  merged. This drives the order of steps in §6. `sync` forgets a PR that was
  marked merged into a non-trunk branch, so the next `submit` opens a new one.
- **Stack numbers share the issue/PR number sequence.**
- **`PUT /pulls/{n}/merge-async`** (used by `gh stack merge`, not in the public
  docs) merges the stack up to `n` with the given `merge_method`. It refuses
  drafts with HTTP 400 and `{"status":"failed","details":{"message":…}}`, so
  `land` marks the PRs it merges ready for review first. That needs GraphQL,
  because REST can't un-draft a PR.
- **Deleting a branch closes the open PRs based on it**, even after its own PR
  merged, whether through `git push --delete` or the REST API (checked Nov
  2026). So `sync` retargets them before it deletes (§7).
- **GitHub takes the `pull.stacked` push option** on a force push (checked
  Dec 2026); `gh stack` sends it so a rebase that leaves a PR's diff unchanged
  keeps its approvals. gh-dags pushes every branch in one `--atomic` push and
  adds the option when the push rewrites a branch. A server that refuses push
  options refuses the whole push, so it's sent again without. Whether
  approvals survive isn't checked yet: that needs a second account.
- **A merged PR keeps the head it merged at** (`headRefOid`), even after more
  pushes to the branch or its deletion. That's how `--delete-merged` tells
  what landed.
- **After a merge, GitHub rebases the rest of the stack.** It force-pushes the
  remaining branches and retargets the next PR to trunk
  (`AutomaticBaseChangeSucceededEvent`). `sync` adopts those rewrites (§7). The
  stack keeps its number, with the merged PRs still listed at the bottom.
  Stacks based on a merged branch (spurs) are *not* rebased; `sync` does that.
- **Merging several PRs at once** (a stack prefix) squashes each into trunk in
  order. The upper PRs end `MERGED` but **still based on the PR below them**,
  not on trunk. So "landed" has to be judged by the merge commit, not the base.
  The fuzz found this bug, and a real two-PR merge confirmed the behavior.

Still open:

1. Merge queues and required checks. The sandbox has neither, so the
   `enqueued` and `pending` paths of `land` haven't run for real.
2. Repos with "automatically delete head branches" on. GitHub may then retarget
   spur PRs itself. `sync` should cope, but it's untested.
3. Command name. The repo `gh-dags` installs as `gh dags`. Naming the repo
   `gh-dag` would give `gh dag`.

## 11. Milestones

1. **Local core.** Model, layout ops, restack (replay and rebase,
   continue/abort), `init/new/track/link/unlink/move/view/restack`, park.
2. **GitHub.** `submit`, `sync`, annotations, `land`.
3. **Done since.** Navigation (`up/down/top/bottom/switch`), tab completion,
   `import` / `checkout <pr>` (rebuild a DAG from its PRs), and worktree
   support (#1).
4. **Next.** An interactive layout editor, and `plan` (dry-run reorders with
   `git merge-tree` conflict prediction).
