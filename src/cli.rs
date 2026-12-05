use std::io::IsTerminal;

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};

use crate::complete;
use crate::github::Gh;
use crate::import;
use crate::layout::{self, FanIn};
use crate::model::{Base, State};
use crate::nav::{self, Nav};
use crate::render::{Style, render, rows};
use crate::restack::{self, Outcome, Scope};
use crate::status;
use crate::store::Repo;
use crate::submit;
use crate::worktree;

/// The clap command tree, for completion.
pub fn command() -> clap::Command {
    Cli::command()
}

#[derive(Parser)]
#[command(
    name = "gh-dags",
    version,
    about = "Dependency DAGs of branches, projected onto GitHub stacked PRs"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum SkillCmd {
    /// Write the skill that matches this version where your agents look for
    /// skills (Claude's ~/.claude/skills by default)
    Install {
        /// Into this repository instead (.claude/skills, or .agents/skills
        /// for Codex and Antigravity)
        #[arg(long)]
        project: bool,
        /// The agents to install it for
        #[arg(long, value_enum, value_delimiter = ',', default_value = "claude")]
        agent: Vec<crate::skill::Agent>,
    },
}

/// Whether a layout command moves branches now.
#[derive(clap::Args)]
struct Later {
    /// Only record the layout change, and move the branches later with
    /// `gh dags restack`
    #[arg(long)]
    no_restack: bool,
}

impl Cmd {
    /// A layout command run with `--no-restack`.
    fn no_restack(&self) -> bool {
        match self {
            Cmd::New { later, .. }
            | Cmd::Track { later, .. }
            | Cmd::Link { later, .. }
            | Cmd::Unlink { later, .. }
            | Cmd::Move { later, .. } => later.no_restack,
            _ => false,
        }
    }
}

