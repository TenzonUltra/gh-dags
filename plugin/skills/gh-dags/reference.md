# gh-dags commands

Run `gh dags <command> --help` for the full text of any of these.

## Setting up

| Command | What it does |
|---|---|
| `gh dags init [--trunk <branch>] [--remote <name>]` | Start tracking changes in this repository |
| `gh dags import [<pr>…] [--all]` | Rebuild a DAG that gh-dags submitted (from another clone or machine) from its PRs |
| `gh dags checkout <pr>` | Switch to a PR's change, importing its DAG first if needed |
| `gh dags track <branch> [--on a,b] [--park]` | Adopt an existing branch as a change |
| `gh dags untrack <change>` | Stop tracking a change; the branch stays |
| `gh dags local <change> [--off]` | Keep a change local as work in progress: no PR, never pushed, and it never holds up `submit`, `sync`, or `land`. What's stacked on it stays local too. `--off` lets it get its PR |

## Making and reshaping changes

| Command | What it does |
|---|---|
| `gh dags new <name> [--on a,b] [--park] [-m <msg>] [--no-checkout \| --worktree <path>]` | New change on its deps (default: the current change) |
| `gh dags link <change> <dep>…` | Add dependencies |
| `gh dags unlink <change> <dep>…` | Remove dependencies; the layout stays put |
| `gh dags move <change> --onto <change-or-trunk>` | Move a change and everything on it |
| `gh dags restack [<change>] [--upstack \| --downstack \| --all] [--trunk]` | Rebase the change's line (what it's on, it, and what's on it; default: the current change) onto their parents. Other lines stay put, and so does a change on trunk unless `--trunk`. `--all`: every change, onto the newest trunk |
| `gh dags restack --continue` / `gh dags restack --abort` | Finish or undo a restack stopped on a conflict |

## Looking and moving around

| Command | What it does |
|---|---|
| `gh dags view [--json]` | The layout, or the full state as JSON (the default command), with where each change stands: worktree, dirty, needs restack |
| `gh dags up [<n>]`, `gh dags down [<n>]` | The change above or below this one |
| `gh dags top`, `gh dags bottom`, `gh dags trunk` | The top or bottom of this stack, or the trunk |
| `gh dags switch <change>` | Switch to a change by name |

Every navigation command takes `--print-path`: it prints the path of the
worktree that has the change (another one's, or this one's after switching),
and nothing else on stdout.

## GitHub

| Command | What it does |
|---|---|
| `gh dags submit [<change>] [--downstack \| --all] [--ready] [--take-over <changes>]` | Push the change's line (default: the current change), open PRs (drafts unless `--ready`), and match GitHub's stacks to the layout. `--downstack` leaves out what's stacked on the change; `--all` is every change. `--take-over` pushes over a branch gh-dags didn't push, or one that diverged, and adopts its open PR |
| `gh dags sync [<change>] [--downstack \| --all] [--delete-merged]` | Absorb every merge, then bring the change's line up to date (default: the current change): take GitHub's rebases, restack onto the new trunk, and update its PRs. It names branches in other lines that changed on GitHub. `--delete-merged` then deletes landed branches here and on GitHub (default: `git config gh-dags.deleteMerged`) |
| `gh dags land <change> [--method squash\|merge\|rebase] [--local] [--delete-merged]` | Move a change and what it needs to the bottom, then merge them. If that means reordering or pushing first, it does that and asks for a second run once CI is green. `--local` only reorders |

## Messages worth knowing

- `isn't tracked; pass --on, or gh dags track <branch> first`: the current
  branch isn't a change.
- `a restack is in progress`: run `gh dags restack --continue` or
  `gh dags restack --abort`.
- `can't go on … yet: it still has …'s commits`: a scoped restack would drop
  commits. Use the `gh dags restack <change> --downstack` it suggests.
- `kept … local: it's parked on …`: parked changes get no PR yet.
- `… changed both here and on GitHub`: each side has commits the other lacks.
  The message counts them, and gives the commands to keep both or only yours.
  Pick one with the user. (`sync` reconciles a rebase GitHub made by itself.)
- `… is already on origin, and gh-dags never pushed it`: someone else's
  branch. `gh dags submit --take-over <change>` replaces it; ask first.
- `kept …: it has commits that didn't land` (after `--delete-merged`): the
  branch got commits after its PR merged. Ask the user what they're for.
- `kept …: it's checked out in …` or `kept … on origin: #N is based on it`:
  deleted by a later `gh dags sync --delete-merged` once that's no longer so.
