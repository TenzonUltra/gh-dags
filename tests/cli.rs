//! End-to-end tests: the real binary against throwaway repositories with a
//! bare `origin`, isolated from the user's git config.

mod common;

use std::fs;
use std::process::Command;

use common::{Sandbox, command};

#[test]
fn submit_land_and_sync_against_a_fake_github() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "Add a");
    sb.git(&["checkout", "-q", "main"]);
    sb.ok(&["new", "b"]);
    sb.commit_file("b", "b\n", "Add b");
    sb.ok(&["new", "c", "--on", "a,b"]);
    sb.commit_file("c", "c\n", "Add c");
    sb.git(&["checkout", "-q", "a"]);
    sb.ok(&["new", "d"]);
    sb.commit_file("d", "d\n", "Add d");
    // Layout: main ← a ← b ← c, plus a spur d on a.

    let out = sb.ok(&["submit", "--all"]);
    for line in [
        "opened #1 a → main",
        "opened #2 b → a",
        "opened #3 c → b",
        "opened #4 d → a",
        "stack #1: #1 ← #2 ← #3",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    let gh = sb.github();
    let body = |n: u64| {
        gh["prs"][n.to_string()]["body"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(
        body(2).contains("Depends only on `main`. Stacked on #1 (`a`) for ordering only"),
        "{}",
        body(2)
    );
    assert!(
        body(3).contains("Depends on #1 (`a`), #2 (`b`)."),
        "{}",
        body(3)
    );
    assert_eq!(sb.stack(1), [1, 2, 3]);

    let calls = sb.github()["calls"].as_array().unwrap().len();
    let out = sb.ok(&["submit", "--all"]);
    assert!(
        !out.contains("pushed") && !out.contains("opened") && !out.contains("stack #"),
        "{out}"
    );
    let new_calls: Vec<String> = sb.github()["calls"].as_array().unwrap()[calls..]
        .iter()
        .map(|c| c.as_str().unwrap().to_string())
        .collect();
    assert!(
        new_calls.iter().all(|c| c.starts_with("GET")),
        "a no-op submit only reads: {new_calls:?}"
    );

    // Landing b first: b moves to the bottom and the GitHub stack is rebuilt.
    let out = sb.ok(&["land", "b"]);
    for line in [
        "b now on main (was a)",
        "dissolved GitHub stack #1",
        "retargeted #2 b → main",
        "stack #2: #2 ← #1 ← #3",
        "run `gh dags land b` again",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    assert_eq!(sb.stack(2), [2, 1, 3]);
    assert_eq!(
        (sb.pr_base(1), sb.pr_base(3), sb.pr_base(4)),
        ("b".into(), "a".into(), "a".into())
    );
    assert!(
        sb.github().get("implicitly_merged").is_none(),
        "no PR's base ever contained its head: {}",
        sb.github()["implicitly_merged"]
    );

    // Now nothing needs to move, so it merges. GitHub rebases a and c onto the
    // new main; sync takes those, drops b, and restacks d onto the new a.
    let out = sb.ok(&["land", "b"]);
    for line in [
        "marked #2 ready for review",
        "merged #2",
        "merged: b",
        "took a from origin",
        "took c from origin",
        "restacked d",
        "in sync",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    let view = sb.ok(&["view"]);
    assert!(!view.contains("○ b"), "{view}");
    assert_eq!(sb.show("main", "b"), "b", "b was squash-merged into main");
    assert_eq!(sb.own_commits("main", "a"), ["Add a"]);
    assert_eq!(sb.own_commits("a", "c"), ["Add c"]);
    assert_eq!(sb.own_commits("a", "d"), ["Add d"]);
    assert_eq!(sb.pr_base(1), "main");
    assert_eq!(
        sb.stack(2),
        [2, 1, 3],
        "the merged PR stays in the stack, the rest is kept"
    );
    assert_eq!(
        sb.tip("d"),
        sb.tip("origin/d"),
        "the restacked spur was pushed"
    );
}

#[test]
fn fan_in_linearizes_and_restacks_after_an_amend() {
    let sb = Sandbox::new();
    sb.ok(&["new", "auth"]);
    sb.commit_file("auth", "v1\n", "auth");
    sb.git(&["checkout", "-q", "main"]);
    sb.ok(&["new", "theme"]);
    sb.commit_file("theme", "dark\n", "theme");

    let out = sb.ok(&["new", "login", "--on", "auth,theme"]);
    assert!(
        out.contains("theme now on auth (was main) · ordering only"),
        "{out}"
    );
    assert!(out.contains("restacked theme"), "{out}");
    assert_eq!(sb.own_commits("auth", "theme"), ["theme"]);
    assert_eq!(sb.tip("login"), sb.tip("theme"));
    sb.commit_file("login", "form\n", "login");

    // Amend auth; restack carries theme and login along, each with only its own commits.
    sb.git(&["checkout", "-q", "auth"]);
    sb.commit_file("auth", "v2\n", "auth v2");
    let out = sb.ok(&["restack"]);
    assert!(out.contains("restacked theme, login"), "{out}");
    assert_eq!(sb.own_commits("main", "auth"), ["auth", "auth v2"]);
    assert_eq!(sb.own_commits("auth", "theme"), ["theme"]);
    assert_eq!(sb.own_commits("theme", "login"), ["login"]);
    assert_eq!(sb.show("login", "auth"), "v2");
    assert_eq!(
        sb.git(&["branch", "--show-current"]),
        "auth",
        "restack returns to the branch you were on"
    );

    let view = sb.ok(&["view"]);
    assert!(
        view.contains("⚠ ordered after auth (independent)"),
        "{view}"
    );
    assert!(view.contains("← auth, theme"), "{view}");
    assert!(sb.ok(&["restack"]).contains("already in place"));
}

#[test]
fn parked_change_sits_on_a_deterministic_sum() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.git(&["checkout", "-q", "main"]);
    sb.ok(&["new", "b"]);
    sb.commit_file("b", "b\n", "b");

    sb.ok(&["new", "c", "--on", "a,b", "--park"]);
    assert_eq!(sb.parents("c"), 2, "c starts on the sum commit");
    assert!(sb.work.join("a").exists() && sb.work.join("b").exists());
    sb.commit_file("c", "c\n", "c");

    let view = sb.ok(&["view"]);
    assert!(view.contains("⊕ parked on a ⊕ b"), "{view}");
    assert!(
        sb.ok(&["restack"]).contains("already in place"),
        "the sum is reproducible"
    );

    sb.git(&["checkout", "-q", "a"]);
    sb.commit_file("a", "a2\n", "a2");
    let out = sb.ok(&["restack"]);
    assert!(out.contains("restacked c"), "{out}");
    assert_eq!(sb.show("c", "a"), "a2");
    assert_eq!(sb.own_commits("c~1", "c"), ["c"]);
    assert_eq!(sb.parents("c~1"), 2);
}

#[test]
fn a_sum_that_cant_be_built_holds_back_only_its_parked_changes() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["new", "b", "--on", "main"]);
    sb.commit_file("b", "b\n", "b");
    sb.ok(&["new", "c", "--on", "a,b", "--park"]);
    sb.commit_file("c", "c\n", "c");
    // a and b both start editing f, so their sum can't be built any more.
    sb.git(&["checkout", "-q", "a"]);
    sb.commit_file("f", "from a\n", "a edits f");
    sb.git(&["checkout", "-q", "b"]);
    sb.commit_file("f", "from b\n", "b edits f");
    let c = sb.tip("c");

    let out = sb.ok(&["restack"]);
    for line in [
        "skipped c: can't build the sum a ⊕ b: b conflicts with a in f",
        "`gh dags move b --onto a`",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    assert_eq!(sb.tip("c"), c);
    assert!(!sb.work.join(".git/gh-dags/restack.json").exists());

    // a and b still get PRs, and submit says why c doesn't.
    let out = sb.ok(&["submit", "--all"]);
    for line in [
        "opened #1 a → main",
        "opened #2 b → main",
        "kept c local: it's parked on a ⊕ b",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }

    // Stacking them unparks c, and the conflict comes up once, in b.
    let (ok, out) = sb.dags(&["move", "b", "--onto", "a"]);
    assert!(!ok && out.contains("conflict in \"b\""), "{out}");
    assert!(out.contains("c now on b"), "{out}");
}

#[test]
fn conflicts_stop_and_continue_or_abort() {
    for finish in ["continue", "abort"] {
        let sb = Sandbox::new();
        sb.ok(&["new", "base"]);
        sb.commit_file("f", "one\n", "base");
        sb.ok(&["new", "top"]);
        sb.commit_file("f", "one\ntwo\n", "top");
        let top_before = sb.tip("top");

        sb.git(&["checkout", "-q", "base"]);
        sb.commit_file("f", "uno\n", "base edit");
        let (ok, out) = sb.dags(&["restack"]);
        assert!(!ok && out.contains("conflict in \"top\""), "{out}");
        let (ok, out) = sb.dags(&["new", "x"]);
        assert!(!ok && out.contains("restack is in progress"), "{out}");

        if finish == "continue" {
            fs::write(sb.work.join("f"), "uno\ntwo\n").unwrap();
            sb.git(&["add", "f"]);
            let out = sb.ok(&["restack", "--continue"]);
            assert!(out.contains("restacked top"), "{out}");
            assert_eq!(sb.show("top", "f"), "uno\ntwo");
            assert_eq!(sb.own_commits("base", "top"), ["top"]);
        } else {
            sb.ok(&["restack", "--abort"]);
            assert_eq!(sb.tip("top"), top_before);
        }
        assert_eq!(sb.git(&["branch", "--show-current"]), "base");
        assert!(sb.ok(&["view"]).contains("top"));
    }
}

#[test]
fn restack_carries_other_worktrees_along() {
    for no_replay in [false, true] {
        let mut sb = Sandbox::new();
        if no_replay {
            sb.env.push(("GH_DAGS_NO_REPLAY".into(), "1".into()));
        }
        sb.ok(&["new", "a"]);
        sb.commit_file("a", "a\n", "a");
        sb.ok(&["new", "b"]);
        sb.commit_file("b", "b\n", "b");
        sb.git(&["checkout", "-q", "a"]);
        let wt = sb.worktree("wt-b", "b");

        sb.commit_file("a2", "a2\n", "a2");
        let out = sb.ok(&["restack"]);
        assert!(
            out.contains("restacked b")
                && out.contains("b's worktree in ")
                && out.contains("moved with it"),
            "{out}"
        );
        assert_eq!(sb.own_commits("a", "b"), ["b"]);
        assert_eq!(wt.branch(), "b");
        assert_eq!(wt.status(), "", "the worktree follows its branch");
        assert_eq!(fs::read_to_string(wt.work.join("a2")).unwrap(), "a2\n");
        assert_eq!(sb.branch(), "a");
    }
}

#[test]
fn conflicts_in_another_worktree_are_resolved_there() {
    for finish in ["continue", "abort"] {
        let sb = Sandbox::new();
        sb.ok(&["new", "a"]);
        sb.commit_file("f", "one\n", "a");
        sb.ok(&["new", "b"]);
        sb.commit_file("f", "one\ntwo\n", "b");
        let b_before = sb.tip("b");
        sb.git(&["checkout", "-q", "a"]);
        let wt = sb.worktree("wt-b", "b");

        sb.commit_file("f", "uno\n", "a edit");
        let (ok, out) = sb.dags(&["restack"]);
        assert!(
            !ok && out.contains("conflict in \"b\" (checked out in ") && out.contains("wt-b)"),
            "{out}"
        );
        // Either worktree can finish it; `a` goes back where it started.
        if finish == "continue" {
            fs::write(wt.work.join("f"), "uno\ntwo\n").unwrap();
            wt.git(&["add", "f"]);
            let out = wt.ok(&["restack", "--continue"]);
            assert!(out.contains("restacked b"), "{out}");
            assert_eq!(sb.show("b", "f"), "uno\ntwo");
            assert_eq!(sb.own_commits("a", "b"), ["b"]);
        } else {
            sb.ok(&["restack", "--abort"]);
            assert_eq!(sb.tip("b"), b_before);
        }
        assert_eq!(wt.branch(), "b");
        assert_eq!(wt.status(), "");
        assert_eq!(sb.branch(), "a");
        assert_eq!(sb.status(), "");
    }
}

#[test]
fn a_dirty_worktree_holds_back_only_its_own_changes() {
    let sb = Sandbox::new();
    // main ← a ← x ← x2, plus a spur y on a.
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["new", "x"]);
    sb.commit_file("x", "x\n", "x");
    sb.ok(&["new", "x2"]);
    sb.commit_file("x2", "x2\n", "x2");
    sb.git(&["checkout", "-q", "a"]);
    sb.ok(&["new", "y"]);
    sb.commit_file("y", "y\n", "y");
    sb.git(&["checkout", "-q", "a"]);
    let wx = sb.worktree("wt-x", "x");
    let wy = sb.worktree("wt-y", "y");
    fs::write(wx.work.join("x"), "dirty\n").unwrap();
    let (x, x2) = (sb.tip("x"), sb.tip("x2"));

    sb.commit_file("a2", "a2\n", "a2");
    let out = sb.ok(&["restack"]);
    for line in [
        "restacked y",
        "skipped x (and x2 on top of it): x is checked out in ",
        "wt-x with uncommitted changes",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    assert_eq!((sb.tip("x"), sb.tip("x2")), (x, x2));
    assert_eq!(wx.status(), "M x");
    assert_eq!(fs::read_to_string(wx.work.join("x")).unwrap(), "dirty\n");
    assert_eq!(wy.status(), "");
    assert!(wy.work.join("a2").exists());

    let (ok, out) = sb.dags(&["submit"]);
    assert!(
        !ok && out.contains("submit needs every change restacked"),
        "{out}"
    );

    wx.git(&["checkout", "--", "x"]);
    let out = sb.ok(&["restack"]);
    assert!(out.contains("restacked x, x2"), "{out}");
    assert_eq!(wx.status(), "");
    assert!(wx.work.join("a2").exists());
}

#[test]
fn sync_updates_branches_checked_out_in_other_worktrees() {
    for dirty in [false, true] {
        let sb = Sandbox::new();
        sb.ok(&["new", "a"]);
        sb.commit_file("a", "a\n", "Add a");
        sb.ok(&["new", "b"]);
        sb.commit_file("b", "b\n", "Add b");
        sb.ok(&["submit"]);
        sb.git(&["checkout", "-q", "a"]);
        let wb = sb.worktree("wt-b", "b");
        let wm = sb.worktree("wt-main", "main");
        if dirty {
            fs::write(wb.work.join("b"), "dirty\n").unwrap();
        }
        let b = sb.tip("b");

        // Merging a makes GitHub rebase b onto main; sync takes that, and
        // fast-forwards main, each in the worktree that has it.
        let (ok, out) = sb.dags(&["land", "a", "--method", "squash"]);
        assert!(out.contains("merged: a"), "{out}");
        assert_eq!(wm.branch(), "main");
        assert_eq!(wm.status(), "");
        assert_eq!(sb.tip("main"), sb.tip("origin/main"));
        assert!(wm.work.join("a").exists());
        assert!(
            out.contains("a merged; switch off it (main is checked out in "),
            "{out}"
        );
        if dirty {
            assert!(
                !ok && out.contains("b is checked out in ") && out.contains("uncommitted changes"),
                "{out}"
            );
            assert_eq!(sb.tip("b"), b);
            assert_eq!(wb.status(), "M b");
            wb.git(&["checkout", "--", "b"]);
            let out = sb.ok(&["sync"]);
            assert!(out.contains("took b from origin"), "{out}");
        } else {
            assert!(ok && out.contains("took b from origin"), "{out}");
        }
        assert_eq!(sb.tip("b"), sb.tip("origin/b"));
        assert_eq!(wb.branch(), "b");
        assert_eq!(wb.status(), "");
        assert!(wb.work.join("a").exists());
    }
}

#[test]
fn new_leaves_nothing_behind_when_its_commit_fails() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    // Nothing staged, so the commit fails: no branch, no change, and HEAD is
    // back where it was.
    let (ok, out) = sb.dags(&["new", "b", "-m", "b"]);
    assert!(
        !ok && out.contains("b wasn't created") && out.contains("nothing to commit"),
        "{out}"
    );
    assert!(!sb.ok(&["view"]).contains(" b"));
    assert_eq!(sb.branch(), "a");
    fs::write(sb.work.join("b"), "b\n").unwrap();
    sb.git(&["add", "b"]);
    sb.ok(&["new", "b", "-m", "b"]);
    assert_eq!(sb.own_commits("a", "b"), ["b"]);

    let (ok, out) = sb.dags(&["new", "c", "-m", "c", "--no-checkout"]);
    assert!(!ok && out.contains("cannot be used with"), "{out}");
    assert!(!sb.git(&["branch", "--list", "c"]).contains('c'));
}

#[test]
fn track_puts_a_branch_without_commits_on_the_change_it_points_at() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.git(&["branch", "b", "a"]);
    let out = sb.ok(&["track", "b"]);
    assert!(out.contains("layout: b on a"), "{out}");
    assert!(sb.ok(&["restack"]).contains("already in place"));

    // Two changes on one commit that the layout doesn't order: ask.
    sb.ok(&["new", "x", "--on", "main", "--no-checkout"]);
    sb.ok(&["new", "y", "--on", "main", "--no-checkout"]);
    sb.git(&["checkout", "-q", "-b", "z", "main"]);
    sb.commit_file("z", "z\n", "z");
    let (ok, out) = sb.dags(&["track", "z"]);
    assert!(
        !ok && out.contains("point at the same commit, so z could be on either; pass --on"),
        "{out}"
    );
}

