# GitHub Actions for Lathe

A right-dock panel for GitHub Actions in the repository open in the current
Lathe window. The newest run on your current branch shows in the status bar.

When the window has more than one folder with a GitHub remote, the repository
name at the top becomes a dropdown to switch between them. Two folders of the
same repository (worktrees) show their folder name too. Folders on other hosts
(Bitbucket, GitLab) never appear: they have no GitHub Actions. GitHub here
means github.com, GitHub Enterprise Cloud (`*.ghe.com`), and any GitHub
Enterprise Server gh is signed in to.

The panel remembers your picks across restarts: each window opens on the
repository you chose most recently among its folders, and a repository keeps
the account you chose for it. They're saved in `gh-actions-state.json` in the
extension's own folder (Lathe's `extensions/work/gh-actions`).

It drives the [`gh`](https://cli.github.com) CLI, so it uses whatever
`gh auth login` you already have. Nothing to configure.

## Setup

The panel opens with a **Setup** checklist, the way the Codacy extension does.
It shows "Setup · ready" and stays closed when everything works, and opens by
itself when something needs attention:

1. **GitHub CLI**: `gh` is installed and on the PATH Lathe started with. If
   not, it links to cli.github.com (on a Mac, `brew install gh`). Restart Lathe
   afterwards.
2. **Repository**: an open folder has a GitHub `origin` remote.
3. **GitHub account**: gh is signed in to the repository's host. **Sign In**
   runs `gh auth login` in a terminal.
4. **Actions access**: an account can read the repository's runs.

### Several GitHub accounts

gh can be signed in to several accounts on one host (`gh auth login` once per
account). The panel picks the account per repository instead of switching
gh's active one, so a work repository and a personal one can be open in two
windows at once:

- It tries gh's active account, then your other signed-in accounts, and
  remembers the first that can see the repository.
- It runs gh as that account by passing the account's token (from
  `gh auth token --user`) in `GH_TOKEN` to its own gh commands and terminal
  tasks only. `gh auth switch` is never run, so other windows, terminals and
  git keep using gh's active account.
- With more than one account, Setup shows **Use for this repository** to pick
  one yourself instead of "Automatic".
- If no account can see the repository, **Add Account** signs another one in.
  gh makes a newly added account active; `gh auth switch` changes that back.

**Check Again** re-runs the checks; so does the Refresh button. Until every
step passes, the run and workflow sections stay hidden.

## What it does

The panel has three collapsible sections, split by lines, each with its count:

- **Running**: every queued or in-progress run. On the left of each, a red
  **Stop** and a **Restart** button. Restart cancels the run, waits for it to
  stop, then re-runs it, in a terminal so you can watch. Right-click for Stop,
  Force Stop, Restart, Watch in Terminal and Open on GitHub.
- **Workflows**: the ones you can start come first, each with two buttons on
  the left: a file icon that opens its YAML, and a green **Run** (default
  branch) or a red **Stop** while it has a run going. The latest result shows
  as a colored badge on the right. Right-click for the same actions plus Run on
  your current branch, Restart and Open on GitHub. Workflows with inputs open a
  terminal where gh asks for each one. Workflows that only start on their own
  (pushes, tags, schedules) sit in a collapsed **Automatic only** group.
- **Recent runs**: the last 30 finished runs. A **Branch** dropdown under the
  header picks whose runs to show: all branches, your current one, or the 25
  most recently pushed. "Other branch…" shows a field to type any branch name
  (Enter applies it). For a searchable list of every branch, run
  `GitHub Actions: Show Runs for Branch…` from the command palette. Choosing a
  branch fetches that branch's runs from GitHub, so older ones show too.
  Right-click a run: re-run failed jobs, re-run all jobs, show failed logs,
  open on GitHub.

Runs, jobs and steps are colored by outcome: green check, red cross, blue
spinner arrows while running, yellow clock while queued. Click a run to load
its jobs, and a job to see its steps.

### Refreshing

One `gh run list` call fills both run sections. The workflow list (and reading
the workflow files) only happens on first load, when the repository changes,
and from the Refresh button. Opening the panel, switching windows, clicking
the status item, and stopping or starting something refresh runs only. Expanded
runs re-fetch their jobs only while they're still going.

## Install for development

Needs Lathe with extension API 0.2.0-alpha.5 (v1.30.0-beta or later), `gh` on
your `PATH`, and the `wasm32-wasip2` Rust target. The colored icons and icon
buttons need Lathe's `:tone` icon suffixes and icon-only buttons
([paterschris/lathe#60](https://github.com/paterschris/lathe/pull/60)); on
older builds those icons don't show. With several Lathe windows open, the
status bar item stays per window with
[paterschris/lathe#61](https://github.com/paterschris/lathe/pull/61).

1. Command palette: `lathe: install dev extension`, then pick this folder.
2. Allow the permissions it asks for (`ui:views`, `ui:status`, `ui:prompt`,
   `tasks:spawn`).
3. Open the Extension Panels button in the right dock, or run
   `GitHub Actions: Toggle Actions`.

Package the way the registry CI does with `script/package`.

## Permissions

| Permission | Why |
|---|---|
| `ui:views` | the panel |
| `ui:status` | the status bar item |
| `ui:prompt` | the branch picker command |
| `tasks:spawn` | watching, logs, restarts and workflows with inputs, in a terminal |
| `process:exec` `gh`, `git` | reading runs; finding the folder's `origin` remote, branch and pushed branches |

## Known limits

- Switching Lathe windows doesn't fetch anything. Lathe stops a
  window-change handler after 2 seconds (and pauses an extension that keeps
  running over), and `gh` calls go over the network. The panel shows the new
  window's repository from what it fetched earlier this session, with a note
  and a **Refresh** button, or a **Load** button if it hasn't fetched it yet.
- No auto-refresh while a run is in progress: the extension API has no timer
  yet. Use "Watch in Terminal" for a live run, or hit Refresh. The same goes
  for a run you just stopped or started: refresh to see it move.
- Whether a workflow can be started comes from its file in your working tree,
  read with a small `on:` scanner rather than a YAML parser. If GitHub's copy
  differs, gh reports the error in the panel.
- Repositories come from each open folder's `origin` remote; other remotes
  (e.g. `upstream`) aren't offered. SSH host aliases (e.g.
  `git@github-work:org/repo`) aren't resolved.