/// Where a navigation command lands.
#[derive(clap::Args)]
struct Dest {
    /// Print the path of the worktree that has the change, for `cd`: another
    /// worktree's if it's checked out there, else this one's after switching
    #[arg(long)]
    print_path: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start tracking changes in this repository
    Init {
        /// The branch stacks land on (default: the remote's default branch)
        #[arg(long)]
        trunk: Option<String>,
        #[arg(long, default_value = "origin")]
        remote: String,
    },
    /// Create a change (a new branch) on top of what it depends on
    New {
        /// Name of the change, which is also its branch
        name: String,
        /// Dependencies, comma-separated (default: the current change)
        #[arg(long, value_delimiter = ',', num_args = 1..)]
        on: Option<Vec<String>>,
        /// With several independent deps, sit on a local merge of them
        /// instead of stacking them on each other
        #[arg(long)]
        park: bool,
        /// Commit the staged changes to the new branch with this message
        #[arg(short, long, conflicts_with = "no_checkout")]
        message: Option<String>,
        /// Create the branch without switching to it
        #[arg(long)]
        no_checkout: bool,
        /// Check the new change out in a new worktree at this path, and
        /// leave this one where it is
        #[arg(long, value_name = "PATH", conflicts_with_all = ["message", "no_checkout"])]
        worktree: Option<std::path::PathBuf>,
        #[command(flatten)]
        later: Later,
    },
    /// Track an existing branch as a change
    Track {
        /// An existing branch
        branch: String,
        /// Dependencies, comma-separated (default: inferred from history)
        #[arg(long, value_delimiter = ',', num_args = 1..)]
        on: Option<Vec<String>>,
        /// With several independent deps, sit on a local merge of them
        /// instead of stacking them on each other
        #[arg(long)]
        park: bool,
        #[command(flatten)]
        later: Later,
    },
    /// Keep a change local, as work in progress: no PR, never pushed, and it
    /// never holds up submit or sync. What's stacked on it stays local too
    Local {
        /// The change
        change: String,
        /// Stop keeping it local: the next submit opens its PR
        #[arg(long)]
        off: bool,
    },
    /// Stop tracking a change (the branch is kept)
    Untrack {
        /// The change to stop tracking
        change: String,
    },
    /// Record that a change depends on others
    Link {
        /// The change that depends on them
        change: String,
        /// What it depends on
        #[arg(required = true)]
        deps: Vec<String>,
        #[command(flatten)]
        later: Later,
    },
    /// Remove dependencies (the layout stays put)
    Unlink {
        /// The change to drop them from
        change: String,
        /// The dependencies to drop
        #[arg(required = true)]
        deps: Vec<String>,
        #[command(flatten)]
        later: Later,
    },
    /// Put a change, and everything on it, onto another change or the trunk
    ///
    /// The change keeps its deps: this only sets what it sits on, and a target
    /// that isn't one of its deps is an ordering-only edge. Moving one member
    /// of a parked change's sum onto another stacks them, which unparks it.
    Move {
        /// The change to move, with everything on it
        change: String,
        /// What it goes on: a change, or the trunk
        #[arg(long)]
        onto: String,
        #[command(flatten)]
        later: Later,
    },
    /// Show the layout (the default command)
    View {
        /// Print the whole state as JSON: each change's deps, fork point, and
        /// PR, and the stacks with their bases
        #[arg(long)]
        json: bool,
    },
    /// Rebase the current change's line onto its parents (--all for every change)
    #[command(alias = "rebase")]
    Restack {
        #[command(flatten)]
        reach: Reach,
        /// Also move the line onto the newest trunk
        #[arg(long, conflicts_with_all = ["no_trunk", "all"])]
        trunk: bool,
        /// Leave changes that sit on the trunk where they are (the default,
        /// except with --all)
        #[arg(long)]
        no_trunk: bool,
        /// Resume after resolving a conflict
        #[arg(long = "continue", conflicts_with_all = ["abort", "upstack", "downstack", "all", "trunk", "no_trunk", "change"])]
        cont: bool,
        /// Undo the restack in progress
        #[arg(long, conflicts_with_all = ["upstack", "downstack", "all", "trunk", "no_trunk", "change"])]
        abort: bool,
    },
    /// Switch to the change above this one (following the stack at a fork)
    Up {
        #[arg(default_value_t = 1)]
        n: usize,
        #[command(flatten)]
        dest: Dest,
    },
    /// Switch to the change this one sits on
    Down {
        #[arg(default_value_t = 1)]
        n: usize,
        #[command(flatten)]
        dest: Dest,
    },
    /// Switch to the top of the current stack
    Top {
        #[command(flatten)]
        dest: Dest,
    },
    /// Switch to the bottom of the current stack
    Bottom {
        #[command(flatten)]
        dest: Dest,
    },
    /// Switch to the trunk branch
    Trunk {
        #[command(flatten)]
        dest: Dest,
    },
    /// Switch to the change for a PR, importing its DAG first if it isn't here
    Checkout {
        /// The PR's number
        pr: u64,
        #[command(flatten)]
        dest: Dest,
    },
    /// Switch to a change (with no name: pick from the tree)
    Switch {
        /// The change to switch to
        change: Option<String>,
        #[command(flatten)]
        dest: Dest,
    },
    /// Print the shell code for tab completion of `gh dags`
    Completion { shell: complete::Shell },
    /// The Claude skill for working with gh-dags
    Skill {
        #[command(subcommand)]
        cmd: SkillCmd,
    },
    /// Completion candidates for a partial command line (used by `completion`)
    #[command(name = "__complete", hide = true)]
    Complete {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<String>,
    },
    /// Push the current change's line, and make its PRs and GitHub stacks
    /// match the layout
    Submit {
        #[command(flatten)]
        reach: Reach,
        /// Open new PRs ready for review instead of as drafts
        #[arg(long)]
        ready: bool,
        /// Push these changes over what's on the remote even though gh-dags
        /// didn't push it, or it changed there (leased on its current tip).
        /// An open PR for the branch comes along
        #[arg(long, value_delimiter = ',', num_args = 1.., value_name = "CHANGES")]
        take_over: Vec<String>,
    },
    /// Bring a DAG that gh-dags submitted (from anywhere) into this repository
    Import {
        /// PR numbers; what they depend on and sit on comes along
        prs: Vec<u64>,
        /// Every open PR that gh-dags made
        #[arg(long, conflicts_with = "prs")]
        all: bool,
    },
    /// Absorb merges from GitHub, then bring the current change's line up to
    /// date: take GitHub's rewrites, restack onto the new trunk, and update
    /// its PRs and stacks
    Sync {
        #[command(flatten)]
        reach: Reach,
        /// Delete the branches of changes that landed, here and on GitHub
        /// (default: the gh-dags.deleteMerged git setting)
        #[arg(long)]
        delete_merged: bool,
    },
    /// Move a change and what it needs to the bottom of its stack, then merge
    /// them once GitHub has seen exactly that
    Land {
        /// The change to land, with everything it needs
        change: String,
        /// squash, merge, or rebase (default: the repository's default)
        #[arg(long)]
        method: Option<String>,
        /// Only reorder and restack locally; don't push or merge
        #[arg(long)]
        local: bool,
        /// Delete the branches that landed, here and on GitHub (default: the
        /// gh-dags.deleteMerged git setting)
        #[arg(long, conflicts_with = "local")]
        delete_merged: bool,
    },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    // Completion works anywhere, and never fails loudly.
    match &cli.cmd {
        Some(Cmd::Complete { words }) => {
            let repo = Repo::open(std::env::current_dir()?).ok();
            let ctx = complete::Context::load(repo.as_ref());
            for (value, desc) in complete::candidates(&command(), &ctx, words) {
                println!("{value}\t{desc}");
            }
            return Ok(());
        }
        Some(Cmd::Completion { shell }) => {
            let gh_script = match shell {
                complete::Shell::Fish => {
                    let out = std::process::Command::new("gh")
                        .args(["completion", "-s", "fish"])
                        .output()
                        .context("running `gh completion`")?;
                    String::from_utf8_lossy(&out.stdout).into_owned()
                }
                _ => String::new(),
            };
            print!("{}", complete::script(*shell, &gh_script));
            return Ok(());
        }
        Some(Cmd::Skill {
            cmd: SkillCmd::Install { project, agent },
        }) => return crate::skill::install(*project, agent),
        _ => {}
    }
    let repo = Repo::open(std::env::current_dir()?)?;
    let style =
        Style::new(std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none());
    let cmd = cli.cmd.unwrap_or(Cmd::View { json: false });
    // Everything but `view` can change the state, refs, or worktrees, and
    // reads the state before writing it back, so it runs alone.
    let _lock = match cmd {
        Cmd::View { .. } => None,
        _ => {
            let args: Vec<String> = std::env::args().skip(1).collect();
            Some(repo.lock(&format!("gh dags {}", args.join(" ")))?)
        }
    };
    match cmd {
        Cmd::Init { trunk, remote } => init(&repo, trunk, remote),
        Cmd::View { json } => {
            let st = repo.load()?;
            let status = status::statuses(&repo, &st)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&view_json(&st, &status)?)?
                );
            } else {
                let current = repo.git.current_branch();
                print!("{}", render(&st, current.as_deref(), &status, &style));
                if repo.has_journal() {
                    println!(
                        "{}",
                        style.yellow(
                            "restack in progress: `gh dags restack --continue` or `--abort`"
                        )
                    );
                }
            }
            Ok(())
        }
        Cmd::Restack {
            reach,
            trunk,
            no_trunk,
            cont,
            abort,
        } => {
            let mut st = repo.load()?;
            if abort {
                restack::abort(&repo, &mut st)?;
                println!("restack aborted; every branch is back where it was");
                return Ok(());
            }
            if cont {
                return report(restack::resume(&repo, &mut st)?);
            }
            let only = reach.scope(&repo, &st)?;
            // A line catches up to trunk only when asked; everything, unless
            // told not to.
            let no_trunk = no_trunk || (only.is_some() && !trunk);
            report(restack::start(
                &repo,
                &mut st,
                &Scope {
                    only,
                    no_trunk,
                    layout_before: None,
                },
            )?)
        }
        Cmd::Up { n, dest } => {
            let st = repo.load()?;
            let from = here(&repo, &st)?;
            go(&repo, &st, nav::up(&st, from.as_deref(), n)?, dest)
        }
        Cmd::Down { n, dest } => {
            let st = repo.load()?;
            let from = current_change(&repo, &st)?;
            go(&repo, &st, nav::down(&st, &from, n)?, dest)
        }
        Cmd::Top { dest } => {
            let st = repo.load()?;
            let from = here(&repo, &st)?;
            go(&repo, &st, nav::top(&st, from.as_deref())?, dest)
        }
        Cmd::Bottom { dest } => {
            let st = repo.load()?;
            let from = here(&repo, &st)?;
            go(&repo, &st, nav::bottom(&st, from.as_deref())?, dest)
        }
        Cmd::Trunk { dest } => {
            let st = repo.load()?;
            go(
                &repo,
                &st,
                Nav {
                    target: None,
                    note: None,
                },
                dest,
            )
        }
        Cmd::Switch { change, dest } => {
            let st = repo.load()?;
            let target = match change {
                Some(c) => c,
                None => pick(&repo, &st, &style)?,
            };
            if target != st.trunk {
                st.change(&target)?;
            }
            let target = (target != st.trunk).then_some(target);
            go(&repo, &st, Nav { target, note: None }, dest)
        }
        Cmd::Submit {
            reach,
            ready,
            take_over,
        } => with_github(&repo, |st, gh| {
            for c in &take_over {
                st.change(c)?;
            }
            // --upstack is the whole line here: a PR needs its base.
            let scope = submit::with_bases(st, reach.scope(&repo, st)?);
            if let Some(only) = &scope
                && let Some(c) = take_over.iter().find(|c| !only.contains(*c))
            {
                bail!("{c} isn't in what this submits; pass `gh dags submit {c}` or --all");
            }
            submit::submit(
                &repo,
                st,
                gh,
                submit::Opts {
                    ready,
                    create: true,
                    take_over,
                    scope,
                    layout_before: None,
                },
                &style,
            )
        }),
        Cmd::Sync {
            reach,
            delete_merged,
        } => {
            let delete = deletes_merged(&repo, delete_merged)?;
            with_github(&repo, |st, gh| {
                let scope = reach.scope(&repo, st)?;
                submit::sync(&repo, st, gh, scope, delete, &style)
            })
        }
        Cmd::Checkout { pr, dest } => with_github(&repo, |st, gh| {
            let tracked = |st: &State| {
                st.changes
                    .iter()
                    .find(|(_, c)| c.pr == Some(pr))
                    .map(|(n, _)| n.clone())
            };
            let name = match tracked(st) {
                Some(n) => n,
                None => {
                    let names = import::import(&repo, st, gh, &[pr], false)?;
                    repo.save(st)?;
                    println!("imported {}", names.join(", "));
                    tracked(st).context("the import didn't bring that PR's change")?
                }
            };
            go(
                &repo,
                st,
                Nav {
                    target: Some(name),
                    note: None,
                },
                dest,
            )
        }),
        Cmd::Import { prs, all } => with_github(&repo, |st, gh| {
            if prs.is_empty() && !all {
                bail!("name the PRs to import, or pass --all");
            }
            let names = import::import(&repo, st, gh, &prs, all)?;
            repo.save(st)?;
            println!("imported {}", names.join(", "));
            let status = status::statuses(&repo, st)?;
            print!(
                "{}",
                render(st, repo.git.current_branch().as_deref(), &status, &style)
            );
            Ok(())
        }),
        Cmd::Land {
            change,
            method,
            local: false,
            delete_merged,
        } => {
            let delete = deletes_merged(&repo, delete_merged)?;
            with_github(&repo, |st, gh| {
                submit::land(&repo, st, gh, &change, method.as_deref(), delete, &style)
            })
        }
        cmd => {
            if repo.has_journal() {
                bail!(
                    "a restack is in progress; run `gh dags restack --continue` or `--abort` first"
                );
            }
            let mut st = repo.load()?;
            let before = st.clone();
            let now = !cmd.no_restack();
            mutate(&repo, &mut st, cmd)?;
            settle(&repo, &before, &mut st, now, &style)
        }
    }
}