#[test]
fn concurrent_commands_run_one_at_a_time() {
    let sb = Sandbox::new();
    sb.git(&["checkout", "-q", "--detach"]);
    let other = sb.worktree("wt-other", "main");
    // Pairs of `new` from two worktrees at once: neither may lose the other's
    // change by writing back a state it read before the other's write.
    let spawn = |dir: &std::path::Path, name: String| {
        command(env!("CARGO_BIN_EXE_gh-dags"), dir, sb._tmp.path())
            .args(["new", &name, "--on", "main", "--no-checkout"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    for i in 0..15 {
        let x = spawn(&sb.work, format!("x{i}"));
        let y = spawn(&other.work, format!("y{i}"));
        let (x, y) = (x.wait_with_output().unwrap(), y.wait_with_output().unwrap());
        assert!(x.status.success() && y.status.success(), "{x:?}\n{y:?}");
    }
    let view = sb.ok(&["view"]);
    for i in 0..15 {
        for name in [format!("x{i}"), format!("y{i}")] {
            assert!(
                view.contains(&format!("○ {name}")),
                "{name} was lost:\n{view}"
            );
        }
    }
}

#[test]
fn a_held_lock_makes_others_wait_and_goes_with_its_holder() {
    use std::io::{BufRead, BufReader};
    let mut sb = Sandbox::new();
    sb.env.push(("GH_DAGS_LOCK_WAIT".into(), "1".into()));
    let lock = sb.work.join(".git/gh-dags/lock");
    assert_eq!(
        fs::read_to_string(&lock).unwrap(),
        "",
        "a finished command clears it"
    );
    // Another process holds the lock, as a running gh-dags would.
    let mut holder = Command::new("python3")
        .args([
            "-c",
            "import fcntl, sys, time\nf = open(sys.argv[1], 'a')\n\
             fcntl.flock(f, fcntl.LOCK_EX)\nprint('locked', flush=True)\ntime.sleep(60)",
            lock.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(holder.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "locked");

    let (ok, out) = sb.dags(&["new", "a"]);
    assert!(
        !ok && out.contains("waiting for another gh-dags command to finish")
            && out.contains("is still running; try again once it's done"),
        "{out}"
    );
    sb.ok(&["view"]);
    // A killed holder takes the lock with it.
    holder.kill().unwrap();
    holder.wait().unwrap();
    sb.ok(&["new", "a"]);
}

#[test]
fn skill_install_writes_the_built_in_skill() {
    let sb = Sandbox::new();
    let skill = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/skills/gh-dags/SKILL.md"),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = command(env!("CARGO_BIN_EXE_gh-dags"), &sb.work, sb._tmp.path())
            .args(args)
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    // Sandbox's HOME is its temp root.
    let out = run(&["skill", "install"]);
    let mine = sb._tmp.path().join(".claude/skills/gh-dags");
    assert!(out.contains("installed the gh-dags skill in"), "{out}");
    assert_eq!(fs::read_to_string(mine.join("SKILL.md")).unwrap(), skill);
    assert!(mine.join("reference.md").exists());
    run(&["skill", "install", "--project"]);
    let theirs = sb.work.join(".claude/skills/gh-dags/SKILL.md");
    assert_eq!(fs::read_to_string(theirs).unwrap(), skill);

    // Codex and Antigravity read the same files from their own places, and
    // share .agents/skills in a repository.
    let out = run(&["skill", "install", "--agent", "codex,antigravity"]);
    for dir in [".agents/skills/gh-dags", ".gemini/config/skills/gh-dags"] {
        let dir = sb._tmp.path().join(dir);
        assert_eq!(fs::read_to_string(dir.join("SKILL.md")).unwrap(), skill);
        assert!(dir.join("reference.md").exists());
    }
    assert_eq!(out.lines().count(), 2, "{out}");
    let out = run(&[
        "skill",
        "install",
        "--project",
        "--agent",
        "codex,antigravity",
    ]);
    assert_eq!(out.lines().count(), 1, "{out}");
    let shared = sb.work.join(".agents/skills/gh-dags/SKILL.md");
    assert_eq!(fs::read_to_string(shared).unwrap(), skill);
}

/// Push a rewrite of `branch` from another clone, as GitHub's rebase or
/// someone else's push would, and fetch it here.
fn rewrite_on_github(sb: &Sandbox, branch: &str, how: &[&[&str]]) {
    let other = sb.another_clone(&format!("github-{branch}"));
    other.git(&["checkout", "-q", branch]);
    for args in how {
        other.git(args);
    }
    other.git(&["push", "-q", "--force", "origin", branch]);
    sb.git(&["fetch", "-q"]);
}

#[test]
fn sync_reconciles_branches_that_changed_on_both_sides() {
    // Yours builds on GitHub's version: push yours.
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["submit"]);
    rewrite_on_github(
        &sb,
        "a",
        &[&["commit", "-q", "--amend", "-m", "a, reworded"]],
    );
    sb.git(&["reset", "-q", "--hard", "origin/a"]);
    sb.commit_file("a2", "a2\n", "more a");
    let out = sb.ok(&["sync"]);
    assert!(
        out.contains("a already builds on what's on GitHub"),
        "{out}"
    );
    assert_eq!(sb.tip("a"), sb.tip("origin/a"));
    assert_eq!(sb.own_commits("main", "a"), ["a, reworded", "more a"]);

    // The same commits under other hashes: take GitHub's.
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["submit"]);
    let redate = [
        "commit",
        "-q",
        "--amend",
        "--no-edit",
        "--date=2001-01-01T00:00:00",
    ];
    rewrite_on_github(&sb, "a", &[&redate]);
    sb.git(&[
        "commit",
        "-q",
        "--amend",
        "--no-edit",
        "--date=2002-02-02T00:00:00",
    ]);
    let out = sb.ok(&["sync"]);
    assert!(
        out.contains("GitHub's rebase has the same commits as yours"),
        "{out}"
    );
    assert_eq!(sb.tip("a"), sb.tip("origin/a"));

    // Both added commits: say what's where, and the hint has to work.
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["submit"]);
    let pushed = sb.tip("a");
    rewrite_on_github(
        &sb,
        "a",
        &[&["commit", "-q", "--allow-empty", "-m", "theirs"]],
    );
    sb.commit_file("mine", "mine\n", "mine");
    let (ok, out) = sb.dags(&["sync"]);
    let hint = format!("git rebase --onto origin/a {} a", &pushed[..9]);
    assert!(
        !ok && out.contains("1 commit on top of it here, 1 commit on top of it on GitHub")
            && out.contains(&hint),
        "{out}"
    );
    sb.git(&["rebase", "-q", "--onto", "origin/a", &pushed[..9], "a"]);
    let out = sb.ok(&["sync"]);
    assert!(
        out.contains("a already builds on what's on GitHub"),
        "{out}"
    );
    assert_eq!(sb.own_commits("main", "a"), ["a", "theirs", "mine"]);
    assert_eq!(sb.tip("a"), sb.tip("origin/a"));
}

#[test]
fn sync_keeps_an_amend_when_github_only_rebased_it() {
    // main ← a ← b; b is amended here, then a squash-merges and GitHub
    // rebases the pushed b onto main.
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "Add a");
    sb.ok(&["new", "b"]);
    sb.commit_file("b", "b\n", "Add b");
    sb.ok(&["submit"]);
    sb.commit_file("b", "b, amended\n", "Amend b");
    let out = sb.ok(&["land", "a", "--method", "squash"]);
    for line in [
        "merged #1",
        "b: GitHub only rebased what gh-dags pushed, so yours is kept",
        "in sync",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    assert_eq!(sb.own_commits("origin/main", "b"), ["Add b", "Amend b"]);
    assert_eq!(sb.show("b", "b"), "b, amended");
    assert_eq!(sb.tip("b"), sb.tip("origin/b"));
    // And the next round is quiet.
    let out = sb.ok(&["sync"]);
    assert!(!out.contains("changed both"), "{out}");

    // The same with a real amend, so local no longer contains what was pushed.
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "Add a");
    sb.ok(&["new", "b"]);
    sb.commit_file("b", "b\n", "Add b");
    sb.ok(&["submit"]);
    fs::write(sb.work.join("b"), "b, amended\n").unwrap();
    sb.git(&["commit", "-q", "-am", "Add b, amended", "--amend"]);
    let out = sb.ok(&["land", "a", "--method", "squash"]);
    assert!(out.contains("so yours is kept"), "{out}");
    assert_eq!(sb.own_commits("origin/main", "b"), ["Add b, amended"]);
    assert_eq!(sb.tip("b"), sb.tip("origin/b"));
}

#[test]
fn sync_keeps_what_sits_on_an_amend_on_the_amend() {
    // main ← a ← f ← g. f is amended here and g restacked onto it, neither
    // pushed; then a squash-merges and GitHub rebases the pushed f and g.
    let sb = Sandbox::new();
    for c in ["a", "f", "g"] {
        sb.ok(&["new", c]);
        sb.commit_file(c, &format!("{c}\n"), &format!("Add {c}"));
    }
    sb.ok(&["submit"]);
    sb.git(&["checkout", "-q", "f"]);
    fs::write(sb.work.join("f"), "f, amended\n").unwrap();
    sb.git(&["commit", "-q", "-am", "Add f, amended", "--amend"]);
    sb.ok(&["restack"]);
    assert_eq!(sb.own_commits("f", "g"), ["Add g"]);

    let out = sb.ok(&["land", "a", "--method", "squash"]);
    assert!(out.contains("in sync"), "{out}");
    assert_eq!(sb.own_commits("origin/main", "f"), ["Add f, amended"]);
    assert_eq!(sb.own_commits("f", "g"), ["Add g"]);
    assert!(sb.git_ok(&["merge-base", "--is-ancestor", "f", "g"]));
    assert_eq!(sb.show("g", "f"), "f, amended");
    assert_eq!(sb.tip("g"), sb.tip("origin/g"));

    // a merges on GitHub's website while f is amended here and g isn't
    // restacked yet, so g is still what was pushed: sync takes GitHub's
    // rebase of g, whose own commit starts on GitHub's f, not back past a.
    let sb = Sandbox::new();
    for c in ["a", "f", "g"] {
        sb.ok(&["new", c]);
        sb.commit_file(c, &format!("{c}\n"), &format!("Add {c}"));
    }
    sb.ok(&["submit", "--ready"]);
    sb.git(&["checkout", "-q", "f"]);
    fs::write(sb.work.join("f"), "f, amended\n").unwrap();
    sb.git(&["commit", "-q", "-am", "Add f, amended", "--amend"]);
    sb.git(&["checkout", "-q", "a"]);
    let merged = command("gh", &sb.work, sb._tmp.path())
        .args([
            "api",
            "--method",
            "PUT",
            "repos/acme/widgets/pulls/1/merge-async",
        ])
        .output()
        .unwrap();
    assert!(merged.status.success());
    let out = sb.ok(&["sync"]);
    assert!(
        out.contains("took g from origin (it changed on GitHub)"),
        "{out}"
    );
    assert_eq!(sb.own_commits("f", "g"), ["Add g"]);
    assert_eq!(sb.show("g", "f"), "f, amended");

    // Report 1's shape: main ← a ← b ← c ← d ← e, with b and d amended and
    // the rest restacked here since the last push.
    let sb = Sandbox::new();
    for c in ["a", "b", "c", "d", "e"] {
        sb.ok(&["new", c]);
        sb.commit_file(c, &format!("{c}\n"), &format!("Add {c}"));
    }
    sb.ok(&["submit"]);
    for c in ["b", "d"] {
        sb.git(&["checkout", "-q", c]);
        fs::write(sb.work.join(c), format!("{c}, amended\n")).unwrap();
        sb.git(&[
            "commit",
            "-q",
            "-am",
            &format!("Add {c}, amended"),
            "--amend",
        ]);
        sb.ok(&["restack"]);
    }
    sb.git(&["checkout", "-q", "e"]);
    let out = sb.ok(&["land", "a", "--method", "squash"]);
    assert!(out.contains("in sync"), "{out}");
    for (parent, c, own) in [
        ("origin/main", "b", "Add b, amended"),
        ("b", "c", "Add c"),
        ("c", "d", "Add d, amended"),
        ("d", "e", "Add e"),
    ] {
        assert_eq!(sb.own_commits(parent, c), [own], "{c}");
        assert_eq!(sb.tip(c), sb.tip(&format!("origin/{c}")), "{c} pushed");
    }
}

#[test]
fn submit_takes_over_a_branch_gh_dags_never_pushed() {
    use std::io::Write;
    let sb = Sandbox::new();
    // Ivo's branch q, with his PR, is already on GitHub.
    let ivo = sb.another_clone("ivo");
    ivo.git(&["checkout", "-q", "-b", "q"]);
    ivo.commit_file("ivo", "ivo\n", "Ivo's q");
    ivo.git(&["push", "-q", "origin", "q"]);
    let mut gh = command("gh", &ivo.work, sb._tmp.path())
        .args([
            "api",
            "--method",
            "POST",
            "repos/acme/widgets/pulls",
            "--input",
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    gh.stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"head": "q", "base": "main", "title": "Ivo's q", "body": "", "draft": false}"#,
        )
        .unwrap();
    assert!(gh.wait().unwrap().success());
    // Here, q is rebuilt and tracked.
    sb.git(&["fetch", "-q"]);
    sb.git(&["checkout", "-q", "-b", "q", "main"]);
    sb.commit_file("mine", "mine\n", "my q");
    sb.ok(&["track", "q", "--on", "main"]);

    let out = sb.ok(&["sync"]);
    assert!(
        out.contains("q is on origin, but gh-dags never pushed it"),
        "{out}"
    );
    let (ok, out) = sb.dags(&["submit"]);
    assert!(
        !ok && out.contains("q is already on origin, and gh-dags never pushed it")
            && out.contains("gh dags submit --take-over q"),
        "{out}"
    );
    assert_ne!(
        sb.tip("q"),
        sb.git(&["ls-remote", "origin", "q"])
            .split('\t')
            .next()
            .unwrap()
    );

    let out = sb.ok(&["submit", "--take-over", "q"]);
    assert!(!out.contains("opened"), "Ivo's PR is reused: {out}");
    assert_eq!(
        sb.git(&["ls-remote", "origin", "q"])
            .split('\t')
            .next()
            .unwrap(),
        sb.tip("q")
    );
    assert_eq!(sb.github()["prs"]["1"]["head"], "q");
    assert!(sb.ok(&["view", "--json"]).contains("\"pr\": 1"));
}

#[test]
fn land_hoists_what_a_change_needs() {
    let sb = Sandbox::new();
    for name in ["a", "b"] {
        sb.git(&["checkout", "-q", "main"]);
        sb.ok(&["new", name]);
        sb.commit_file(name, "x\n", name);
    }
    sb.ok(&["new", "c", "--on", "a,b"]);
    sb.commit_file("c", "x\n", "c");
    assert_eq!(sb.own_commits("main", "b"), ["a", "b"]);

    let out = sb.ok(&["land", "b", "--local"]);
    assert!(out.contains("b now on main (was a)"), "{out}");
    assert_eq!(sb.own_commits("main", "b"), ["b"], "b no longer carries a");
    assert_eq!(sb.own_commits("b", "a"), ["a"]);
    assert_eq!(sb.own_commits("a", "c"), ["c"]);
    assert!(sb.ok(&["land", "b", "--local"]).contains("b is ready"));
}

#[test]
fn track_infers_deps_and_moves_are_validated() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "x\n", "a");
    sb.git(&["checkout", "-q", "-b", "manual"]);
    sb.commit_file("m", "x\n", "manual");

    let out = sb.ok(&["track", "manual"]);
    assert!(out.contains("manual on a"), "{out}");
    let (ok, out) = sb.dags(&["move", "manual", "--onto", "main"]);
    assert!(!ok && out.contains("depends on \"a\""), "{out}");

    sb.ok(&["unlink", "manual", "a"]);
    let out = sb.ok(&["move", "manual", "--onto", "main"]);
    assert!(out.contains("manual now on main (was a)"), "{out}");
    assert_eq!(sb.own_commits("main", "manual"), ["manual"]);
}

