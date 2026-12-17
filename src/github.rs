//! Talking to `git` and `gh`. Extensions can't set a working directory for
//! the processes they run, so git gets `-C <folder>` and gh gets `-R <repo>`.

use std::collections::BTreeMap;

use serde::Deserialize;
use zed_extension_api as zed;

const RUN_FIELDS: &str = "databaseId,number,attempt,workflowDatabaseId,workflowName,displayTitle,headBranch,event,status,conclusion,createdAt";
const WORKFLOWS_FOLDER: &str = ".github/workflows";

/// The GitHub repository behind an open folder.
/// A gh account's token. Its `Debug` hides the value so it can't end up in
/// logs or error messages.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl std::fmt::Debug for Token {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Token(hidden)")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Repo {
    pub folder: String,
    pub host: String,
    pub owner: String,
    pub name: String,
    pub branch: Option<String>,
    /// The gh account the panel uses for this repository.
    pub account: Option<String>,
    /// That account's token, when it isn't gh's active account. gh then runs
    /// as that account for this repository only; gh's active account, which
    /// other windows and terminals use, stays as it is.
    pub token: Option<Token>,
}

impl Repo {
    /// The `-R` argument gh takes, with the host so GitHub Enterprise works.
    /// Safe to put in a shell command: `parse_remote` only accepts plain
    /// names.
    pub fn gh_repo(&self) -> String {
        format!("{}/{}/{}", self.host, self.owner, self.name)
    }

