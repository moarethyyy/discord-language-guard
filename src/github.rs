use crate::state::Lease;
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use reqwest::header::{ACCEPT, ETAG, IF_NONE_MATCH, USER_AGENT};
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::sync::Mutex as AsyncMutex;
use tracing::info;

const API_CALLS_PER_HOUR: usize = 300;
const STATE_BRANCH: &str = "state";
const STATE_FILE_PATH: &str = "state.json";
const WATCH_FILE_PATH: &str = "watch.json";
pub(crate) const REPO_ACTIVITY_PER_PAGE: usize = 100;
pub(crate) const REPO_LIST_PER_PAGE: usize = 100;
pub(crate) const REPO_BRANCH_PAGES: usize = 10;
const BUDGET_LOG_INTERVAL: Duration = Duration::from_secs(600);
const RATE_WINDOW: Duration = Duration::from_secs(3600);

pub(crate) struct Github {
    client: Client,
    token: Option<String>,
    owner: String,
    name: String,
    repo: String,
    limiter: ApiLimiter,
    state_lock: AsyncMutex<()>,
}

#[derive(Debug, Clone)]
pub(crate) struct ReleaseInfo {
    pub(crate) id: u64,
    pub(crate) body: String,
}

pub(crate) struct StateFile {
    pub(crate) content: String,
    pub(crate) sha: String,
}

pub(crate) enum PutStateResult {
    Updated { sha: Option<String> },
    Conflict,
}

pub(crate) struct PollResponse {
    pub(crate) not_modified: bool,
    pub(crate) etag: Option<String>,
    pub(crate) value: Option<Value>,
}

impl Github {
    pub(crate) fn new(repo: &str, token: &str) -> Result<Self> {
        let (owner, name) = split_repo(repo)?;
        let client = Client::builder()
            .user_agent("discord-language-guard/0.1.0")
            .build()
            .context("build GitHub client")?;
        let token = if token.trim().is_empty() {
            None
        } else {
            Some(token.to_string())
        };
        Ok(Self {
            client,
            token,
            owner: owner.to_string(),
            name: name.to_string(),
            repo: repo.to_string(),
            limiter: ApiLimiter::default(),
            state_lock: AsyncMutex::new(()),
        })
    }

    pub(crate) async fn ensure_state_release(&self) -> Result<()> {
        if self.read_release().await?.is_some() {
            return Ok(());
        }

        let payload = json!({
            "tag_name": "state",
            "name": "state",
            "body": Lease::default().to_body(),
            "draft": false,
            "prerelease": true,
            "make_latest": "false",
        });
        match self
            .request(Method::POST, &self.api("/releases"), Some(payload))
            .await
        {
            Ok(Some(_)) => {
                info!(event = "state_release_created");
                Ok(())
            }
            Ok(None) => bail!("state release creation returned no body"),
            Err(error) => {
                if self.read_release().await?.is_some() {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    pub(crate) async fn read_release(&self) -> Result<Option<ReleaseInfo>> {
        let Some(value) = self
            .request(Method::GET, &self.api("/releases/tags/state"), None)
            .await?
        else {
            return Ok(None);
        };
        let id = value
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("state release has no id"))?;
        let body = value
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        Ok(Some(ReleaseInfo { id, body }))
    }

    pub(crate) async fn read_lease(&self) -> Result<(ReleaseInfo, Lease)> {
        let release = self
            .read_release()
            .await?
            .ok_or_else(|| anyhow!("state release missing"))?;
        let lease = Lease::from_body(&release.body);
        Ok((release, lease))
    }

    pub(crate) async fn patch_lease(&self, release_id: u64, lease: &Lease) -> Result<()> {
        let payload = json!({ "body": lease.to_body() });
        self.request(
            Method::PATCH,
            &self.api(&format!("/releases/{release_id}")),
            Some(payload),
        )
        .await?;
        Ok(())
    }

    async fn branch_head(&self) -> Result<Option<String>> {
        let Some(value) = self
            .request(
                Method::GET,
                &self.api(&format!("/git/ref/heads/{STATE_BRANCH}")),
                None,
            )
            .await?
        else {
            return Ok(None);
        };
        let sha = value
            .pointer("/object/sha")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("state branch ref has no sha"))?;
        Ok(Some(sha.to_string()))
    }

    pub(crate) async fn read_bot_state(&self) -> Result<Option<StateFile>> {
        self.read_state_file(STATE_FILE_PATH).await
    }

    pub(crate) async fn read_watch_state(&self) -> Result<Option<StateFile>> {
        self.read_state_file(WATCH_FILE_PATH).await
    }

    async fn read_state_file(&self, path: &str) -> Result<Option<StateFile>> {
        let Some(head) = self.branch_head().await? else {
            return Ok(None);
        };
        let url = self.api(&format!("/contents/{path}?ref={head}"));
        let Some(value) = self.request(Method::GET, &url, None).await? else {
            return Ok(None);
        };
        let sha = value
            .get("sha")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("state file has no sha"))?
            .to_string();
        let encoding = value
            .get("encoding")
            .and_then(Value::as_str)
            .unwrap_or("base64");
        if encoding != "base64" {
            bail!("state file has unsupported encoding");
        }
        let encoded = value
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("state file has no content"))?;
        let compact: String = encoded
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        let bytes = STANDARD.decode(compact).context("decode state file")?;
        let content = String::from_utf8(bytes).context("state file is not utf-8")?;
        Ok(Some(StateFile { content, sha }))
    }