impl Sandbox {
    /// Run a shell snippet in the work tree with the sandbox's environment.
    fn shell(&self, shell: &str, script: &str) -> String {
        let out = command(shell, &self.work, self._tmp.path())
            .args(["-c", script])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{shell} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }
}

fn has(program: &str) -> bool {
    Command::new(program).arg("--version").output().is_ok()
}

/// main ← auth ← tests, with theme ← login as a spur on auth.
fn forked(sb: &Sandbox) {
    sb.ok(&["new", "auth"]);
    sb.commit_file("auth", "x\n", "auth");
    sb.ok(&["new", "tests"]);
    sb.commit_file("tests", "x\n", "tests");
    sb.git(&["checkout", "-q", "auth"]);
    sb.ok(&["new", "theme"]);
    sb.commit_file("theme", "x\n", "theme");
    sb.ok(&["new", "login"]);
    sb.commit_file("login", "x\n", "login");
}

#[test]
fn navigation_follows_stacks_and_crosses_spurs() {
    let sb = Sandbox::new();
    forked(&sb);
    sb.ok(&["trunk"]);
    assert_eq!(sb.branch(), "main");

    sb.ok(&["up"]);
    assert_eq!(
        sb.branch(),
        "auth",
        "one stack on trunk, so up is unambiguous"
    );
    let out = sb.ok(&["up"]);
    assert_eq!(sb.branch(), "tests");
    assert!(
        out.contains("also branching off on the way: theme"),
        "{out}"
    );
    let (ok, out) = sb.dags(&["up"]);
    assert!(!ok && out.contains("already at the top"), "{out}");

    sb.ok(&["switch", "login"]);
    sb.ok(&["bottom"]);
    assert_eq!(sb.branch(), "theme", "bottom of the spur's stack");
    sb.ok(&["top"]);
    assert_eq!(sb.branch(), "login");
    sb.ok(&["down", "2"]);
    assert_eq!(
        sb.branch(),
        "auth",
        "down crosses from the spur into its anchor"
    );
    let (ok, out) = sb.dags(&["down"]);
    assert!(!ok && out.contains("already at the bottom"), "{out}");

    let (ok, out) = sb.dags(&["switch"]);
    assert!(
        !ok && out.contains("name the change"),
        "no picker without a terminal: {out}"
    );
    let (ok, out) = sb.dags(&["switch", "nope"]);
    assert!(!ok && out.contains("not a tracked change"), "{out}");
}

