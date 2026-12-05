//! The GitHub projection (DESIGN.md §6–7): `submit` pushes branches and
//! makes PRs and stacks match the layout, `sync` absorbs what happened on
//! GitHub, and `land` hoists a change and merges it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::json;

use crate::git::Git;
use crate::github::{Gh, MergeStatus, PrInfo, RemoteStack, status_of};
use crate::layout;
use crate::model::{Base, State};
use crate::render::Style;
use crate::restack::{self, Outcome};
use crate::store::Repo;
use crate::worktree;

const START: &str = "<!-- gh-dags:start -->";
const END: &str = "<!-- gh-dags:end -->";

pub struct Opts {
    /// Open new PRs ready for review instead of as drafts.
    pub ready: bool,
    /// Create PRs for changes that don't have one (sync only updates).
    pub create: bool,
    /// Push these over the remote whatever's there (leased on its tip).
    pub take_over: Vec<String>,
    /// Only these changes (a line, or half of one), lazily: no catching up to
    /// trunk, and nothing outside can block. Every change when `None`.
    pub scope: Option<BTreeSet<String>>,
    /// The layout before the command reordered it (`land`), which a stopped
    /// restack's `--abort` puts back.
    pub layout_before: Option<State>,
}

/// A scope for pushing: what its changes sit on comes along, since a PR
/// needs its base on GitHub.
pub fn with_bases(st: &State, scope: Option<BTreeSet<String>>) -> Option<BTreeSet<String>> {
    scope.map(|only| {
        let mut all = only.clone();
        for c in &only {
            all.extend(st.phys_ancestors(c));
        }
        all
    })
}

impl Opts {
    fn covers(&self, name: &str) -> bool {
        self.scope.as_ref().is_none_or(|s| s.contains(name))
    }
}

/// What one layout stack should look like on GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Desired {
    /// Index into `State::stacks`.
    pub stack: usize,
    pub base: String,
    pub prs: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Keep(u64),
    Append(u64, Vec<u64>),
    Create(Vec<u64>),
    /// Fewer than two PRs: GitHub stacks need at least two.
    Plain,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Plan {
    /// Remote stacks to dissolve first (their bases can't change while stacked).
    pub unstack: BTreeSet<u64>,
    pub actions: Vec<(usize, Action)>,
}

/// Decide, per layout stack, whether its GitHub stack can stay, only needs
/// appending (cheap), or has to be rebuilt (unstack, retarget, create).
pub fn plan_stacks(desired: &[Desired], remote: &[RemoteStack]) -> Plan {
    let mut owner: BTreeMap<u64, &RemoteStack> = BTreeMap::new();
    for r in remote {
        for (n, open) in &r.prs {
            if *open {
                owner.insert(*n, r);
            }
        }
    }
    let mut plan = Plan::default();
    for d in desired {
        let touching: BTreeMap<u64, &RemoteStack> = d
            .prs
            .iter()
            .filter_map(|n| owner.get(n).map(|r| (r.number, *r)))
            .collect();
        if touching.len() == 1 {
            let r = touching.values().next().unwrap();
            let open: Vec<u64> = r.prs.iter().filter(|(_, o)| *o).map(|(n, _)| *n).collect();
            // GitHub chains what's added onto the stack's last PR, even a
            // closed one, so a stack with a closed top can't grow.
            let top_open = r.prs.last().is_some_and(|(_, o)| *o);
            if r.base == d.base && d.prs.starts_with(&open) {
                if open.len() == d.prs.len() {
                    plan.actions.push((d.stack, Action::Keep(r.number)));
                    continue;
                }
                if top_open {
                    let more = d.prs[open.len()..].to_vec();
                    plan.actions.push((d.stack, Action::Append(r.number, more)));
                    continue;
                }
            }
        }
        plan.unstack.extend(touching.keys());
        let action = if d.prs.len() >= 2 {
            Action::Create(d.prs.clone())
        } else {
            Action::Plain
        };
        plan.actions.push((d.stack, action));
    }
    plan
}

/// The block gh-dags owns in each PR body: the real dependencies, which the
/// stack map alone can't show, plus machine-readable metadata.
pub fn annotation(st: &State, name: &str) -> String {
    let refer = |c: &str| match st.changes.get(c).and_then(|c| c.pr) {
        Some(n) => format!("#{n} (`{c}`)"),
        None => format!("`{c}`"),
    };
    let change = &st.changes[name];
    let mut text = if change.deps.is_empty() {
        format!("Depends only on `{}`.", st.trunk)
    } else {
        let deps: Vec<String> = change.deps.iter().map(|d| refer(d)).collect();
        format!("Depends on {}.", deps.join(", "))
    };
    if let Some(p) = st.ordering_only_parent(name) {
        text.push_str(&format!(
            " Stacked on {} for ordering only: it doesn't need that change.",
            refer(&p)
        ));
    }
    let meta = json!({"v": 1, "change": name, "deps": change.deps});
    format!("{START}\n---\n**gh-dags** · {text}\n<!-- gh-dags:meta {meta} -->\n{END}")
}

/// The machine-readable line in gh-dags' block: which change a PR is, and
/// what it depends on.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Meta {
    pub v: u32,
    pub change: String,
    #[serde(default)]
    pub deps: BTreeSet<String>,
}

/// Read the metadata back out of a PR body. `None` if the PR wasn't made by
/// gh-dags, or by a version whose format this one doesn't know.
pub fn parse_meta(body: &str) -> Option<Meta> {
    let s = body.find(START)?;
    let e = s + body[s..].find(END)?;
    let line = body[s..e].lines().find_map(|l| {
        l.trim()
            .strip_prefix("<!-- gh-dags:meta ")?
            .strip_suffix(" -->")
    })?;
    let meta: Meta = serde_json::from_str(line).ok()?;
    (meta.v == 1).then_some(meta)
}

