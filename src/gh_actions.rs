//! A right-dock panel for GitHub Actions in the repository open in the
//! current window, in three sections: runs in progress (stop, restart),
//! workflows (start, stop, open), and recent finished runs. Runs expand into
//! jobs, and jobs into steps. Everything goes through the `gh` CLI, so it uses
//! the user's `gh auth`.
//!
//! Icons take a `:tone` suffix (`"check:success"`) that Lathe draws in the
//! theme's color for that tone.

mod github;

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use github::{Job, Repo, Run, Trigger, Workflow};
use lathe_extension_api::{
    ButtonNode, Disclosure, DockSide, ListItemNode, MenuEntry, NodeKind, PickItem, StatusItem,
    SurfaceEvent, TaskReveal, TaskSpec, TextStyle, Tone, ViewBuilder, ViewEvent,
};
use serde::{Deserialize, Serialize};
use zed_extension_api as zed;

const PANEL: &str = "gh-actions";
/// One `gh run list` call feeds both the Running and Recent sections.
const RUN_LIMIT: u32 = 50;
const RECENT_SHOWN: usize = 30;
/// Branches offered in the panel's dropdown; the command's picker gets more.
const BRANCH_CHOICES: u32 = 25;
const BRANCH_PICKER_CHOICES: u32 = 500;
const ALL_BRANCHES: &str = "*all*";
const OTHER_BRANCH: &str = "*other*";
const OTHER_WORKFLOWS: &str = "workflows-automatic";
const SETUP_TOGGLE: &str = "setup-toggle";
const LOAD: &str = "load";
const SETUP_CHECK: &str = "setup-check";
const SETUP_SIGN_IN: &str = "setup-sign-in";
const SETUP_ACCOUNT: &str = "setup-account";
const AUTOMATIC_ACCOUNT: &str = "*automatic*";
/// How long a restart waits for the cancelled run to stop: 150 tries, 2s
/// apart.
const RESTART_WAIT_TRIES: u32 = 150;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    Running,
    Workflows,
    Recent,
}

impl Section {
    fn id(self) -> &'static str {
        match self {
            Self::Running => "section:running",
            Self::Workflows => "section:workflows",
            Self::Recent => "section:recent",
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        [Self::Running, Self::Workflows, Self::Recent]
            .into_iter()
            .find(|section| section.id() == id)
    }
}

/// One step of the Setup checklist.
#[derive(Clone, Debug, Default, PartialEq)]
enum Step {
    /// Not checked yet.
    #[default]
    Unknown,
    /// Done; says how, e.g. the gh version.
    Done(String),
    /// Needs the user; says what's wrong.
    Needed(String),
}

impl Step {
    fn is_done(&self) -> bool {
        matches!(self, Self::Done(_))
    }
}

/// What the panel needs before it can show anything, in order: gh, a
/// GitHub folder, gh signed in to its host, and GitHub letting that account
/// read the repository's Actions.
#[derive(Default)]
struct Setup {
    gh: Step,
    repository: Step,
    signed_in: Step,
    /// The host `signed_in` was checked for.
    signed_in_host: Option<String>,
    access: Step,
}

impl Setup {
    fn steps(&self) -> [&Step; 4] {
        [&self.gh, &self.repository, &self.signed_in, &self.access]
    }

    fn ready(&self) -> bool {
        self.steps().iter().all(|step| step.is_done())
    }

    fn needing_attention(&self) -> usize {
        self.steps()
            .iter()
            .filter(|step| matches!(step, Step::Needed(_)))
            .count()
    }
}

/// The file in the extension's own folder (Lathe gives each extension one
/// as its working directory) that keeps choices across restarts.
const SAVED_FILE: &str = "gh-actions-state.json";
/// How many repository choices to remember.
const SAVED_REPOSITORIES: usize = 50;

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    /// Folders the user picked in the header dropdown, most recent first.
    /// A window shows the most recent one it has open.
    #[serde(default)]
    recent_folders: Vec<String>,
    /// Accounts the user picked for repositories, by `host/owner/name`.
    #[serde(default)]
    account_picks: BTreeMap<String, String>,
}

impl Saved {
    /// What was saved last session; nothing when there's no file yet or it
    /// can't be read, since choices are only a convenience.
    fn load() -> Self {
        match std::fs::read_to_string(SAVED_FILE) {
            Ok(json) => serde_json::from_str(&json).unwrap_or_else(|error| {
                eprintln!("GitHub Actions: ignoring {SAVED_FILE}: {error}");
                Self::default()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                eprintln!("GitHub Actions: couldn't read {SAVED_FILE}: {error}");
                Self::default()
            }
        }
    }

    fn save(&self) {
        let result = serde_json::to_string_pretty(self)
            .map_err(|error| error.to_string())
            .and_then(|json| std::fs::write(SAVED_FILE, json).map_err(|error| error.to_string()));
        if let Err(error) = result {
            eprintln!("GitHub Actions: couldn't save {SAVED_FILE}: {error}");
        }
    }

    fn remember_folder(&mut self, folder: &str) {
        self.recent_folders.retain(|recent| recent != folder);
        self.recent_folders.insert(0, folder.to_string());
        self.recent_folders.truncate(SAVED_REPOSITORIES);
    }

    /// The most recently picked of `repos`, or the window's first.
    fn choose<'a>(&self, repos: &'a [Repo]) -> Option<&'a Repo> {
        self.recent_folders
            .iter()
            .find_map(|folder| repos.iter().find(|repo| &repo.folder == folder))
            .or_else(|| repos.first())
    }
}

/// A repository's data as the panel last showed it, so switching back to a
/// window that shows it needs no network calls.
struct Snapshot {
    repo: Repo,
    runs: Vec<Run>,
    workflows: Vec<(Workflow, Trigger)>,
    workflows_loaded: bool,
    expanded_runs: BTreeMap<u64, Result<Vec<Job>, String>>,
    expanded_jobs: BTreeSet<u64>,
    stopping: BTreeSet<u64>,
    branch_filter: Option<String>,
    branch_runs: Vec<Run>,
    branches: Vec<String>,
    access: Step,
}

/// How current the shown repository's data is.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Freshness {
    /// Fetched by the last refresh.
    #[default]
    Fresh,
    /// From the cache, after switching windows.
    Cached,
    /// Switched to by changing windows and never fetched this session.
    NotLoaded,
}

#[derive(Default)]
struct State {
    /// Earlier repositories' data, by folder.
    cache: BTreeMap<String, Snapshot>,
    freshness: Freshness,
    setup: Setup,
    /// Whether the user opened or closed the Setup checklist. Until then it
    /// is open exactly when something needs attention.
    setup_expanded: Option<bool>,
    /// The accounts gh is signed in to on the repository's host.
    accounts: Vec<github::Account>,
    /// Every account gh is signed in to, by host; fetched with the sign-in
    /// check. Its hosts also count as GitHub Enterprise servers.
    gh_accounts: Option<BTreeMap<String, Vec<github::Account>>>,
    /// The account found to work for a repository, tried first next time.
    account_found: BTreeMap<String, String>,
    /// Tokens of accounts that aren't gh's active one, by `login@host`,
    /// fetched once per session from gh's keyring.
    tokens: BTreeMap<String, github::Token>,
    /// The repository the panel shows, with its current branch.
    repo: Option<Repo>,
    /// Every open folder with a GitHub remote, for the header's dropdown.
    repos: Vec<Repo>,
    /// What's kept between sessions in the extension's own folder.
    saved: Saved,
    /// The newest runs on every branch, newest first, running or not.
    runs: Vec<Run>,
    /// Fetched on the first refresh, when the repository changes, and from
    /// the Refresh button: workflows rarely change, and listing them plus
    /// reading their files is the slow part of a refresh.
    workflows: Vec<(Workflow, Trigger)>,
    workflows_loaded: bool,
    /// Jobs of the expanded runs. A refresh re-fetches only those of runs
    /// still going; a finished run's jobs don't change.
    expanded_runs: BTreeMap<u64, Result<Vec<Job>, String>>,
    expanded_jobs: BTreeSet<u64>,
    collapsed_sections: BTreeSet<Section>,
    show_automatic_workflows: bool,
    /// Runs the user stopped that GitHub still reports as running.
    stopping: BTreeSet<u64>,
    /// The branch Recent runs shows, or none for every branch.
    branch_filter: Option<String>,
    /// That branch's runs, fetched with `gh run list -b` so older runs show
    /// too, not only those among the newest on every branch.
    branch_runs: Vec<Run>,
    /// Remote branches for the dropdown, most recent first.
    branches: Vec<String>,
    /// Whether the "type a branch" field is showing.
    typing_branch: bool,
    loading: bool,
    error: Option<String>,
    /// What the last action did, e.g. "Started Release".
    notice: Option<String>,
    /// Whether the panel is open. Fetching is skipped while it isn't.
    shown: bool,
}

impl State {
    fn active_runs(&self) -> impl Iterator<Item = &Run> {
        self.runs.iter().filter(|run| run.is_active())
    }

    fn recent_runs(&self) -> impl Iterator<Item = &Run> {
        let runs = if self.branch_filter.is_some() {
            &self.branch_runs
        } else {
            &self.runs
        };
        runs.iter()
            .filter(|run| !run.is_active())
            .take(RECENT_SHOWN)
    }

