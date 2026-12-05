//! A thin wrapper over the git CLI. Everything gh-dags does to a repository
//! goes through here.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

pub struct Git {
    dir: PathBuf,
}

pub struct Output {
    pub ok: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

pub struct Worktree {
    pub path: PathBuf,
    /// The branch checked out there, if it's on one.
    pub branch: Option<String>,
}

/// Result of replaying a change's own commits onto a new base.
pub enum Replay {
    /// The new tip.
    Done(String),
    /// The range had no commits.
    Empty,
    /// Conflict, merge commits, or anything else replay can't do in memory.
    Failed,
}

/// The oldest git gh-dags works with: `merge-tree --write-tree` (2.38)
/// builds the sums parked changes sit on.
const MIN_GIT: (u32, u32) = (2, 38);

/// The oldest `git replay` the in-memory restack uses. 2.53 added
/// `--ref-action`, and 2.54 drops commits that become empty, as `git rebase`
/// does; the tests run against that. Older gits restack with `git rebase`.
const REPLAY_GIT: (u32, u32) = (2, 54);

/// The installed git's (major, minor), if `git --version` can be read.
pub fn version() -> Option<(u32, u32)> {
    static VERSION: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    *VERSION.get_or_init(|| {
        let out = Command::new("git").arg("--version").output().ok()?;
        parse_version(&String::from_utf8_lossy(&out.stdout))
    })
}

/// `git version 2.54.0 (Apple Git-157)` and `git version 2.45.1.windows.1`
/// both read as (2, minor).
fn parse_version(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.trim().strip_prefix("git version ")?.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Fail unless git is new enough for gh-dags.
pub fn check_version() -> Result<()> {
    match version() {
        Some(v) if v < MIN_GIT => bail!(
            "gh-dags needs git {}.{} or newer, and this is git {}.{}; upgrade git",
            MIN_GIT.0,
            MIN_GIT.1,
            v.0,
            v.1
        ),
        _ => Ok(()),
    }
}

/// Whether restacks can replay in memory instead of running `git rebase`.
pub fn can_replay() -> bool {
    version().is_some_and(|v| v >= REPLAY_GIT)
}

/// Fixed identity for synthetic sum commits, so identical inputs always give
/// an identical commit.
const SUM_IDENT: &str = "gh-dags";
const SUM_EMAIL: &str = "gh-dags@localhost";

/// For tests: with `GH_DAGS_DIE_AT=k`, exit as an interrupt would instead of
/// running the k-th git command, so a test can stop gh-dags anywhere.
fn interrupt_point() {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static DIE_AT: OnceLock<Option<usize>> = OnceLock::new();
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let die_at = DIE_AT.get_or_init(|| std::env::var("GH_DAGS_DIE_AT").ok()?.parse().ok());
    if let Some(k) = die_at
        && CALLS.fetch_add(1, Ordering::SeqCst) + 1 == *k
    {
        std::process::exit(130);
    }
}

impl Git {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Git { dir: dir.into() }
    }

    pub fn exec(
        &self,
        args: &[&str],
        stdin: Option<&str>,
        env: &[(&str, String)],
    ) -> Result<Output> {
        interrupt_point();
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.dir).args(args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().context("running git")?;
        if let Some(input) = stdin {
            child.stdin.take().unwrap().write_all(input.as_bytes())?;
        }
        let out = child.wait_with_output()?;
        Ok(Output {
            ok: out.status.success(),
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).trim_end().to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).trim_end().to_string(),
        })
    }

    /// Run git and return trimmed stdout, failing with git's stderr.
    pub fn run(&self, args: &[&str]) -> Result<String> {
        let out = self.exec(args, None, &[])?;
        if !out.ok {
            // Some failures (`git commit` with nothing staged) only explain
            // themselves on stdout.
            let why = if out.stderr.is_empty() {
                &out.stdout
            } else {
                &out.stderr
            };
            bail!("git {} failed: {why}", args.join(" "));
        }
        Ok(out.stdout)
    }

    /// Run git with the terminal attached, for commands the user may need to
    /// see (rebase conflicts, push progress). Returns whether it succeeded.
    pub fn run_visible(&self, args: &[&str], env: &[(&str, &str)]) -> Result<bool> {
        interrupt_point();
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.dir).args(args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        Ok(cmd.status().context("running git")?.success())
    }

    pub fn ok(&self, args: &[&str]) -> bool {
        self.exec(args, None, &[]).is_ok_and(|o| o.ok)
    }

    pub fn resolve(&self, rev: &str) -> Option<String> {
        let spec = format!("{rev}^{{commit}}");
        self.exec(&["rev-parse", "--verify", "--quiet", &spec], None, &[])
            .ok()
            .filter(|o| o.ok)
            .map(|o| o.stdout)
    }

    pub fn branch_tip(&self, branch: &str) -> Result<String> {
        self.resolve(&format!("refs/heads/{branch}"))
            .with_context(|| format!("branch {branch:?} doesn't exist"))
    }

    /// Where the refs matching `patterns` point, by full name, in one call.
    pub fn refs(&self, patterns: &[&str]) -> Result<BTreeMap<String, String>> {
        let mut args = vec!["for-each-ref", "--format=%(objectname) %(refname)"];
        args.extend(patterns);
        let out = self.run(&args)?;
        Ok(out
            .lines()
            .filter_map(|l| {
                let (sha, r) = l.split_once(' ')?;
                Some((r.to_string(), sha.to_string()))
            })
            .collect())
    }

    pub fn branch_exists(&self, branch: &str) -> bool {
        self.resolve(&format!("refs/heads/{branch}")).is_some()
    }

    pub fn common_dir(&self) -> Result<PathBuf> {
        let dir = self.run(&["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        Ok(PathBuf::from(dir))
    }

    pub fn toplevel(&self) -> Result<PathBuf> {
        Ok(PathBuf::from(self.run(&["rev-parse", "--show-toplevel"])?))
    }

    pub fn current_branch(&self) -> Option<String> {
        self.exec(&["symbolic-ref", "--quiet", "--short", "HEAD"], None, &[])
            .ok()
            .filter(|o| o.ok)
            .map(|o| o.stdout)
    }

    /// The branch name if on one, else the detached commit.
    pub fn head(&self) -> Result<String> {
        match self.current_branch() {
            Some(b) => Ok(b),
            None => self
                .resolve("HEAD")
                .context("HEAD doesn't point at a commit"),
        }
    }

    pub fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        self.exec(&["merge-base", a, b], None, &[])
            .ok()
            .filter(|o| o.ok)
            .map(|o| o.stdout)
    }

    pub fn is_ancestor(&self, ancestor: &str, of: &str) -> bool {
        self.ok(&["merge-base", "--is-ancestor", ancestor, of])
    }

    /// No staged or unstaged changes to tracked files.
    pub fn is_clean(&self) -> Result<bool> {
        Ok(self
            .run(&["status", "--porcelain", "--untracked-files=no"])?
            .is_empty())
    }

    pub fn rebase_in_progress(&self) -> bool {
        ["rebase-merge", "rebase-apply"].iter().any(|d| {
            self.run(&["rev-parse", "--path-format=absolute", "--git-path", d])
                .is_ok_and(|p| Path::new(&p).exists())
        })
    }

    /// The git operation stopped part-way here (a rebase, merge, cherry-pick
    /// or revert), if any.
    pub fn operation(&self) -> Option<&'static str> {
        const MARKERS: [(&str, &str); 6] = [
            ("rebase-merge", "rebase"),
            ("rebase-apply", "rebase"),
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
            ("REVERT_HEAD", "revert"),
            ("sequencer", "cherry-pick"),
        ];
        let mut args = vec!["rev-parse", "--path-format=absolute"];
        for (marker, _) in MARKERS {
            args.extend(["--git-path", marker]);
        }
        let out = self.run(&args).ok()?;
        out.lines()
            .zip(MARKERS)
            .find(|(path, _)| Path::new(path).exists())
            .map(|(_, (_, op))| op)
    }

    /// Every worktree of the repository, this one included.
    pub fn worktrees(&self) -> Result<Vec<Worktree>> {
        let out = self.run(&["worktree", "list", "--porcelain"])?;
        let mut list = Vec::new();
        for entry in out.split("\n\n") {
            let mut path = None;
            let mut branch = None;
            for line in entry.lines() {
                if let Some(p) = line.strip_prefix("worktree ") {
                    path = Some(PathBuf::from(p));
                } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                    branch = Some(b.to_string());
                }
            }
            if let Some(path) = path {
                list.push(Worktree { path, branch });
            }
        }
        Ok(list)
    }

    /// The commits a ref has pointed at, newest first (empty without a reflog).
    pub fn reflog(&self, refname: &str) -> Vec<String> {
        self.exec(&["reflog", "show", "--format=%H", refname, "--"], None, &[])
            .ok()
            .filter(|o| o.ok)
            .map(|o| o.stdout.lines().map(String::from).collect())
            .unwrap_or_default()
    }

    /// The commits in `fork..tip` that `onto` already has as copies (the same
    /// patch, a different commit): replaying them onto `onto` would drop them
    /// as already applied.
    pub fn copies_in(&self, onto: &str, fork: &str, tip: &str) -> Result<Vec<String>> {
        let own = self.run(&["rev-list", &format!("{fork}..{tip}")])?;
        let own: std::collections::BTreeSet<&str> = own.lines().collect();
        let marked = self.run(&[
            "rev-list",
            "--cherry-mark",
            "--right-only",
            "--no-merges",
            &format!("{onto}...{tip}"),
        ])?;
        Ok(marked
            .lines()
            .filter_map(|l| l.strip_prefix('='))
            .filter(|c| own.contains(c))
            .map(String::from)
            .collect())
    }

    /// Merge two commits in memory: the tree, or the paths that conflict.
    pub fn merge_tree(&self, a: &str, b: &str) -> Result<Result<String, Vec<String>>> {
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            a,
            b,
        ];
        let out = self.exec(&args, None, &[])?;
        let mut lines = out.stdout.lines();
        let tree = lines.next().unwrap_or_default().to_string();
        match out.code {
            Some(0) => Ok(Ok(tree)),
            Some(1) => {
                let mut paths: Vec<String> = lines.map(String::from).collect();
                paths.dedup();
                Ok(Err(paths))
            }
            _ => bail!("git merge-tree failed: {}", out.stderr),
        }
    }

    pub fn committer_time(&self, rev: &str) -> Result<i64> {
        Ok(self.run(&["log", "-1", "--format=%ct", rev])?.parse()?)
    }

    /// A commit with a fixed identity and the given time, so it is
    /// reproducible from its inputs.
    pub fn commit_tree(
        &self,
        tree: &str,
        parents: &[String],
        msg: &str,
        time: i64,
    ) -> Result<String> {
        let mut args = vec!["commit-tree", tree];
        for p in parents {
            args.extend(["-p", p.as_str()]);
        }
        args.extend(["-m", msg]);
        let date = format!("@{time} +0000");
        let env = [
            ("GIT_AUTHOR_NAME", SUM_IDENT.to_string()),
            ("GIT_AUTHOR_EMAIL", SUM_EMAIL.to_string()),
            ("GIT_AUTHOR_DATE", date.clone()),
            ("GIT_COMMITTER_NAME", SUM_IDENT.to_string()),
            ("GIT_COMMITTER_EMAIL", SUM_EMAIL.to_string()),
            ("GIT_COMMITTER_DATE", date),
        ];
        let out = self.exec(&args, None, &env)?;
        if !out.ok {
            bail!("git commit-tree failed: {}", out.stderr);
        }
        Ok(out.stdout)
    }

    /// Replay `fork..branch` onto `onto` without touching the worktree.
    pub fn replay(&self, onto: &str, fork: &str, branch: &str) -> Result<Replay> {
        let full = format!("refs/heads/{branch}");
        let range = format!("{fork}..{full}");
        let onto_arg = format!("--onto={onto}");
        let out = self.exec(
            &["replay", "--ref-action=print", &onto_arg, &range],
            None,
            &[],
        )?;
        if !out.ok {
            return Ok(Replay::Failed);
        }
        for line in out.stdout.lines() {
            let mut parts = line.split_whitespace();
            if let (Some("update"), Some(r), Some(new)) = (parts.next(), parts.next(), parts.next())
                && r == full
            {
                return Ok(Replay::Done(new.to_string()));
            }
        }
        Ok(Replay::Empty)
    }

    /// Move a branch, failing if it isn't at `old` any more.
    pub fn update_branch(&self, branch: &str, new: &str, old: &str) -> Result<()> {
        let full = format!("refs/heads/{branch}");
        self.run(&["update-ref", "-m", "gh-dags restack", &full, new, old])?;
        Ok(())
    }

    /// Oldest-first subjects of the commits in `from..to`.
    pub fn subjects(&self, from: &str, to: &str) -> Result<Vec<String>> {
        let out = self.run(&["log", "--reverse", "--format=%s", &format!("{from}..{to}")])?;
        Ok(out.lines().map(String::from).collect())
    }

    /// The patch-id and message of each commit in `from..to`, oldest first.
    /// Two ranges with equal lists hold the same commits, whatever they sit on.
    pub fn patches(&self, from: &str, to: &str) -> Result<Vec<(String, String)>> {
        let commits = self.run(&["rev-list", "--reverse", &format!("{from}..{to}")])?;
        let mut out = Vec::new();
        for c in commits.lines() {
            let diff = self.run(&["diff-tree", "-p", "--no-commit-id", c])?;
            let id = self.exec(&["patch-id", "--stable"], Some(&diff), &[])?;
            let id = id
                .stdout
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
            out.push((id, self.run(&["log", "-1", "--format=%B", c])?));
        }
        Ok(out)
    }

    pub fn count(&self, from: &str, to: &str) -> Result<usize> {
        Ok(self
            .run(&["rev-list", "--count", &format!("{from}..{to}")])?
            .parse()?)
    }

    /// Where the given branches are on the remote right now (absent if not there).
    pub fn remote_tips(
        &self,
        remote: &str,
        branches: &[String],
    ) -> Result<BTreeMap<String, String>> {
        let refs: Vec<String> = branches.iter().map(|b| format!("refs/heads/{b}")).collect();
        let mut args = vec!["ls-remote", remote];
        args.extend(refs.iter().map(String::as_str));
        let out = self.run(&args)?;
        Ok(out
            .lines()
            .filter_map(|l| {
                let (sha, r) = l.split_once('\t')?;
                Some((r.strip_prefix("refs/heads/")?.to_string(), sha.to_string()))
            })
            .collect())
    }

    /// Push branches in one atomic push, each leased on where we expect it to
    /// be on the remote (empty: must not exist yet). When it rewrites a
    /// branch, it tells GitHub it's a stacked PR's rebase (`pull.stacked`),
    /// which keeps a PR's approvals when its diff didn't change.
    pub fn push_leased(&self, remote: &str, leases: &[(String, String)]) -> Result<()> {
        let mut args: Vec<String> = vec![
            "push".into(),
            "--atomic".into(),
            "--quiet".into(),
            remote.into(),
        ];
        for (branch, expect) in leases {
            args.push(format!("--force-with-lease=refs/heads/{branch}:{expect}"));
        }
        for (branch, _) in leases {
            args.push(format!("refs/heads/{branch}:refs/heads/{branch}"));
        }
        let forced = leases.iter().any(|(branch, expect)| {
            !expect.is_empty() && !self.is_ancestor(expect, &format!("refs/heads/{branch}"))
        });
        if forced {
            let mut with = args.clone();
            with.insert(1, "--push-option=pull.stacked".into());
            let with: Vec<&str> = with.iter().map(String::as_str).collect();
            let out = self.exec(&with, None, &[])?;
            // A server that doesn't take push options refuses the whole
            // push, so nothing moved: push again without.
            if out.ok || !out.stderr.contains("does not support push options") {
                if !out.ok {
                    bail!("git push failed: {}", out.stderr);
                }
                return Ok(());
            }
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.run(&args)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::parse_version;

    #[test]
    fn reads_git_versions() {
        assert_eq!(
            parse_version("git version 2.54.0 (Apple Git-157)\n"),
            Some((2, 54))
        );
        assert_eq!(parse_version("git version 2.45.1.windows.1"), Some((2, 45)));
        assert_eq!(parse_version("git version 2.39.5"), Some((2, 39)));
        assert_eq!(parse_version("not git"), None);
    }
}