/// The tracked change that's checked out.
/// Which changes a command acts on: the current change's line by default.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct Reach {
    /// The change whose line to act on (default: the current one)
    change: Option<String>,
    /// Only the change and everything stacked on it
    #[arg(long, conflicts_with_all = ["downstack", "all"])]
    upstack: bool,
    /// Only the change and everything it's stacked on
    #[arg(long, conflicts_with = "all")]
    downstack: bool,
    /// Every change, not just one line
    #[arg(long, conflicts_with = "change")]
    all: bool,
}

impl Reach {
    /// The changes covered, or `None` for every change: with `--all`, or on
    /// a branch that isn't a change (the trunk), which says so.
    pub fn scope(&self, repo: &Repo, st: &State) -> Result<Option<BTreeSet<String>>> {
        if self.all {
            return Ok(None);
        }
        let c = match &self.change {
            Some(c) => c.clone(),
            None => match repo.git.current_branch() {
                Some(b) if st.has(&b) => b,
                Some(b) if !self.upstack && !self.downstack => {
                    println!("{b} isn't a change, so this covers every change (as with --all)");
                    return Ok(None);
                }
                _ => current_change(repo, st)?,
            },
        };
        st.change(&c)?;
        Ok(Some(if self.upstack {
            st.subtree(&c)
        } else if self.downstack {
            let mut set = st.phys_ancestors(&c);
            set.insert(c);
            set
        } else {
            st.line(&c)
        }))
    }
}