    fn workflow_runs(&self, workflow_id: u64) -> impl Iterator<Item = &Run> {
        self.runs
            .iter()
            .filter(move |run| run.workflow_database_id == workflow_id)
    }

    fn find_run(&self, run_id: u64) -> Option<&Run> {
        self.runs
            .iter()
            .chain(&self.branch_runs)
            .find(|run| run.database_id == run_id)
    }

    fn find_workflow(&self, workflow_id: u64) -> Option<(Workflow, Trigger)> {
        self.workflows
            .iter()
            .find(|(workflow, _)| workflow.id == workflow_id)
            .cloned()
    }

    fn run_name(&self, run_id: u64) -> String {
        self.find_run(run_id)
            .map_or(format!("run {run_id}"), |run| {
                format!("{} #{}", run.workflow_name, run.number)
            })
    }
}

/// How a run, job or step is doing, as an icon, a tone and a word.
fn outcome(status: &str, conclusion: &str) -> (&'static str, Tone, String) {
    match status {
        "completed" => match conclusion {
            "success" => ("check", Tone::Success, "succeeded".into()),
            "failure" | "timed_out" | "startup_failure" => {
                ("x_circle", Tone::Error, conclusion.replace('_', " "))
            }
            "cancelled" => ("stop", Tone::Neutral, "cancelled".into()),
            "skipped" | "neutral" => ("dash", Tone::Neutral, conclusion.into()),
            "action_required" => ("warning", Tone::Warning, "action required".into()),
            other => ("circle", Tone::Neutral, other.replace('_', " ")),
        },
        "in_progress" => ("arrow_circle", Tone::Accent, "running".into()),
        other => ("clock", Tone::Warning, other.replace('_', " ")),
    }
}

/// An icon string with Lathe's tone suffix. Neutral icons stay muted.
fn toned(icon: &str, tone: Tone) -> String {
    let suffix = match tone {
        Tone::Neutral => return icon.to_string(),
        Tone::Accent => "accent",
        Tone::Success => "success",
        Tone::Warning => "warning",
        Tone::Error => "error",
    };
    format!("{icon}:{suffix}")
}

fn outcome_icon(status: &str, conclusion: &str) -> String {
    let (icon, tone, _) = outcome(status, conclusion);
    toned(icon, tone)
}

/// Longest label and detail a row shows. Lathe's scroll area grows to its
/// widest row and scrolls sideways, so one long row would push every row's
/// right-hand column (badges, branches, counts) out of view. Cut text keeps
/// its full form in the row's tooltip.
const MAX_LABEL: usize = 36;
const MAX_DETAIL: usize = 22;

/// `text` cut to `max` characters, ending in an ellipsis when cut.
fn fit(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", kept.trim_end())
}

/// Like [`fit`], but keeps the end, where branch names differ
/// (`gha-deploy/…/staging-v2`).
fn fit_end(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let kept: String = text.chars().skip(count - max.saturating_sub(1)).collect();
    format!("…{}", kept.trim_start())
}

/// Adds `full` to the tooltip when the row shows a cut version of it.
fn note_full(tooltip: &mut Option<String>, shown: &str, full: &str) {
    if shown == full {
        return;
    }
    *tooltip = Some(match tooltip.take() {
        Some(existing) => format!("{full}\n{existing}"),
        None => full.to_string(),
    });
}

/// `2026-12-15T20:59:16Z` as `2026-12-15 20:59 UTC`.
fn short_time(timestamp: &str) -> String {
    match timestamp.get(..16) {
        Some(minutes) => format!("{} UTC", minutes.replace('T', " ")),
        None => timestamp.to_string(),
    }
}

struct Item {
    id: String,
    label: String,
    detail: Option<String>,
    icon: Option<String>,
    tooltip: Option<String>,
    indent: u8,
    disclosure: Disclosure,
    menu: Vec<(String, String)>,
}

impl Item {
    fn new(id: String, label: String) -> Self {
        Self {
            id,
            label,
            detail: None,
            icon: None,
            tooltip: None,
            indent: 0,
            disclosure: Disclosure::None,
            menu: Vec::new(),
        }
    }

    fn node(self) -> NodeKind {
        NodeKind::ListItem(ListItemNode {
            id: self.id,
            label: self.label,
            detail: self.detail,
            icon: self.icon,
            tooltip: self.tooltip,
            selected: false,
            disabled: false,
            indent: self.indent,
            disclosure: self.disclosure,
            menu: self
                .menu
                .into_iter()
                .map(|(id, label)| MenuEntry { id, label })
                .collect(),
        })
    }
}

fn menu(entries: &[(&str, &str)]) -> Vec<(String, String)> {
    entries
        .iter()
        .map(|(id, label)| (id.to_string(), label.to_string()))
        .collect()
}

/// Whether the workflow's file was found in the open folder. GitHub-managed
/// workflows (Pages, Dependabot) have no file at all.
fn has_local_file(workflow: &Workflow, trigger: Trigger) -> bool {
    workflow.path.starts_with(".github/") && trigger != Trigger::Unknown
}

/// A compact icon-only button.
fn icon_button(id: String, icon: String, tooltip: String, disabled: bool) -> NodeKind {
    NodeKind::Button(ButtonNode {
        id,
        label: String::new(),
        icon: Some(icon),
        tooltip: Some(tooltip),
        disabled,
    })
}

fn disclosure(expanded: bool) -> Disclosure {
    if expanded {
        Disclosure::Expanded
    } else {
        Disclosure::Collapsed
    }
}

fn draw(state: &State) -> lathe_extension_api::Result<()> {
    draw_status_item(state)?;
    if !state.shown {
        return Ok(());
    }
    let mut view = ViewBuilder::column();
    view.nested(true, |row| {
        row.icon("github");
        match &state.repo {
            Some(repo) if state.repos.len() > 1 => {
                let options = repo_options(&state.repos);
                let options: Vec<(&str, &str)> = options
                    .iter()
                    .map(|(value, label)| (value.as_str(), label.as_str()))
                    .collect();
                row.select("repo", &options, Some(&repo.folder));
            }
            Some(repo) => {
                row.text(&repo.display_name(), TextStyle::Heading);
            }
            None => {
                row.text("GitHub Actions", TextStyle::Heading);
            }
        }
        row.spacer();
        if state.loading {
            row.progress(None, None);
        }
        row.push(icon_button(
            "refresh".into(),
            "rotate_cw".into(),
            "Refresh runs and workflows".into(),
            state.loading,
        ));
    });
    if let Some(error) = &state.error {
        view.toned_text(error, TextStyle::Body, Tone::Error);
    }
    if let Some(notice) = &state.notice {
        view.text(notice, TextStyle::Muted);
    }
    if let Some(repo) = &state.repo {
        let message = match state.freshness {
            Freshness::Fresh => None,
            Freshness::Cached => Some((
                "Showing runs from before you switched windows.".to_string(),
                "Refresh",
            )),
            Freshness::NotLoaded => Some((
                format!("{} hasn't loaded yet.", repo.display_name()),
                "Load",
            )),
        };
        if let Some((message, action)) = message {
            view.nested(true, |row| {
                row.text(&message, TextStyle::Muted).spacer();
                row.push(NodeKind::Button(ButtonNode {
                    id: LOAD.into(),
                    label: action.into(),
                    icon: Some("rotate_cw".into()),
                    tooltip: Some("Fetch runs and workflows from GitHub".into()),
                    disabled: state.loading,
                }));
            });
        }
    }
    view.divider();
    draw_setup(&mut view, state);
    if state.setup.ready() && state.repo.is_some() {
        view.scrolling(|list| {
            list.divider();
            draw_running(list, state);
            list.divider();
            draw_workflows(list, state);
            list.divider();
            draw_recent(list, state);
        });
    }
    lathe_extension_api::update_view(PANEL, &view.build())
}

