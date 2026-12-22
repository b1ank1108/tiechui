//! Read-only GitHub queries on the session's execution host.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tiechui_protocol::workspace::{GitHubUnavailable, PullRequestDetails, PullRequestInfo};
use tokio::process::Command;

use crate::git;

mod evidence;
mod runs;
pub use evidence::{Change, changes};
pub use runs::{CompletedRun, Head, RunBatch};

const PR_FIELDS: &str = "number,title,additions,deletions,url,headRefOid,headRefName";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PullRequestId {
    repo: String,
    number: u32,
}

impl PullRequestId {
    pub fn new(repo: &str, number: u32) -> Option<Self> {
        if number == 0 {
            return None;
        }
        Some(Self {
            repo: repository(repo)?,
            number,
        })
    }

    pub fn from_url(url: &str) -> Option<Self> {
        let (repo, digits) = url
            .strip_prefix("https://github.com/")?
            .split_once("/pull/")?;
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Self::new(repo, digits.parse().ok()?)
    }

    fn details(&self, info: PullRequestInfo) -> PullRequestDetails {
        PullRequestDetails {
            repo: self.repo.clone(),
            number: self.number,
            url: format!("https://github.com/{}/pull/{}", self.repo, self.number),
            info,
        }
    }
}

fn repository(repo: &str) -> Option<String> {
    let (owner, name) = repo.split_once('/')?;
    let valid = !owner.is_empty()
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !matches!(name, "" | "." | "..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b));
    valid.then(|| repo.to_ascii_lowercase())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestResponse {
    number: u32,
    url: String,
    title: String,
    head_ref_oid: String,
    head_ref_name: Option<String>,
    additions: Option<u64>,
    deletions: Option<u64>,
    is_cross_repository: Option<bool>,
}

#[derive(Deserialize)]
struct Commit {
    sha: String,
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

impl PullRequestResponse {
    fn info(self, id: &PullRequestId) -> Result<PullRequestInfo, GitHubUnavailable> {
        if self.number != id.number
            || PullRequestId::from_url(&self.url).as_ref() != Some(id)
            || self.title.trim().is_empty()
            || !valid_sha(&self.head_ref_oid)
        {
            return Err(GitHubUnavailable::InvalidResponse);
        }
        let title = self.title;
        let head_sha = self.head_ref_oid.to_ascii_lowercase();
        let head_branch = self.head_ref_name.filter(|name| !name.is_empty());
        Ok(match (self.additions, self.deletions) {
            (Some(additions), Some(deletions)) => PullRequestInfo::Available {
                title,
                head_sha,
                head_branch,
                additions,
                deletions,
            },
            _ => PullRequestInfo::StatsMissing {
                title,
                head_sha,
                head_branch,
            },
        })
    }
}

pub struct GitHub {
    root: PathBuf,
    env: BTreeMap<String, String>,
}

impl GitHub {
    pub fn new(root: PathBuf, env: BTreeMap<String, String>) -> Self {
        Self { root, env }
    }

    pub async fn details(&self, id: &PullRequestId) -> PullRequestDetails {
        let number = id.number.to_string();
        let info = self
            .query::<PullRequestResponse>(&[
                "pr", "view", &number, "--repo", &id.repo, "--json", PR_FIELDS,
            ])
            .await
            .and_then(|pr| pr.info(id))
            .unwrap_or_else(|reason| PullRequestInfo::Unavailable { reason });
        id.details(info)
    }

    pub async fn resolve(
        &self,
        source: &Change,
    ) -> Result<Option<PullRequestDetails>, GitHubUnavailable> {
        match source {
            Change::Created(id) => Ok(Some(self.details(id).await)),
            Change::Pushed { repo, branch, sha } => self.resolve_pushed(repo, branch, sha).await,
        }
    }

    async fn resolve_pushed(
        &self,
        repo: &str,
        branch: &str,
        sha: &str,
    ) -> Result<Option<PullRequestDetails>, GitHubUnavailable> {
        let prs: Vec<PullRequestResponse> = self
            .query(&[
                "pr",
                "list",
                "--repo",
                repo,
                "--head",
                branch,
                "--state",
                "open",
                "--json",
                &format!("{PR_FIELDS},isCrossRepository"),
            ])
            .await?;
        let Some(mut pr) = single_open_branch_pr(prs, branch) else {
            return Ok(None);
        };
        let id = PullRequestId::new(repo, pr.number).ok_or(GitHubUnavailable::InvalidResponse)?;
        if !pr.head_ref_oid.starts_with(sha) {
            let Some(earlier) = self.earlier_commit(&id, branch, sha).await? else {
                return Ok(None);
            };
            pr.head_ref_oid = earlier;
            pr.additions = None;
            pr.deletions = None;
        }
        Ok(Some(id.details(pr.info(&id)?)))
    }

    async fn earlier_commit(
        &self,
        id: &PullRequestId,
        branch: &str,
        prefix: &str,
    ) -> Result<Option<String>, GitHubUnavailable> {
        let sha = if valid_sha(prefix) {
            prefix.to_owned()
        } else {
            let path = format!("repos/{}/commits/{prefix}", id.repo);
            let commit: Commit = self
                .query(&["api", "--method", "GET", &path, "--jq", "{sha: .sha}"])
                .await?;
            if !valid_sha(&commit.sha) || !commit.sha.starts_with(prefix) {
                return Err(GitHubUnavailable::InvalidResponse);
            }
            commit.sha
        };
        let path = format!("repos/{}/commits/{sha}/pulls", id.repo);
        let prs: Vec<serde_json::Value> = self.query(&["api", "--method", "GET", &path]).await?;
        let linked = prs.iter().any(|pr| {
            pr["number"] == id.number
                && pr["state"] == "open"
                && pr["head"]["ref"] == branch
                && pr["base"]["repo"]["full_name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(&id.repo))
        });
        Ok(linked.then_some(sha))
    }

    async fn query<T: DeserializeOwned>(&self, args: &[&str]) -> Result<T, GitHubUnavailable> {
        static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
        let _slot = SLOTS
            .acquire()
            .await
            .map_err(|_| GitHubUnavailable::Unknown)?;
        let mut command = Command::from(git::command("gh", &self.root, args, &self.env));
        command
            .env("GH_HOST", "github.com")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .kill_on_drop(true);
        let output = tokio::time::timeout(Duration::from_secs(10), command.output())
            .await
            .map_err(|_| GitHubUnavailable::Network)?
            .map_err(|error| match error.kind() {
                ErrorKind::NotFound => GitHubUnavailable::GhMissing,
                _ => GitHubUnavailable::Unknown,
            })?;
        if !output.status.success() {
            return Err(gh_error(output.status.code(), &output.stderr));
        }
        serde_json::from_slice(&output.stdout).map_err(|_| GitHubUnavailable::InvalidResponse)
    }
}

fn single_open_branch_pr(
    prs: Vec<PullRequestResponse>,
    branch: &str,
) -> Option<PullRequestResponse> {
    let mut matching = prs.into_iter().filter(|pr| {
        pr.head_ref_name.as_deref() == Some(branch) && pr.is_cross_repository == Some(false)
    });
    let pr = matching.next()?;
    matching.next().is_none().then_some(pr)
}

fn gh_error(code: Option<i32>, stderr: &[u8]) -> GitHubUnavailable {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    let has = |patterns: &[&str]| patterns.iter().any(|pattern| message.contains(pattern));
    if has(&["rate limit", "http 429", "too many requests"]) {
        GitHubUnavailable::RateLimited
    } else if code == Some(4)
        || has(&[
            "gh auth login",
            "not logged in",
            "http 401",
            "bad credentials",
        ])
    {
        GitHubUnavailable::NotLoggedIn
    } else if has(&[
        "error connecting",
        "network",
        "dial tcp",
        "timeout",
        "timed out",
        "connection refused",
        "no such host",
        "tls handshake",
    ]) {
        GitHubUnavailable::Network
    } else if has(&[
        "could not resolve to",
        "no pull requests found",
        "http 404",
        "not found",
    ]) {
        GitHubUnavailable::NotFound
    } else {
        GitHubUnavailable::Unknown
    }
}