    pub(crate) async fn ensure_bot_state_branch(&self, initial_body: &str) -> Result<()> {
        if self.branch_head().await?.is_some() {
            return Ok(());
        }

        let blob = self
            .request(
                Method::POST,
                &self.api("/git/blobs"),
                Some(json!({
                    "content": initial_body,
                    "encoding": "utf-8",
                })),
            )
            .await?
            .ok_or_else(|| anyhow!("state blob creation returned no body"))?;
        let blob_sha = blob
            .get("sha")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("state blob has no sha"))?
            .to_string();

        let tree = self
            .request(
                Method::POST,
                &self.api("/git/trees"),
                Some(json!({
                    "tree": [{
                        "path": STATE_FILE_PATH,
                        "mode": "100644",
                        "type": "blob",
                        "sha": blob_sha,
                    }],
                })),
            )
            .await?
            .ok_or_else(|| anyhow!("state tree creation returned no body"))?;
        let tree_sha = tree
            .get("sha")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("state tree has no sha"))?
            .to_string();

        let commit = self
            .request(
                Method::POST,
                &self.api("/git/commits"),
                Some(json!({
                    "message": "Initialize anti-ping state",
                    "tree": tree_sha,
                    "parents": [],
                })),
            )
            .await?
            .ok_or_else(|| anyhow!("state commit creation returned no body"))?;
        let commit_sha = commit
            .get("sha")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("state commit has no sha"))?
            .to_string();

        let (status, _) = self
            .request_raw(
                Method::POST,
                &self.api("/git/refs"),
                Some(json!({
                    "ref": format!("refs/heads/{STATE_BRANCH}"),
                    "sha": commit_sha,
                })),
            )
            .await?;
        if status.is_success() {
            info!(event = "state_branch_created");
            Ok(())
        } else if status == StatusCode::CONFLICT || status == StatusCode::UNPROCESSABLE_ENTITY {
            Ok(())
        } else {
            Err(anyhow!("github ref creation status {}", status.as_u16()))
        }
    }

    pub(crate) async fn write_bot_state(
        &self,
        body: &str,
        sha: Option<&str>,
    ) -> Result<PutStateResult> {
        self.write_state_file(STATE_FILE_PATH, "Update anti-ping state", body, sha)
            .await
    }

    pub(crate) async fn write_watch_state(
        &self,
        body: &str,
        sha: Option<&str>,
    ) -> Result<PutStateResult> {
        self.write_state_file(WATCH_FILE_PATH, "Update repository watch state", body, sha)
            .await
    }

    async fn write_state_file(
        &self,
        path: &str,
        message: &str,
        body: &str,
        sha: Option<&str>,
    ) -> Result<PutStateResult> {
        let _guard = self.state_lock.lock().await;
        let mut payload = json!({
            "message": message,
            "content": STANDARD.encode(body.as_bytes()),
            "branch": STATE_BRANCH,
        });
        if let Some(sha) = sha {
            payload["sha"] = Value::String(sha.to_string());
        }
        let url = self.api(&format!("/contents/{path}"));
        let (status, value) = self.request_raw(Method::PUT, &url, Some(payload)).await?;
        if status.is_success() {
            let sha = value
                .as_ref()
                .and_then(|value| value.pointer("/content/sha"))
                .and_then(Value::as_str)
                .map(str::to_string);
            Ok(PutStateResult::Updated { sha })
        } else if status == StatusCode::NOT_FOUND
            || status == StatusCode::CONFLICT
            || status == StatusCode::UNPROCESSABLE_ENTITY
        {
            Ok(PutStateResult::Conflict)
        } else {
            Err(anyhow!("github state write status {}", status.as_u16()))
        }
    }

    pub(crate) async fn repo_activity(
        &self,
        repo: &str,
        etag: Option<&str>,
    ) -> Result<PollResponse> {
        let (owner, name) = split_repo(repo)?;
        let url = format!(
            "https://api.github.com/repos/{owner}/{name}/activity?per_page={REPO_ACTIVITY_PER_PAGE}&direction=desc&time_period=week"
        );
        self.request_poll(&url, etag).await
    }

    pub(crate) async fn repo_releases(
        &self,
        repo: &str,
        page: usize,
        etag: Option<&str>,
    ) -> Result<PollResponse> {
        ensure_page(page, "releases")?;
        let (owner, name) = split_repo(repo)?;
        let url = format!(
            "https://api.github.com/repos/{owner}/{name}/releases?per_page={REPO_LIST_PER_PAGE}&page={page}"
        );
        self.request_poll(&url, etag).await
    }

    pub(crate) async fn repo_tags(
        &self,
        repo: &str,
        page: usize,
        etag: Option<&str>,
    ) -> Result<PollResponse> {
        ensure_page(page, "tags")?;
        let (owner, name) = split_repo(repo)?;
        let url = format!(
            "https://api.github.com/repos/{owner}/{name}/tags?per_page={REPO_LIST_PER_PAGE}&page={page}"
        );
        self.request_poll(&url, etag).await
    }

    pub(crate) async fn repo_pulls(
        &self,
        repo: &str,
        page: usize,
        etag: Option<&str>,
    ) -> Result<PollResponse> {
        ensure_page(page, "pulls")?;
        let (owner, name) = split_repo(repo)?;
        let url = format!(
            "https://api.github.com/repos/{owner}/{name}/pulls?state=all&sort=updated&direction=desc&per_page={REPO_LIST_PER_PAGE}&page={page}"
        );
        self.request_poll(&url, etag).await
    }

    pub(crate) async fn repo_issues(
        &self,
        repo: &str,
        page: usize,
        etag: Option<&str>,
    ) -> Result<PollResponse> {
        ensure_page(page, "issues")?;
        let (owner, name) = split_repo(repo)?;
        let url = format!(
            "https://api.github.com/repos/{owner}/{name}/issues?state=all&sort=updated&direction=desc&per_page={REPO_LIST_PER_PAGE}&page={page}"
        );
        self.request_poll(&url, etag).await
    }

    pub(crate) async fn repo_branches(&self, repo: &str) -> Result<Vec<Value>> {
        let (owner, name) = split_repo(repo)?;
        let mut branches = Vec::new();
        for page in 1..=REPO_BRANCH_PAGES {
            let url = format!(
                "https://api.github.com/repos/{owner}/{name}/branches?per_page={REPO_LIST_PER_PAGE}&page={page}"
            );
            let Some(value) = self.request(Method::GET, &url, None).await? else {
                break;
            };
            let page_items = value
                .as_array()
                .ok_or_else(|| anyhow!("branches response is not an array"))?;
            let count = page_items.len();
            branches.extend(page_items.iter().cloned());
            if count < REPO_LIST_PER_PAGE {
                break;
            }
        }
        Ok(branches)
    }

    pub(crate) async fn compare_commits_page(
        &self,
        repo: &str,
        base: &str,
        head: &str,
        per_page: usize,
        page: usize,
    ) -> Result<Option<Value>> {
        if !valid_sha(base) || !valid_sha(head) {
            bail!("invalid commit sha");
        }
        ensure_page(page, "compare")?;
        if per_page == 0 {
            bail!("compare per_page must be at least 1");
        }
        let (owner, name) = split_repo(repo)?;
        let url = format!(
            "https://api.github.com/repos/{owner}/{name}/compare/{base}...{head}?per_page={per_page}&page={page}"
        );
        let (status, _, value) = self
            .request_conditional_raw(Method::GET, &url, None, None)
            .await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            bail!("github compare status {}", status.as_u16());
        }
        Ok(Some(value.ok_or_else(|| {
            anyhow!("github compare returned no body")
        })?))
    }

    pub(crate) async fn commit(&self, repo: &str, sha: &str) -> Result<Option<Value>> {
        if !valid_sha(sha) {
            bail!("invalid commit sha");
        }
        let (owner, name) = split_repo(repo)?;
        let url = format!("https://api.github.com/repos/{owner}/{name}/commits/{sha}");
        self.request(Method::GET, &url, None).await
    }

    pub(crate) async fn run_status(&self, run_id: &str) -> Result<String> {
        if run_id.is_empty() || !run_id.chars().all(|character| character.is_ascii_digit()) {
            return Err(anyhow!("run id must be numeric"));
        }
        self.limiter.note_request().await;
        let output = tokio::process::Command::new("gh")
            .arg("run")
            .arg("view")
            .arg(run_id)
            .arg("--repo")
            .arg(&self.repo)
            .arg("--json")
            .arg("status")
            .arg("--jq")
            .arg(".status")
            .env("GH_TOKEN", self.gh_token())
            .output()
            .await
            .context("gh run view")?;
        if !output.status.success() {
            return Err(anyhow!("gh run view failed"));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    pub(crate) async fn dispatch_successor(
        &self,
        lifetime_minutes: u64,
        dry_run: bool,
        generations_left: Option<u32>,
        predecessor_run_id: &str,
    ) -> Result<()> {
        self.limiter.note_request().await;
        let mut command = tokio::process::Command::new("gh");
        command
            .arg("workflow")
            .arg("run")
            .arg("host.yml")
            .arg("--repo")
            .arg(&self.repo)
            .arg("-f")
            .arg(format!("lifetime_minutes={lifetime_minutes}"))
            .arg("-f")
            .arg(format!("dry_run={dry_run}"))
            .arg("-f")
            .arg(format!("predecessor_run_id={predecessor_run_id}"));
        if let Some(generations_left) = generations_left {
            command
                .arg("-f")
                .arg(format!("generations_left={generations_left}"));
        }
        command.env("GH_TOKEN", self.gh_token());
        let output = command.output().await.context("gh workflow run")?;
        if !output.status.success() {
            return Err(anyhow!("gh workflow run failed"));
        }
        Ok(())
    }

    fn gh_token(&self) -> &str {
        self.token.as_deref().unwrap_or_default()
    }

    fn api(&self, path: &str) -> String {
        format!(
            "https://api.github.com/repos/{}/{}{path}",
            self.owner, self.name
        )
    }

    async fn request(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<Option<Value>> {
        let (status, value) = self.request_raw(method, url, body).await?;
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(anyhow!("github request status {}", status.as_u16()));
        }
        Ok(value)
    }

    async fn request_raw(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
    ) -> Result<(StatusCode, Option<Value>)> {
        self.limiter.note_request().await;
        let mut request = self
            .client
            .request(method, url)
            .header(USER_AGENT, "discord-language-guard/0.1.0")
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.context("github request")?;
        let status = response.status();
        let bytes = response.bytes().await.context("github response body")?;
        if !status.is_success() || bytes.is_empty() {
            return Ok((status, None));
        }
        let value = serde_json::from_slice(&bytes).context("github response json")?;
        Ok((status, Some(value)))
    }

    async fn request_poll(&self, url: &str, etag: Option<&str>) -> Result<PollResponse> {
        let (status, etag, value) = self
            .request_conditional_raw(Method::GET, url, None, etag)
            .await?;
        if status == StatusCode::NOT_MODIFIED {
            return Ok(PollResponse {
                not_modified: true,
                etag,
                value: None,
            });
        }
        if !status.is_success() {
            bail!("github poll status {}", status.as_u16());
        }
        Ok(PollResponse {
            not_modified: false,
            etag,
            value: Some(value.ok_or_else(|| anyhow!("github poll returned no body"))?),
        })
    }

    async fn request_conditional_raw(
        &self,
        method: Method,
        url: &str,
        body: Option<Value>,
        etag: Option<&str>,
    ) -> Result<(StatusCode, Option<String>, Option<Value>)> {
        self.limiter.wait_for_slot().await;
        let mut request = self
            .client
            .request(method, url)
            .header(USER_AGENT, "discord-language-guard/0.1.0")
            .header(ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(etag) = etag {
            request = request.header(IF_NONE_MATCH, etag);
        }
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.context("github conditional request")?;
        let status = response.status();
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        if status == StatusCode::NOT_MODIFIED {
            return Ok((status, etag, None));
        }
        self.limiter.record_request();
        let bytes = response
            .bytes()
            .await
            .context("github conditional response body")?;
        if !status.is_success() || bytes.is_empty() {
            return Ok((status, etag, None));
        }
        let value = serde_json::from_slice(&bytes).context("github response json")?;
        Ok((status, etag, Some(value)))
    }
}

fn ensure_page(page: usize, name: &str) -> Result<()> {
    if page == 0 {
        bail!("{name} page must be at least 1");
    }
    Ok(())
}

fn split_repo(repo: &str) -> Result<(&str, &str)> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| anyhow!("repository must be owner/repo"))?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        bail!("repository must be owner/repo");
    }
    Ok((owner, name))
}