fn draw_setup(view: &mut ViewBuilder, state: &State) {
    let setup = &state.setup;
    let attention = setup.needing_attention();
    let expanded = state.setup_expanded.unwrap_or(attention > 0);
    let summary = if setup.ready() {
        "Setup · ready".to_string()
    } else if attention == 0 {
        "Setup · checking…".to_string()
    } else if attention == 1 {
        "Setup · 1 step needs attention".to_string()
    } else {
        format!("Setup · {attention} steps need attention")
    };
    let mut header = Item::new(SETUP_TOGGLE.into(), summary);
    header.icon = Some(if setup.ready() {
        toned("check", Tone::Success)
    } else if attention > 0 {
        toned("warning", Tone::Warning)
    } else {
        "circle".to_string()
    });
    header.disclosure = disclosure(expanded);
    view.push(header.node());
    if !expanded {
        return;
    }

    let host = setup.signed_in_host.as_deref().unwrap_or("github.com");
    let steps: [(&str, &Step, &str); 4] = [
        ("GitHub CLI", &setup.gh, "checked first"),
        ("Repository", &setup.repository, "checked once gh works"),
        (
            "GitHub account",
            &setup.signed_in,
            "checked once a repository is found",
        ),
        (
            "Actions access",
            &setup.access,
            "checked once gh is signed in",
        ),
    ];
    for (name, step, unknown) in steps {
        let (icon, detail) = match step {
            Step::Done(detail) => (toned("check", Tone::Success), detail.as_str()),
            Step::Needed(_) => (toned("warning", Tone::Warning), "needs attention"),
            Step::Unknown => ("circle".to_string(), unknown),
        };
        let mut item = Item::new(format!("setup-step:{name}"), name.into());
        item.icon = Some(icon);
        let shown = fit_end(detail, MAX_DETAIL + 10);
        note_full(&mut item.tooltip, &shown, detail);
        item.detail = Some(shown);
        view.push(item.node());
        if name == "GitHub account" {
            draw_account_picker(view, state);
        }

        let Step::Needed(problem) = step else {
            continue;
        };
        view.toned_text(problem, TextStyle::Muted, Tone::Warning);
        match name {
            "GitHub CLI" => {
                view.markdown(
                    "The panel gets everything through the GitHub CLI. Install it from \
                     [cli.github.com](https://cli.github.com) (on a Mac, `brew install gh`). \
                     Lathe reads your PATH when it starts, so quit Lathe completely and reopen \
                     it afterwards.",
                );
            }
            "Repository" => {
                view.markdown(
                    "Open a folder that's a clone of a GitHub repository. The panel reads each \
                     folder's `origin` remote. SSH host aliases such as \
                     `git@github-work:org/repo` aren't supported yet.",
                );
            }
            "GitHub account" => {
                view.markdown(&format!(
                    "**Sign In** runs `gh auth login --hostname {host}` in a terminal. Follow \
                     its prompts, then check again."
                ));
                view.button(SETUP_SIGN_IN, "Sign In", Some("github"));
            }
            _ => {
                view.markdown(&format!(
                    "If this repository belongs to another GitHub account, **Add Account** signs \
                     it in to gh too (`gh auth login --hostname {host}` in a terminal). gh keeps \
                     every account it's signed in to, and this panel uses whichever can see \
                     each repository, so other windows keep working with theirs. gh makes the \
                     new account its active one; `gh auth switch` changes that back."
                ));
                view.button(SETUP_SIGN_IN, "Add Account", Some("github"));
            }
        }
        view.button(SETUP_CHECK, "Check Again", Some("rotate_cw"));
    }
}

/// When gh has several accounts on the host, a dropdown to choose which one
/// this repository uses. "Automatic" tries them until one can see it.
fn draw_account_picker(view: &mut ViewBuilder, state: &State) {
    let usable: Vec<&github::Account> = state
        .accounts
        .iter()
        .filter(|account| account.problem.is_none())
        .collect();
    let Some(repo) = &state.repo else {
        return;
    };
    if usable.len() < 2 {
        return;
    }
    let mut options = vec![(AUTOMATIC_ACCOUNT.to_string(), "Automatic".to_string())];
    options.extend(usable.iter().map(|account| {
        let label = if account.active {
            format!("{} (gh's active account)", account.login)
        } else {
            account.login.clone()
        };
        (account.login.clone(), label)
    }));
    let options: Vec<(&str, &str)> = options
        .iter()
        .map(|(value, label)| (value.as_str(), label.as_str()))
        .collect();
    let selected = state
        .saved
        .account_picks
        .get(&repo.gh_repo())
        .map_or(AUTOMATIC_ACCOUNT, String::as_str);
    view.nested(true, |row| {
        row.text("Use for this repository", TextStyle::Muted)
            .select(SETUP_ACCOUNT, &options, Some(selected));
    });
}

/// The header dropdown's options, one per folder: `owner/name`, with the
/// folder's name added when two folders hold the same repository (worktrees).
fn repo_options(repos: &[Repo]) -> Vec<(String, String)> {
    repos
        .iter()
        .map(|repo| {
            let name = repo.display_name();
            let shared = repos
                .iter()
                .filter(|other| other.display_name() == name)
                .count()
                > 1;
            let label = if shared {
                let folder = repo
                    .folder
                    .rsplit(['/', '\\'])
                    .next()
                    .unwrap_or(&repo.folder);
                format!("{name} ({folder})")
            } else {
                name
            };
            (repo.folder.clone(), label)
        })
        .collect()
}

/// A section's header row, with its count at the right. Returns whether the
/// section is expanded.
fn draw_section(
    list: &mut ViewBuilder,
    state: &State,
    section: Section,
    label: &str,
    count: usize,
) -> bool {
    let expanded = !state.collapsed_sections.contains(&section);
    let mut header = Item::new(section.id().into(), label.into());
    header.detail = Some(count.to_string());
    header.disclosure = disclosure(expanded);
    list.push(header.node());
    expanded
}

fn draw_running(list: &mut ViewBuilder, state: &State) {
    let active: Vec<&Run> = state.active_runs().collect();
    if !draw_section(list, state, Section::Running, "Running", active.len()) {
        return;
    }
    if active.is_empty() {
        list.text("Nothing running.", TextStyle::Muted);
        return;
    }
    for run in active {
        let stopping = state.stopping.contains(&run.database_id);
        list.nested(true, |row| {
            row.push(icon_button(
                format!("stop:{}", run.database_id),
                toned("stop", if stopping { Tone::Neutral } else { Tone::Error }),
                if stopping {
                    "Stopping…".into()
                } else {
                    "Stop this run".into()
                },
                stopping,
            ));
            row.push(icon_button(
                format!("restart:{}", run.database_id),
                toned("rerun", Tone::Accent),
                "Restart: stop this run, wait for it, then run it again (in a terminal)".into(),
                false,
            ));
            let mut item = run_item(state, run, 0);
            item.menu = menu(&[
                ("stop", "Stop"),
                ("force-stop", "Force Stop"),
                ("restart", "Restart"),
                ("watch", "Watch in Terminal"),
                ("web", "Open on GitHub"),
            ]);
            row.push(item.node());
        });
        draw_jobs(list, state, run);
    }
}

fn draw_workflows(list: &mut ViewBuilder, state: &State) {
    let count = state.workflows.len();
    if !draw_section(list, state, Section::Workflows, "Workflows", count) {
        return;
    }
    if !state.workflows_loaded {
        list.text("Loading workflows…", TextStyle::Muted);
        return;
    }
    if state.workflows.is_empty() {
        list.text("No enabled workflows.", TextStyle::Muted);
        return;
    }
    // Workflows that can only start on their own (pushes, tags, schedules)
    // go in a group below, so every row in the main list has a play button.
    let (startable, automatic): (Vec<_>, Vec<_>) = state
        .workflows
        .iter()
        .partition(|(_, trigger)| *trigger != Trigger::NotManual);
    for (workflow, trigger) in startable {
        draw_workflow(list, state, workflow, *trigger);
    }
    if automatic.is_empty() {
        return;
    }
    // Drawn exactly like a section header, so its arrow and count line up
    // with "Workflows" above it, and the workflows under it line up with
    // the ones above.
    let mut group = Item::new(OTHER_WORKFLOWS.into(), "Automatic only".into());
    group.detail = Some(automatic.len().to_string());
    group.tooltip = Some(
        "Workflows without a workflow_dispatch trigger. They start on their own events \
         (pushes, tags, schedules), so they can't be run from here."
            .into(),
    );
    group.disclosure = disclosure(state.show_automatic_workflows);
    list.push(group.node());
    if state.show_automatic_workflows {
        for (workflow, trigger) in automatic {
            draw_workflow(list, state, workflow, *trigger);
        }
    }
}

/// `[file] [run or stop]  Name ............ [latest result]`
fn draw_workflow(list: &mut ViewBuilder, state: &State, workflow: &Workflow, trigger: Trigger) {
    let running = state
        .workflow_runs(workflow.id)
        .filter(|run| run.is_active())
        .count();
    let latest = state.workflow_runs(workflow.id).next();
    let has_file = has_local_file(workflow, trigger);
    let startable = trigger != Trigger::NotManual;
    let branch = state.repo.as_ref().and_then(|repo| repo.branch.as_deref());

    list.nested(true, |row| {
        row.push(icon_button(
            format!("open-file:{}", workflow.id),
            "file_code".into(),
            if has_file {
                format!("Open {}", workflow.path)
            } else {
                "Its file isn't in this folder".into()
            },
            !has_file,
        ));
        if running > 0 {
            row.push(icon_button(
                format!("stop-workflow:{}", workflow.id),
                toned("stop", Tone::Error),
                if running == 1 {
                    "Stop its run".into()
                } else {
                    format!("Stop its {running} runs")
                },
                false,
            ));
        } else if startable {
            row.push(icon_button(
                format!("start:{}", workflow.id),
                toned("play_filled", Tone::Success),
                if trigger == (Trigger::Manual { inputs: true }) {
                    "Run on the default branch; asks for its inputs in a terminal".into()
                } else {
                    "Run on the default branch".into()
                },
                false,
            ));
        } else {
            // Holds the play button's place so names line up with the
            // workflows above, and says why there's nothing to press.
            row.push(icon_button(
                format!("automatic:{}", workflow.id),
                "bolt_outlined".into(),
                "Starts on its own events (pushes, tags, schedules); it has no \
                 workflow_dispatch trigger to run it from here"
                    .into(),
                true,
            ));
        }

        let label = fit(&workflow.name, MAX_LABEL);
        let mut item = Item::new(format!("workflow:{}", workflow.id), label.clone());
        item.tooltip = Some(match latest {
            Some(run) => format!(
                "{}\nLatest: #{} on {}, {}",
                workflow.path,
                run.number,
                run.head_branch,
                short_time(&run.created_at)
            ),
            None => workflow.path.clone(),
        });
        note_full(&mut item.tooltip, &label, &workflow.name);
        let mut entries = Vec::new();
        if running > 0 {
            entries.push(("stop-workflow".to_string(), "Stop".to_string()));
            entries.push(("restart-workflow".to_string(), "Restart".to_string()));
        }
        if startable {
            entries.push(("start".to_string(), "Run on Default Branch".to_string()));
            if let Some(branch) = branch {
                entries.push(("start-current".to_string(), format!("Run on {branch}")));
            }
        }
        if has_file {
            entries.push(("open-file".to_string(), "Open File".to_string()));
        }
        entries.push(("web".to_string(), "Open on GitHub".to_string()));
        item.menu = entries;
        row.push(item.node());

        if let Some(run) = latest {
            let (_, tone, word) = outcome(&run.status, &run.conclusion);
            row.badge(&word, tone);
        }
    });
}

