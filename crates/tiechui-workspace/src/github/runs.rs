use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use tiechui_protocol::TurnId;
use tiechui_protocol::workspace::{
    CiConclusion, CiResult, GitHubUnavailable, PullRequestDetails, PullRequestInfo,
};

use super::{Change, GitHub, PullRequestId, valid_sha};

#[derive(Clone)]
pub struct Head {
    pr: PullRequestId,
    sha: String,
    branch: Option<String>,
}

impl Head {
    pub fn of(pr: &PullRequestDetails) -> Option<Self> {
        let (sha, branch) = match &pr.info {
            PullRequestInfo::Available {
                head_sha,
                head_branch,
                ..
            }
            | PullRequestInfo::StatsMissing {
                head_sha,
                head_branch,
                ..
            } => (head_sha, head_branch),
            PullRequestInfo::Unavailable { .. } => return None,
        };
        if !valid_sha(sha) {
            return None;
        }
        Some(Self {
            pr: PullRequestId::new(&pr.repo, pr.number)?,
            sha: sha.clone(),
            branch: branch.clone(),
        })
    }

    pub fn same_commit(&self, pr: &PullRequestDetails) -> bool {
        self.pr.number == pr.number
            && self.pr.repo == pr.repo
            && match &pr.info {
                PullRequestInfo::Available { head_sha, .. }
                | PullRequestInfo::StatsMissing { head_sha, .. } => head_sha == &self.sha,
                PullRequestInfo::Unavailable { .. } => false,
            }
    }

    pub fn result(&self, turn_id: TurnId, run: &CompletedRun) -> CiResult {
        CiResult {
            turn_id,
            repo: self.pr.repo.clone(),
            number: self.pr.number,
            head_sha: self.sha.clone(),
            run_id: run.id.to_string(),
            run_attempt: run.attempt,
            conclusion: run.conclusion,
        }
    }
}

impl Change {
    pub fn verified_details(&self, pr: PullRequestDetails) -> Option<PullRequestDetails> {
        let id = PullRequestId::new(&pr.repo, pr.number)?;
        match self {
            Self::Created(expected) => verify_created_details(expected, &id, &pr)?,
            Self::Pushed { repo, branch, sha } => {
                verify_pushed_details(repo, branch, sha, &id, &pr)?;
            }
        }
        Some(id.details(pr.info))
    }
}

fn verify_created_details(
    expected: &PullRequestId,
    id: &PullRequestId,
    pr: &PullRequestDetails,
) -> Option<()> {
    if id != expected {
        return None;
    }
    if !matches!(pr.info, PullRequestInfo::Unavailable { .. }) {
        Head::of(pr)?;
    }
    Some(())
}

fn verify_pushed_details(
    repo: &str,
    branch: &str,
    sha: &str,
    id: &PullRequestId,
    pr: &PullRequestDetails,
) -> Option<()> {
    let head = Head::of(pr)?;
    if id.repo != repo || head.branch.as_deref() != Some(branch) || !head.sha.starts_with(sha) {
        return None;
    }
    Some(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletedRun {
    pub id: u64,
    pub attempt: u32,
    pub conclusion: CiConclusion,
}

#[derive(Default)]
pub struct RunBatch {
    pub completed: Vec<CompletedRun>,
    pub pending: bool,
    pub retry: Option<GitHubUnavailable>,
}

#[derive(Deserialize)]
struct RunPage {
    workflow_runs: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Repo {
    full_name: String,
}

#[derive(Deserialize)]
struct PullRequest {
    number: u32,
}

#[derive(Deserialize)]
struct WorkflowRun {
    id: u64,
    run_attempt: u32,
    head_sha: String,
    head_branch: Option<String>,
    repository: Repo,
    head_repository: Option<Repo>,
    pull_requests: Vec<PullRequest>,
    event: String,
    status: String,
    conclusion: Option<String>,
}

impl WorkflowRun {
    fn matches(&self, head: &Head) -> bool {
        if !self
            .repository
            .full_name
            .eq_ignore_ascii_case(&head.pr.repo)
            || self.head_sha != head.sha
            || (head.branch.is_some() && self.head_branch != head.branch)
        {
            return false;
        }
        if !self.pull_requests.is_empty() {
            return self
                .pull_requests
                .iter()
                .any(|pr| pr.number == head.pr.number);
        }
        self.event == "push"
            && head.branch.is_some()
            && self
                .head_repository
                .as_ref()
                .is_none_or(|repo| repo.full_name.eq_ignore_ascii_case(&head.pr.repo))
    }

    fn completed(&self) -> Option<CompletedRun> {
        if self.status != "completed" || self.id == 0 || self.run_attempt == 0 {
            return None;
        }
        let conclusion = match self.conclusion.as_deref()? {
            "success" => CiConclusion::Passed,
            "failure" | "timed_out" | "action_required" | "startup_failure" => CiConclusion::Failed,
            "cancelled" => CiConclusion::Cancelled,
            _ => return None,
        };
        Some(CompletedRun {
            id: self.id,
            attempt: self.run_attempt,
            conclusion,
        })
    }
}

impl GitHub {
    pub async fn runs(
        &self,
        head: &Head,
        known: &[CompletedRun],
    ) -> Result<RunBatch, GitHubUnavailable> {
        let endpoint = format!(
            "repos/{}/actions/runs?head_sha={}&per_page=100",
            head.pr.repo, head.sha
        );
        let pages: Vec<RunPage> = self
            .query(&["api", "--method", "GET", "--paginate", "--slurp", &endpoint])
            .await?;
        let mut batch = RunBatch::default();
        let mut seen: HashSet<_> = known.iter().map(|run| (run.id, run.attempt)).collect();
        let reruns = collect_matching_runs(pages, head, &mut seen, &mut batch);
        self.fetch_missing_attempts(head, reruns, &mut seen, &mut batch)
            .await;
        batch.completed.sort_by_key(|run| (run.id, run.attempt));
        Ok(batch)
    }

    async fn fetch_missing_attempts(
        &self,
        head: &Head,
        reruns: Vec<(u64, u32)>,
        seen: &mut HashSet<(u64, u32)>,
        batch: &mut RunBatch,
    ) {
        let missing = reruns
            .into_iter()
            .flat_map(|(id, attempt)| (1..attempt).map(move |n| (id, n)))
            .filter(|key| seen.insert(*key));
        for (id, attempt) in missing.take(8) {
            let path = format!(
                "repos/{}/actions/runs/{id}/attempts/{attempt}",
                head.pr.repo
            );
            match self
                .query::<WorkflowRun>(&["api", "--method", "GET", &path])
                .await
            {
                Ok(run) if run.id == id && run.run_attempt == attempt && run.matches(head) => {
                    batch.completed.extend(run.completed());
                }
                Ok(_) => {}
                Err(error) => {
                    batch.retry = Some(error);
                    break;
                }
            }
        }
    }
}

fn collect_matching_runs(
    pages: Vec<RunPage>,
    head: &Head,
    seen: &mut HashSet<(u64, u32)>,
    batch: &mut RunBatch,
) -> Vec<(u64, u32)> {
    let mut reruns = Vec::new();
    for run in pages
        .into_iter()
        .flat_map(|page| page.workflow_runs)
        .filter_map(|run| serde_json::from_value::<WorkflowRun>(run).ok())
        .filter(|run| run.matches(head))
    {
        batch.pending |= run.status != "completed";
        seen.insert((run.id, run.run_attempt));
        if run.id > 0 && run.run_attempt > 1 {
            reruns.push((run.id, run.run_attempt));
        }
        batch.completed.extend(run.completed());
    }
    reruns
}