/// Replace gh-dags' block in a PR body, or append it. The rest of the body
/// is left alone.
pub fn upsert_block(body: &str, block: &str) -> String {
    if let (Some(s), Some(e)) = (body.find(START), body.find(END))
        && s < e
    {
        return format!("{}{block}{}", &body[..s], &body[e + END.len()..]);
    }
    let body = body.trim_end();
    if body.is_empty() {
        block.to_string()
    } else {
        format!("{body}\n\n{block}")
    }
}

fn base_branch(st: &State, name: &str) -> String {
    match st.parent(name) {
        Some(Base::Change(p)) => p,
        _ => st.trunk.clone(),
    }
}

/// Each submittable layout stack, as the run of its changes that have PRs.
/// What each layout stack in `scope` should look like on GitHub (every stack
/// when `None`). A stack only partly in scope stays as it is there: the rest
/// of it isn't being pushed.
fn desired_stacks(st: &State, scope: &Option<BTreeSet<String>>) -> Vec<Desired> {
    let mut out = Vec::new();
    for (si, s) in st.stacks.iter().enumerate() {
        if st.stays_local(&s.changes[0]) {
            continue;
        }
        if let Some(only) = scope
            && !s.changes.iter().all(|c| only.contains(c))
        {
            continue;
        }
        let prs: Vec<u64> = s.changes.iter().map_while(|c| st.changes[c].pr).collect();
        if !prs.is_empty() {
            out.push(Desired {
                stack: si,
                base: base_branch(st, &s.changes[0]),
                prs,
            });
        }
    }
    out
}

/// Print what a restack moved, and fail if it had to leave changes behind
/// that get PRs: `what` needs every one of those in place.
fn restacked(r: restack::Report, st: &State, what: &str) -> Result<()> {
    if !r.moved.is_empty() {
        println!("restacked {}", r.moved.join(", "));
    }
    // Parked and local changes stay off GitHub, so one left behind doesn't
    // stop `what`.
    let (parked, blocked): (Vec<_>, Vec<_>) =
        r.blocked.iter().partition(|b| st.stays_local(&b.change));
    for b in parked {
        println!("{}", b.describe());
    }
    if !blocked.is_empty() {
        let lines: Vec<String> = blocked.iter().map(|b| b.describe()).collect();
        bail!(
            "{}\n{what} needs every change restacked; run it again once they're clean",
            lines.join("\n")
        );
    }
    Ok(())
}