#[test]
fn view_shows_worktrees_and_pending_restacks() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["new", "b"]);
    sb.commit_file("b", "b\n", "b");
    sb.git(&["checkout", "-q", "main"]);
    sb.ok(&["new", "x"]);
    sb.commit_file("x", "x\n", "x");
    sb.git(&["checkout", "-q", "main"]);
    sb.ok(&["new", "y"]);
    sb.commit_file("y", "y\n", "y");
    sb.ok(&["move", "y", "--onto", "b"]);
    sb.git(&["checkout", "-q", "main"]);
    let wb = sb.worktree("wt-b", "b");
    // a changes under b, and b's worktree has uncommitted changes.
    sb.git(&["checkout", "-q", "a"]);
    sb.commit_file("a2", "a2\n", "a2");
    fs::write(wb.work.join("b"), "dirty\n").unwrap();

    let view = sb.ok(&["view"]);
    let line = |name: &str| {
        view.lines()
            .find(|l| l.contains(&format!(" {name} ")) || l.ends_with(&format!(" {name}")))
            .unwrap_or_else(|| panic!("no {name} in:\n{view}"))
            .to_string()
    };
    assert!(
        line("b").contains("in ../wt-b (uncommitted)") && line("b").contains("needs restack"),
        "{view}"
    );
    assert!(
        !line("y").contains("needs restack"),
        "only the root cause is marked:\n{view}"
    );
    assert!(!line("a").contains("needs restack"), "{view}");

    let json: serde_json::Value = serde_json::from_str(&sb.ok(&["view", "--json"])).unwrap();
    let c = &json["changes"];
    assert_eq!(c["a"]["needs_restack"], false);
    assert_eq!(c["b"]["needs_restack"], true);
    assert_eq!(c["y"]["needs_restack"], true, "it'd move when b does");
    assert_eq!(c["y"]["after"], "b");
    assert_eq!(c["b"]["dirty"], true);
    assert!(c["b"]["worktree"].as_str().unwrap().ends_with("wt-b"));
    assert_eq!(c["a"]["head"], sb.tip("a"));
    assert!(c["a"].get("worktree").is_none());

    // Trunk moving on is shown, but not as needing a restack.
    let other = sb.another_clone("upstream");
    other.commit_file("up", "up\n", "upstream work");
    other.git(&["push", "-q", "origin", "main"]);
    sb.git(&["fetch", "-q"]);
    let view = sb.ok(&["view"]);
    assert!(
        view.lines()
            .any(|l| l.contains(" x ") && l.contains("behind origin/main")),
        "{view}"
    );
}

#[test]
fn navigation_points_at_other_worktrees() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["new", "b"]);
    sb.commit_file("b", "b\n", "b");
    sb.git(&["checkout", "-q", "a"]);
    let wb = sb.worktree("wt-b", "b");
    // stdout only: that's what `cd (gh dags up --print-path)` reads.
    let path_from = |args: &[&str]| {
        let out = command(env!("CARGO_BIN_EXE_gh-dags"), &sb.work, sb._tmp.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} failed");
        let p = String::from_utf8(out.stdout).unwrap();
        fs::canonicalize(p.trim()).unwrap()
    };

    let (ok, out) = sb.dags(&["up"]);
    assert!(
        !ok && out.contains("b is checked out in ") && out.contains("wt-b"),
        "{out}"
    );
    assert_eq!(sb.branch(), "a");
    assert_eq!(
        path_from(&["up", "--print-path"]),
        fs::canonicalize(&wb.work).unwrap()
    );
    assert_eq!(
        sb.branch(),
        "a",
        "--print-path doesn't switch to another worktree's change"
    );
    assert_eq!(
        path_from(&["trunk", "--print-path"]),
        fs::canonicalize(&sb.work).unwrap()
    );
    assert_eq!(
        sb.branch(),
        "main",
        "a change nobody else has is switched to here"
    );
}