fn current_change(repo: &Repo, st: &State) -> Result<String> {
    match repo.git.current_branch() {
        Some(b) if st.has(&b) => Ok(b),
        Some(b) => bail!("{b:?} isn't a tracked change"),
        None => bail!("HEAD is detached; switch to a change first"),
    }
}

/// Where navigation starts: a tracked change, or `None` on the trunk.
fn here(repo: &Repo, st: &State) -> Result<Option<String>> {
    match repo.git.current_branch() {
        Some(b) if b == st.trunk => Ok(None),
        _ => current_change(repo, st).map(Some),
    }
}

fn go(repo: &Repo, st: &State, nav: Nav, dest: Dest) -> Result<()> {
    let branch = nav.target.unwrap_or_else(|| st.trunk.clone());
    let here = repo.git.toplevel()?;
    // With --print-path, stdout is just the path, for `cd`.
    let say = |line: &str| {
        if dest.print_path {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    };
    let path = match worktree::checkout_of(&repo.git, &branch)? {
        Some(there) if !worktree::same_path(&there, &here) => {
            if !dest.print_path {
                bail!(
                    "{branch} is checked out in {}; `cd` there to work on it",
                    there.display()
                );
            }
            say(&format!("{branch} is checked out in {}", there.display()));
            there
        }
        _ => {
            if repo.git.current_branch().as_deref() != Some(branch.as_str()) {
                let out = repo.git.exec(&["switch", "--quiet", &branch], None, &[])?;
                if !out.ok {
                    bail!("couldn't switch to {branch}: {}", out.stderr);
                }
            }
            say(&format!("on {branch}"));
            here
        }
    };
    if let Some(note) = nav.note {
        say(&note);
    }
    if dest.print_path {
        println!("{}", path.display());
    }
    Ok(())
}

/// The state as JSON, each change with where it stands: its branch tip, whether
/// a restack would move it, the change it's only ordered after, and the other
/// worktree it's checked out in.
fn view_json(st: &State, status: &status::Statuses) -> Result<serde_json::Value> {
    let mut v = serde_json::to_value(st)?;
    if let Some(changes) = v["changes"].as_object_mut() {
        for (name, c) in changes {
            let Some(c) = c.as_object_mut() else { continue };
            if let Some(s) = status.of.get(name) {
                c.insert("head".into(), s.head.clone().into());
                c.insert("needs_restack".into(), s.needs_restack.into());
                if let Some(path) = &s.worktree {
                    c.insert("worktree".into(), path.display().to_string().into());
                    c.insert("dirty".into(), s.dirty.into());
                }
            }
            if let Some(after) = st.ordering_only_parent(name) {
                c.insert("after".into(), after.into());
            }
        }
    }
    Ok(v)
}

/// `switch` with no name: number the tree's rows and read a choice.
fn pick(repo: &Repo, st: &State, style: &Style) -> Result<String> {
    if !std::io::stdin().is_terminal() {
        bail!("name the change to switch to");
    }
    let current = repo.git.current_branch();
    let status = status::statuses(repo, st)?;
    let mut choices = Vec::new();
    for (name, text) in rows(st, current.as_deref(), &status, style) {
        match name {
            Some(n) => {
                choices.push(n);
                println!("{} {text}", style.dim(&format!("{:>3}", choices.len())));
            }
            None => println!("    {text}"),
        }
    }
    eprint!("switch to (number or name): ");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    let answer = answer.trim();
    if let Ok(i) = answer.parse::<usize>()
        && (1..=choices.len()).contains(&i)
    {
        return Ok(choices[i - 1].clone());
    }
    if choices.iter().any(|c| c == answer) {
        return Ok(answer.to_string());
    }
    bail!("no change {answer:?}");
}

/// `--delete-merged`, or else the `gh-dags.deleteMerged` git setting.
fn deletes_merged(repo: &Repo, flag: bool) -> Result<bool> {
    if flag {
        return Ok(true);
    }
    let key = "gh-dags.deleteMerged";
    let out = repo
        .git
        .exec(&["config", "--type=bool", "--get", key], None, &[])?;
    // Unset exits 1 quietly; a value that isn't a boolean says so.
    if !out.ok && !out.stderr.trim().is_empty() {
        bail!("{key}: {}", out.stderr.trim());
    }
    Ok(out.ok && out.stdout.trim() == "true")
}

fn with_github(repo: &Repo, f: impl FnOnce(&mut State, &Gh) -> Result<()>) -> Result<()> {
    if repo.has_journal() {
        bail!("a restack is in progress; run `gh dags restack --continue` or `--abort` first");
    }
    let mut st = repo.load()?;
    let gh = Gh::new(std::env::current_dir()?)?;
    f(&mut st, &gh)
}

fn init(repo: &Repo, trunk: Option<String>, remote: String) -> Result<()> {
    if repo.is_initialized() {
        println!("gh-dags is already set up here");
        return Ok(());
    }
    let git = &repo.git;
    let trunk = match trunk {
        Some(t) => t,
        None => git
            .run(&[
                "symbolic-ref",
                "--short",
                &format!("refs/remotes/{remote}/HEAD"),
            ])
            .ok()
            .and_then(|r| r.split_once('/').map(|(_, b)| b.to_string()))
            .or_else(|| {
                ["main", "master"]
                    .into_iter()
                    .find(|b| git.branch_exists(b))
                    .map(String::from)
            })
            .context("couldn't tell which branch is the trunk; pass --trunk")?,
    };
    if git.resolve(&trunk).is_none() && git.resolve(&format!("{remote}/{trunk}")).is_none() {
        bail!("trunk branch {trunk:?} doesn't exist");
    }
    // Conflicts during restacks repeat; let git remember the resolutions.
    git.run(&["config", "rerere.enabled", "true"])?;
    repo.save(&State::new(&trunk, &remote))?;
    println!("tracking changes on top of {trunk}");
    Ok(())
}

/// Apply a layout command. Branch creation happens here too, since a new
/// change needs its branch before the restack that follows.
fn mutate(repo: &Repo, st: &mut State, cmd: Cmd) -> Result<()> {
    let git = &repo.git;
    match cmd {
        Cmd::New {
            name,
            on,
            park,
            message,
            no_checkout,
            worktree,
            ..
        } => {
            if git.branch_exists(&name) {
                bail!("branch {name:?} already exists; use `gh dags track {name}`");
            }
            let deps = match on {
                Some(on) => without_trunk(st, on),
                None => match git.current_branch() {
                    Some(b) if st.has(&b) => vec![b],
                    Some(b) if b == st.trunk => vec![],
                    None => vec![],
                    Some(b) => {
                        bail!("{b:?} isn't tracked; pass --on, or `gh dags track {b}` first")
                    }
                },
            };
            let mut trial = st.clone();
            layout::add_change(&mut trial, &name, &deps, fan_in(park))?;
            if park && !trial.is_parked(&name) {
                println!("note: {name}'s deps are already in one line, so there's nothing to park");
            }
            if others_moved(st, &trial) && !git.is_clean()? {
                bail!(
                    "this reorders existing changes, which needs a clean worktree; commit or stash first"
                );
            }
            *st = trial;
            let start = restack::parent_tip(git, st, &name)?;
            let back = git.head()?;
            if let Some(path) = &worktree {
                git.run(&["branch", "--no-track", &name, &start])?;
                let path = path.to_string_lossy();
                let added = git.exec(&["worktree", "add", "--quiet", &path, &name], None, &[])?;
                if !added.ok {
                    git.run(&["branch", "-D", &name])?;
                    bail!(
                        "{name} wasn't created: git worktree add failed: {}",
                        added.stderr
                    );
                }
                println!("{name} is checked out in {path}");
            } else if no_checkout {
                git.run(&["branch", "--no-track", &name, &start])?;
            } else {
                git.run(&["checkout", "--quiet", "--no-track", "-b", &name, &start])?;
            }
            st.change_mut(&name)?.fork = Some(start);
            if let Some(msg) = message
                && let Err(e) = git.run(&["commit", "--quiet", "-m", &msg])
            {
                // Leave nothing behind (the state isn't saved either), so
                // the same `new` can just be run again.
                git.run(&["checkout", "--quiet", &back])?;
                git.run(&["branch", "-D", &name])?;
                return Err(e.context(format!("{name} wasn't created")));
            }
        }
        Cmd::Track {
            branch, on, park, ..
        } => {
            if !git.branch_exists(&branch) {
                bail!("branch {branch:?} doesn't exist");
            }
            let deps = match on {
                Some(on) => without_trunk(st, on),
                None => infer_deps(repo, st, &branch)?,
            };
            layout::add_change(st, &branch, &deps, fan_in(park))?;
            // Record where the branch's own commits start, so a later restack
            // replays only those.
            let onto = restack::parent_tip(git, st, &branch)?;
            let tip = git.branch_tip(&branch)?;
            let fork = if git.is_ancestor(&onto, &tip) {
                Some(onto)
            } else {
                git.merge_base(&tip, &onto)
            };
            st.change_mut(&branch)?.fork = fork;
        }
        Cmd::Untrack { change } => layout::untrack(st, &change)?,
        Cmd::Local { change, off } => {
            layout::set_local(st, &change, !off)?;
            if off {
                println!("{change} gets a PR on the next submit");
            } else {
                println!("{change} stays local: no PR, never pushed");
            }
        }
        Cmd::Link { change, deps, .. } => {
            for d in deps {
                layout::link(st, &change, &d)?;
            }
        }
        Cmd::Unlink { change, deps, .. } => {
            for d in deps {
                layout::unlink(st, &change, &d)?;
            }
        }
        Cmd::Move { change, onto, .. } => {
            let onto = if onto == st.trunk {
                Base::Trunk
            } else {
                Base::Change(onto)
            };
            layout::move_onto(st, &change, onto)?;
        }
        Cmd::Land { change, .. } => {
            let before = st.clone();
            if layout::hoist(st, &change)? {
                layout::say_left_out(&before, &change);
            } else {
                println!("{change} is ready: only what it needs is below it");
            }
        }
        Cmd::Init { .. }
        | Cmd::View { .. }
        | Cmd::Restack { .. }
        | Cmd::Submit { .. }
        | Cmd::Sync { .. }
        | Cmd::Up { .. }
        | Cmd::Down { .. }
        | Cmd::Top { .. }
        | Cmd::Bottom { .. }
        | Cmd::Trunk { .. }
        | Cmd::Switch { .. }
        | Cmd::Completion { .. }
        | Cmd::Skill { .. }
        | Cmd::Complete { .. }
        | Cmd::Import { .. }
        | Cmd::Checkout { .. } => {
            unreachable!()
        }
    }
    Ok(())
}

/// Save, print what moved, and restack if existing changes moved.
fn settle(repo: &Repo, before: &State, st: &mut State, now: bool, style: &Style) -> Result<()> {
    repo.save(st)?;
    let moves = layout::describe_moves(before, st);
    for m in &moves {
        println!("{} {m}", style.dim("layout:"));
    }
    if !others_moved(before, st) {
        return Ok(());
    }
    if !now {
        println!("branches weren't moved (--no-restack); run `gh dags restack` when ready");
        return Ok(());
    }
    if !repo.git.is_clean()? {
        println!(
            "uncommitted changes, so branches weren't moved yet; run `gh dags restack` when ready"
        );
        return Ok(());
    }
    // Only what the layout change moved, and what's on it. Other stacks stay
    // where they are; `sync` and `restack --all` catch them up to trunk.
    let moved: BTreeSet<String> = before
        .changes
        .keys()
        .filter(|c| st.has(c) && before.parent(c) != st.parent(c))
        .flat_map(|c| st.subtree(c))
        .collect();
    report(restack::start(
        repo,
        st,
        &restack::Scope {
            only: Some(moved),
            no_trunk: false,
            layout_before: Some(before.clone()),
        },
    )?)
}

fn report(outcome: Outcome) -> Result<()> {
    match outcome {
        Outcome::Done(r) => {
            if !r.moved.is_empty() {
                println!("restacked {}", r.moved.join(", "));
            } else if r.blocked.is_empty() {
                println!("everything is already in place");
            }
            for (name, path) in &r.followed {
                println!("{name}'s worktree in {} moved with it", path.display());
            }
            for b in &r.blocked {
                println!("{}", b.describe());
            }
            if !r.blocked.is_empty() {
                println!("then run `gh dags restack` again");
            }
            Ok(())
        }
        Outcome::Conflict {
            change,
            worktree,
            borrowed,
        } => bail!(
            "restack stopped on a conflict in {}. Resolve it, `git add` the files, then run \
             `gh dags restack --continue` (or `--abort` to undo everything)",
            restack::conflict_place(&change, &worktree, &borrowed)
        ),
    }
}

/// Whether any change that existed before now has a different parent.
fn others_moved(before: &State, after: &State) -> bool {
    before
        .changes
        .keys()
        .any(|c| after.has(c) && before.parent(c) != after.parent(c))
}

fn fan_in(park: bool) -> FanIn {
    if park { FanIn::Park } else { FanIn::Linearize }
}

fn without_trunk(st: &State, deps: Vec<String>) -> Vec<String> {
    deps.into_iter()
        .filter(|d| *d != st.trunk && !d.is_empty())
        .collect()
}

/// The tracked changes this branch was built on: those whose tips are in its
/// history, minus any implied by another.
fn infer_deps(repo: &Repo, st: &State, branch: &str) -> Result<Vec<String>> {
    let git = &repo.git;
    let tip = git.branch_tip(branch)?;
    // Tracked changes in the branch's history. One at the branch's own tip
    // counts too: the branch just has no commits of its own yet.
    let mut found = Vec::new();
    for name in st.changes.keys() {
        let t = git.branch_tip(name)?;
        if git.is_ancestor(&t, &tip) {
            found.push((name.clone(), t));
        }
    }
    // The newest of them: none below another one's tip.
    let newest: Vec<(String, String)> = found
        .iter()
        .filter(|(_, t)| !found.iter().any(|(_, u)| u != t && git.is_ancestor(t, u)))
        .cloned()
        .collect();
    // Changes on the same commit: take the one stacked highest. If the
    // layout doesn't order them, history can't say which the branch is on.
    let deps: Vec<&(String, String)> = newest
        .iter()
        .filter(|(n, t)| {
            !newest
                .iter()
                .any(|(m, u)| u == t && m != n && st.phys_ancestors(m).contains(n))
        })
        .collect();
    for (n, t) in &deps {
        if let Some((m, _)) = deps.iter().find(|(m, u)| u == t && m != n) {
            bail!(
                "{n} and {m} point at the same commit, so {branch} could be on either; pass --on"
            );
        }
    }
    Ok(deps.into_iter().map(|(n, _)| n.clone()).collect())
}