fn draw_recent(list: &mut ViewBuilder, state: &State) {
    let recent: Vec<&Run> = state.recent_runs().collect();
    if !draw_section(list, state, Section::Recent, "Recent runs", recent.len()) {
        return;
    }
    draw_branch_picker(list, state);
    if recent.is_empty() {
        list.text(
            match &state.branch_filter {
                Some(_) => "No finished runs on this branch.",
                None => "No finished runs.",
            },
            TextStyle::Muted,
        );
    }
    for run in recent {
        let mut item = run_item(state, run, 0);
        item.menu = menu(&[
            ("rerun-failed", "Re-run Failed Jobs"),
            ("rerun", "Re-run All Jobs"),
            ("logs", "Show Failed Logs"),
            ("web", "Open on GitHub"),
        ]);
        list.push(item.node());
        draw_jobs(list, state, run);
    }
}

/// The dropdown's options: every branch, the current one, recently pushed
/// branches, the chosen one if it isn't among those, and "Other branch…",
/// which shows a field to type any branch name.
fn branch_options(state: &State) -> Vec<(String, String)> {
    let current = state.repo.as_ref().and_then(|repo| repo.branch.clone());
    let mut options = vec![(ALL_BRANCHES.to_string(), "All branches".to_string())];
    let mut seen = BTreeSet::new();
    let candidates = current
        .iter()
        .chain(state.branch_filter.iter())
        .chain(&state.branches);
    for branch in candidates {
        if !seen.insert(branch.clone()) {
            continue;
        }
        let label = if current.as_ref() == Some(branch) {
            format!("{branch} (current)")
        } else {
            branch.clone()
        };
        options.push((branch.clone(), label));
    }
    options.push((OTHER_BRANCH.to_string(), "Other branch…".to_string()));
    options
}

fn draw_branch_picker(list: &mut ViewBuilder, state: &State) {
    let options = branch_options(state);
    let options: Vec<(&str, &str)> = options
        .iter()
        .map(|(value, label)| (value.as_str(), label.as_str()))
        .collect();
    let selected = if state.typing_branch {
        OTHER_BRANCH
    } else {
        state.branch_filter.as_deref().unwrap_or(ALL_BRANCHES)
    };
    list.nested(true, |row| {
        row.text("Branch", TextStyle::Muted)
            .select("branch", &options, Some(selected));
    });
    if state.typing_branch {
        list.text_input(
            "branch-name",
            "",
            Some("Type a branch name and press Enter"),
        );
    }
}

fn run_item(state: &State, run: &Run, indent: u8) -> Item {
    let (_, _, word) = outcome(&run.status, &run.conclusion);
    let stopping = state.stopping.contains(&run.database_id);
    let word = if stopping {
        "stopping".to_string()
    } else {
        word
    };
    // The number stays whole; the workflow name gives way. Re-run
    // attempts are a small suffix ("#7·2") with the words in the tooltip.
    let number = if run.attempt > 1 {
        format!("#{}·{}", run.number, run.attempt)
    } else {
        format!("#{}", run.number)
    };
    let name_room = MAX_LABEL.saturating_sub(number.chars().count() + 1);
    let label = format!("{} {number}", fit(&run.workflow_name, name_room));
    let mut item = Item::new(format!("run:{}", run.database_id), label);
    item.detail = Some(fit_end(&run.head_branch, MAX_DETAIL));
    item.icon = Some(outcome_icon(&run.status, &run.conclusion));
    let attempt = if run.attempt > 1 {
        format!(" (attempt {})", run.attempt)
    } else {
        String::new()
    };
    item.tooltip = Some(format!(
        "{} #{}{attempt} on {}\n{}\n{word} · {} · {}",
        run.workflow_name,
        run.number,
        run.head_branch,
        run.display_title,
        run.event.replace('_', " "),
        short_time(&run.created_at)
    ));
    item.indent = indent;
    item.disclosure = disclosure(state.expanded_runs.contains_key(&run.database_id));
    item
}

fn draw_jobs(list: &mut ViewBuilder, state: &State, run: &Run) {
    match state.expanded_runs.get(&run.database_id) {
        None => {}
        Some(Err(error)) => {
            list.toned_text(error, TextStyle::Muted, Tone::Error);
        }
        Some(Ok(jobs)) if jobs.is_empty() => {
            list.text("No jobs yet.", TextStyle::Muted);
        }
        Some(Ok(jobs)) => {
            for job in jobs {
                draw_job(list, state, run.database_id, job);
            }
        }
    }
}

fn draw_job(list: &mut ViewBuilder, state: &State, run_id: u64, job: &Job) {
    let expanded = state.expanded_jobs.contains(&job.database_id);
    let label = fit(&job.name, MAX_LABEL);
    let mut item = Item::new(format!("job:{run_id}:{}", job.database_id), label.clone());
    note_full(&mut item.tooltip, &label, &job.name);
    item.detail = Some(outcome(&job.status, &job.conclusion).2);
    item.icon = Some(outcome_icon(&job.status, &job.conclusion));
    item.indent = 1;
    item.disclosure = if job.steps.is_empty() {
        Disclosure::None
    } else {
        disclosure(expanded)
    };
    item.menu = menu(&[("logs", "Show Logs"), ("web", "Open on GitHub")]);
    list.push(item.node());
    if !expanded {
        return;
    }
    for step in &job.steps {
        let full = format!("{}. {}", step.number, step.name);
        let label = fit(&full, MAX_LABEL);
        let mut item = Item::new(
            format!("step:{}:{}", job.database_id, step.number),
            label.clone(),
        );
        note_full(&mut item.tooltip, &label, &full);
        item.detail = Some(outcome(&step.status, &step.conclusion).2);
        item.icon = Some(outcome_icon(&step.status, &step.conclusion));
        item.indent = 2;
        list.push(item.node());
    }
}

/// The newest run on the current branch, in the status bar.
fn draw_status_item(state: &State) -> lathe_extension_api::Result<()> {
    let latest = state.repo.as_ref().and_then(|repo| {
        let branch = repo.branch.as_deref()?;
        state.runs.iter().find(|run| run.head_branch == branch)
    });
    let Some(run) = latest else {
        return lathe_extension_api::set_status_item(None);
    };
    let (icon, tone, word) = outcome(&run.status, &run.conclusion);
    lathe_extension_api::set_status_item(Some(&StatusItem {
        label: run.workflow_name.clone(),
        icon: Some(icon.to_string()),
        tooltip: Some(format!(
            "{} #{} {word} on {}. Click to refresh.",
            run.workflow_name, run.number, run.head_branch
        )),
        tone,
    }))
}

/// Shows the spinner, then re-reads the repository and its runs, and the
/// workflows when `include_workflows` is set or they haven't been loaded.
fn refresh(state: &mut State, include_workflows: bool) {
    state.loading = true;
    // Draws the spinner while gh runs; a failure here only costs the spinner.
    draw(state).ok();
    load(state, include_workflows);
    state.loading = false;
}

/// Keeps the shown repository's data in the cache, if it got as far as
/// loading.
fn stash_repository(state: &mut State) {
    let Some(repo) = state.repo.take() else {
        return;
    };
    if !state.setup.access.is_done() {
        return;
    }
    state.cache.insert(
        repo.folder.clone(),
        Snapshot {
            repo,
            runs: std::mem::take(&mut state.runs),
            workflows: std::mem::take(&mut state.workflows),
            workflows_loaded: state.workflows_loaded,
            expanded_runs: std::mem::take(&mut state.expanded_runs),
            expanded_jobs: std::mem::take(&mut state.expanded_jobs),
            stopping: std::mem::take(&mut state.stopping),
            branch_filter: state.branch_filter.take(),
            branch_runs: std::mem::take(&mut state.branch_runs),
            branches: std::mem::take(&mut state.branches),
            access: state.setup.access.clone(),
        },
    );
}

fn restore_repository(state: &mut State, snapshot: Snapshot) {
    state.repo = Some(snapshot.repo);
    state.runs = snapshot.runs;
    state.workflows = snapshot.workflows;
    state.workflows_loaded = snapshot.workflows_loaded;
    state.expanded_runs = snapshot.expanded_runs;
    state.expanded_jobs = snapshot.expanded_jobs;
    state.stopping = snapshot.stopping;
    state.branch_filter = snapshot.branch_filter;
    state.branch_runs = snapshot.branch_runs;
    state.branches = snapshot.branches;
    state.typing_branch = false;
    state.notice = None;
    state.setup.access = snapshot.access;
}

