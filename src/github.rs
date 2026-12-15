use crate::state::Lease;
use anyhow::{anyhow, bail, Context, Result};
use reqwest::header::{ACCEPT, USER_AGENT};
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::info;

const API_CALLS_PER_HOUR: usize = 300;
const BUDGET_LOG_INTERVAL: Duration = Duration::from_secs(600);
const RATE_WINDOW: Duration = Duration::from_secs(3600);

pub(crate) struct Github {
    client: Client,
    token: Option<String>,
    owner: String,
    name: String,
    repo: String,
    limiter: ApiLimiter,
}

#[derive(Debug, Clone)]
pub(crate) struct ReleaseInfo {
    pub(crate) id: u64,
    pub(crate) body: String,
}

impl Github {
    pub(crate) fn new(repo: &str, token: &str) -> Result<Self> {
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| anyhow!("GITHUB_REPOSITORY must be owner/repo"))?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            bail!("GITHUB_REPOSITORY must be owner/repo");
        }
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
        if status == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            return Err(anyhow!("github request status {}", status.as_u16()));
        }
        let bytes = response.bytes().await.context("github response body")?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let value = serde_json::from_slice(&bytes).context("github response json")?;
        Ok(Some(value))
    }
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
    async fn note_request(&self) {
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
                    state.calls.push_back(now);
                    if now.duration_since(state.last_log) >= BUDGET_LOG_INTERVAL {
                        info!(
                            event = "gh_api_budget",
                            gh_api_calls_60m = state.calls.len(),
                            limit = API_CALLS_PER_HOUR
                        );
                        state.last_log = now;
                    }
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
}