#[test]
fn restack_can_be_scoped() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "1\n", "a");
    sb.ok(&["new", "b"]);
    sb.commit_file("b", "x\n", "b");
    sb.ok(&["new", "c"]);
    sb.commit_file("c", "x\n", "c");
    sb.git(&["checkout", "-q", "main"]);
    sb.ok(&["new", "d"]);
    sb.commit_file("d", "x\n", "d");
    // Trunk moves on, and a is amended.
    sb.git(&["checkout", "-q", "main"]);
    sb.commit_file("m", "x\n", "main moved");
    sb.git(&["push", "-q", "origin", "main"]);
    sb.git(&["checkout", "-q", "a"]);
    sb.commit_file("a", "2\n", "a2");
    let on_trunk = |b: &str| sb.git_ok(&["merge-base", "--is-ancestor", "origin/main", b]);

    let out = sb.ok(&["restack", "b", "--upstack"]);
    assert!(out.contains("restacked b, c"), "{out}");
    assert_eq!(sb.own_commits("a", "b"), ["b"]);
    assert!(!on_trunk("a"), "upstack of b leaves a where it was");

    assert!(
        sb.ok(&["restack", "--no-trunk"])
            .contains("already in place")
    );
    assert!(
        !on_trunk("a") && !on_trunk("d"),
        "--no-trunk leaves trunk-based changes alone"
    );

    let out = sb.ok(&["restack", "c", "--downstack", "--trunk"]);
    assert!(out.contains("restacked a, b, c"), "{out}");
    assert!(
        on_trunk("c") && !on_trunk("d"),
        "downstack of c doesn't touch d"
    );

    // A change's line is the default, and stays off a newer trunk until
    // --trunk; --all is everything.
    assert!(sb.ok(&["restack", "d"]).contains("already in place"));
    sb.git(&["checkout", "-q", "d"]);
    assert!(sb.ok(&["restack"]).contains("already in place"));
    assert!(sb.ok(&["restack", "--trunk"]).contains("restacked d"));
    assert!(on_trunk("d"));
    assert!(sb.ok(&["restack", "--all"]).contains("already in place"));
}

#[test]
fn a_restack_waits_when_further_down_still_has_the_change() {
    // main ← p ← q ← r, then p moves to the top: main ← q ← r ← p. q's
    // worktree is dirty, so q can't move off p yet. Restacking r's upstack
    // must not put p back on top of its own old commits.
    let sb = Sandbox::new();
    sb.ok(&["new", "p"]);
    sb.commit_file("p", "1\n", "p1");
    sb.commit_file("p", "2\n", "p2");
    for c in ["q", "r"] {
        sb.ok(&["new", c]);
        sb.commit_file(c, "x\n", c);
    }
    sb.git(&["checkout", "-q", "main"]);
    let wq = sb.worktree("wt-q", "q");
    fs::write(wq.work.join("q"), "dirty\n").unwrap();
    sb.ok(&["unlink", "q", "p", "--no-restack"]);
    sb.ok(&["move", "q", "--onto", "main", "--no-restack"]);
    sb.ok(&["move", "p", "--onto", "r", "--no-restack"]);
    let p = sb.tip("p");

    let out = sb.ok(&["restack", "r", "--upstack"]);
    assert!(
        out.contains("skipped p: p can't go on r yet: what's under r still has p's commits"),
        "{out}"
    );
    assert_eq!(sb.tip("p"), p);
    assert!(!sb.work.join(".git/gh-dags/restack.json").exists());

    fs::write(wq.work.join("q"), "x\n").unwrap();
    sb.ok(&["restack", "--all"]);
    assert_eq!(sb.own_commits("main", "q"), ["q"]);
    assert_eq!(sb.own_commits("r", "p"), ["p1", "p2"]);
}

#[test]
fn scoped_restack_waits_for_a_stale_parent() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["new", "b", "--on", "main"]);
    sb.commit_file("b", "b\n", "b");
    sb.ok(&["move", "b", "--onto", "a"]);
    // Reorder to main ← b ← a while the worktree is dirty, so nothing is
    // restacked yet and b still holds a's commit.
    sb.git(&["checkout", "-q", "main"]);
    fs::write(sb.work.join("README"), "dirty\n").unwrap();
    sb.ok(&["move", "b", "--onto", "main"]);
    sb.ok(&["move", "a", "--onto", "b"]);
    sb.git(&["checkout", "--", "README"]);
    let (a, b) = (sb.tip("a"), sb.tip("b"));

    let out = sb.ok(&["restack", "a", "--upstack"]);
    assert!(
        out.contains("skipped a: a can't go on b yet: it still has a's commits"),
        "{out}"
    );
    assert_eq!((sb.tip("a"), sb.tip("b")), (a, b));
    sb.ok(&["restack", "a", "--downstack"]);
    assert_eq!(sb.own_commits("main", "b"), ["b"]);
    assert_eq!(sb.own_commits("b", "a"), ["a"]);
}

/// A `git` on PATH that reports `version` and is the real git otherwise.
fn git_reporting(sb: &mut Sandbox, version: &str) {
    use std::os::unix::fs::PermissionsExt;
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    let dir = sb._tmp.path().join(format!("git-{version}"));
    fs::create_dir_all(&dir).unwrap();
    let script = dir.join("git");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'git version {version}'; \
             else exec {} \"$@\"; fi\n",
            real.trim()
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap_or_default();
    sb.env.retain(|(k, _)| k != "PATH");
    sb.env
        .push(("PATH".into(), format!("{}:{path}", dir.display())));
}

#[test]
fn older_gits_restack_with_rebase_or_are_turned_away() {
    let mut sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["new", "b"]);
    sb.commit_file("b", "b\n", "b");
    sb.git(&["checkout", "-q", "a"]);
    sb.commit_file("a2", "a2\n", "a2");

    // A replay without --ref-action: the restack runs `git rebase` instead.
    git_reporting(&mut sb, "2.50.1");
    let out = sb.ok(&["restack"]);
    assert!(
        out.contains("Successfully rebased") && out.contains("restacked b"),
        "{out}"
    );
    assert_eq!(sb.own_commits("a", "b"), ["b"]);

    git_reporting(&mut sb, "2.34.1");
    let (ok, out) = sb.dags(&["view"]);
    assert!(
        !ok && out.contains("needs git 2.38 or newer, and this is git 2.34"),
        "{out}"
    );
}

#[test]
fn layout_commands_restack_only_what_they_move() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.git(&["checkout", "-q", "main"]);
    sb.ok(&["new", "c"]);
    sb.commit_file("c", "c\n", "c");
    sb.git(&["checkout", "-q", "main"]);
    sb.ok(&["new", "x"]);
    sb.commit_file("x", "x\n", "x");
    // Trunk moves on; only `sync` and `restack` catch up to it.
    let other = sb.another_clone("upstream");
    other.commit_file("up", "up\n", "upstream work");
    other.git(&["push", "-q", "origin", "main"]);
    sb.git(&["fetch", "-q"]);
    let (a, x) = (sb.tip("a"), sb.tip("x"));

    let out = sb.ok(&["move", "c", "--onto", "a", "--no-restack"]);
    assert!(
        out.contains("branches weren't moved (--no-restack)"),
        "{out}"
    );
    assert_eq!(sb.own_commits("main", "c"), ["c"], "c didn't move yet");
    sb.ok(&["move", "c", "--onto", "main"]);
    let out = sb.ok(&["move", "c", "--onto", "a"]);
    assert!(out.contains("restacked c"), "{out}");
    assert_eq!((sb.tip("a"), sb.tip("x")), (a, x), "a and x stay put");
    assert_eq!(sb.own_commits("a", "c"), ["c"]);
    let out = sb.ok(&["restack", "--all"]);
    assert!(
        out.contains("restacked a, c, x") || out.contains("restacked a, x, c"),
        "{out}"
    );
}

#[test]
fn a_parent_with_old_copies_of_a_changes_commits_holds_it_back() {
    // main ← c ← p, with p held back by a dirty worktree while trunk moves,
    // so c's commit is restacked and p keeps the old copy.
    let sb = Sandbox::new();
    sb.ok(&["new", "c"]);
    sb.commit_file("c", "c\n", "c");
    sb.ok(&["new", "p"]);
    sb.commit_file("p", "p\n", "p");
    sb.git(&["checkout", "-q", "main"]);
    let wp = sb.worktree("wt-p", "p");
    fs::write(wp.work.join("p"), "dirty\n").unwrap();
    let other = sb.another_clone("upstream");
    other.commit_file("up", "up\n", "upstream work");
    other.git(&["push", "-q", "origin", "main"]);
    sb.git(&["fetch", "-q"]);
    sb.ok(&["restack"]);
    // Flip them: p onto main (held back, still dirty), then c onto p, which
    // still has the old copy of c's commit.
    sb.ok(&["unlink", "p", "c"]);
    sb.ok(&["move", "p", "--onto", "main"]);
    let c = sb.tip("c");
    let out = sb.ok(&["move", "c", "--onto", "p"]);
    assert!(
        out.contains("skipped c: c can't go on p yet: it still has c's commits"),
        "{out}"
    );
    assert_eq!(sb.tip("c"), c);
    // Once p is clean, everything lands where it should.
    wp.git(&["checkout", "--", "p"]);
    sb.ok(&["restack"]);
    assert_eq!(sb.own_commits("origin/main", "p"), ["p"]);
    assert_eq!(sb.own_commits("p", "c"), ["c"]);
}

#[test]
fn restack_never_moves_changes_onto_an_older_trunk() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    let old = sb.tip("origin/main");
    let other = sb.another_clone("upstream");
    other.commit_file("up", "up\n", "upstream work");
    other.git(&["push", "-q", "origin", "main"]);
    sb.git(&["fetch", "-q"]);
    sb.ok(&["restack", "--all"]);
    let a = sb.tip("a");
    // The remote-tracking trunk falls behind where a sits.
    sb.git(&["update-ref", "refs/remotes/origin/main", &old]);
    let out = sb.ok(&["restack", "--all"]);
    assert!(
        out.contains("skipped a: origin/main is behind where a sits; fetch it"),
        "{out}"
    );
    assert_eq!(sb.tip("a"), a);
    sb.git(&["fetch", "-q"]);
    assert!(sb.ok(&["restack", "--all"]).contains("already in place"));
}