/// Shows the repository for the window the user switched to, from what's
/// already known. Lathe stops a window-change handler that takes longer
/// than 2 seconds and reloads the extension, so this runs only local `git`
/// commands, never `gh` (which goes over the network). The data is fetched
/// when the user presses Load or Refresh.
fn follow_window(state: &mut State) {
    if !state.setup.gh.is_done() {
        return;
    }
    let folders = match lathe_extension_api::window_folders() {
        Ok(folders) => folders,
        Err(error) => {
            state.error = Some(error);
            return;
        }
    };
    let gh_hosts: Vec<String> = state
        .gh_accounts
        .as_ref()
        .map(|hosts| hosts.keys().cloned().collect())
        .unwrap_or_default();
    let repos = match github::find_repos(&folders, &gh_hosts) {
        Ok(repos) => repos,
        Err(problem) => {
            stash_repository(state);
            forget_repository(state);
            state.repos.clear();
            state.setup.repository = Step::Needed(problem);
            state.setup.access = Step::Unknown;
            state.freshness = Freshness::Fresh;
            return;
        }
    };
    let Some(mut chosen) = state.saved.choose(&repos).cloned() else {
        return;
    };
    chosen.branch = github::current_branch(&chosen.folder);
    state.repos = repos;
    state.error = None;
    state.setup.repository = Step::Done(chosen.display_name());

    if let Some(repo) = &mut state.repo
        && repo.folder == chosen.folder
    {
        repo.branch = chosen.branch;
        return;
    }
    stash_repository(state);
    forget_repository(state);
    // Sign-in for the new host, from gh's accounts as last fetched.
    let accounts = state
        .gh_accounts
        .as_ref()
        .and_then(|hosts| hosts.get(&chosen.host).cloned());
    if let Some(accounts) = accounts {
        state.setup.signed_in = match accounts.iter().find(|account| account.problem.is_none()) {
            Some(account) => Step::Done(format!("{} on {}", account.login, chosen.host)),
            None => Step::Needed(format!("gh isn't signed in to {}", chosen.host)),
        };
        state.setup.signed_in_host = Some(chosen.host.clone());
        state.accounts = accounts;
    } else {
        state.setup.signed_in = Step::Unknown;
        state.setup.signed_in_host = None;
    }
    match state.cache.remove(&chosen.folder) {
        Some(mut snapshot) => {
            snapshot.repo.branch = chosen.branch;
            restore_repository(state, snapshot);
            state.freshness = Freshness::Cached;
        }
        None => {
            state.repo = Some(chosen);
            state.setup.access = Step::Unknown;
            state.freshness = Freshness::NotLoaded;
        }
    }
}

/// Forgets everything about the repository the panel was showing.
fn forget_repository(state: &mut State) {
    state.repo = None;
    state.runs.clear();
    state.workflows.clear();
    state.workflows_loaded = false;
    state.expanded_runs.clear();
    state.expanded_jobs.clear();
    state.stopping.clear();
    state.notice = None;
    state.branch_filter = None;
    state.branch_runs.clear();
    state.branches.clear();
    state.typing_branch = false;
}

/// Checks the steps in order, stopping at the first that fails since the
/// later ones depend on it. Steps already done are only checked again with
/// `recheck` (the Refresh and Check Again buttons), except that sign-in is
/// checked again when the repository's host changes.
fn check_setup(state: &mut State, recheck: bool) -> Option<Repo> {
    if recheck {
        state.gh_accounts = None;
        state.tokens.clear();
        state.account_found.clear();
        let host = state.setup.signed_in_host.take();
        state.setup = Setup {
            signed_in_host: host,
            ..Setup::default()
        };
    }
    if !state.setup.gh.is_done() {
        state.setup.gh = match github::gh_version() {
            Ok(version) => Step::Done(format!("gh {version}")),
            Err(problem) => Step::Needed(problem),
        };
    }
    if !state.setup.gh.is_done() {
        state.setup.repository = Step::Unknown;
        state.setup.signed_in = Step::Unknown;
        state.setup.access = Step::Unknown;
        forget_repository(state);
        return None;
    }

    let folders = match lathe_extension_api::window_folders() {
        Ok(folders) => folders,
        Err(error) => {
            state.error = Some(error);
            return None;
        }
    };
    if state.gh_accounts.is_none() {
        match github::all_accounts() {
            Ok(accounts) => state.gh_accounts = Some(accounts),
            Err(error) => {
                eprintln!("GitHub Actions: couldn't list gh's accounts: {error}");
            }
        }
    }
    let gh_hosts: Vec<String> = state
        .gh_accounts
        .as_ref()
        .map(|hosts| hosts.keys().cloned().collect())
        .unwrap_or_default();
    let repos = match github::find_repos(&folders, &gh_hosts) {
        Ok(repos) => repos,
        Err(problem) => {
            state.setup.repository = Step::Needed(problem);
            state.setup.signed_in = Step::Unknown;
            state.setup.access = Step::Unknown;
            state.repos.clear();
            forget_repository(state);
            return None;
        }
    };
    let chosen = state.saved.choose(&repos);
    let mut repo = chosen.cloned()?;
    repo.branch = github::current_branch(&repo.folder);
    state.repos = repos;
    state.setup.repository = Step::Done(repo.display_name());

    if state.setup.signed_in_host.as_deref() != Some(repo.host.as_str()) {
        state.setup.signed_in = Step::Unknown;
        state.setup.access = Step::Unknown;
    }
    if !state.setup.signed_in.is_done() {
        match state
            .gh_accounts
            .as_ref()
            .map(|hosts| hosts.get(&repo.host).cloned().unwrap_or_default())
            .ok_or_else(|| "couldn't ask gh which accounts it's signed in to".to_string())
        {
            Ok(accounts) => {
                let working = accounts.iter().find(|account| account.problem.is_none());
                state.setup.signed_in = match (working, accounts.first()) {
                    (Some(account), _) => Step::Done(format!("{} on {}", account.login, repo.host)),
                    (None, Some(broken)) => {
                        Step::Needed(broken.problem.clone().unwrap_or_default())
                    }
                    (None, None) => Step::Needed(format!("gh isn't signed in to {}", repo.host)),
                };
                state.accounts = accounts;
            }
            Err(problem) => {
                state.setup.signed_in = Step::Needed(problem);
                state.accounts.clear();
            }
        }
        state.setup.signed_in_host = Some(repo.host.clone());
    }
    Some(repo)
}

/// "a", "a and b", "a, b and c".
fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// Picks the gh account for `repo` and fetches its runs as that account.
/// Tries the user's choice only, if they made one; otherwise the account
/// that worked last time, then gh's active account, then the others. An
/// account GitHub says can't see the repository (404/403) moves on to the
/// next; any other failure, such as being offline, stops there.
///
/// gh's active account is never changed, so other windows and terminals
/// keep using it.
fn connect(state: &mut State, repo: &Repo) -> Result<(Repo, Vec<Run>), String> {
    let key = repo.gh_repo();
    let usable: Vec<github::Account> = state
        .accounts
        .iter()
        .filter(|account| account.problem.is_none())
        .cloned()
        .collect();
    let candidates: Vec<&github::Account> = match state.saved.account_picks.get(&key) {
        Some(pick) => {
            let chosen: Vec<_> = usable
                .iter()
                .filter(|account| &account.login == pick)
                .collect();
            if chosen.is_empty() {
                return Err(format!(
                    "{pick} isn't signed in to gh on {} anymore. Choose another account or sign \
                     it in again.",
                    repo.host
                ));
            }
            chosen
        }
        None => {
            let found = state.account_found.get(&key);
            // `usable` lists gh's active account first.
            let mut ordered: Vec<_> = usable
                .iter()
                .filter(|account| Some(&account.login) == found)
                .collect();
            ordered.extend(
                usable
                    .iter()
                    .filter(|account| Some(&account.login) != found),
            );
            ordered
        }
    };

    let mut denied = Vec::new();
    for account in candidates {
        let mut attempt = repo.clone();
        attempt.account = Some(account.login.clone());
        attempt.token = None;
        if !account.active {
            let token_key = format!("{}@{}", account.login, repo.host);
            let token = match state.tokens.get(&token_key) {
                Some(token) => token.clone(),
                None => {
                    let token = github::account_token(&repo.host, &account.login)?;
                    state.tokens.insert(token_key, token.clone());
                    token
                }
            };
            attempt.token = Some(token);
        }
        match github::list_runs(&attempt, None, RUN_LIMIT) {
            Ok(runs) => {
                state.account_found.insert(key, account.login.clone());
                return Ok((attempt, runs));
            }
            Err(error) if github::is_access_denied(&error) => denied.push(account.login.clone()),
            Err(error) => return Err(error),
        }
    }
    Err(match denied.len() {
        0 => format!("No gh account on {} works right now.", repo.host),
        1 => format!(
            "{} can't see {} on {}.",
            denied[0],
            repo.display_name(),
            repo.host
        ),
        _ => format!(
            "None of your gh accounts on {} ({}) can see {}.",
            repo.host,
            join_names(&denied),
            repo.display_name()
        ),
    })
}

