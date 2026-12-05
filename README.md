# gh-dags

Stacked PRs for branches with more than one dependency.

> Built mostly with coding agents, as a personal tool. I'd rather use it on
> projects I care about than polish every line here. If you build it more
> properly, let me know :)

GitHub Stacks only do straight lines. `gh dags` tracks the real dependency
DAG, lays it out as stacks GitHub can show, and keeps it rebased.

```
$ gh dags new login --on auth,theme
layout: login on theme ← auth, theme
layout: theme now on auth (was main) · ordering only
restacked theme, login

$ gh dags
main
├── ○ auth           #12
│   ├── ○ auth-tests #15
│   └── ○ theme      #13  ⚠ ordered after auth (independent)
│       └── ◉ login  #14  ← auth, theme
└── ○ docs           #16
```

`login` needs `auth` and `theme`, so `theme` was moved onto `auth` to make one
line. ⚠ marks that order as layout-only.

## Install

```bash
gh extension install TenzonUltra/gh-dags
```

Prebuilt for Linux and macOS (x86-64 and arm64); update with
`gh extension upgrade dags`. Needs git 2.38+. On git 2.54+ restacks run in
memory, and on older gits they use `git rebase`.

To build from source instead (Rust 1.88+):

```bash
cargo build --release
mkdir -p ~/.local/share/gh/extensions/gh-dags
ln -sf "$PWD/target/release/gh-dags" ~/.local/share/gh/extensions/gh-dags/gh-dags
```

## With Claude, Codex or Antigravity

A skill teaches the agent to work through `gh dags` instead of rebasing and
pushing by hand. Install it as a Claude Code plugin:

```bash
claude plugin install gh-dags --marketplace TenzonUltra/gh-dags
```

Or `gh dags skill install` writes the copy that matches your gh-dags to
`~/.claude/skills/` (`--project` for this repo's `.claude/skills/`).
`--agent codex,antigravity` installs it for those instead (or as well, with
`claude` in the list). Each release also attaches `gh-dags-skill.zip`, for
uploading to claude.ai.

## Use

```
gh dags init
gh dags new <name> [--on a,b] [--park]
gh dags submit
gh dags sync
gh dags land <change>
```

Also: `view`, `track`, `untrack`, `local`, `link`, `unlink`, `move`, `restack`, `switch`,
`up`, `down`, `top`, `bottom`, `trunk`, `completion <fish|zsh|bash>`,
`import` (rebuild a submitted DAG on another clone), `checkout <pr>`.
`restack`, `submit`, and `sync` act on the current change's line (what it
sits on, it, and what's on it) and leave other lines alone; `--all` covers
everything. `sync` and `land` take `--delete-merged` to delete landed branches here and
on GitHub (`git config gh-dags.deleteMerged true` makes it the default).
For a worktree per change, `gh dags new <name> --worktree <path>`, and
navigation takes `--print-path`: `cd "$(gh dags up --print-path)"`.

## More

[DESIGN.md](DESIGN.md) for the model, [VERIFICATION.md](VERIFICATION.md) for
testing. Merge queues and required checks are untested.