#[test]
fn new_can_start_a_change_in_its_own_worktree() {
    let sb = Sandbox::new();
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    let path = sb._tmp.path().join("wt-b");
    let out = sb.ok(&["new", "b", "--worktree", path.to_str().unwrap()]);
    assert!(
        out.contains("layout: b on a") && out.contains("b is checked out in "),
        "{out}"
    );
    assert_eq!(sb.branch(), "a", "this worktree stays where it was");
    let wt = Sandbox {
        _tmp: sb._tmp.clone(),
        work: path.clone(),
        env: sb.env.clone(),
    };
    assert_eq!(wt.branch(), "b");
    assert_eq!(wt.status(), "");

    // A path that's taken leaves nothing behind.
    let (ok, out) = sb.dags(&["new", "c", "--worktree", path.to_str().unwrap()]);
    assert!(!ok && out.contains("c wasn't created"), "{out}");
    assert!(sb.git(&["branch", "--list", "c"]).is_empty());
    assert!(!sb.ok(&["view"]).contains(" c"));
    let (ok, _) = sb.dags(&["new", "c", "-m", "c", "--worktree", "../wt-c"]);
    assert!(
        !ok,
        "a commit needs this worktree's changes, so it can't go elsewhere"
    );
}

#[test]
fn landed_branches_are_deleted_once_nothing_is_based_on_them() {
    let sb = Sandbox::new();
    // main ← a ← b, with the spur s on a: s's PR is based on a and isn't in
    // a's GitHub stack, so a can only go once sync has retargeted s.
    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "Add a");
    sb.ok(&["new", "b"]);
    sb.commit_file("b", "b\n", "Add b");
    sb.git(&["checkout", "-q", "a"]);
    sb.ok(&["new", "s"]);
    sb.commit_file("s", "s\n", "Add s");
    sb.ok(&["submit", "--all"]);
    let gone = |b: &str| {
        sb.git(&["branch", "--list", b]).is_empty()
            && sb
                .git(&["ls-remote", "origin", &format!("refs/heads/{b}")])
                .is_empty()
    };

    let out = sb.ok(&["land", "a", "--method", "squash", "--delete-merged"]);
    assert!(out.contains("retargeted #3 s → main"), "{out}");
    assert!(out.contains("deleted a here and on origin"), "{out}");
    assert!(gone("a"));
    assert_eq!(sb.pr_base(3), "main");
    assert!(
        sb.github().get("closed_by_deletion").is_none(),
        "{}",
        sb.github()["closed_by_deletion"]
    );

    // Without the flag, landed branches stay until a sync that has it: b gets
    // a commit that didn't land, and s is checked out in a worktree.
    let out = sb.ok(&["land", "b", "--method", "squash"]);
    assert!(
        out.contains("merged: b (`gh dags sync --delete-merged` deletes its branch)"),
        "{out}"
    );
    sb.git(&["checkout", "-q", "main"]);
    let ws = sb.worktree("wt-s", "s");
    sb.ok(&["land", "s", "--method", "squash"]);
    sb.git(&["checkout", "-q", "b"]);
    sb.commit_file("b2", "b2\n", "More b");
    sb.git(&["checkout", "-q", "main"]);
    let out = sb.ok(&["sync", "--delete-merged"]);
    for line in [
        "kept b: it has commits that didn't land",
        "deleted b on origin",
        "kept s: it's checked out in ",
        "deleted s on origin",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    assert_eq!(sb.own_commits("main", "b").last().unwrap(), "More b");
    let out = sb.ok(&["sync", "--delete-merged"]);
    assert!(!out.contains("kept b"), "said once: {out}");
    assert!(out.contains("kept s: it's checked out in "), "{out}");

    // The setting makes it the default.
    sb.git(&["worktree", "remove", ws.work.to_str().unwrap()]);
    sb.git(&["config", "gh-dags.deleteMerged", "true"]);
    let out = sb.ok(&["sync"]);
    assert!(out.contains("deleted s here"), "{out}");
    assert!(gone("s"));
    assert!(
        !fs::read_to_string(sb.work.join(".git/gh-dags/state.json"))
            .unwrap()
            .contains("landed")
    );
    assert!(sb.github().get("closed_by_deletion").is_none());
    sb.git(&["config", "gh-dags.deleteMerged", "maybe"]);
    let (ok, out) = sb.dags(&["sync"]);
    assert!(!ok && out.contains("gh-dags.deleteMerged"), "{out}");
}

#[test]
fn a_stack_whose_top_pr_was_closed_is_rebuilt_to_grow() {
    let sb = Sandbox::new();
    for c in ["a", "b", "c"] {
        sb.ok(&["new", c]);
        sb.commit_file(c, "x\n", c);
    }
    sb.ok(&["submit"]);
    assert_eq!(sb.stack(1), [1, 2, 3]);

    // Close c's PR on GitHub and put d where c was.
    let mut close = command("gh", &sb.work, sb._tmp.path())
        .args([
            "api",
            "--method",
            "PATCH",
            "repos/acme/widgets/pulls/3",
            "--input",
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    use std::io::Write;
    close
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"state": "closed"}"#)
        .unwrap();
    assert!(close.wait().unwrap().success());
    sb.ok(&["untrack", "c"]);
    sb.ok(&["new", "d", "--on", "b"]);
    sb.commit_file("d", "x\n", "d");

    // GitHub chains a stack's new PRs onto its last one, closed or not.
    let out = sb.ok(&["submit"]);
    assert!(out.contains("stack #2: #1 ← #2 ← #4"), "{out}");
    assert_eq!(sb.stack(2), [1, 2, 4]);
}

/// main ← a ← b ← c with main moved on, this worktree on c and b checked out
/// in another; returns that worktree. `rebase`: take the `git rebase` path.
fn interruptible(rebase: bool) -> (Sandbox, Sandbox) {
    let mut sb = Sandbox::new();
    if rebase {
        sb.env.push(("GH_DAGS_NO_REPLAY".into(), "1".into()));
    }
    for c in ["a", "b", "c"] {
        sb.ok(&["new", c]);
        sb.commit_file(c, &format!("{c}\n"), c);
    }
    sb.git(&["checkout", "-q", "main"]);
    sb.commit_file("m", "m\n", "m");
    sb.git(&["push", "-q", "origin", "main"]);
    sb.git(&["checkout", "-q", "c"]);
    let wb = sb.worktree("wt-b", "b");
    (sb, wb)
}

/// Where everything stands: each change's own commits and that it sits on its
/// parent, which branch each worktree has, whether it's clean, and whether a
/// restack is still in progress.
fn restack_shape(sb: &Sandbox, wb: &Sandbox) -> String {
    let mut out = String::new();
    for (parent, c) in [("main", "a"), ("a", "b"), ("b", "c")] {
        let on = sb.git_ok(&["merge-base", "--is-ancestor", parent, c]);
        out += &format!("{c}: {:?} on {parent}: {on}\n", sb.own_commits(parent, c));
    }
    for (name, w) in [("here", sb), ("wt-b", wb)] {
        out += &format!("{name}: {} {:?}\n", w.branch(), w.status());
    }
    out += &format!(
        "journal: {}",
        sb.work.join(".git/gh-dags/restack.json").exists()
    );
    out
}

#[test]
fn restack_recovers_from_an_interrupt_at_every_step_of_a_rebase() {
    interrupt_every_step(true);
}

#[test]
fn restack_recovers_from_an_interrupt_at_every_step_of_a_replay() {
    interrupt_every_step(false);
}

/// Stop `restack` before each of its git calls in turn, then `--continue`
/// (it has to end as an uninterrupted run would) or, every other call,
/// `--abort` (everything back as it was).
fn interrupt_every_step(rebase: bool) {
    {
        let (sb, wb) = interruptible(rebase);
        let before = restack_shape(&sb, &wb);
        sb.ok(&["restack", "--all"]);
        let clean = restack_shape(&sb, &wb);
        assert!(clean.contains("c: [\"c\"] on b: true"), "{clean}");
        assert!(sb.git_ok(&["merge-base", "--is-ancestor", "origin/main", "a"]));
        assert_ne!(clean, before, "the restack moves the stack");

        let mut stopped = 0;
        'k: for k in 1.. {
            {
                let abort = k % 2 == 0;
                let (mut sb, wb) = interruptible(rebase);
                sb.env.push(("GH_DAGS_DIE_AT".into(), k.to_string()));
                let (ok, _) = sb.dags(&["restack", "--all"]);
                sb.env.pop();
                if ok {
                    // It got through without reaching the k-th git call.
                    assert_eq!(restack_shape(&sb, &wb), clean);
                    break 'k;
                }
                let journal = sb.work.join(".git/gh-dags/restack.json").exists();
                stopped += usize::from(journal);
                let (want, out) = match (journal, abort) {
                    (true, true) => (&before, sb.ok(&["restack", "--abort"])),
                    (true, false) => (&clean, sb.ok(&["restack", "--continue"])),
                    // Stopped before it changed anything; start over.
                    (false, _) => (&clean, sb.ok(&["restack", "--all"])),
                };
                let now = restack_shape(&sb, &wb);
                assert_eq!(
                    &now, want,
                    "rebase {rebase}, interrupted before git call {k}, abort {abort}:\n{out}"
                );
            }
        }
        // Most interrupts land mid-restack, with something to continue or undo.
        assert!(
            stopped >= 20,
            "rebase {rebase}: only {stopped} stopped mid-restack"
        );
    }
}