fn load(state: &mut State, include_workflows: bool) {
    let was_ready = state.setup.ready() && state.freshness == Freshness::Fresh;
    load_repository(state, include_workflows);
    state.freshness = Freshness::Fresh;
    // Something that worked broke: show the checklist again even if the
    // user had closed it.
    if was_ready && !state.setup.ready() {
        state.setup_expanded = None;
    }
}

fn load_repository(state: &mut State, include_workflows: bool) {
    state.error = None;
    let Some(repo) = check_setup(state, include_workflows) else {
        return;
    };
    if !state.setup.signed_in.is_done() {
        state.setup.access = Step::Unknown;
        let repos = std::mem::take(&mut state.repos);
        forget_repository(state);
        state.repos = repos;
        state.repo = Some(repo);
        return;
    }
    let same_repo = state.repo.as_ref().is_some_and(|old| {
        (&old.host, &old.owner, &old.name) == (&repo.host, &repo.owner, &repo.name)
    });
    if !same_repo {
        let repos = std::mem::take(&mut state.repos);
        stash_repository(state);
        forget_repository(state);
        state.cache.remove(&repo.folder);
        state.repos = repos;
    }

    // The first GitHub call doubles as the access check: when it fails,
    // nothing else would work either.
    let repo = match connect(state, &repo) {
        Ok((repo, runs)) => {
            state.runs = runs;
            state.setup.access = Step::Done("can read Actions".into());
            if let Some(login) = &repo.account {
                state.setup.signed_in = Step::Done(format!("{login} on {}", repo.host));
            }
            repo
        }
        Err(problem) => {
            state.setup.access = Step::Needed(problem);
            state.runs.clear();
            state.repo = Some(repo);
            return;
        }
    };
    let mut errors = Vec::new();
    if let Some(branch) = &state.branch_filter {
        match github::list_runs(&repo, Some(branch), RECENT_SHOWN as u32) {
            Ok(runs) => state.branch_runs = runs,
            Err(error) => errors.push(error),
        }
    }
    state.branches = github::remote_branches(&repo, BRANCH_CHOICES);
    let active: BTreeSet<u64> = state.active_runs().map(|run| run.database_id).collect();
    state.stopping.retain(|run_id| active.contains(run_id));

    if include_workflows || !state.workflows_loaded {
        match github::list_workflows(&repo) {
            Ok(workflows) => {
                let triggers = github::workflow_triggers(&repo);
                state.workflows = workflows
                    .into_iter()
                    .map(|workflow| {
                        let trigger = github::trigger_for(&triggers, &workflow);
                        (workflow, trigger)
                    })
                    .collect();
                state.workflows_loaded = true;
            }
            Err(error) => errors.push(error),
        }
    }

    let listed: BTreeSet<u64> = state
        .runs
        .iter()
        .chain(&state.branch_runs)
        .map(|run| run.database_id)
        .collect();
    state
        .expanded_runs
        .retain(|run_id, _| listed.contains(run_id));
    let stale: Vec<u64> = state
        .expanded_runs
        .iter()
        .filter(|(run_id, jobs)| jobs.is_err() || active.contains(run_id))
        .map(|(run_id, _)| *run_id)
        .collect();
    for run_id in stale {
        state
            .expanded_runs
            .insert(run_id, github::list_jobs(&repo, run_id));
    }
    state.repo = Some(repo);
    if !errors.is_empty() {
        state.error = Some(errors.join("\n"));
    }
}

fn spawn_task(repo: &Repo, label: String, command: &str, args: Vec<String>) -> Result<(), String> {
    lathe_extension_api::spawn_task(&TaskSpec {
        label,
        command: command.to_string(),
        args,
        cwd: Some(repo.folder.clone()),
        // So watch, logs, restarts and workflow inputs run as the same
        // account as the panel.
        env: repo.gh_env(),
        reveal: TaskReveal::Always,
    })
}

fn spawn_gh_task(repo: &Repo, label: String, args: &[&str]) -> Result<(), String> {
    let mut args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    args.extend(["-R".to_string(), repo.gh_repo()]);
    spawn_task(repo, label, "gh", args)
}

/// GitHub won't re-run a run that's still going, so a restart cancels it,
/// waits for it to stop, then re-runs it. That takes a while, so it runs in
/// a terminal where the user can watch it. The run id is a number and the
/// repository is checked by `parse_remote`, so both are safe in the script.
fn restart_script(run_id: u64, gh_repo: &str, windows: bool) -> (&'static str, Vec<String>) {
    let tries = RESTART_WAIT_TRIES;
    if windows {
        let script = format!(
            "gh run cancel {run_id} -R {gh_repo}; \
             Write-Host 'Waiting for the run to stop...'; \
             for ($try = 0; (gh run view {run_id} -R {gh_repo} --json status -q .status) -ne 'completed'; $try++) {{ \
               if ($try -ge {tries}) {{ Write-Host 'Gave up waiting for the run to stop.'; exit 1 }}; \
               Start-Sleep -Seconds 2 }}; \
             gh run rerun {run_id} -R {gh_repo}"
        );
        (
            "powershell",
            vec!["-NoProfile".into(), "-Command".into(), script],
        )
    } else {
        let script = [
            format!("gh run cancel {run_id} -R {gh_repo} || echo 'The run had already stopped.'"),
            "echo 'Waiting for the run to stop...'".to_string(),
            "try=0".to_string(),
            format!(
                "until [ \"$(gh run view {run_id} -R {gh_repo} --json status -q .status)\" = completed ]; \
                 do try=$((try + 1)); \
                 if [ \"$try\" -ge {tries} ]; then echo 'Gave up waiting for the run to stop.'; exit 1; fi; \
                 sleep 2; done"
            ),
            format!("gh run rerun {run_id} -R {gh_repo}"),
        ]
        .join("; ");
        ("sh", vec!["-c".into(), script])
    }
}

fn stop_runs(state: &mut State, repo: &Repo, run_ids: &[u64], force: bool) -> Result<(), String> {
    for run_id in run_ids {
        let id = run_id.to_string();
        let mut args = vec!["run", "cancel", id.as_str()];
        if force {
            // For runs that ignore a normal cancel, e.g. a job stuck in `always()`.
            args.push("--force");
        }
        github::gh(repo, &args)?;
        state.stopping.insert(*run_id);
    }
    let names: Vec<String> = run_ids
        .iter()
        .map(|run_id| state.run_name(*run_id))
        .collect();
    refresh(state, false);
    state.notice = Some(format!(
        "Stopping {}. It can take a few seconds.",
        names.join(", ")
    ));
    Ok(())
}

fn restart_run(state: &mut State, repo: &Repo, run_id: u64) -> Result<(), String> {
    let windows = matches!(zed::current_platform().0, zed::Os::Windows);
    let (command, args) = restart_script(run_id, &repo.gh_repo(), windows);
    let name = state.run_name(run_id);
    spawn_task(repo, format!("restart {name}"), command, args)?;
    state.stopping.insert(run_id);
    state.notice = Some(format!(
        "Restarting {name} in a terminal. Refresh once it says it's re-run."
    ));
    Ok(())
}

fn start_workflow(
    state: &mut State,
    repo: &Repo,
    workflow_id: u64,
    on_current_branch: bool,
) -> Result<(), String> {
    let Some((workflow, trigger)) = state.find_workflow(workflow_id) else {
        return Ok(());
    };
    let id = workflow.id.to_string();
    let branch = repo.branch.clone().filter(|_| on_current_branch);
    let mut args = vec!["workflow", "run", id.as_str()];
    if let Some(branch) = &branch {
        args.extend(["--ref", branch]);
    }
    let target = branch.as_deref().unwrap_or("the default branch");

    if trigger == (Trigger::Manual { inputs: true }) {
        // gh asks for each input, with its default, when it has a terminal.
        spawn_gh_task(repo, format!("run {}", workflow.name), &args)?;
        state.notice = Some(format!(
            "Fill in {}'s inputs in the terminal, then refresh to see it run.",
            workflow.name
        ));
        return Ok(());
    }

    let output = github::gh(repo, &args)?;
    refresh(state, false);
    // gh prints the new run's URL when GitHub returns it; until then the run
    // may not be listed yet.
    state.notice = Some(if output.contains("/actions/runs/") {
        format!("Started {} on {target}.", workflow.name)
    } else {
        format!(
            "Started {} on {target}. Refresh in a few seconds to see it.",
            workflow.name
        )
    });
    Ok(())
}

fn handle_workflow_action(
    state: &mut State,
    repo: &Repo,
    workflow_id: u64,
    action: &str,
) -> Result<(), String> {
    let Some((workflow, trigger)) = state.find_workflow(workflow_id) else {
        return Ok(());
    };
    let active: Vec<u64> = state
        .workflow_runs(workflow_id)
        .filter(|run| run.is_active())
        .map(|run| run.database_id)
        .collect();
    match action {
        "start" => start_workflow(state, repo, workflow_id, false),
        "start-current" => start_workflow(state, repo, workflow_id, true),
        "stop-workflow" => stop_runs(state, repo, &active, false),
        // The newest run; the panel lists runs newest first.
        "restart-workflow" => match active.first() {
            Some(run_id) => restart_run(state, repo, *run_id),
            None => Ok(()),
        },
        "open-file" if !has_local_file(&workflow, trigger) => Ok(()),
        "open-file" => {
            let path = format!("{}/{}", repo.folder, workflow.path);
            lathe_extension_api::open_location(&path, None, None)
        }
        "web" => github::gh(
            repo,
            &["workflow", "view", &workflow_id.to_string(), "--web"],
        )
        .map(|_| ()),
        _ => Ok(()),
    }
}