/// Parked changes don't get PRs. Say so, rather than skip them silently.
fn say_what_stays_local(st: &State, opts: &Opts) -> Result<()> {
    // Each parked change under the sum nearest below it.
    let mut groups: Vec<(Vec<String>, Vec<String>)> = Vec::new();
    for name in st.topo_order()?.into_iter().filter(|n| opts.covers(n)) {
        let mut at = name.clone();
        let ms = loop {
            match st.parent(&at) {
                Some(Base::Change(p)) => at = p,
                Some(Base::Sum(ms)) => break ms,
                _ => break Vec::new(),
            }
        };
        if ms.is_empty() {
            continue;
        }
        match groups.iter_mut().find(|(sum, _)| *sum == ms) {
            Some((_, kept)) => kept.push(name),
            None => groups.push((ms, vec![name])),
        }
    }
    // Marked local, or stacked on one that is.
    let local: Vec<String> = st
        .topo_order()?
        .into_iter()
        .filter(|n| opts.covers(n) && !st.is_parked(n) && st.stays_local(n))
        .collect();
    if !local.is_empty() {
        println!(
            "kept {} local (`gh dags local <change> --off` lets a change get its PR)",
            local.join(", ")
        );
    }
    for (ms, kept) in groups {
        let names = kept
            .iter()
            .map(|c| c.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let (pronoun, get, them) = if kept.len() == 1 {
            ("it's", "gets a PR", "it")
        } else {
            ("they're", "get PRs", "them")
        };
        println!(
            "kept {names} local: {pronoun} parked on {}, and {get} once all but one of those \
             have landed (`gh dags move` stacks {them} sooner)",
            ms.join(" ⊕ ")
        );
    }
    Ok(())
}

fn ensure_restacked(repo: &Repo, st: &mut State, opts: &Opts) -> Result<()> {
    // A line catches up to trunk only through `sync`; everything does.
    let scope = restack::Scope {
        only: opts.scope.clone(),
        no_trunk: opts.scope.is_some(),
        layout_before: opts.layout_before.clone(),
    };
    if restack::needs_restack(&repo.git, st, &scope, true)? {
        match restack::start(repo, st, &scope)? {
            Outcome::Done(r) => restacked(r, st, "submit")?,
            Outcome::Conflict {
                change,
                worktree,
                borrowed,
            } => bail!(
                "restack stopped on a conflict in {}; resolve it and run \
                 `gh dags restack --continue`, then submit again",
                restack::conflict_place(&change, &worktree, &borrowed)
            ),
        }
    }
    Ok(())
}

pub fn submit(repo: &Repo, st: &mut State, gh: &Gh, opts: Opts, style: &Style) -> Result<()> {
    let git = &repo.git;
    ensure_restacked(repo, st, &opts)?;
    if opts.create {
        say_what_stays_local(st, &opts)?;
    }
    let order: Vec<String> = st
        .topo_order()?
        .into_iter()
        .filter(|c| !st.stays_local(c) && opts.covers(c))
        .collect();
    if order.is_empty() {
        println!("nothing to submit");
        return Ok(());
    }

    // Order matters here. GitHub marks a PR as merged the moment its base
    // branch contains its head, so pushing a reordered stack while PRs still
    // have their old bases "merges" them into each other. Trunk never
    // contains unmerged work, so every PR whose base changes goes to trunk
    // first, and only gets its real base after the push.

    // 1. What needs pushing, leased on what we last pushed.
    let remote_tips = git.remote_tips(&st.remote, &order)?;
    let mut leases = Vec::new();
    let mut stale = Vec::new();
    let mut foreign = Vec::new();
    for name in &order {
        let local = git.branch_tip(name)?;
        let remote = remote_tips.get(name);
        if remote == Some(&local) {
            st.change_mut(name)?.pushed = Some(local);
            continue;
        }
        let pushed = st.changes[name].pushed.as_ref();
        let lease = (name.clone(), remote.cloned().unwrap_or_default());
        if opts.take_over.contains(name) {
            leases.push(lease);
            continue;
        }
        // A remote tip that local already contains is safe to push over.
        match (remote, pushed) {
            (Some(r), Some(p)) if r != p && !git.is_ancestor(r, &local) => stale.push(name.clone()),
            (Some(r), None) if !git.is_ancestor(r, &local) => foreign.push(name.clone()),
            _ => leases.push(lease),
        }
    }
    if !foreign.is_empty() {
        let one = foreign.len() == 1;
        bail!(
            "{} {} already on {}, and gh-dags never pushed {}, so it won't overwrite what's \
             there. To replace {} with yours (and take over {} open PR), run \
             `gh dags submit --take-over {}`",
            foreign.join(", "),
            if one { "is" } else { "are" },
            st.remote,
            if one { "it" } else { "them" },
            if one { "it" } else { "them" },
            if one { "its" } else { "each one's" },
            foreign.join(","),
        );
    }
    if !stale.is_empty() {
        bail!(
            "{} changed on the remote since gh-dags last pushed (a GitHub rebase or someone \
             else's push); run `gh dags sync` to take those changes first",
            stale.join(", ")
        );
    }

    // 2. The PRs that exist: recorded ones still open, or one already open
    //    for the branch.
    let known: Vec<u64> = order.iter().filter_map(|n| st.changes[n].pr).collect();
    let mut info: BTreeMap<u64, PrInfo> = gh.prs(&known)?;
    for name in &order {
        if let Some(n) = st.changes[name].pr {
            match info.get(&n).map(|p| p.state.as_str()) {
                Some("OPEN") => continue,
                Some("MERGED") => bail!("#{n} ({name}) has merged; run `gh dags sync` first"),
                _ => st.change_mut(name)?.pr = None,
            }
        }
        if let Some(n) = gh.open_pr_for(name)? {
            st.change_mut(name)?.pr = Some(n);
            info.extend(gh.prs(&[n])?);
        }
    }

    // 3. Free every PR whose base changes: out of its stack, onto trunk.
    //    A stacked PR's base can't change, so any stack holding one is
    //    dissolved, whatever the plan says (the plan only sees each layout
    //    stack up to its first change without a PR).
    let mut moving = Vec::new();
    for name in &order {
        let Some(pr) = st.changes[name].pr.and_then(|n| info.get(&n)) else {
            continue;
        };
        let base = base_branch(st, name);
        if pr.base != base {
            moving.push((name.clone(), pr.number, pr.base.clone(), base));
        }
    }
    let remote = gh.stacks()?;
    let mut unstack = plan_stacks(&desired_stacks(st, &opts.scope), &remote).unstack;
    for (name, n, _, base) in &moving {
        if let Some(r) = remote.iter().find(|r| r.prs.contains(&(*n, true))) {
            // Rebuilding it would take PRs this submit leaves alone.
            let left_out: Vec<String> = st
                .changes
                .iter()
                .filter(|(c, ch)| {
                    !opts.covers(c) && ch.pr.is_some_and(|p| r.prs.contains(&(p, true)))
                })
                .map(|(c, _)| c.clone())
                .collect();
            if !left_out.is_empty() {
                bail!(
                    "#{n} ({name}) moves to {base}, so its GitHub stack has to be rebuilt, and \
                     that stack also has {}, which this submit leaves out; submit them \
                     together (`gh dags submit --all`)",
                    left_out.join(", ")
                );
            }
            unstack.insert(r.number);
        }
    }
    for number in &unstack {
        gh.unstack(*number)?;
        println!(
            "dissolved GitHub stack {} to rebuild it",
            style.cyan(&format!("#{number}"))
        );
    }
    for (_, n, old, _) in &moving {
        if *old != st.trunk {
            gh.update_pr(*n, json!({"base": st.trunk}))?;
        }
    }

    // 4. Push.
    if !leases.is_empty() {
        git.push_leased(&st.remote, &leases)?;
        for (name, _) in &leases {
            st.change_mut(name)?.pushed = Some(git.branch_tip(name)?);
        }
        repo.save(st)?;
        let names: Vec<&str> = leases.iter().map(|(n, _)| n.as_str()).collect();
        println!("pushed {}", names.join(", "));
    }

    // 5. Open PRs for changes without one, then give moved PRs their bases.
    for name in &order {
        if st.changes[name].pr.is_some() || !opts.create {
            continue;
        }
        let base = base_branch(st, name);
        let fork = st.changes[name].fork.clone().unwrap_or(base.clone());
        let Some(title) = git
            .subjects(&fork, &format!("refs/heads/{name}"))?
            .into_iter()
            .next()
        else {
            println!(
                "{} {name} has no commits yet, so it has no PR",
                style.dim("skipped:")
            );
            continue;
        };
        let body = annotation(st, name);
        let (n, url) = gh.create_pr(name, &base, &title, &body, !opts.ready)?;
        println!(
            "opened {} {name} → {base}  {}",
            style.cyan(&format!("#{n}")),
            style.dim(&url)
        );
        st.change_mut(name)?.pr = Some(n);
        repo.save(st)?;
        info.extend(gh.prs(&[n])?);
    }
    for (name, n, _, base) in &moving {
        if *base != st.trunk {
            gh.update_pr(*n, json!({"base": base}))?;
        }
        println!("retargeted #{n} {name} → {base}");
    }

    // 6. Annotations, now that every PR number is known.
    for name in &order {
        let Some(n) = st.changes[name].pr else {
            continue;
        };
        let Some(pr) = info.get(&n) else { continue };
        let body = upsert_block(&pr.body, &annotation(st, name));
        if body != pr.body {
            gh.update_pr(n, json!({"body": body}))?;
        }
    }

    // 7. Stacks: create or append. Anything that had to be dissolved already was.
    let plan = plan_stacks(&desired_stacks(st, &opts.scope), &gh.stacks()?);
    for number in &plan.unstack {
        gh.unstack(*number)?;
    }
    for (si, action) in plan.actions {
        let label = |prs: &[u64]| {
            prs.iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(" ← ")
        };
        match action {
            Action::Keep(number) => st.stacks[si].github = Some(number),
            Action::Append(number, prs) => {
                gh.add_to_stack(number, &prs)?;
                st.stacks[si].github = Some(number);
                println!(
                    "stack {}: added {}",
                    style.cyan(&format!("#{number}")),
                    label(&prs)
                );
            }
            Action::Create(prs) => match gh.create_stack(&prs) {
                Ok(number) => {
                    st.stacks[si].github = Some(number);
                    println!(
                        "stack {}: {}",
                        style.cyan(&format!("#{number}")),
                        label(&prs)
                    );
                }
                Err(e) if status_of(&e) == Some(422) => {
                    st.stacks[si].github = None;
                    println!(
                        "{} GitHub didn't accept a stack for {}, so they stay plain PRs: {e}",
                        style.yellow("note:"),
                        label(&prs)
                    );
                }
                Err(e) => return Err(e),
            },
            Action::Plain => st.stacks[si].github = None,
        }
    }
    repo.save(st)?;
    Ok(())
}

/// `scope`: the changes to bring up to date (every change when `None`).
/// Merges are absorbed everywhere, since that only changes gh-dags' records;
/// taking GitHub's rewrites, restacking onto the new trunk and pushing stay
/// in the scope. `delete_merged`: delete the branches of changes that
/// landed, here and on the remote, once nothing would be lost (see
/// `delete_landed`).
pub fn sync(
    repo: &Repo,
    st: &mut State,
    gh: &Gh,
    scope: Option<BTreeSet<String>>,
    delete_merged: bool,
    style: &Style,
) -> Result<()> {
    let git = &repo.git;
    let scope = with_bases(st, scope);
    let covers = |n: &str| scope.as_ref().is_none_or(|s| s.contains(n));
    git.run(&["fetch", "--quiet", "--prune", &st.remote])?;

    // Merged changes leave the DAG, in physical order (GitHub merges prefixes).
    let numbers: Vec<u64> = st.changes.values().filter_map(|c| c.pr).collect();
    let info = gh.prs(&numbers)?;
    let trunk = git.resolve(&format!("refs/remotes/{}/{}", st.remote, st.trunk));
    let parked_before: BTreeSet<String> = st
        .changes
        .keys()
        .filter(|c| st.is_parked(c))
        .cloned()
        .collect();
    let mut merged = Vec::new();
    for name in st.topo_order()? {
        let Some(n) = st.changes[&name].pr else {
            continue;
        };
        let Some(pr) = info.get(&n) else { continue };
        // Landed means the merge commit is in trunk. A stack merge leaves the
        // upper PRs based on the branch below them, so the base can't tell.
        let landed = match &pr.merge_commit {
            Some(c) => trunk.as_ref().is_some_and(|t| git.is_ancestor(c, t)),
            None => pr.base == st.trunk,
        };
        match pr.state.as_str() {
            "MERGED" if landed => match layout::absorb_merged(st, &name) {
                Ok(()) => {
                    if !pr.head_sha.is_empty() {
                        st.landed.insert(name.clone(), pr.head_sha.clone());
                    }
                    merged.push(name)
                }
                Err(e) => println!(
                    "{} #{n} ({name}) merged, but {e:#}",
                    style.yellow("warning:")
                ),
            },
            // Merged somewhere other than trunk, usually GitHub's implicit
            // merge (the base came to contain the head). The change itself
            // hasn't landed, so it gets a new PR.
            "MERGED" => {
                println!(
                    "{} #{n} ({name}) was marked merged into {}, but not into {}; it'll get a new PR on the next submit",
                    style.yellow("warning:"),
                    pr.base,
                    st.trunk
                );
                st.change_mut(&name)?.pr = None;
            }
            "CLOSED" => println!(
                "{} #{n} ({name}) was closed without merging",
                style.yellow("warning:")
            ),
            _ => {}
        }
    }
    // A merge takes a dep out of the PRs above it. Their annotations are
    // only PR text, so every one is kept right, in scope or not.
    if !merged.is_empty() {
        for (name, c) in &st.changes {
            let Some(pr) = c.pr.and_then(|n| info.get(&n)) else {
                continue;
            };
            if covers(name) || pr.state != "OPEN" {
                continue;
            }
            let body = upsert_block(&pr.body, &annotation(st, name));
            if body != pr.body {
                gh.update_pr(pr.number, json!({"body": body}))?;
            }
        }
    }
    for name in &merged {
        if delete_merged {
            println!("merged: {name}");
        } else {
            println!("merged: {name} (`gh dags sync --delete-merged` deletes its branch)");
        }
    }
    // sync only updates PRs; opening new ones is submit's job.
    for name in parked_before
        .iter()
        .filter(|c| st.has(c) && !st.is_parked(c))
    {
        println!("{name} isn't parked any more; `gh dags submit` opens its PR");
    }

    // Take remote rewrites (e.g. GitHub's rebase after a merge) when we
    // haven't changed the branch since our last push, or when the two sides
    // hold the same commits. When both changed, see what each side holds.
    let mut diverged = Vec::new();
    let mut held = Vec::new();
    let mut later = Vec::new();
    for name in st.topo_order()? {
        let Some(remote) = git.resolve(&format!("refs/remotes/{}/{name}", st.remote)) else {
            continue;
        };
        let local = git.branch_tip(&name)?;
        if !covers(&name) {
            if remote != local && st.changes[&name].pushed.as_ref() != Some(&remote) {
                later.push(name);
            }
            continue;
        }
        let Some(pushed) = st.changes[&name].pushed.clone() else {
            // On the remote, but not from gh-dags (someone else's branch).
            if !st.stays_local(&name) && remote != local && !git.is_ancestor(&remote, &local) {
                println!(
                    "{} {name} is on {}, but gh-dags never pushed it, and it differs from \
                     yours; `gh dags submit --take-over {name}` replaces it with yours",
                    style.yellow("note:"),
                    st.remote
                );
            }
            continue;
        };
        if remote == pushed || remote == local {
            continue;
        }
        let mut same = false;
        if local != pushed {
            match reconcile(git, st, &name, &pushed, &remote, &local)? {
                Reconciled::Ahead { fork } => {
                    let c = st.change_mut(&name)?;
                    c.pushed = Some(remote);
                    c.fork = fork.or(c.fork.take());
                    println!("{name} already builds on what's on GitHub; yours gets pushed");
                    continue;
                }
                Reconciled::Moved => {
                    st.change_mut(&name)?.pushed = Some(remote);
                    println!(
                        "{name}: GitHub only rebased what gh-dags pushed, so yours is kept, \
                         restacked, and pushed"
                    );
                    continue;
                }
                Reconciled::Same => same = true,
                Reconciled::Diverged(why) => {
                    diverged.push(why);
                    continue;
                }
            }
        }
        if let Some(path) = worktree::checkout_of(git, &name)?
            && let Some(why) = worktree::blocker(git, &name, &path)
        {
            held.push(why);
            continue;
        }
        let onto = restack::parent_tip(git, st, &name)?;
        let fork = adopted_fork(git, st, &name, &local, &remote, &onto)?;
        worktree::move_branch(git, &name, &remote, &local)?;
        let c = st.change_mut(&name)?;
        c.fork = fork;
        c.pushed = Some(remote);
        if same {
            println!(
                "took {name} from {}: GitHub's rebase has the same commits as yours",
                st.remote
            );
        } else {
            println!("took {name} from {} (it changed on GitHub)", st.remote);
        }
    }
    fast_forward_trunk(repo, st, &merged)?;
    repo.save(st)?;
    if !diverged.is_empty() {
        bail!(
            "these changed both here and on GitHub since gh-dags last pushed them:\n  {}\n\
             then run `gh dags sync` again",
            diverged.join("\n  ")
        );
    }
    if !held.is_empty() {
        bail!(
            "these changed on GitHub, but can't be updated here yet:\n  {}\nthen run `gh dags sync` again",
            held.join("\n  ")
        );
    }

    if !later.is_empty() {
        println!(
            "{} {} changed on GitHub, in other lines; `gh dags sync <change>` or \
             `gh dags sync --all` takes {}",
            style.dim("not synced:"),
            later.join(", "),
            if later.len() == 1 { "it" } else { "them" }
        );
    }
    // Catching up to trunk is what sync is for, in its scope.
    let line = restack::Scope {
        only: scope.clone(),
        no_trunk: false,
        layout_before: None,
    };
    if restack::needs_restack(git, st, &line, true)? {
        match restack::start(repo, st, &line)? {
            Outcome::Done(r) => restacked(r, st, "sync")?,
            Outcome::Conflict {
                change,
                worktree,
                borrowed,
            } => bail!(
                "restack stopped on a conflict in {}; resolve it and run `gh dags restack --continue`",
                restack::conflict_place(&change, &worktree, &borrowed)
            ),
        }
    }
    if st.changes.values().any(|c| c.pr.is_some()) {
        submit(
            repo,
            st,
            gh,
            Opts {
                ready: false,
                create: false,
                take_over: Vec::new(),
                scope: scope.clone(),
                layout_before: None,
            },
            style,
        )?;
    }
    delete_landed(repo, st, gh, delete_merged, style)?;
    repo.save(st)?;
    println!("in sync with {}", st.remote);
    Ok(())
}

/// Delete the branches of landed changes, here and on the remote, where
/// nothing that didn't land goes with them: the branch is (an ancestor of)
/// the head its PR merged at, and no worktree has it checked out. Runs after
/// submit retargeted the PRs based on them, since deleting a PR's base
/// closes the PR. Landed branches are remembered until they're gone, so a
/// sync that stopped early, or a later `--delete-merged`, still gets them.
fn delete_landed(repo: &Repo, st: &mut State, gh: &Gh, delete: bool, style: &Style) -> Result<()> {
    let git = &repo.git;
    for (name, merged) in std::mem::take(&mut st.landed) {
        let local = git.resolve(&format!("refs/heads/{name}"));
        let remote = git.resolve(&format!("refs/remotes/{}/{name}", st.remote));
        // Gone, or the name is a new change's now.
        if (local.is_none() && remote.is_none()) || st.has(&name) {
            continue;
        }
        if !delete {
            st.landed.insert(name, merged);
            continue;
        }
        // Kept for later: what's only kept for now.
        let mut later = false;
        let mut deleted = Vec::new();
        if let Some(local) = local {
            if !git.is_ancestor(&local, &merged) {
                println!("kept {name}: it has commits that didn't land");
            } else if let Some(path) = worktree::checkout_of(git, &name)? {
                println!("kept {name}: it's checked out in {}", path.display());
                later = true;
            } else {
                git.run(&["update-ref", "-d", &format!("refs/heads/{name}"), &local])?;
                deleted.push("here".to_string());
            }
        }
        if let Some(remote) = remote {
            if !git.is_ancestor(&remote, &merged) {
                println!(
                    "kept {name} on {}: it has commits that didn't land",
                    st.remote
                );
            } else if let Some(n) = gh.open_prs_on(&name)?.first() {
                println!("kept {name} on {}: #{n} is based on it", st.remote);
                later = true;
            } else {
                let lease = format!("--force-with-lease=refs/heads/{name}:{remote}");
                let gone = format!(":refs/heads/{name}");
                let out = git.exec(&["push", "--quiet", &lease, &st.remote, &gone], None, &[])?;
                if out.ok {
                    deleted.push(format!("on {}", st.remote));
                } else {
                    println!(
                        "{} {name} wasn't deleted on {}: {}",
                        style.yellow("warning:"),
                        st.remote,
                        out.stderr.trim()
                    );
                    later = true;
                }
            }
        }
        if !deleted.is_empty() {
            println!("deleted {name} {}", deleted.join(" and "));
        }
        if later {
            st.landed.insert(name, merged);
        }
    }
    Ok(())
}

/// Bring local trunk up to the remote's, and step off a branch that merged.
/// How a branch that changed both here and on GitHub since the last push
/// reconciles, judged by the commits each side holds rather than by hash.
enum Reconciled {
    /// Local already contains GitHub's version; push local over it. `fork`
    /// is where the change's own commits start now.
    Ahead { fork: Option<String> },
    /// GitHub only moved what was pushed onto a new base (its rebase after a
    /// merge), so local has everything; restack it and push it.
    Moved,
    /// Both sides hold the same commits on different bases; take GitHub's.
    Same,
    /// Each side has commits the other lacks.
    Diverged(String),
}

fn reconcile(
    git: &Git,
    st: &State,
    name: &str,
    pushed: &str,
    remote: &str,
    local: &str,
) -> Result<Reconciled> {
    // Where GitHub's version of the change starts: on its parent's branch
    // there, or on trunk.
    let parent_there = match st.parent(name) {
        Some(Base::Trunk) => git.resolve(&format!("refs/remotes/{}/{}", st.remote, st.trunk)),
        Some(Base::Change(p)) => git
            .resolve(&format!("refs/remotes/{}/{p}", st.remote))
            .or_else(|| git.resolve(&format!("refs/heads/{p}"))),
        _ => None,
    };
    let base_there = parent_there.and_then(|p| git.merge_base(remote, &p));
    if git.is_ancestor(remote, local) {
        return Ok(Reconciled::Ahead { fork: base_there });
    }
    if let Some(base) = &base_there {
        let theirs = git.patches(base, remote)?;
        let fork = st.changes[name]
            .fork
            .clone()
            .filter(|f| git.is_ancestor(f, local));
        if let Some(fork) = fork
            && git.patches(&fork, local)? == theirs
        {
            return Ok(Reconciled::Same);
        }
        if let Some(below) = git.resolve(&format!("{pushed}~{}", theirs.len()))
            && git.patches(&below, pushed)? == theirs
        {
            return Ok(Reconciled::Moved);
        }
    }
    let short = &pushed[..pushed.len().min(9)];
    let side = |tip: &str, place: &str| -> Result<String> {
        Ok(if git.is_ancestor(pushed, tip) {
            let n = git.count(pushed, tip)?;
            format!(
                "{n} commit{} on top of it {place}",
                if n == 1 { "" } else { "s" }
            )
        } else {
            format!("rewritten {place}")
        })
    };
    let mut why = format!(
        "{name} (last pushed {short}): {}, {}",
        side(local, "here")?,
        side(remote, "on GitHub")?
    );
    if git.is_ancestor(pushed, local) {
        why.push_str(&format!(
            "; to keep both, put yours on GitHub's: `git rebase --onto {}/{name} {short} {name}`",
            st.remote
        ));
    }
    why.push_str(&format!(
        "; to keep only yours: `gh dags submit --take-over {name}`"
    ));
    Ok(Reconciled::Diverged(why))
}

/// Where the change's own commits start in `remote`, GitHub's version of it
/// that replaces `local`. On the parent's tip here if it's there; otherwise
/// GitHub moved them, so they're as many commits as start at the fork here,
/// with the same patches. A merge base with the parent would reach back
/// past commits the parent replaced here (an amend, a squash merge), and the
/// next restack would replay them.
fn adopted_fork(
    git: &Git,
    st: &State,
    name: &str,
    local: &str,
    remote: &str,
    onto: &str,
) -> Result<Option<String>> {
    if git.is_ancestor(onto, remote) {
        return Ok(Some(onto.to_string()));
    }
    if let Some(fork) = st.changes[name].fork.as_deref()
        && git.is_ancestor(fork, local)
    {
        let ours = git.patches(fork, local)?;
        if let Some(below) = git.resolve(&format!("{remote}~{}", ours.len()))
            && git.patches(&below, remote)? == ours
        {
            return Ok(Some(below));
        }
    }
    Ok(git.merge_base(remote, onto))
}

fn fast_forward_trunk(repo: &Repo, st: &State, merged: &[String]) -> Result<()> {
    let git = &repo.git;
    let (Some(remote), Some(local)) = (
        git.resolve(&format!("refs/remotes/{}/{}", st.remote, st.trunk)),
        git.resolve(&format!("refs/heads/{}", st.trunk)),
    ) else {
        return Ok(());
    };
    let trunk_at = worktree::checkout_of(git, &st.trunk)?;
    if local != remote && git.is_ancestor(&local, &remote) {
        match &trunk_at {
            None => git.update_branch(&st.trunk, &remote, &local)?,
            // Restacks build on the remote trunk anyway, so a worktree that
            // can't take the fast-forward just keeps its trunk for now.
            Some(path) => match worktree::blocker(git, &st.trunk, path) {
                None => {
                    Git::new(path).run(&["merge", "--ff-only", "--quiet", &remote])?;
                }
                Some(why) => println!("note: {} wasn't fast-forwarded: {why}", st.trunk),
            },
        }
    }
    if let Some(c) = git.current_branch()
        && merged.contains(&c)
        && git.is_clean()?
    {
        match trunk_at {
            Some(path) if !worktree::same_path(&path, &git.toplevel()?) => println!(
                "{c} merged; switch off it ({} is checked out in {})",
                st.trunk,
                path.display()
            ),
            _ => {
                git.run(&["checkout", "--quiet", &st.trunk])?;
                println!("{c} merged, so you're now on {}", st.trunk);
            }
        }
    }
    Ok(())
}

pub fn land(
    repo: &Repo,
    st: &mut State,
    gh: &Gh,
    change: &str,
    method: Option<&str>,
    delete_merged: bool,
    style: &Style,
) -> Result<()> {
    let mut needs = st.logical_ancestors(change);
    needs.insert(change.to_string());
    if let Some(l) = needs.iter().find(|c| st.changes[*c].local) {
        let what = if l == change {
            format!("{change} is local")
        } else {
            format!("{change} needs {l}, which is local")
        };
        bail!("{what}; `gh dags local {l} --off` first");
    }
    let before = st.clone();
    if layout::hoist(st, change)? {
        for m in layout::describe_moves(&before, st) {
            println!("{} {m}", style.dim("layout:"));
        }
        layout::say_left_out(&before, change);
        repo.save(st)?;
        submit(
            repo,
            st,
            gh,
            Opts {
                ready: false,
                create: true,
                take_over: Vec::new(),
                scope: Some(st.line(change)),
                layout_before: Some(before.clone()),
            },
            style,
        )?;
        println!(
            "{change} and what it needs are now at the bottom of its stack. CI has to run on the \
             new heads; run `gh dags land {change}` again once it's green"
        );
        return Ok(());
    }

    // Merge only what GitHub has seen: everything up to `change`, pushed as-is.
    let (si, pos) = st.locate(change).unwrap();
    let prefix = st.stacks[si].changes[..=pos].to_vec();
    // Parked changes aren't merged, so they don't hold the merge up.
    let line = restack::Scope {
        only: Some(st.line(change)),
        no_trunk: true,
        layout_before: None,
    };
    let mut current = !restack::needs_restack(&repo.git, st, &line, false)?;
    for c in &prefix {
        let tip = repo.git.branch_tip(c)?;
        let ch = &st.changes[c];
        current &= ch.pr.is_some() && ch.pushed.as_deref() == Some(tip.as_str());
    }
    if !current {
        submit(
            repo,
            st,
            gh,
            Opts {
                ready: false,
                create: true,
                take_over: Vec::new(),
                scope: Some(st.line(change)),
                layout_before: None,
            },
            style,
        )?;
        println!("pushed; run `gh dags land {change}` again once CI is green");
        return Ok(());
    }

    // GitHub won't merge drafts, and asking to land is asking to merge.
    let numbers: Vec<u64> = prefix.iter().filter_map(|c| st.changes[c].pr).collect();
    for pr in gh.prs(&numbers)?.values().filter(|p| p.draft) {
        gh.mark_ready(&pr.id)?;
        println!("marked #{} ready for review", pr.number);
    }
    let n = st.changes[change].pr.unwrap();
    println!("merging #{n} ({change}) and everything below it");
    // What's left of the change's line once it lands is what sync brings up
    // to date.
    let line_before = st.line(change);
    let mut status = gh.merge(n, method)?;
    for _ in 0..100 {
        let MergeStatus::Pending(uuid) = &status else {
            break;
        };
        std::thread::sleep(Duration::from_secs(3));
        status = gh.merge_progress(n, uuid)?;
    }
    match status {
        MergeStatus::Merged => {
            println!("merged #{n}");
            sync(repo, st, gh, Some(line_before), delete_merged, style)
        }
        MergeStatus::Enqueued => {
            println!("#{n} is in the merge queue; run `gh dags sync` once it lands");
            Ok(())
        }
        MergeStatus::Pending(_) => {
            println!("GitHub is still merging #{n}; run `gh dags sync` later");
            Ok(())
        }
        MergeStatus::Failed(msg) => bail!("GitHub didn't merge #{n}: {msg}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{FanIn, add_change};

    fn remote(number: u64, base: &str, prs: &[(u64, bool)]) -> RemoteStack {
        RemoteStack {
            number,
            base: base.into(),
            prs: prs.to_vec(),
        }
    }

    fn want(stack: usize, base: &str, prs: &[u64]) -> Desired {
        Desired {
            stack,
            base: base.into(),
            prs: prs.to_vec(),
        }
    }

    #[test]
    fn unchanged_stacks_are_kept_and_growth_is_appended() {
        let r = [remote(7, "main", &[(1, false), (2, true), (3, true)])];
        let plan = plan_stacks(&[want(0, "main", &[2, 3])], &r);
        assert_eq!(plan.actions, [(0, Action::Keep(7))]);
        assert!(plan.unstack.is_empty());

        let plan = plan_stacks(&[want(0, "main", &[2, 3, 4, 5])], &r);
        assert_eq!(plan.actions, [(0, Action::Append(7, vec![4, 5]))]);
        assert!(plan.unstack.is_empty());
    }

    #[test]
    fn a_stack_whose_top_was_closed_is_rebuilt_to_grow() {
        let r = [remote(7, "main", &[(1, true), (2, true), (3, false)])];
        let plan = plan_stacks(&[want(0, "main", &[1, 2])], &r);
        assert_eq!(plan.actions, [(0, Action::Keep(7))]);

        let plan = plan_stacks(&[want(0, "main", &[1, 2, 4])], &r);
        assert_eq!(plan.unstack, BTreeSet::from([7]));
        assert_eq!(plan.actions, [(0, Action::Create(vec![1, 2, 4]))]);
    }

    #[test]
    fn reorders_and_rebases_rebuild() {
        let r = [remote(7, "main", &[(1, true), (2, true), (3, true)])];
        let plan = plan_stacks(&[want(0, "main", &[2, 1, 3])], &r);
        assert_eq!(plan.unstack, BTreeSet::from([7]));
        assert_eq!(plan.actions, [(0, Action::Create(vec![2, 1, 3]))]);

        // The stack's bottom moved onto another change (now a spur).
        let plan = plan_stacks(&[want(0, "auth", &[1, 2, 3])], &r);
        assert_eq!(plan.unstack, BTreeSet::from([7]));
    }

    #[test]
    fn splitting_a_stack_rebuilds_each_part() {
        let r = [remote(7, "main", &[(1, true), (2, true), (3, true)])];
        let plan = plan_stacks(&[want(0, "main", &[1, 2]), want(1, "1-branch", &[3])], &r);
        assert_eq!(plan.unstack, BTreeSet::from([7]));
        assert_eq!(
            plan.actions,
            [(0, Action::Create(vec![1, 2])), (1, Action::Plain)]
        );
    }

    #[test]
    fn merging_two_stacks_rebuilds_both() {
        let r = [
            remote(7, "main", &[(1, true), (2, true)]),
            remote(8, "main", &[(3, true), (4, true)]),
        ];
        let plan = plan_stacks(&[want(0, "main", &[1, 2, 3, 4])], &r);
        assert_eq!(plan.unstack, BTreeSet::from([7, 8]));
        assert_eq!(plan.actions, [(0, Action::Create(vec![1, 2, 3, 4]))]);
    }

    #[test]
    fn single_prs_stay_plain() {
        let plan = plan_stacks(&[want(0, "main", &[1])], &[]);
        assert_eq!(plan.actions, [(0, Action::Plain)]);
    }

    #[test]
    fn annotations_show_real_deps_and_ordering_only_edges() {
        let mut st = State::new("main", "origin");
        for (n, d) in [
            ("auth", vec![]),
            ("theme", vec![]),
            ("login", vec!["auth", "theme"]),
        ] {
            let d: Vec<String> = d.into_iter().map(String::from).collect();
            add_change(&mut st, n, &d, FanIn::Linearize).unwrap();
        }
        st.changes.get_mut("auth").unwrap().pr = Some(12);
        st.changes.get_mut("theme").unwrap().pr = Some(13);
        let theme = annotation(&st, "theme");
        assert!(
            theme.contains("Depends only on `main`. Stacked on #12 (`auth`) for ordering only"),
            "{theme}"
        );
        let login = annotation(&st, "login");
        assert!(
            login.contains("Depends on #12 (`auth`), #13 (`theme`)."),
            "{login}"
        );
        assert!(
            login.contains(
                r#"<!-- gh-dags:meta {"change":"login","deps":["auth","theme"],"v":1} -->"#
            ),
            "{login}"
        );
    }

    #[test]
    fn meta_reads_back_what_annotation_writes() {
        let mut st = State::new("main", "origin");
        for (n, d) in [
            ("auth", vec![]),
            ("theme", vec![]),
            ("login", vec!["auth", "theme"]),
        ] {
            let d: Vec<String> = d.into_iter().map(String::from).collect();
            add_change(&mut st, n, &d, FanIn::Linearize).unwrap();
        }
        let body = upsert_block("Some words.\n", &annotation(&st, "login"));
        let meta = parse_meta(&body).unwrap();
        assert_eq!(meta.change, "login");
        assert_eq!(meta.deps, st.changes["login"].deps);
        assert!(
            parse_meta(&annotation(&st, "auth"))
                .unwrap()
                .deps
                .is_empty()
        );

        assert_eq!(parse_meta("A PR made by hand."), None);
        let future = format!("{START}\n<!-- gh-dags:meta {{\"v\":2,\"change\":\"x\"}} -->\n{END}");
        assert_eq!(parse_meta(&future), None, "unknown versions are left alone");
        let outside = "<!-- gh-dags:meta {\"v\":1,\"change\":\"x\"} -->";
        assert_eq!(parse_meta(outside), None, "only gh-dags' own block counts");
    }

    #[test]
    fn upsert_replaces_only_our_block() {
        let block = format!("{START}\nnew\n{END}");
        assert_eq!(upsert_block("", &block), block);
        assert_eq!(
            upsert_block("Intro.\n", &block),
            format!("Intro.\n\n{block}")
        );
        let old = format!("Intro.\n\n{START}\nold\n{END}\n\nOutro.");
        assert_eq!(
            upsert_block(&old, &block),
            format!("Intro.\n\n{block}\n\nOutro.")
        );
    }
}