#[test]
fn continue_refuses_a_stopped_rebase_left_on_another_branch() {
    let mut sb = Sandbox::new();
    sb.env.push(("GH_DAGS_NO_REPLAY".into(), "1".into()));
    for c in ["a", "b", "c"] {
        sb.ok(&["new", c]);
        sb.commit_file(c, &format!("{c}\n"), c);
    }
    // Trunk gets its own c, so moving c onto it stops on a conflict.
    sb.git(&["checkout", "-q", "main"]);
    sb.commit_file("c", "trunk's c\n", "trunk c");
    sb.git(&["push", "-q", "origin", "main"]);
    let b = sb.tip("b");
    let (ok, out) = sb.dags(&["restack"]);
    assert!(!ok && out.contains("conflict in \"c\""), "{out}");
    assert!(
        !sb.git_ok(&["symbolic-ref", "--quiet", "HEAD"]),
        "picks run detached"
    );

    // The state from #51: the stopped rebase has b's branch checked out.
    let b_now = sb.tip("b");
    sb.git(&["symbolic-ref", "HEAD", "refs/heads/b"]);
    let (ok, out) = sb.dags(&["restack", "--continue"]);
    assert!(!ok && out.contains("is on branch b"), "{out}");
    assert_eq!(sb.tip("b"), b_now, "b didn't move");

    sb.ok(&["restack", "--abort"]);
    assert_eq!(sb.tip("b"), b);
    assert_eq!(sb.branch(), "main");
    assert_eq!(sb.status(), "");
}

#[test]
fn a_conflict_on_a_change_checked_out_nowhere_hands_the_worktree_back() {
    for abort in [false, true] {
        // main ← p ← w8 ← w9, with this worktree on w9. w8 edits p's file,
        // so moving w8 onto an amended p conflicts, and w8 isn't checked out
        // anywhere, so the conflict stops here.
        let sb = Sandbox::new();
        sb.ok(&["new", "p"]);
        sb.commit_file("p", "p\n", "p");
        sb.ok(&["new", "w8"]);
        sb.commit_file("p", "p, w8's\n", "w8");
        sb.ok(&["new", "w9"]);
        sb.commit_file("w9", "w9\n", "w9");
        let wp = sb.worktree("wt-p", "p");
        fs::write(wp.work.join("p"), "p, amended\n").unwrap();
        wp.git(&["commit", "-q", "-am", "p", "--amend"]);

        let (ok, out) = sb.dags(&["restack", "w8", "--upstack"]);
        assert!(!ok && out.contains("conflict in \"w8\""), "{out}");
        assert!(out.contains("w9 is checked out there again"), "{out}");
        if abort {
            sb.ok(&["restack", "--abort"]);
        } else {
            fs::write(sb.work.join("p"), "p, w8's, amended\n").unwrap();
            sb.git(&["add", "p"]);
            sb.ok(&["restack", "--continue"]);
            assert_eq!(sb.own_commits("p", "w8"), ["w8"]);
            assert_eq!(sb.own_commits("w8", "w9"), ["w9"]);
        }
        assert_eq!(sb.branch(), "w9", "abort {abort}");
        assert_eq!(sb.status(), "", "abort {abort}");
        assert_eq!(wp.branch(), "p");
    }
}

#[test]
fn force_pushes_say_they_are_a_stacked_rebase() {
    use std::os::unix::fs::PermissionsExt;
    let sb = Sandbox::new();
    let origin = sb._tmp.path().join("origin.git");
    let log = sb._tmp.path().join("push-options");
    sb.git(&[
        "--git-dir",
        origin.to_str().unwrap(),
        "config",
        "receive.advertisePushOptions",
        "true",
    ]);
    let hook = origin.join("hooks/pre-receive");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ncat >/dev/null\necho \"${{GIT_PUSH_OPTION_0:-none}}\" >> {}\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let pushed = || fs::read_to_string(&log).unwrap_or_default();

    sb.ok(&["new", "a"]);
    sb.commit_file("a", "a\n", "a");
    sb.ok(&["submit"]);
    sb.git(&["commit", "-q", "--amend", "-m", "a, amended"]);
    sb.ok(&["submit"]);
    sb.commit_file("a2", "a2\n", "a2");
    sb.ok(&["submit"]);
    assert_eq!(
        pushed(),
        "none\npull.stacked\nnone\n",
        "new, forced, fast-forward"
    );

    // A remote that doesn't take push options still gets the force push.
    sb.git(&[
        "--git-dir",
        origin.to_str().unwrap(),
        "config",
        "receive.advertisePushOptions",
        "false",
    ]);
    sb.git(&["commit", "-q", "--amend", "-m", "a2, amended"]);
    sb.ok(&["submit"]);
    assert_eq!(sb.tip("a"), sb.tip("origin/a"));
}

#[test]
fn submit_pushes_only_the_line_and_only_the_line_can_block_it() {
    // Two stacks, main ← a1 ← a2 and main ← b1 ← b2, all with PRs.
    let sb = Sandbox::new();
    for (base, cs) in [("main", ["a1", "a2"]), ("main", ["b1", "b2"])] {
        sb.git(&["checkout", "-q", base]);
        for c in cs {
            sb.ok(&["new", c]);
            sb.commit_file(c, &format!("{c}\n"), c);
        }
    }
    sb.ok(&["submit", "--all"]);
    let a2_pushed = sb.tip("origin/a2");

    // a1 is amended and a2's worktree has work in progress, so a2 can't be
    // restacked (#53's 11-09 report).
    sb.git(&["checkout", "-q", "a1"]);
    sb.commit_file("a1", "a1 fixed\n", "a1 fix");
    sb.git(&["checkout", "-q", "main"]);
    let wa = sb.worktree("wt-a2", "a2");
    fs::write(wa.work.join("a2"), "wip\n").unwrap();

    // A fix low in the other stack: submitting from b1 pushes b1's line.
    sb.git(&["checkout", "-q", "b1"]);
    sb.commit_file("b1", "b1 fixed\n", "b1 fix");
    let out = sb.ok(&["submit"]);
    assert!(
        out.contains("restacked b2") && out.contains("pushed b1, b2"),
        "{out}"
    );
    assert!(!out.contains("a1") && !out.contains("a2"), "{out}");
    assert_eq!(sb.tip("b2"), sb.tip("origin/b2"));
    assert_eq!(
        sb.tip("origin/a2"),
        a2_pushed,
        "the other stack stays as it was"
    );

    // Every change: that has to wait for a2.
    let (ok, out) = sb.dags(&["submit", "--all"]);
    assert!(!ok && out.contains("a2"), "{out}");

    // --downstack: b1 without what's on it.
    sb.commit_file("b1", "b1 fixed again\n", "b1 fix 2");
    let b2 = sb.tip("b2");
    let out = sb.ok(&["submit", "b1", "--downstack"]);
    assert!(out.contains("pushed b1") && !out.contains("b2"), "{out}");
    assert_eq!(sb.tip("b2"), b2, "b2 waits for its own submit");
    assert_eq!(sb.tip("b1"), sb.tip("origin/b1"));
}