fn handle_run_event(
    state: &mut State,
    repo: &Repo,
    run_id: u64,
    event: &ViewEvent,
) -> Result<(), String> {
    let id = run_id.to_string();
    match event {
        ViewEvent::MenuChosen(entry) => match entry.as_str() {
            "stop" => stop_runs(state, repo, &[run_id], false)?,
            "force-stop" => stop_runs(state, repo, &[run_id], true)?,
            "restart" => restart_run(state, repo, run_id)?,
            "web" => github::gh(repo, &["run", "view", &id, "--web"]).map(|_| ())?,
            "watch" => spawn_gh_task(repo, format!("watch run {id}"), &["run", "watch", &id])?,
            "logs" => spawn_gh_task(
                repo,
                format!("logs for run {id}"),
                &["run", "view", &id, "--log-failed"],
            )?,
            "rerun" | "rerun-failed" => {
                let mut args = vec!["run", "rerun", id.as_str()];
                if entry == "rerun-failed" {
                    args.push("--failed");
                }
                github::gh(repo, &args)?;
                let name = state.run_name(run_id);
                refresh(state, false);
                state.notice = Some(format!("Re-running {name}."));
            }
            _ => {}
        },
        // The arrow says the new state; clicking the row flips it.
        ViewEvent::Toggled(expand) => set_run_expanded(state, repo, run_id, *expand),
        ViewEvent::Clicked => {
            let expand = !state.expanded_runs.contains_key(&run_id);
            set_run_expanded(state, repo, run_id, expand);
        }
        _ => {}
    }
    Ok(())
}

fn set_run_expanded(state: &mut State, repo: &Repo, run_id: u64, expand: bool) {
    if expand {
        state
            .expanded_runs
            .insert(run_id, github::list_jobs(repo, run_id));
    } else {
        state.expanded_runs.remove(&run_id);
    }
}

fn handle_job_event(
    state: &mut State,
    repo: &Repo,
    job_id: u64,
    event: &ViewEvent,
) -> Result<(), String> {
    let id = job_id.to_string();
    let expand = match event {
        ViewEvent::MenuChosen(entry) => {
            return match entry.as_str() {
                "web" => github::gh(repo, &["run", "view", "--job", &id, "--web"]).map(|_| ()),
                "logs" => spawn_gh_task(
                    repo,
                    format!("logs for job {id}"),
                    &["run", "view", "--job", &id, "--log"],
                ),
                _ => Ok(()),
            };
        }
        ViewEvent::Toggled(expand) => *expand,
        ViewEvent::Clicked => !state.expanded_jobs.contains(&job_id),
        _ => return Ok(()),
    };
    if expand {
        state.expanded_jobs.insert(job_id);
    } else {
        state.expanded_jobs.remove(&job_id);
    }
    Ok(())
}

/// Shows Recent runs for one branch, or for all of them, and fetches that
/// branch's runs.
fn set_branch_filter(state: &mut State, branch: Option<String>) {
    state.typing_branch = false;
    if state.branch_filter == branch {
        return;
    }
    state.branch_filter = branch;
    state.branch_runs.clear();
    state.collapsed_sections.remove(&Section::Recent);
    refresh(state, false);
}

/// The command palette's branch picker: a searchable list of every branch on
/// `origin`. Prompts can only open from a command, not from a panel click.
fn pick_branch(state: &mut State) -> lathe_extension_api::Result<()> {
    if state.repo.is_none() {
        refresh(state, false);
    }
    let Some(repo) = state.repo.clone() else {
        return draw(state);
    };
    let current = repo.branch.clone();
    let mut items = vec![PickItem {
        id: ALL_BRANCHES.to_string(),
        label: "All branches".to_string(),
        detail: None,
    }];
    let mut branches = github::remote_branches(&repo, BRANCH_PICKER_CHOICES);
    if let Some(current) = &current
        && !branches.contains(current)
    {
        branches.insert(0, current.clone());
    }
    items.extend(branches.into_iter().map(|branch| PickItem {
        detail: (current.as_ref() == Some(&branch)).then(|| "current branch".to_string()),
        id: branch.clone(),
        label: branch,
    }));
    let Some(choice) = lathe_extension_api::quick_pick("Show runs for branch", &items)? else {
        return Ok(());
    };
    set_branch_filter(state, (choice != ALL_BRANCHES).then_some(choice));
    draw(state)
}

fn handle_view_event(state: &mut State, element_id: &str, event: &ViewEvent) -> Result<(), String> {
    if element_id == "refresh" {
        state.notice = None;
        refresh(state, true);
        return Ok(());
    }
    if let Some(section) = Section::from_id(element_id) {
        let collapse = match event {
            ViewEvent::Toggled(expanded) => !expanded,
            _ => !state.collapsed_sections.contains(&section),
        };
        if collapse {
            state.collapsed_sections.insert(section);
        } else {
            state.collapsed_sections.remove(&section);
        }
        return Ok(());
    }
    if element_id == SETUP_TOGGLE {
        let expanded = state
            .setup_expanded
            .unwrap_or(state.setup.needing_attention() > 0);
        state.setup_expanded = Some(match event {
            ViewEvent::Toggled(expanded) => *expanded,
            _ => !expanded,
        });
        return Ok(());
    }
    if element_id == LOAD {
        state.notice = None;
        refresh(state, false);
        return Ok(());
    }
    if element_id == SETUP_CHECK {
        state.notice = None;
        refresh(state, true);
        return Ok(());
    }
    if element_id == SETUP_ACCOUNT {
        if let (ViewEvent::Selected(login), Some(repo)) = (event, &state.repo) {
            let key = repo.gh_repo();
            if login == AUTOMATIC_ACCOUNT {
                state.saved.account_picks.remove(&key);
            } else {
                state.saved.account_picks.insert(key, login.clone());
            }
            state.saved.save();
            refresh(state, false);
        }
        return Ok(());
    }
    if element_id == SETUP_SIGN_IN {
        let host = state
            .setup
            .signed_in_host
            .clone()
            .unwrap_or_else(|| "github.com".to_string());
        lathe_extension_api::spawn_task(&TaskSpec {
            label: "sign in to GitHub".to_string(),
            command: "gh".to_string(),
            args: vec![
                "auth".to_string(),
                "login".to_string(),
                "--hostname".to_string(),
                host,
            ],
            cwd: state.repo.as_ref().map(|repo| repo.folder.clone()),
            env: Vec::new(),
            reveal: TaskReveal::Always,
        })?;
        state.notice = Some("Finish in the terminal, then press Check Again.".into());
        return Ok(());
    }
    if element_id == OTHER_WORKFLOWS {
        state.show_automatic_workflows = match event {
            ViewEvent::Toggled(expanded) => *expanded,
            _ => !state.show_automatic_workflows,
        };
        return Ok(());
    }
    if element_id == "repo" {
        if let ViewEvent::Selected(folder) = event
            && state.repo.as_ref().map(|repo| &repo.folder) != Some(folder)
        {
            state.saved.remember_folder(folder);
            state.saved.save();
            refresh(state, false);
        }
        return Ok(());
    }
    if element_id == "branch" {
        if let ViewEvent::Selected(value) = event {
            if value == OTHER_BRANCH {
                state.typing_branch = true;
            } else if value == ALL_BRANCHES {
                set_branch_filter(state, None);
            } else {
                set_branch_filter(state, Some(value.clone()));
            }
        }
        return Ok(());
    }
    if element_id == "branch-name" {
        if let ViewEvent::Submitted(text) = event {
            let branch = text.trim();
            set_branch_filter(state, (!branch.is_empty()).then(|| branch.to_string()));
        }
        return Ok(());
    }

    let Some(repo) = state.repo.clone() else {
        return Ok(());
    };
    let Some((kind, rest)) = element_id.split_once(':') else {
        return Ok(());
    };
    // Job ids are `job:<run>:<job>`; every other id is `<kind>:<number>`.
    let number = rest
        .rsplit(':')
        .next()
        .and_then(|id| id.parse::<u64>().ok());
    let Some(number) = number else {
        return Ok(());
    };
    match kind {
        "stop" => stop_runs(state, &repo, &[number], false),
        "restart" => restart_run(state, &repo, number),
        "start" | "stop-workflow" | "open-file" => {
            handle_workflow_action(state, &repo, number, kind)
        }
        "workflow" => match event {
            ViewEvent::MenuChosen(action) => handle_workflow_action(state, &repo, number, action),
            ViewEvent::Clicked => handle_workflow_action(state, &repo, number, "open-file"),
            _ => Ok(()),
        },
        "run" => handle_run_event(state, &repo, number, event),
        "job" => handle_job_event(state, &repo, number, event),
        _ => Ok(()),
    }
}

struct GhActions;