    pub fn display_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// The environment that makes gh act as the chosen account. gh reads
    /// `GH_TOKEN` for github.com and `GH_ENTERPRISE_TOKEN` for other hosts.
    pub fn gh_env(&self) -> Vec<(String, String)> {
        let Some(Token(token)) = &self.token else {
            return Vec::new();
        };
        let variable = if self.host == "github.com" {
            "GH_TOKEN"
        } else {
            "GH_ENTERPRISE_TOKEN"
        };
        vec![(variable.to_string(), token.clone())]
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub database_id: u64,
    pub number: u64,
    pub attempt: u32,
    pub workflow_database_id: u64,
    pub workflow_name: String,
    pub display_title: String,
    pub head_branch: String,
    pub event: String,
    pub status: String,
    pub conclusion: String,
    pub created_at: String,
}

impl Run {
    pub fn is_active(&self) -> bool {
        self.status != "completed"
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub database_id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: String,
    #[serde(default)]
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Step {
    pub number: u32,
    pub name: String,
    pub status: String,
    pub conclusion: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Workflow {
    pub id: u64,
    pub name: String,
    pub path: String,
}

/// Whether a workflow can be started by hand, read from its file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Trigger {
    /// Has `on.workflow_dispatch`; `inputs` says whether it declares inputs.
    Manual { inputs: bool },
    /// Its file has no `workflow_dispatch` trigger.
    NotManual,
    /// Its file isn't in the open folder, e.g. it only exists on another
    /// branch. gh will say if it can't be started.
    Unknown,
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    run_with_env(program, args, &[])
}

fn run_with_env(program: &str, args: &[&str], env: &[(String, String)]) -> Result<String, String> {
    let output = zed::process::Command::new(program)
        .args(args.iter().copied())
        .envs(env.iter().cloned())
        .output()
        .map_err(|error| format!("couldn't run {program}: {error}"))?;
    if output.status != Some(0) {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Name the command by its first two words; the full argument list
        // (JSON field names, flags) only buries the reason.
        let command = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
        return Err(format!("{program} {command}: {}", stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Runs gh as the repository's chosen account.
fn run_gh(repo: &Repo, args: &[&str]) -> Result<String, String> {
    run_with_env("gh", args, &repo.gh_env())
}

fn is_plain_name(part: &str) -> bool {
    !part.is_empty()
        && part
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
}

/// Splits a remote URL into host, owner and repository name. Handles scp-style
/// (`git@host:owner/repo.git`), `ssh://` and `https://` remotes.
pub fn parse_remote(url: &str) -> Option<(String, String, String)> {
    let url = url.trim();
    let (host, path) = if let Some((_, rest)) = url.split_once("://") {
        let rest = rest.split_once('@').map_or(rest, |(_, rest)| rest);
        let (host, path) = rest.split_once('/')?;
        // `ssh://git@host:22/owner/repo` puts a port after the host.
        (host.split(':').next()?, path)
    } else {
        let rest = url.split_once('@').map_or(url, |(_, rest)| rest);
        rest.split_once(':')?
    };
    let path = path.trim_end_matches('/').trim_end_matches(".git");
    let (owner, name) = path.split_once('/')?;
    if !is_plain_name(host) || !is_plain_name(owner) || !is_plain_name(name) {
        return None;
    }
    Some((host.to_string(), owner.to_string(), name.to_string()))
}

/// The installed gh's version, such as `2.89.0`.
pub fn gh_version() -> Result<String, String> {
    let output = run("gh", &["--version"])
        .map_err(|_| "gh isn't installed, or isn't on the PATH Lathe started with".to_string())?;
    // `gh version 2.89.0 (2026-03-26)`
    Ok(output
        .split_whitespace()
        .nth(2)
        .unwrap_or("installed")
        .to_string())
}

/// An account gh is signed in to on a host.
#[derive(Debug, Clone, PartialEq)]
pub struct Account {
    pub login: String,
    /// gh's active account for the host, the one plain `gh` commands use.
    pub active: bool,
    /// Why its sign-in doesn't work (expired, revoked), if it doesn't.
    pub problem: Option<String>,
}

/// Every account gh is signed in to, by host, each host's active account
/// first. The hosts are also the GitHub Enterprise servers gh knows.
pub fn all_accounts() -> Result<BTreeMap<String, Vec<Account>>, String> {
    let json = run("gh", &["auth", "status", "--json", "hosts"])?;
    parse_all_accounts(&json)
}

pub fn parse_all_accounts(json: &str) -> Result<BTreeMap<String, Vec<Account>>, String> {
    #[derive(Deserialize)]
    struct Hosts {
        hosts: BTreeMap<String, serde_json::Value>,
    }
    let hosts: Hosts =
        serde_json::from_str(json).map_err(|error| format!("unexpected gh output: {error}"))?;
    hosts
        .hosts
        .keys()
        .map(|host| Ok((host.clone(), parse_accounts(json, host)?)))
        .collect()
}

pub fn parse_accounts(json: &str, host: &str) -> Result<Vec<Account>, String> {
    #[derive(Deserialize)]
    struct Status {
        hosts: BTreeMap<String, Vec<Entry>>,
    }
    #[derive(Deserialize)]
    struct Entry {
        state: String,
        #[serde(default)]
        active: bool,
        #[serde(default)]
        login: String,
        #[serde(default)]
        error: String,
    }
    let status: Status =
        serde_json::from_str(json).map_err(|error| format!("unexpected gh output: {error}"))?;
    let mut accounts: Vec<Account> = status
        .hosts
        .get(host)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|entry| Account {
            login: entry.login.clone(),
            active: entry.active,
            problem: (entry.state != "success").then(|| {
                if entry.error.is_empty() {
                    format!("gh's sign-in for {} doesn't work anymore", entry.login)
                } else {
                    entry.error.clone()
                }
            }),
        })
        .collect();
    accounts.sort_by_key(|account| !account.active);
    Ok(accounts)
}

/// The token gh keeps for `login` on `host`, for running gh as that
/// account without making it gh's active one.
pub fn account_token(host: &str, login: &str) -> Result<Token, String> {
    let token = run(
        "gh",
        &["auth", "token", "--hostname", host, "--user", login],
    )?;
    let token = token.trim();
    if token.is_empty() {
        return Err(format!("gh has no token for {login} on {host}"));
    }
    Ok(Token(token.to_string()))
}

/// Whether a gh error means the account can't see the repository, as
/// opposed to a network or other failure. GitHub answers 404 rather than 403
/// for private repositories an account can't see.
pub fn is_access_denied(error: &str) -> bool {
    ["HTTP 404", "HTTP 403", "Could not resolve to a Repository"]
        .iter()
        .any(|marker| error.contains(marker))
}

/// Whether `host` is GitHub: github.com, a GitHub Enterprise Cloud host
/// (`*.ghe.com`), or a GitHub Enterprise Server gh is signed in to.
pub fn is_github_host(host: &str, gh_hosts: &[String]) -> bool {
    host == "github.com" || host.ends_with(".ghe.com") || gh_hosts.iter().any(|known| known == host)
}

/// The open folders whose `origin` remote is on GitHub, in the window's
/// order. Folders on other hosts (Bitbucket, GitLab) are left out: they
/// have no GitHub Actions. `branch` is left empty; see [`current_branch`].
pub fn find_repos(folders: &[String], gh_hosts: &[String]) -> Result<Vec<Repo>, String> {
    let mut repos = Vec::new();
    let mut elsewhere = Vec::new();
    for folder in folders {
        // A folder that isn't a git clone, or has no origin, has no Actions.
        let Ok(remote) = run("git", &["-C", folder, "remote", "get-url", "origin"]) else {
            continue;
        };
        let Some((host, owner, name)) = parse_remote(&remote) else {
            continue;
        };
        if !is_github_host(&host, gh_hosts) {
            elsewhere.push(format!("{owner}/{name} on {host}"));
            continue;
        }
        repos.push(Repo {
            folder: folder.clone(),
            host,
            owner,
            name,
            branch: None,
            account: None,
            token: None,
        });
    }
    if !repos.is_empty() {
        return Ok(repos);
    }
    Err(if elsewhere.is_empty() {
        "None of this window's folders is a GitHub repository. Open a clone of one.".to_string()
    } else {
        format!(
            "None of this window's folders is on GitHub ({}), so there are no GitHub \
             Actions to show.",
            elsewhere.join(", ")
        )
    })
}

/// The branch checked out in `folder`; none when HEAD is detached.
pub fn current_branch(folder: &str) -> Option<String> {
    run("git", &["-C", folder, "branch", "--show-current"])
        .ok()
        .map(|branch| branch.trim().to_string())
        .filter(|branch| !branch.is_empty())
}

/// The newest runs, on one branch or all of them, newest first.
pub fn list_runs(repo: &Repo, branch: Option<&str>, limit: u32) -> Result<Vec<Run>, String> {
    let gh_repo = repo.gh_repo();
    let limit = limit.to_string();
    let mut args = vec![
        "run", "list", "-R", &gh_repo, "-L", &limit, "--json", RUN_FIELDS,
    ];
    if let Some(branch) = branch {
        args.extend(["-b", branch]);
    }
    let json = run_gh(repo, &args)?;
    serde_json::from_str(&json).map_err(|error| format!("unexpected gh output: {error}"))
}

pub fn list_jobs(repo: &Repo, run_id: u64) -> Result<Vec<Job>, String> {
    #[derive(Deserialize)]
    struct Jobs {
        jobs: Vec<Job>,
    }
    let json = run_gh(
        repo,
        &[
            "run",
            "view",
            &run_id.to_string(),
            "-R",
            &repo.gh_repo(),
            "--json",
            "jobs",
        ],
    )?;
    let jobs: Jobs =
        serde_json::from_str(&json).map_err(|error| format!("unexpected gh output: {error}"))?;
    Ok(jobs.jobs)
}

/// Branches on `origin`, most recently committed to first, from the local
/// clone's remote-tracking refs (as of the last fetch). Runs only exist for
/// pushed branches, so these are the ones worth offering.
pub fn remote_branches(repo: &Repo, limit: u32) -> Vec<String> {
    let count = format!("--count={limit}");
    let output = run(
        "git",
        &[
            "-C",
            &repo.folder,
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:lstrip=3)",
            &count,
            "refs/remotes/origin",
        ],
    );
    // A clone with no remote-tracking refs just gets no suggestions.
    output
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|branch| !branch.is_empty() && *branch != "HEAD")
        .map(str::to_string)
        .collect()
}

/// Enabled workflows, sorted by name.
pub fn list_workflows(repo: &Repo) -> Result<Vec<Workflow>, String> {
    let json = run_gh(
        repo,
        &[
            "workflow",
            "list",
            "-R",
            &repo.gh_repo(),
            "-L",
            "200",
            "--json",
            "id,name,path",
        ],
    )?;
    let mut workflows: Vec<Workflow> =
        serde_json::from_str(&json).map_err(|error| format!("unexpected gh output: {error}"))?;
    workflows.sort_by_key(|workflow| workflow.name.to_lowercase());
    Ok(workflows)
}

/// How each workflow file in the folder can be triggered, by path. Reads every
/// file in one `git grep` (the working tree's tracked files) rather than one
/// process per workflow.
pub fn workflow_triggers(repo: &Repo) -> BTreeMap<String, Trigger> {
    let output = match run(
        "git",
        &[
            "-C",
            &repo.folder,
            "grep",
            "-n",
            "--no-color",
            "-e",
            "",
            "--",
            WORKFLOWS_FOLDER,
        ],
    ) {
        Ok(output) => output,
        // git grep exits 1 when nothing matches, i.e. there are no workflows.
        Err(_) => return BTreeMap::new(),
    };
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for line in output.lines() {
        let Some((path, rest)) = line.split_once(':') else {
            continue;
        };
        let Some((_, text)) = rest.split_once(':') else {
            continue;
        };
        let file = files.entry(path.to_string()).or_default();
        file.push_str(text);
        file.push('\n');
    }
    files
        .into_iter()
        .map(|(path, contents)| (path, parse_trigger(&contents)))
        .collect()
}

pub fn trigger_for(triggers: &BTreeMap<String, Trigger>, workflow: &Workflow) -> Trigger {
    // GitHub-managed workflows (Pages, Dependabot, Copilot) have no file.
    if !workflow.path.starts_with(WORKFLOWS_FOLDER) {
        return Trigger::NotManual;
    }
    triggers
        .get(&workflow.path)
        .copied()
        .unwrap_or(Trigger::Unknown)
}

fn strip_comment(line: &str) -> &str {
    let mut previous_is_space = true;
    for (index, character) in line.char_indices() {
        if character == '#' && previous_is_space {
            return &line[..index];
        }
        previous_is_space = character.is_whitespace();
    }
    line
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// Looks for `workflow_dispatch` in the workflow's top-level `on:` section,
/// so a mention elsewhere (an `if:` comparing `github.event_name`) doesn't
/// count. A full YAML parser would be more exact; this covers the block,
/// list and inline forms GitHub documents.
pub fn parse_trigger(contents: &str) -> Trigger {
    let lines: Vec<&str> = contents
        .lines()
        .map(strip_comment)
        .map(str::trim_end)
        .collect();
    let on_keys = ["on:", "\"on\":", "'on':", "true:"];
    let Some(on_index) = lines
        .iter()
        .position(|line| indent(line) == 0 && on_keys.iter().any(|key| line.starts_with(key)))
    else {
        return Trigger::NotManual;
    };
    let on_line = lines[on_index];
    let inline = on_line
        .split_once(':')
        .map_or("", |(_, value)| value)
        .trim();
    if !inline.is_empty() {
        return if inline.contains("workflow_dispatch") {
            Trigger::Manual { inputs: false }
        } else {
            Trigger::NotManual
        };
    }
    let section: Vec<&str> = lines[on_index + 1..]
        .iter()
        .copied()
        .take_while(|line| line.trim().is_empty() || indent(line) > 0)
        .collect();
    let Some(dispatch_index) = section
        .iter()
        .position(|line| line.contains("workflow_dispatch"))
    else {
        return Trigger::NotManual;
    };
    let dispatch_line = section[dispatch_index];
    let dispatch_indent = indent(dispatch_line);
    let inputs = section[dispatch_index + 1..]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .take_while(|line| indent(line) > dispatch_indent)
        .any(|line| line.trim_start().starts_with("inputs:"));
    Trigger::Manual { inputs }
}

/// Runs gh against the repository and returns what it printed.
pub fn gh(repo: &Repo, args: &[&str]) -> Result<String, String> {
    let gh_repo = repo.gh_repo();
    let mut args = args.to_vec();
    args.extend(["-R", &gh_repo]);
    run_gh(repo, &args)
}

#[cfg(test)]
mod tests {
    use super::{
        Repo, Token, Trigger, is_access_denied, is_github_host, parse_accounts, parse_all_accounts,
        parse_remote, parse_trigger,
    };

    #[test]
    fn test_is_github_host() {
        let known = ["github.example.com".to_string()];
        assert!(is_github_host("github.com", &[]));
        assert!(is_github_host("acme.ghe.com", &[]));
        assert!(is_github_host("github.example.com", &known));
        assert!(!is_github_host("bitbucket.org", &known));
        assert!(!is_github_host("gitlab.com", &known));
    }

    #[test]
    fn test_parse_all_accounts() {
        let json = r#"{"hosts":{
            "github.com":[{"state":"success","active":true,"login":"personal"}],
            "github.example.com":[{"state":"success","active":true,"login":"work"}]
        }}"#;
        let hosts = parse_all_accounts(json).expect("parses");
        let names: Vec<&str> = hosts.keys().map(String::as_str).collect();
        assert_eq!(names, ["github.com", "github.example.com"]);
        assert_eq!(hosts["github.example.com"][0].login, "work");
    }

    #[test]
    fn test_parse_accounts() {
        let json = r#"{"hosts":{"github.com":[
            {"state":"success","active":false,"login":"work"},
            {"state":"success","active":true,"login":"personal"},
            {"state":"error","active":false,"login":"old","error":"token expired"}
        ]}}"#;
        let accounts = parse_accounts(json, "github.com").expect("parses");
        let logins: Vec<&str> = accounts
            .iter()
            .map(|account| account.login.as_str())
            .collect();
        assert_eq!(logins, ["personal", "work", "old"]);
        assert!(accounts[0].active);
        assert_eq!(accounts[2].problem.as_deref(), Some("token expired"));
        assert!(
            parse_accounts(r#"{"hosts":{}}"#, "github.com")
                .expect("parses")
                .is_empty()
        );
        assert!(parse_accounts("not json", "github.com").is_err());
    }