#[test]
fn sync_absorbs_every_merge_but_brings_only_its_line_up_to_date() {
    // Two lines: main ← a1, and main ← x ← y.
    let sb = Sandbox::new();
    sb.ok(&["new", "a1"]);
    sb.commit_file("a1", "a1\n", "a1");
    sb.git(&["checkout", "-q", "main"]);
    for c in ["x", "y"] {
        sb.ok(&["new", c]);
        sb.commit_file(c, &format!("{c}\n"), c);
    }
    sb.ok(&["submit", "--all", "--ready"]);
    let y = sb.tip("y");
    let y_pr = sb.github()["prs"]
        .as_object()
        .unwrap()
        .values()
        .find(|p| p["head"] == "y")
        .unwrap()["number"]
        .as_u64()
        .unwrap();

    // x merges on GitHub, which rebases y onto main.
    let x_pr = y_pr - 1;
    let merged = command("gh", &sb.work, sb._tmp.path())
        .args([
            "api",
            "--method",
            "PUT",
            &format!("repos/acme/widgets/pulls/{x_pr}/merge-async"),
        ])
        .output()
        .unwrap();
    assert!(merged.status.success());

    sb.git(&["checkout", "-q", "a1"]);
    let out = sb.ok(&["sync"]);
    assert!(out.contains("merged: x"), "{out}");
    assert!(
        out.contains("not synced: y changed on GitHub, in other lines"),
        "{out}"
    );
    assert_eq!(sb.tip("y"), y, "y's line waits");
    let body = sb.github()["prs"][y_pr.to_string()]["body"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(body.contains(r#""deps":[]"#), "y's record drops x: {body}");

    let out = sb.ok(&["sync", "y"]);
    assert!(out.contains("took y from origin"), "{out}");
    assert_eq!(sb.own_commits("origin/main", "y"), ["y"]);
}

#[test]
fn a_local_change_gets_no_pr_and_holds_nothing_up() {
    // main ← a ← b ← w, with w work in progress.
    let sb = Sandbox::new();
    for c in ["a", "b", "w"] {
        sb.ok(&["new", c]);
        sb.commit_file(c, &format!("{c}\n"), c);
    }
    let out = sb.ok(&["local", "w"]);
    assert!(out.contains("w stays local"), "{out}");
    sb.git(&["checkout", "-q", "a"]);
    let out = sb.ok(&["submit"]);
    assert!(
        out.contains("pushed a, b") && out.contains("kept w local"),
        "{out}"
    );
    assert!(sb.git(&["ls-remote", "origin", "refs/heads/w"]).is_empty());
    assert!(sb.ok(&["view"]).contains("local"));

    // w's worktree is dirty and a is amended, so w can't follow: the submit
    // goes ahead without it.
    let ww = sb.worktree("wt-w", "w");
    fs::write(ww.work.join("w"), "wip\n").unwrap();
    sb.commit_file("a", "a2\n", "a2");
    let out = sb.ok(&["submit"]);
    assert!(
        out.contains("restacked b") && out.contains("skipped w"),
        "{out}"
    );
    assert_eq!(sb.tip("b"), sb.tip("origin/b"));

    let (ok, out) = sb.dags(&["land", "w"]);
    assert!(
        !ok && out.contains("w is local; `gh dags local w --off` first"),
        "{out}"
    );
    let (ok, out) = sb.dags(&["local", "a"]);
    assert!(!ok && out.contains("a has PR #1"), "{out}");

    fs::write(ww.work.join("w"), "w\n").unwrap();
    sb.ok(&["local", "w", "--off"]);
    let out = sb.ok(&["submit"]);
    assert!(out.contains("opened #3 w → b"), "{out}");
}

#[test]
fn land_says_what_it_leaves_out_and_abort_puts_the_layout_back() {
    // main ← x ← y, y only ordered after x, and both edit f.
    let sb = Sandbox::new();
    sb.ok(&["new", "x"]);
    sb.commit_file("f", "x\n", "x");
    sb.ok(&["new", "y"]);
    sb.commit_file("f", "y\n", "y");
    sb.ok(&["unlink", "y", "x"]);
    let state = fs::read_to_string(sb.work.join(".git/gh-dags/state.json")).unwrap();
    let (x, y) = (sb.tip("x"), sb.tip("y"));

    let (ok, out) = sb.dags(&["land", "y", "--local"]);
    assert!(
        out.contains("land leaves out x: y doesn't depend on it, so it moved above it")
            && out.contains("`gh dags link y x` lands x with it"),
        "{out}"
    );
    assert!(!ok && out.contains("conflict"), "{out}");

    let out = sb.ok(&["restack", "--abort"]);
    assert!(out.contains("back where it was"), "{out}");
    assert_eq!((sb.tip("x"), sb.tip("y")), (x, y));
    assert_eq!(
        fs::read_to_string(sb.work.join(".git/gh-dags/state.json")).unwrap(),
        state,
        "the layout is back too"
    );
    assert!(!sb.ok(&["view"]).contains("needs restack"));
}

#[test]
fn completion_offers_names_from_the_repo() {
    let sb = Sandbox::new();
    forked(&sb);
    let out = sb.ok(&["__complete", "--", "switch", ""]);
    assert!(
        out.contains("theme\ton auth\n") && out.contains("main\ttrunk\n"),
        "{out}"
    );
    let out = sb.ok(&["__complete", "--", ""]);
    assert!(
        out.contains("up\t") && out.contains("restack\t") && !out.contains("__complete"),
        "{out}"
    );

    // Outside a repository there's nothing to offer, but no error either.
    let out = command(
        env!("CARGO_BIN_EXE_gh-dags"),
        sb._tmp.path(),
        sb._tmp.path(),
    )
    .args(["__complete", "--", "switch", ""])
    .output()
    .unwrap();
    assert!(out.status.success() && out.stdout.is_empty());
}

#[test]
fn fish_completion_survives_ghs_own_script() {
    if !has("fish") {
        eprintln!("fish isn't installed; skipping");
        return;
    }
    let sb = Sandbox::new();
    forked(&sb);
    // Installed the documented way: as fish's gh.fish, which gh's script
    // (erasing every gh rule first) shares with ours.
    let script = sb.ok(&["completion", "fish"]);
    let dir = sb._tmp.path().join("config/fish/completions");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("gh.fish"), script).unwrap();

    let out = sb.shell("fish", "complete -C 'gh dags switch '");
    assert!(
        out.contains("theme\ton auth") && out.contains("login\ton theme"),
        "{out}"
    );
    let out = sb.shell("fish", "complete -C 'gh dags new x --on auth,'");
    assert!(out.contains("auth,theme"), "{out}");
    let out = sb.shell("fish", "complete -C 'gh '");
    assert!(
        out.contains("pr") && !out.contains("theme"),
        "gh's own completion still works: {out}"
    );
}

#[test]
fn bash_completion_hands_other_commands_to_gh() {
    if !has("bash") {
        return;
    }
    let sb = Sandbox::new();
    forked(&sb);
    let script = sb.ok(&["completion", "bash"]);
    let run = |words: &str, cword: usize| {
        sb.shell(
            "bash",
            &format!(
                "{script}\nCOMP_WORDS=({words}); COMP_CWORD={cword}; _gh_dags_wrap; printf '%s\\n' \"${{COMPREPLY[@]}}\""
            ),
        )
    };
    let out = run("gh dags switch th", 3);
    assert_eq!(out.trim(), "theme");
    let out = run("gh pr ''", 2);
    assert_eq!(out.split_whitespace().collect::<Vec<_>>(), ["pr", "repo"]);
}

#[test]
fn zsh_completion_script_parses() {
    if !has("zsh") {
        return;
    }
    let sb = Sandbox::new();
    let script = sb.ok(&["completion", "zsh"]);
    let path = sb._tmp.path().join("gh-dags.zsh");
    fs::write(&path, script).unwrap();
    let out = Command::new("zsh").arg("-n").arg(&path).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A change without a PR yet, linked in under a stacked PR: submit has to
/// free the stacked PR before retargeting it. (Found while formalizing the
/// retarget order in Lean: the pre-push plan only looked at stacks up to their
/// first PR-less change, so it missed this one.)
#[test]
fn submit_frees_a_stacked_pr_before_retargeting_it() {
    let sb = Sandbox::new();
    sb.ok(&["new", "m"]);
    sb.commit_file("m", "x\n", "m");
    sb.ok(&["new", "n"]);
    sb.commit_file("n", "x\n", "n");
    sb.ok(&["submit"]);
    assert_eq!(sb.stack(1), [1, 2]);

    sb.git(&["checkout", "-q", "main"]);
    sb.ok(&["new", "x"]);
    sb.commit_file("x", "x\n", "x");
    sb.ok(&["link", "m", "x"]);
    let out = sb.ok(&["submit"]);
    assert!(out.contains("retargeted #1 m → x"), "{out}");
    assert_eq!(sb.pr_base(1), "x");
    assert_eq!(sb.stack(2), [3, 1, 2]);
    assert!(sb.github().get("implicitly_merged").is_none());
}

/// `view --json` minus what may differ between clones: creation order and
/// the order stacks are listed in.
fn comparable(sb: &Sandbox) -> serde_json::Value {
    let mut v: serde_json::Value = serde_json::from_str(&sb.ok(&["view", "--json"])).unwrap();
    v["next_seq"] = serde_json::json!(0);
    for c in v["changes"].as_object_mut().unwrap().values_mut() {
        c.as_object_mut().unwrap().remove("seq");
    }
    v["stacks"]
        .as_array_mut()
        .unwrap()
        .sort_by_key(|s| s["changes"][0].as_str().unwrap().to_string());
    v
}

#[test]
fn new_names_its_deps_and_submit_names_each_parked_change_once() {
    let sb = Sandbox::new();
    for name in ["a", "b", "x"] {
        sb.git(&["checkout", "-q", "main"]);
        sb.ok(&["new", name]);
        sb.commit_file(name, &format!("{name}\n"), name);
    }
    sb.ok(&["new", "c", "--on", "a,b", "--park"]);
    sb.commit_file("c", "c\n", "c");
    sb.ok(&["new", "d", "--on", "c,x", "--park"]);
    sb.commit_file("d", "d\n", "d");
    let out = sb.ok(&["submit"]);
    for line in [
        "kept c local: it's parked on a ⊕ b",
        "kept d local: it's parked on c ⊕ x",
    ] {
        assert!(out.contains(line), "missing {line:?} in:\n{out}");
    }
    assert!(!out.contains("kept c, d"), "{out}");

    // Deps already in one line: the new change names them all.
    sb.ok(&["move", "x", "--onto", "a"]);
    let out = sb.ok(&["new", "f", "--on", "a,x", "--no-checkout"]);
    assert!(out.contains("layout: f on x ← a, x"), "{out}");
}

#[test]
fn import_rebuilds_the_dag_in_another_clone() {
    let a = Sandbox::new();
    a.ok(&["new", "auth"]);
    a.commit_file("auth", "x\n", "auth");
    a.ok(&["new", "tests"]);
    a.commit_file("tests", "x\n", "tests");
    a.git(&["checkout", "-q", "main"]);
    a.ok(&["new", "theme"]);
    a.commit_file("theme", "x\n", "theme");
    a.ok(&["new", "login", "--on", "auth,theme"]);
    a.commit_file("login", "x\n", "login");
    a.git(&["checkout", "-q", "main"]);
    a.ok(&["new", "docs"]);
    a.commit_file("docs", "x\n", "docs");
    // main ← auth ← tests, theme ← login a spur on auth, docs alone.
    a.ok(&["submit", "--all"]);

    let b = a.another_clone("work2");
    let out = b.ok(&["import", "--all"]);
    assert!(out.contains("imported"), "{out}");
    assert_eq!(
        comparable(&b),
        comparable(&a),
        "the same DAG, PRs and fork points"
    );
    assert!(b.ok(&["restack"]).contains("already in place"));

    // One PR brings what it needs and sits on, and nothing else.
    let login = serde_json::from_str::<serde_json::Value>(&a.ok(&["view", "--json"])).unwrap()["changes"]["login"]["pr"]
        .as_u64()
        .unwrap()
        .to_string();
    let c = a.another_clone("work3");
    c.ok(&["import", &login]);
    let tracked: Vec<String> = comparable(&c)["changes"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(tracked, ["auth", "login", "theme"]);
    let (ok, out) = c.dags(&["import", &login]);
    assert!(!ok && out.contains("already tracked"), "{out}");

    // The importing clone carries on from there.
    b.git(&["checkout", "-q", "auth"]);
    b.commit_file("auth", "y\n", "auth v2");
    assert!(b.ok(&["restack"]).contains("restacked"));
    let out = b.ok(&["submit", "--all"]);
    assert!(out.contains("pushed auth"), "{out}");
    assert!(b.github().get("implicitly_merged").is_none());
}

#[test]
fn checkout_imports_a_pr_then_switches_to_it() {
    let a = Sandbox::new();
    a.ok(&["new", "base"]);
    a.commit_file("base", "x\n", "base");
    a.ok(&["new", "top"]);
    a.commit_file("top", "x\n", "top");
    a.ok(&["submit"]);

    let b = a.another_clone("work2");
    let out = b.ok(&["checkout", "2"]);
    assert!(
        out.contains("imported base, top") && out.contains("on top"),
        "{out}"
    );
    assert_eq!(b.branch(), "top");
    let out = b.ok(&["checkout", "1"]);
    assert!(
        !out.contains("imported") && out.contains("on base"),
        "already here: {out}"
    );
    assert_eq!(b.branch(), "base");
}