fn valid_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.chars().all(|character| character.is_ascii_hexdigit())
}

struct ApiLimiter {
    state: Mutex<LimiterState>,
}

struct LimiterState {
    calls: VecDeque<Instant>,
    last_log: Instant,
}

impl Default for ApiLimiter {
    fn default() -> Self {
        Self {
            state: Mutex::new(LimiterState {
                calls: VecDeque::new(),
                last_log: Instant::now(),
            }),
        }
    }
}

impl ApiLimiter {
    async fn wait_for_slot(&self) {
        loop {
            let wait = {
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                let now = Instant::now();
                while state
                    .calls
                    .front()
                    .is_some_and(|at| now.duration_since(*at) >= RATE_WINDOW)
                {
                    state.calls.pop_front();
                }
                if state.calls.len() < API_CALLS_PER_HOUR {
                    return;
                }
                let Some(oldest) = state.calls.front().copied() else {
                    return;
                };
                (oldest + RATE_WINDOW).saturating_duration_since(now)
            };
            tokio::time::sleep(wait.max(Duration::from_millis(100))).await;
        }
    }

    fn record_request(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let now = Instant::now();
        while state
            .calls
            .front()
            .is_some_and(|at| now.duration_since(*at) >= RATE_WINDOW)
        {
            state.calls.pop_front();
        }
        state.calls.push_back(now);
        if now.duration_since(state.last_log) >= BUDGET_LOG_INTERVAL {
            info!(
                event = "gh_api_budget",
                gh_api_calls_60m = state.calls.len(),
                limit = API_CALLS_PER_HOUR
            );
            state.last_log = now;
        }
    }

    async fn note_request(&self) {
        self.wait_for_slot().await;
        self.record_request();
    }
}