    #[test]
    fn test_gh_env_and_hidden_token() {
        let mut repo = Repo {
            folder: "/repo".into(),
            host: "github.com".into(),
            owner: "owner".into(),
            name: "repo".into(),
            branch: None,
            account: Some("work".into()),
            token: None,
        };
        assert!(repo.gh_env().is_empty());
        repo.token = Some(Token("secret-value".into()));
        assert_eq!(
            repo.gh_env(),
            [("GH_TOKEN".to_string(), "secret-value".to_string())]
        );
        assert!(!format!("{repo:?}").contains("secret-value"));
        repo.host = "ghe.example.com".into();
        assert_eq!(repo.gh_env()[0].0, "GH_ENTERPRISE_TOKEN");
    }

    #[test]
    fn test_is_access_denied() {
        assert!(is_access_denied(
            "gh run list: failed to get runs: HTTP 404: Not Found (https://api.github.com/...)"
        ));
        assert!(!is_access_denied("gh run list: dial tcp: no such host"));
    }

    fn parsed(host: &str, owner: &str, name: &str) -> Option<(String, String, String)> {
        Some((host.into(), owner.into(), name.into()))
    }

    #[test]
    fn test_parse_remote() {
        let expected = parsed("github.com", "paterschris", "lathe");
        assert_eq!(
            parse_remote("git@github.com:paterschris/lathe.git"),
            expected
        );
        assert_eq!(
            parse_remote("https://github.com/paterschris/lathe"),
            expected
        );
        assert_eq!(
            parse_remote("https://github.com/paterschris/lathe.git\n"),
            expected
        );
        assert_eq!(
            parse_remote("ssh://git@github.com/paterschris/lathe.git"),
            expected
        );
        assert_eq!(
            parse_remote("ssh://git@github.com:22/paterschris/lathe"),
            expected
        );
        assert_eq!(
            parse_remote("https://token@github.com/paterschris/lathe/"),
            expected
        );
        assert_eq!(
            parse_remote("git@ghe.example.com:team/service.git"),
            parsed("ghe.example.com", "team", "service")
        );
        assert_eq!(
            parse_remote("git@github.com:123org/repo.git"),
            parsed("github.com", "123org", "repo")
        );
        assert_eq!(parse_remote("/local/path/repo"), None);
        assert_eq!(parse_remote("not a url"), None);
        assert_eq!(parse_remote("git@github.com:owner/re po;rm"), None);
    }