impl zed::Extension for GhActions {
    fn new() -> Self {
        let state = Rc::new(RefCell::new(State {
            saved: Saved::load(),
            ..State::default()
        }));

        lathe_extension_api::register_panel(PANEL, "Actions", Some("github"), DockSide::Right)
            .expect("registering the Actions panel");

        lathe_extension_api::register_command("refresh", "Refresh Runs", {
            let state = state.clone();
            move || {
                let mut state = state.borrow_mut();
                refresh(&mut state, true);
                draw(&state)
            }
        })
        .expect("registering the refresh command");

        lathe_extension_api::register_command("pick-branch", "Show Runs for Branch…", {
            let state = state.clone();
            move || pick_branch(&mut state.borrow_mut())
        })
        .expect("registering the branch picker command");

        lathe_extension_api::on_window_changed({
            let state = state.clone();
            move || {
                let mut state = state.borrow_mut();
                if !state.shown {
                    return Ok(());
                }
                follow_window(&mut state);
                draw(&state)
            }
        });

        lathe_extension_api::on_surface_event({
            let state = state.clone();
            move |event| {
                let mut state = state.borrow_mut();
                match event {
                    SurfaceEvent::ViewShown(view_id) if view_id == PANEL => {
                        state.shown = true;
                        refresh(&mut state, false);
                        draw(&state)
                    }
                    SurfaceEvent::ViewHidden(view_id) if view_id == PANEL => {
                        state.shown = false;
                        Ok(())
                    }
                    SurfaceEvent::StatusItemClicked => {
                        refresh(&mut state, false);
                        draw(&state)
                    }
                    _ => Ok(()),
                }
            }
        });

        lathe_extension_api::on_view_event(move |_view_id, element_id, event| {
            let mut state = state.borrow_mut();
            // Failed actions show in the panel rather than as a bare error.
            if let Err(error) = handle_view_event(&mut state, element_id, event) {
                state.loading = false;
                state.error = Some(error);
            }
            draw(&state)
        });

        GhActions
    }
}

zed::register_extension!(GhActions);

#[cfg(test)]
mod tests {
    use super::{
        ALL_BRANCHES, OTHER_BRANCH, State, branch_options, outcome, outcome_icon, restart_script,
        short_time, toned,
    };
    use crate::github::Repo;
    use lathe_extension_api::Tone;

    fn repo(folder: &str, owner: &str, name: &str) -> Repo {
        Repo {
            folder: folder.into(),
            host: "github.com".into(),
            owner: owner.into(),
            name: name.into(),
            branch: None,
            account: None,
            token: None,
        }
    }

    #[test]
    fn test_repo_options() {
        let options = super::repo_options(&[
            repo("/code/lathe", "paterschris", "lathe"),
            repo("/code/lathe-review", "paterschris", "lathe"),
            repo("/code/site", "paterschris", "site"),
        ]);
        let labels: Vec<&str> = options.iter().map(|(_, label)| label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "paterschris/lathe (lathe)",
                "paterschris/lathe (lathe-review)",
                "paterschris/site"
            ]
        );
        assert_eq!(options[1].0, "/code/lathe-review");
    }

    #[test]
    fn test_fit() {
        assert_eq!(super::fit("short", 10), "short");
        assert_eq!(
            super::fit("Shared staging branch qualification", 20),
            "Shared staging bran…"
        );
        assert_eq!(super::fit("ab cdef", 4), "ab…");
        assert_eq!(
            super::fit_end("gha-deploy/original-staging", 12),
            "…nal-staging"
        );
        assert_eq!(super::fit_end("main", 12), "main");

        let mut tooltip = Some("path".to_string());
        super::note_full(&mut tooltip, "Shared…", "Shared staging");
        assert_eq!(tooltip.as_deref(), Some("Shared staging\npath"));
        super::note_full(&mut tooltip, "same", "same");
        assert_eq!(tooltip.as_deref(), Some("Shared staging\npath"));
    }

    #[test]
    fn test_saved_choice() {
        let repos = [
            repo("/code/lathe", "me", "lathe"),
            repo("/code/backend", "work", "backend"),
        ];
        let mut saved = super::Saved::default();
        assert_eq!(
            saved.choose(&repos).map(|repo| repo.folder.as_str()),
            Some("/code/lathe")
        );
        saved.remember_folder("/code/backend");
        saved.remember_folder("/elsewhere/other");
        assert_eq!(saved.recent_folders, ["/elsewhere/other", "/code/backend"]);
        // The most recent pick this window has open.
        assert_eq!(
            saved.choose(&repos).map(|repo| repo.folder.as_str()),
            Some("/code/backend")
        );
        saved.remember_folder("/code/backend");
        assert_eq!(saved.recent_folders, ["/code/backend", "/elsewhere/other"]);

        let json = serde_json::to_string(&saved).expect("serializes");
        let loaded: super::Saved = serde_json::from_str(&json).expect("loads");
        assert_eq!(loaded.recent_folders, saved.recent_folders);
        let old: super::Saved = serde_json::from_str("{}").expect("missing fields default");
        assert!(old.recent_folders.is_empty());
    }

    #[test]
    fn test_stash_and_restore() {
        let mut state = State {
            repo: Some(repo("/code/lathe", "me", "lathe")),
            workflows_loaded: true,
            branch_filter: Some("main".into()),
            ..State::default()
        };
        state.setup.access = super::Step::Done("can read Actions".into());
        super::stash_repository(&mut state);
        assert!(state.repo.is_none());
        assert!(state.branch_filter.is_none());
        let snapshot = state.cache.remove("/code/lathe").expect("cached");
        super::restore_repository(&mut state, snapshot);
        assert_eq!(state.repo.as_ref().map(|repo| repo.name.as_str()), Some("lathe"));
        assert_eq!(state.branch_filter.as_deref(), Some("main"));
        assert!(state.workflows_loaded);

        // A repository that never loaded isn't cached.
        state.setup.access = super::Step::Unknown;
        super::stash_repository(&mut state);
        assert!(state.cache.is_empty());
    }

    #[test]
    fn test_join_names() {
        let names = |list: &[&str]| list.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        assert_eq!(super::join_names(&names(&["a"])), "a");
        assert_eq!(super::join_names(&names(&["a", "b"])), "a and b");
        assert_eq!(super::join_names(&names(&["a", "b", "c"])), "a, b and c");
    }

    #[test]
    fn test_setup_summary_counts() {
        let mut setup = super::Setup::default();
        assert!(!setup.ready());
        assert_eq!(setup.needing_attention(), 0);
        setup.gh = super::Step::Done("gh 2.89.0".into());
        setup.repository = super::Step::Needed("no remote".into());
        assert_eq!(setup.needing_attention(), 1);
        setup.repository = super::Step::Done("owner/repo".into());
        setup.signed_in = super::Step::Done("me on github.com".into());
        setup.access = super::Step::Done("can read Actions".into());
        assert!(setup.ready());
    }

    #[test]
    fn test_branch_options() {
        let state = State {
            repo: Some(Repo {
                folder: "/repo".into(),
                host: "github.com".into(),
                owner: "owner".into(),
                name: "repo".into(),
                branch: Some("feature".into()),
                account: None,
                token: None,
            }),
            branch_filter: Some("typed-branch".into()),
            branches: vec!["main".into(), "feature".into(), "release".into()],
            ..State::default()
        };
        let options = branch_options(&state);
        let values: Vec<&str> = options.iter().map(|(value, _)| value.as_str()).collect();
        assert_eq!(
            values,
            [
                ALL_BRANCHES,
                "feature",
                "typed-branch",
                "main",
                "release",
                OTHER_BRANCH
            ]
        );
        assert_eq!(options[1].1, "feature (current)");
    }

    #[test]
    fn test_outcome() {
        assert_eq!(outcome("completed", "success").0, "check");
        assert!(matches!(outcome("completed", "timed_out").1, Tone::Error));
        assert_eq!(outcome("completed", "timed_out").2, "timed out");
        assert_eq!(outcome("in_progress", "").0, "arrow_circle");
        assert_eq!(outcome("queued", "").2, "queued");
    }

    #[test]
    fn test_toned_icons() {
        assert_eq!(outcome_icon("completed", "success"), "check:success");
        assert_eq!(outcome_icon("completed", "failure"), "x_circle:error");
        assert_eq!(outcome_icon("in_progress", ""), "arrow_circle:accent");
        assert_eq!(outcome_icon("completed", "cancelled"), "stop");
        assert_eq!(toned("play_filled", Tone::Success), "play_filled:success");
    }

    #[test]
    fn test_short_time() {
        assert_eq!(short_time("2026-12-15T20:59:16Z"), "2026-12-15 20:59 UTC");
        assert_eq!(short_time("bad"), "bad");
    }

    #[test]
    fn test_restart_script() {
        let (command, args) = restart_script(42, "github.com/owner/repo", false);
        assert_eq!(command, "sh");
        assert_eq!(args[0], "-c");
        assert!(args[1].starts_with("gh run cancel 42 -R github.com/owner/repo"));
        assert!(args[1].ends_with("gh run rerun 42 -R github.com/owner/repo"));
        assert!(!args[1].contains('\n'));
        let (command, _) = restart_script(42, "github.com/owner/repo", true);
        assert_eq!(command, "powershell");
    }
}