    #[test]
    fn test_parse_trigger() {
        let manual = Trigger::Manual { inputs: false };
        assert_eq!(parse_trigger("on: workflow_dispatch\njobs: {}\n"), manual);
        assert_eq!(parse_trigger("on: [push, workflow_dispatch]\n"), manual);
        assert_eq!(
            parse_trigger("\"on\":\n  - push\n  - workflow_dispatch\n"),
            manual
        );
        assert_eq!(
            parse_trigger("on:\n  push:\n  workflow_dispatch:\njobs:\n"),
            manual
        );
        assert_eq!(
            parse_trigger(
                "on:\n  workflow_dispatch:\n    inputs:\n      tag:\n        required: true\n"
            ),
            Trigger::Manual { inputs: true }
        );
        // `inputs` under a sibling trigger isn't the dispatch's.
        assert_eq!(
            parse_trigger(
                "on:\n  workflow_dispatch:\n  workflow_call:\n    inputs:\n      a: {}\n"
            ),
            manual
        );
        assert_eq!(parse_trigger("on: push\n"), Trigger::NotManual);
        assert_eq!(
            parse_trigger(
                "on:\n  push:\n  # workflow_dispatch:\njobs:\n  a:\n    if: github.event_name == 'workflow_dispatch'\n"
            ),
            Trigger::NotManual
        );
    }
}
