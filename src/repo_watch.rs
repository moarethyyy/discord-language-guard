use crate::bot::Runtime;
use crate::diff_image::{render_commit_image, CommitImage};
use crate::github::{PollResponse, PutStateResult, REPO_LIST_PER_PAGE};
use anyhow::{anyhow, bail, Context, Result};
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use serenity::http::Http;
use serenity::model::id::{ChannelId, MessageId};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

const WATCH_REPO: &str = "Morethy/gtasa_android_poarthy";
const REPO_URL: &str = "https://github.com/Morethy/gtasa_android_poarthy";
const OWNER_AVATAR: &str = "https://github.com/Morethy.png?size=64";
const WATCH_STATE_VERSION: u32 = 2;
const SEEN_LIMIT: usize = 2_000;
const POLL_INTERVAL: Duration = Duration::from_secs(5);
const SNAPSHOT_POLL_EVERY: u64 = 2;
const MAX_REPO_PAGES: usize = 10;
const MAX_COMPARE_PAGES: usize = 10;
const MAX_TITLE_CHARS: usize = 256;
const MAX_AUTHOR_CHARS: usize = 100;
const MAX_RELEASE_BODY: usize = 600;
const MAX_EVENT_BODY: usize = 300;
const MAX_RELEASE_ASSETS: usize = 3;
const MAX_COMMIT_DETAIL_FETCHES: usize = 20;
const THREAD_NAME: &str = "comments";
const WATCH_STATE_RETRIES: usize = 5;
const COLOR_CODE: u32 = 0x3B82F6;
const COLOR_CREATE: u32 = 0x57F287;
const COLOR_DELETE: u32 = 0xED4245;
const COLOR_MERGE: u32 = 0xFAA61A;
const COLOR_RELEASE: u32 = 0xEB459E;
const COLOR_INFO: u32 = 0x95A5A6;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct WatchState {
    version: u32,
    #[serde(default)]
    seen_keys: VecDeque<String>,
    #[serde(default)]
    releases: BTreeMap<String, ReleaseTrack>,
    #[serde(default)]
    tags: BTreeMap<String, String>,
    #[serde(default)]
    pulls: BTreeMap<String, PullTrack>,
    #[serde(default)]
    issues: BTreeMap<String, IssueTrack>,
    #[serde(default)]
    etags: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ReleaseTrack {
    sig: String,
    tag: String,
    name: String,
    prerelease: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct PullTrack {
    sig: String,
    state: String,
    merged: bool,
    draft: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct IssueTrack {
    sig: String,
    title: String,
    state: String,
    author: String,
    labels: Vec<String>,
}

#[derive(Debug)]
enum LoadedWatchState {
    Current(WatchState),
    Legacy,
}

impl WatchState {
    fn new() -> Self {
        Self {
            version: WATCH_STATE_VERSION,
            seen_keys: VecDeque::new(),
            releases: BTreeMap::new(),
            tags: BTreeMap::new(),
            pulls: BTreeMap::new(),
            issues: BTreeMap::new(),
            etags: BTreeMap::new(),
        }
    }

    fn from_json(body: &str) -> Result<LoadedWatchState> {
        let value: Value = serde_json::from_str(body).context("parse repository watch state")?;
        let version = value
            .get("version")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("repository watch state has no version"))?;
        match version {
            1 => Ok(LoadedWatchState::Legacy),
            2 => {
                let mut state: Self =
                    serde_json::from_value(value).context("parse repository watch state")?;
                state.trim();
                Ok(LoadedWatchState::Current(state))
            }
            other => bail!("unsupported repository watch state version {other}"),
        }
    }

    fn to_json(&self) -> Result<String> {
        serde_json::to_string(self).context("serialize repository watch state")
    }

    fn contains_key(&self, key: &str) -> bool {
        self.seen_keys.iter().any(|seen| seen == key)
    }

    fn remember_key(&mut self, key: String) {
        if !self.contains_key(&key) {
            self.seen_keys.push_back(key);
        }
        self.trim();
    }

    fn trim(&mut self) {
        while self.seen_keys.len() > SEEN_LIMIT {
            self.seen_keys.pop_front();
        }
    }

    fn etag(&self, source: &str) -> Option<&str> {
        self.etags.get(source).map(String::as_str)
    }

    fn set_etag(&mut self, source: &str, etag: Option<String>) {
        if let Some(etag) = etag {
            self.etags.insert(source.to_string(), etag);
        } else {
            self.etags.remove(source);
        }
    }

    fn merge(&mut self, remote: &WatchState) {
        let mut merged = remote.clone();
        for key in &self.seen_keys {
            if !merged.contains_key(key) {
                merged.seen_keys.push_back(key.clone());
            }
        }
        merged.trim();
        *self = merged;
    }
}

struct Watcher {
    rt: Arc<Runtime>,
    webhook_client: reqwest::Client,
    webhook_url: String,
    state: WatchState,
    watch_sha: Option<String>,
    initialized: bool,
    loaded: bool,
    dirty: bool,
}

struct ListFetch {
    not_modified: bool,
    items: Vec<Value>,
    etag: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirectSource {
    Releases,
    Tags,
    Pulls,
    Issues,
}

impl DirectSource {
    fn key(self) -> &'static str {
        match self {
            Self::Releases => "releases",
            Self::Tags => "tags",
            Self::Pulls => "pulls",
            Self::Issues => "issues",
        }
    }
}

pub(crate) fn spawn(rt: &Arc<Runtime>) {
    let rt = rt.clone();
    tokio::spawn(async move {
        let webhook_url = rt.host.repo_watch_webhook_url.clone();
        let mut watcher = Watcher::new(rt.clone(), webhook_url);
        let mut interval = tokio::time::interval(POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut tick = 0u64;
        loop {
            interval.tick().await;
            if !rt.running.load(Ordering::SeqCst) {
                break;
            }
            if !rt.active.load(Ordering::SeqCst) {
                continue;
            }
            if !watcher.loaded {
                if let Err(error) = watcher.load().await {
                    warn!(event = "repo_watch_state_load_failed", error = %error);
                    continue;
                }
            }
            if watcher.dirty {
                if let Err(error) = watcher.save().await {
                    warn!(event = "repo_watch_state_save_failed", error = %error);
                    continue;
                }
            }
            if !watcher.initialized {
                if let Err(error) = watcher.seed().await {
                    warn!(event = "repo_watch_seed_failed", error = %error);
                }
                continue;
            }
            if let Err(error) = watcher.poll_activity().await {
                warn!(event = "repo_watch_activity_poll_failed", error = %error);
            }
            if tick.is_multiple_of(SNAPSHOT_POLL_EVERY) {
                for source in [
                    DirectSource::Releases,
                    DirectSource::Tags,
                    DirectSource::Pulls,
                    DirectSource::Issues,
                ] {
                    if !watcher.active() {
                        break;
                    }
                    if let Err(error) = watcher.poll_direct(source).await {
                        warn!(
                            event = "repo_watch_snapshot_poll_failed",
                            source = source.key(),
                            error = %error
                        );
                    }
                }
            }
            tick = tick.wrapping_add(1);
        }
    });
}

impl Watcher {
    fn new(rt: Arc<Runtime>, webhook_url: String) -> Self {
        let webhook_client = reqwest::Client::builder()
            .user_agent("discord-language-guard/0.1.0")
            .build()
            .expect("build repository watch webhook client");
        Self {
            rt,
            webhook_client,
            webhook_url,
            state: WatchState::new(),
            watch_sha: None,
            initialized: false,
            loaded: false,
            dirty: false,
        }
    }

    fn active(&self) -> bool {
        self.rt.running.load(Ordering::SeqCst) && self.rt.active.load(Ordering::SeqCst)
    }

    async fn load(&mut self) -> Result<()> {
        match self.rt.github.read_watch_state().await? {
            Some(file) => {
                self.watch_sha = Some(file.sha);
                match WatchState::from_json(&file.content) {
                    Ok(LoadedWatchState::Current(state)) => {
                        info!(
                            event = "repo_watch_state_loaded",
                            seen_keys = state.seen_keys.len(),
                            releases = state.releases.len(),
                            tags = state.tags.len(),
                            pulls = state.pulls.len(),
                            issues = state.issues.len()
                        );
                        self.state = state;
                        self.initialized = true;
                    }
                    Ok(LoadedWatchState::Legacy) => {
                        info!(event = "repo_watch_state_legacy");
                        self.state = WatchState::new();
                        self.initialized = false;
                    }
                    Err(error) => {
                        warn!(event = "repo_watch_state_invalid", error = %error);
                        self.state = WatchState::new();
                        self.initialized = false;
                    }
                }
            }
            None => {
                self.state = WatchState::new();
                self.watch_sha = None;
                self.initialized = false;
                info!(event = "repo_watch_state_missing");
            }
        }
        self.loaded = true;
        self.dirty = false;
        Ok(())
    }

    async fn seed(&mut self) -> Result<()> {
        let activity = self.fetch_activity(None).await?;
        if activity.not_modified {
            bail!("repository activity returned not modified without an ETag");
        }
        let releases = self.fetch_direct(DirectSource::Releases, None).await?;
        let tags = self.fetch_direct(DirectSource::Tags, None).await?;
        let pulls = self.fetch_direct(DirectSource::Pulls, None).await?;
        let issues = self.fetch_direct(DirectSource::Issues, None).await?;

        let mut state = WatchState::new();
        for item in &activity.items {
            if let Some(id) = item_id(item) {
                state.remember_key(format!("activity:{id}"));
            }
        }
        state.set_etag("activity", activity.etag);
        state.releases = releases.items.iter().filter_map(release_track).collect();
        state.tags = parse_tags(&tags.items);
        state.pulls = pulls.items.iter().filter_map(pull_track).collect();
        state.issues = issues.items.iter().filter_map(issue_track).collect();
        state.set_etag("releases", releases.etag);
        state.set_etag("tags", tags.etag);
        state.set_etag("pulls", pulls.etag);
        state.set_etag("issues", issues.etag);

        self.state = state;
        self.dirty = true;
        self.save().await?;
        self.initialized = true;
        info!(
            event = "repo_watch_seeded",
            seen_keys = self.state.seen_keys.len(),
            releases = self.state.releases.len(),
            tags = self.state.tags.len(),
            pulls = self.state.pulls.len(),
            issues = self.state.issues.len()
        );
        Ok(())
    }

    async fn fetch_activity(&self, etag: Option<&str>) -> Result<ListFetch> {
        let response = self.rt.github.repo_activity(WATCH_REPO, etag).await?;
        let PollResponse {
            not_modified,
            etag,
            value,
        } = response;
        if not_modified {
            return Ok(ListFetch {
                not_modified: true,
                items: Vec::new(),
                etag,
            });
        }
        Ok(ListFetch {
            not_modified: false,
            items: parse_array(value)?,
            etag,
        })
    }

    async fn fetch_direct(&self, source: DirectSource, etag: Option<&str>) -> Result<ListFetch> {
        let response = self.github_list(source, 1, etag).await?;
        let PollResponse {
            not_modified,
            etag,
            value,
        } = response;
        if not_modified {
            return Ok(ListFetch {
                not_modified: true,
                items: Vec::new(),
                etag,
            });
        }
        let mut items = parse_array(value)?;
        if items.len() == REPO_LIST_PER_PAGE {
            for page in 2..=MAX_REPO_PAGES {
                let response = self.github_list(source, page, None).await?;
                if response.not_modified {
                    break;
                }
                let page_items = parse_array(response.value)?;
                let count = page_items.len();
                items.extend(page_items);
                if count < REPO_LIST_PER_PAGE {
                    break;
                }
            }
        }
        Ok(ListFetch {
            not_modified: false,
            items,
            etag,
        })
    }

    async fn github_list(
        &self,
        source: DirectSource,
        page: usize,
        etag: Option<&str>,
    ) -> Result<PollResponse> {
        match source {
            DirectSource::Releases => self.rt.github.repo_releases(WATCH_REPO, page, etag).await,
            DirectSource::Tags => self.rt.github.repo_tags(WATCH_REPO, page, etag).await,
            DirectSource::Pulls => self.rt.github.repo_pulls(WATCH_REPO, page, etag).await,
            DirectSource::Issues => self.rt.github.repo_issues(WATCH_REPO, page, etag).await,
        }
    }

    async fn poll_activity(&mut self) -> Result<()> {
        let etag = self.state.etag("activity").map(str::to_string);
        let fetch = self.fetch_activity(etag.as_deref()).await?;
        if fetch.not_modified {
            return Ok(());
        }
        let mut activities = fetch.items;
        activities.sort_by(|left, right| activity_timestamp(left).cmp(activity_timestamp(right)));
        for activity in &activities {
            let Some(id) = item_id(activity) else {
                continue;
            };
            let key = format!("activity:{id}");
            if self.state.contains_key(&key) {
                continue;
            }
            if !self.active() {
                return Ok(());
            }
            if !self.handle_activity(activity, &id).await? {
                return Ok(());
            }
            self.remember_and_save(key).await?;
        }
        self.state.set_etag("activity", fetch.etag);
        self.dirty = true;
        self.save().await?;
        Ok(())
    }

    async fn poll_direct(&mut self, source: DirectSource) -> Result<()> {
        let etag = self.state.etag(source.key()).map(str::to_string);
        let fetch = self.fetch_direct(source, etag.as_deref()).await?;
        if fetch.not_modified {
            return Ok(());
        }
        match source {
            DirectSource::Releases => self.apply_releases(fetch.items, fetch.etag).await,
            DirectSource::Tags => self.apply_tags(fetch.items, fetch.etag).await,
            DirectSource::Pulls => self.apply_pulls(fetch.items, fetch.etag).await,
            DirectSource::Issues => self.apply_issues(fetch.items, fetch.etag).await,
        }
    }

    async fn handle_activity(&mut self, activity: &Value, activity_id: &str) -> Result<bool> {
        let activity_type = activity
            .get("activity_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let raw_ref = activity.get("ref").and_then(Value::as_str).unwrap_or("");
        match activity_type {
            "push" => {
                let before = activity_field(activity, "before");
                let after = activity_field(activity, "after");
                let commits = self.push_commits(before, after).await?;
                self.emit_commits(&commits, raw_ref).await
            }
            "force_push" => {
                let before = activity_field(activity, "before");
                let after = activity_field(activity, "after");
                let branch = short_ref(raw_ref);
                let key = format!("force-push:{activity_id}");
                if !self
                    .send_keyed(&key, &force_push_embed(branch, before, after))
                    .await?
                {
                    return Ok(false);
                }
                let commits = self.push_commits(before, after).await?;
                self.emit_commits(&commits, raw_ref).await
            }
            "branch_creation" => {
                let branch = short_ref(raw_ref);
                let key = format!("branch-created:{activity_id}");
                let head = activity_field(activity, "after");
                if !self
                    .send_keyed(&key, &branch_embed(branch, head, true))
                    .await?
                {
                    return Ok(false);
                }
                let commits = self.branch_creation_commits(branch, head).await?;
                self.emit_commits(&commits, raw_ref).await
            }
            "branch_deletion" => {
                let branch = short_ref(raw_ref);
                let key = format!("branch-deleted:{activity_id}");
                let head = activity_field(activity, "before");
                self.send_keyed(&key, &branch_embed(branch, head, false))
                    .await
            }
            "pr_merge" | "merge_queue_merge" => Ok(true),
            "" => Ok(true),
            other => {
                let key = format!("activity-type:{activity_id}:{other}");
                self.send_keyed(&key, &generic_activity_embed(activity, other))
                    .await
            }
        }
    }

    async fn emit_commits(&mut self, commits: &[Value], raw_ref: &str) -> Result<bool> {
        let mut detail_budget = MAX_COMMIT_DETAIL_FETCHES;
        for commit in commits {
            if !self
                .emit_commit(commit, raw_ref, &mut detail_budget)
                .await?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn emit_commit(
        &mut self,
        commit: &Value,
        raw_ref: &str,
        detail_budget: &mut usize,
    ) -> Result<bool> {
        let Some(sha) = commit
            .get("sha")
            .or_else(|| commit.get("id"))
            .and_then(Value::as_str)
        else {
            return Ok(true);
        };
        let key = format!("commit:{sha}");
        if self.state.contains_key(&key) {
            return Ok(true);
        }
        let mut detail = None;
        if *detail_budget > 0 && commit_needs_detail(commit) {
            *detail_budget -= 1;
            match self.head_commit(sha).await {
                Ok(Some(value)) => detail = Some(value),
                Ok(None) => {}
                Err(error) => warn!(
                    event = "repo_watch_commit_detail_failed",
                    commit = %short_sha(sha),
                    error = %error
                ),
            }
        }
        let commit = detail.as_ref().unwrap_or(commit);
        let Some(post) = commit_post(commit, raw_ref) else {
            return Ok(true);
        };
        let image = match render_commit_image(
            commit,
            &post.first_line,
            post.author_name.as_deref(),
            WATCH_REPO,
            short_ref(raw_ref),
        )
        .await
        {
            Ok(image) => image,
            Err(error) => {
                warn!(
                    event = "repo_watch_commit_image_failed",
                    event_key = %key,
                    commit = %short_sha(sha),
                    error = %error
                );
                None
            }
        };
        if image.is_none() {
            warn!(
                event = "repo_watch_commit_image_unavailable",
                event_key = %key,
                commit = %short_sha(sha)
            );
        }
        self.send_keyed_commit(&key, &post.spec, image).await
    }

    async fn push_commits(&self, before: &str, after: &str) -> Result<Vec<Value>> {
        if after.is_empty() || is_zero_sha(after) {
            return Ok(Vec::new());
        }
        if before.is_empty() || is_zero_sha(before) {
            return Ok(self.head_commit(after).await?.into_iter().collect());
        }
        if before == after {
            return Ok(Vec::new());
        }
        match self.compare_all(before, after).await? {
            Some(commits) => Ok(commits),
            None => Ok(self.head_commit(after).await?.into_iter().collect()),
        }
    }

    async fn branch_creation_commits(&self, branch: &str, head: &str) -> Result<Vec<Value>> {
        if head.is_empty() || is_zero_sha(head) {
            return Ok(Vec::new());
        }
        let branches = self.rt.github.repo_branches(WATCH_REPO).await?;
        let mut best: Option<(u64, String)> = None;
        for branch_value in &branches {
            let Some(name) = branch_value.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name == branch {
                continue;
            }
            let Some(sha) = branch_value.pointer("/commit/sha").and_then(Value::as_str) else {
                continue;
            };
            if !valid_sha(sha) || sha == head {
                continue;
            }
            let Some(compare) = self
                .rt
                .github
                .compare_commits_page(WATCH_REPO, sha, head, 1, 1)
                .await?
            else {
                continue;
            };
            let ahead_by = compare.get("ahead_by").and_then(Value::as_u64).unwrap_or(0);
            if ahead_by == 0 {
                continue;
            }
            let replace = match best.as_ref() {
                None => true,
                Some((best_ahead, _)) => ahead_by < *best_ahead,
            };
            if replace {
                best = Some((ahead_by, sha.to_string()));
            }
        }
        let Some((_, base)) = best else {
            return Ok(Vec::new());
        };
        match self.compare_all(&base, head).await? {
            Some(commits) => Ok(commits),
            None => bail!("branch compare range unavailable"),
        }
    }

    async fn compare_all(&self, base: &str, head: &str) -> Result<Option<Vec<Value>>> {
        let mut commits = Vec::new();
        let mut total: Option<u64> = None;
        for page in 1..=MAX_COMPARE_PAGES {
            let Some(value) = self
                .rt
                .github
                .compare_commits_page(WATCH_REPO, base, head, REPO_LIST_PER_PAGE, page)
                .await?
            else {
                return Ok(None);
            };
            if page == 1 {
                total = value.get("total_commits").and_then(Value::as_u64);
            }
            let page_commits = value
                .get("commits")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = page_commits.len();
            if total.is_none() {
                total = Some(count as u64);
            }
            commits.extend(page_commits);
            let Some(expected) = total else {
                break;
            };
            if commits.len() as u64 >= expected || count < REPO_LIST_PER_PAGE {
                break;
            }
        }
        Ok(Some(commits))
    }

    async fn head_commit(&self, sha: &str) -> Result<Option<Value>> {
        self.rt.github.commit(WATCH_REPO, sha).await
    }

    async fn remember_and_save(&mut self, key: String) -> Result<()> {
        self.state.remember_key(key);
        self.dirty = true;
        self.save().await
    }

    async fn send_keyed(&mut self, key: &str, spec: &EmbedSpec) -> Result<bool> {
        let payload = webhook_payload(spec);
        self.send_keyed_payload(key, payload, None).await
    }

    async fn send_keyed_commit(
        &mut self,
        key: &str,
        spec: &EmbedSpec,
        image: Option<CommitImage>,
    ) -> Result<bool> {
        let payload = commit_webhook_payload(spec, image.as_ref());
        self.send_keyed_payload(key, payload, image).await
    }

    async fn send_keyed_payload(
        &mut self,
        key: &str,
        payload: Value,
        image: Option<CommitImage>,
    ) -> Result<bool> {
        if self.state.contains_key(key) {
            return Ok(true);
        }
        if !self.active() {
            return Ok(false);
        }
        let posted = post_webhook(&self.webhook_client, &self.webhook_url, &payload, image).await?;
        info!(event = "repo_watch_event_posted", event_key = %key);
        match posted {
            Some(posted) => {
                let thread = match self.rt.http.get() {
                    Some(http) => create_comments_thread(http, &posted).await,
                    None => Err(anyhow!("Discord HTTP client unavailable")),
                };
                match thread {
                    Ok(()) => info!(
                        event = "repo_watch_thread_created",
                        event_key = %key,
                        channel_id = %posted.channel_id,
                        message_id = %posted.message_id,
                    ),
                    Err(error) => warn!(
                        event = "repo_watch_thread_create_failed",
                        event_key = %key,
                        channel_id = %posted.channel_id,
                        message_id = %posted.message_id,
                        error = %error,
                    ),
                }
            }
            None => warn!(event = "repo_watch_thread_skipped", event_key = %key),
        }
        self.remember_and_save(key.to_string()).await?;
        Ok(true)
    }

    async fn process_actions(&mut self, actions: Vec<(String, EmbedSpec)>) -> Result<bool> {
        for (key, spec) in actions {
            if !self.send_keyed(&key, &spec).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn apply_releases(&mut self, items: Vec<Value>, etag: Option<String>) -> Result<()> {
        let mut next = BTreeMap::new();
        let mut actions = Vec::new();
        for release in items.iter().rev() {
            let Some((id, track)) = release_track(release) else {
                continue;
            };
            match self.state.releases.get(&id) {
                None => actions.push((
                    format!("release:{id}:published:{}", track.sig),
                    release_embed(release, "published"),
                )),
                Some(previous) if previous.sig != track.sig => actions.push((
                    format!("release:{id}:updated:{}", track.sig),
                    release_embed(release, "updated"),
                )),
                _ => {}
            }
            next.insert(id, track);
        }
        for (id, previous) in &self.state.releases {
            if !next.contains_key(id) {
                actions.push((
                    format!("release:{id}:deleted:{}", previous.sig),
                    release_deleted_embed(previous),
                ));
            }
        }
        if !self.process_actions(actions).await? {
            return Ok(());
        }
        self.state.releases = next;
        self.state.set_etag("releases", etag);
        self.dirty = true;
        self.save().await
    }

    async fn apply_tags(&mut self, items: Vec<Value>, etag: Option<String>) -> Result<()> {
        let next = parse_tags(&items);
        let mut actions = Vec::new();
        for (name, sha) in &next {
            match self.state.tags.get(name) {
                None => actions.push((
                    format!("tag:{name}:created:{sha}"),
                    tag_embed(name, sha, "created", None),
                )),
                Some(previous) if previous != sha => actions.push((
                    format!("tag:{name}:updated:{previous}:{sha}"),
                    tag_embed(name, sha, "updated", Some(previous)),
                )),
                _ => {}
            }
        }
        for (name, sha) in &self.state.tags {
            if !next.contains_key(name) {
                actions.push((
                    format!("tag:{name}:deleted:{sha}"),
                    tag_embed(name, sha, "deleted", None),
                ));
            }
        }
        if !self.process_actions(actions).await? {
            return Ok(());
        }
        self.state.tags = next;
        self.state.set_etag("tags", etag);
        self.dirty = true;
        self.save().await
    }

    async fn apply_pulls(&mut self, items: Vec<Value>, etag: Option<String>) -> Result<()> {
        let mut next = BTreeMap::new();
        let mut actions = Vec::new();
        for pull in items.iter().rev() {
            let Some((number, track)) = pull_track(pull) else {
                continue;
            };
            let action = match self.state.pulls.get(&number) {
                None if track.merged => Some("merged"),
                None if track.state == "closed" => Some("closed"),
                None => Some("opened"),
                Some(previous) if previous.sig != track.sig => Some(pull_action(previous, &track)),
                _ => None,
            };
            if let Some(action) = action {
                actions.push((
                    format!("pull:{number}:{action}:{}", track.sig),
                    pull_embed(pull, action),
                ));
            }
            next.insert(number, track);
        }
        if !self.process_actions(actions).await? {
            return Ok(());
        }
        self.state.pulls = next;
        self.state.set_etag("pulls", etag);
        self.dirty = true;
        self.save().await
    }

    async fn apply_issues(&mut self, items: Vec<Value>, etag: Option<String>) -> Result<()> {
        let mut next = BTreeMap::new();
        let mut actions = Vec::new();
        for issue in items.iter().rev() {
            let Some((number, track)) = issue_track(issue) else {
                continue;
            };
            let action = match self.state.issues.get(&number) {
                None if track.state == "closed" => Some("closed"),
                None => Some("opened"),
                Some(previous) if previous.sig != track.sig => Some(issue_action(previous, &track)),
                _ => None,
            };
            if let Some(action) = action {
                actions.push((
                    format!("issue:{number}:{action}:{}", track.sig),
                    issue_embed(issue, action),
                ));
            }
            next.insert(number, track);
        }
        for (number, previous) in &self.state.issues {
            if !next.contains_key(number) {
                actions.push((
                    format!("issue:{number}:deleted:{}", previous.sig),
                    issue_deleted_embed(number, previous),
                ));
            }
        }
        if !self.process_actions(actions).await? {
            return Ok(());
        }
        self.state.issues = next;
        self.state.set_etag("issues", etag);
        self.dirty = true;
        self.save().await
    }

    async fn save(&mut self) -> Result<()> {
        for attempt in 0..WATCH_STATE_RETRIES {
            let body = self.state.to_json()?;
            match self
                .rt
                .github
                .write_watch_state(&body, self.watch_sha.as_deref())
                .await?
            {
                PutStateResult::Updated { sha } => {
                    self.watch_sha = sha;
                    self.dirty = false;
                    return Ok(());
                }
                PutStateResult::Conflict => {
                    match self.rt.github.read_watch_state().await? {
                        Some(file) => {
                            match WatchState::from_json(&file.content) {
                                Ok(LoadedWatchState::Current(remote)) => self.state.merge(&remote),
                                Ok(LoadedWatchState::Legacy) => {
                                    warn!(event = "repo_watch_state_conflict_legacy")
                                }
                                Err(error) => warn!(
                                    event = "repo_watch_state_conflict_invalid",
                                    error = %error
                                ),
                            }
                            self.watch_sha = Some(file.sha);
                        }
                        None => self.watch_sha = None,
                    }
                    sleep_backoff(attempt).await;
                }
            }
        }
        bail!("repository watch state write conflicted repeatedly")
    }
}

#[derive(Clone, Debug)]
struct EmbedSpec {
    title: String,
    description: Option<String>,
    url: Option<String>,
    color: u32,
    fields: Vec<EmbedField>,
    author: Option<EmbedAuthor>,
}

#[derive(Clone, Debug)]
struct EmbedAuthor {
    name: String,
    url: Option<String>,
    icon_url: Option<String>,
}

#[derive(Clone, Debug)]
struct EmbedField {
    name: String,
    value: String,
    inline: bool,
}

fn field(name: &str, value: impl Into<String>, inline: bool) -> EmbedField {
    EmbedField {
        name: name.to_string(),
        value: value.into(),
        inline,
    }
}

fn event_embed(title: impl Into<String>, color: u32) -> EmbedSpec {
    let title = title.into();
    EmbedSpec {
        title: truncate(&title, MAX_TITLE_CHARS),
        description: None,
        url: Some(REPO_URL.to_string()),
        color,
        fields: Vec::new(),
        author: None,
    }
}

fn commit_link(sha: &str) -> String {
    format!("[{}]({REPO_URL}/commit/{sha})", short_sha(sha))
}

fn change_count(count: u64) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}

fn body_description(headline: &str, body: &str, limit: usize) -> String {
    let body = body.trim();
    if body.is_empty() {
        headline.to_string()
    } else {
        format!("{headline}\n\n{}", truncate(body, limit))
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / GIB)
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / MIB)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn release_asset_line(asset: &Value) -> Option<String> {
    let name = asset
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())?;
    let url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .unwrap_or("");
    let label = if url.is_empty() {
        format!("`{name}`")
    } else {
        format!("[{name}]({url})")
    };
    match asset.get("size").and_then(Value::as_u64) {
        Some(size) => Some(format!("{label} ({})", format_bytes(size))),
        None => Some(label),
    }
}

fn branch_embed(branch: &str, head: &str, created: bool) -> EmbedSpec {
    let verb = if created { "created" } else { "deleted" };
    let title = if branch.is_empty() {
        format!("Branch {verb}")
    } else {
        format!("Branch {verb}: {branch}")
    };
    let mut spec = event_embed(title, if created { COLOR_CREATE } else { COLOR_DELETE });
    if created && !branch.is_empty() {
        spec.url = Some(format!("{REPO_URL}/tree/{branch}"));
    }
    if !branch.is_empty() {
        spec.fields
            .push(field("BRANCH", format!("`{branch}`"), true));
    }
    if valid_sha(head) && !is_zero_sha(head) {
        let label = if created { "HEAD" } else { "LAST COMMIT" };
        spec.fields.push(field(label, commit_link(head), true));
    }
    spec
}

fn force_push_embed(branch: &str, before: &str, after: &str) -> EmbedSpec {
    let title = if branch.is_empty() {
        "Branch force-pushed".to_string()
    } else {
        format!("Branch force-pushed: {branch}")
    };
    let mut spec = event_embed(title, COLOR_CODE);
    if let Some(url) = push_url(before, after) {
        spec.url = Some(url);
    }
    if !branch.is_empty() {
        spec.fields
            .push(field("BRANCH", format!("`{branch}`"), true));
    }
    if valid_sha(before) && !is_zero_sha(before) {
        spec.fields.push(field("BEFORE", commit_link(before), true));
    }
    if valid_sha(after) && !is_zero_sha(after) {
        spec.fields.push(field("AFTER", commit_link(after), true));
    }
    spec
}

fn commit_message_parts(commit: &Value) -> (&str, &str) {
    let message = commit
        .pointer("/commit/message")
        .and_then(Value::as_str)
        .or_else(|| commit.get("message").and_then(Value::as_str))
        .unwrap_or("(no message)");
    match message.split_once('\n') {
        Some((first_line, body)) => (first_line.trim(), body.trim()),
        None => (message.trim(), ""),
    }
}

fn commit_needs_detail(commit: &Value) -> bool {
    commit.get("stats").and_then(Value::as_object).is_none()
        || commit
            .get("files")
            .and_then(Value::as_array)
            .is_none_or(|files| files.is_empty())
}

struct CommitPost {
    spec: EmbedSpec,
    first_line: String,
    author_name: Option<String>,
}

fn commit_post(commit: &Value, raw_ref: &str) -> Option<CommitPost> {
    let sha = commit
        .get("sha")
        .or_else(|| commit.get("id"))
        .and_then(Value::as_str)?;
    let (first_line, _) = commit_message_parts(commit);
    let first_line = if first_line.is_empty() {
        "(no message)"
    } else {
        first_line
    };
    let url = commit
        .get("html_url")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("{REPO_URL}/commit/{sha}"));
    let branch = short_ref(raw_ref);
    let title = if branch.is_empty() {
        first_line.to_string()
    } else {
        format!("{branch}: {first_line}")
    };
    let mut spec = event_embed(title, COLOR_CODE);
    spec.url = Some(url.clone());
    spec.author = commit_author(commit);
    spec.fields.push(field(
        "COMMIT",
        format!("[{}]({url})", short_sha(sha)),
        true,
    ));
    let author_name = spec.author.as_ref().map(|author| author.name.clone());
    Some(CommitPost {
        spec,
        first_line: first_line.to_string(),
        author_name,
    })
}

fn commit_author(commit: &Value) -> Option<EmbedAuthor> {
    let login = commit
        .pointer("/author/login")
        .and_then(Value::as_str)
        .filter(|login| !login.is_empty());
    let git_name = commit
        .pointer("/commit/author/name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let name = login.or(git_name)?;
    Some(EmbedAuthor {
        name: truncate(name, MAX_AUTHOR_CHARS),
        url: commit
            .pointer("/author/html_url")
            .and_then(Value::as_str)
            .map(str::to_string),
        icon_url: commit
            .pointer("/author/avatar_url")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn release_track(release: &Value) -> Option<(String, ReleaseTrack)> {
    if release
        .get("draft")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    let id = item_id(release)?;
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = release
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let body = release.get("body").and_then(Value::as_str).unwrap_or("");
    let url = release
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let prerelease = release
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let published_at = release
        .get("published_at")
        .and_then(Value::as_str)
        .unwrap_or("");
    let prerelease_sig = prerelease.to_string();
    let sig = signature(&[
        tag.as_str(),
        name.as_str(),
        body,
        &prerelease_sig,
        published_at,
        url.as_str(),
    ]);
    Some((
        id,
        ReleaseTrack {
            sig,
            tag,
            name,
            prerelease,
        },
    ))
}

fn release_embed(release: &Value, action: &str) -> EmbedSpec {
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = release.get("name").and_then(Value::as_str).unwrap_or("");
    let display = if name.is_empty() { tag } else { name };
    let prerelease = release
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let label = if prerelease { "Prerelease" } else { "Release" };
    let title = if display.is_empty() {
        format!("{label} {action}")
    } else {
        format!("{label} {action}: {display}")
    };
    let mut spec = event_embed(title, COLOR_RELEASE);
    if let Some(body) = release.get("body").and_then(Value::as_str) {
        let body = body.trim();
        if !body.is_empty() {
            spec.description = Some(truncate(body, MAX_RELEASE_BODY));
        }
    }
    if let Some(url) = release.get("html_url").and_then(Value::as_str) {
        if !url.is_empty() {
            spec.url = Some(url.to_string());
        }
    }
    if !tag.is_empty() {
        spec.fields.push(field("TAG", format!("`{tag}`"), true));
    }
    if let Some(target) = release
        .get("target_commitish")
        .and_then(Value::as_str)
        .filter(|target| !target.is_empty())
    {
        spec.fields
            .push(field("TARGET", format!("`{target}`"), true));
    }
    if let Some(author) = release
        .pointer("/author/login")
        .and_then(Value::as_str)
        .filter(|author| !author.is_empty())
    {
        spec.fields.push(field("AUTHOR", user_link(author), true));
    }
    if let Some(assets) = release.get("assets").and_then(Value::as_array) {
        if !assets.is_empty() {
            let mut lines: Vec<String> = assets
                .iter()
                .filter_map(release_asset_line)
                .take(MAX_RELEASE_ASSETS)
                .collect();
            if lines.is_empty() {
                lines.push(assets.len().to_string());
            } else {
                let remaining = assets.len().saturating_sub(lines.len());
                if remaining > 0 {
                    lines.push(format!("... and {remaining} more"));
                }
            }
            spec.fields.push(field("ASSETS", lines.join("\n"), false));
        }
    }
    spec
}

fn release_deleted_embed(track: &ReleaseTrack) -> EmbedSpec {
    let label = if track.prerelease {
        "Prerelease"
    } else {
        "Release"
    };
    let display = if track.name.is_empty() {
        track.tag.as_str()
    } else {
        track.name.as_str()
    };
    let title = if display.is_empty() {
        format!("{label} deleted")
    } else {
        format!("{label} deleted: {display}")
    };
    let mut spec = event_embed(title, COLOR_DELETE);
    if !track.tag.is_empty() {
        spec.fields
            .push(field("TAG", format!("`{}`", track.tag), true));
    }
    spec
}

fn parse_tags(items: &[Value]) -> BTreeMap<String, String> {
    items
        .iter()
        .filter_map(|tag| {
            let name = tag.get("name").and_then(Value::as_str)?;
            if name.is_empty() {
                return None;
            }
            let sha = tag.pointer("/commit/sha").and_then(Value::as_str)?;
            Some((name.to_string(), sha.to_string()))
        })
        .collect()
}

fn tag_embed(name: &str, sha: &str, action: &str, previous_sha: Option<&str>) -> EmbedSpec {
    let title = if name.is_empty() {
        format!("Tag {action}")
    } else {
        format!("Tag {action}: {name}")
    };
    let color = match action {
        "created" => COLOR_CREATE,
        "deleted" => COLOR_DELETE,
        _ => COLOR_CODE,
    };
    let mut spec = event_embed(title, color);
    if action != "deleted" && !name.is_empty() {
        spec.url = Some(format!("{REPO_URL}/tree/{name}"));
    }
    if !name.is_empty() {
        spec.fields.push(field("TAG", format!("`{name}`"), true));
    }
    if !sha.is_empty() {
        spec.fields.push(field("COMMIT", commit_link(sha), true));
    }
    if let Some(previous) = previous_sha {
        if !sha.is_empty() && previous != sha {
            spec.description = Some(format!(
                "Moved from {} to {}.",
                commit_link(previous),
                commit_link(sha)
            ));
        }
    }
    spec
}

fn pull_merged(pull: &Value) -> bool {
    pull.get("merged").and_then(Value::as_bool).unwrap_or(false)
        || pull
            .get("merged_at")
            .and_then(Value::as_str)
            .is_some_and(|merged_at| !merged_at.is_empty())
}

fn pull_track(pull: &Value) -> Option<(String, PullTrack)> {
    let number = pull.get("number").and_then(Value::as_u64)?;
    let title = pull
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let state = pull
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let merged = pull_merged(pull);
    let draft = pull.get("draft").and_then(Value::as_bool).unwrap_or(false);
    let head_ref = pull
        .pointer("/head/ref")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let base_ref = pull
        .pointer("/base/ref")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let head_sha = pull
        .pointer("/head/sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    let merge_commit_sha = pull
        .get("merge_commit_sha")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let url = pull
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let author = pull
        .pointer("/user/login")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let merged_sig = merged.to_string();
    let draft_sig = draft.to_string();
    let sig = signature(&[
        title.as_str(),
        state.as_str(),
        &merged_sig,
        &draft_sig,
        head_ref.as_str(),
        base_ref.as_str(),
        head_sha,
        merge_commit_sha.as_str(),
        url.as_str(),
        author.as_str(),
    ]);
    Some((
        number.to_string(),
        PullTrack {
            sig,
            state,
            merged,
            draft,
        },
    ))
}

fn pull_action(previous: &PullTrack, next: &PullTrack) -> &'static str {
    if !previous.merged && next.merged {
        "merged"
    } else if previous.state != next.state {
        if next.state == "closed" {
            "closed"
        } else {
            "reopened"
        }
    } else if !previous.draft && next.draft {
        "converted to draft"
    } else if previous.draft && !next.draft {
        "ready for review"
    } else {
        "updated"
    }
}

fn pull_embed(pull: &Value, action: &str) -> EmbedSpec {
    let number = pull.get("number").and_then(Value::as_u64);
    let title = if action == "merged" {
        number
            .map(|number| format!("Pull request #{number} merged"))
            .unwrap_or_else(|| "Pull request merged".to_string())
    } else {
        let suffix = number
            .map(|number| format!(": #{number}"))
            .unwrap_or_default();
        format!("Pull request {action}{suffix}")
    };
    let color = match action {
        "opened" | "reopened" | "ready for review" => COLOR_CREATE,
        "merged" => COLOR_MERGE,
        "closed" => COLOR_DELETE,
        _ => COLOR_CODE,
    };
    let mut spec = event_embed(title, color);
    if let Some(title) = pull.get("title").and_then(Value::as_str) {
        if !title.is_empty() {
            let body = pull.get("body").and_then(Value::as_str).unwrap_or("");
            spec.description = Some(body_description(title, body, MAX_EVENT_BODY));
        }
    }
    if let Some(url) = pull.get("html_url").and_then(Value::as_str) {
        if !url.is_empty() {
            spec.url = Some(url.to_string());
        }
    }
    if let Some(head) = pull.pointer("/head/ref").and_then(Value::as_str) {
        if !head.is_empty() {
            spec.fields.push(field("FROM", format!("`{head}`"), true));
        }
    }
    if let Some(base) = pull.pointer("/base/ref").and_then(Value::as_str) {
        if !base.is_empty() {
            spec.fields.push(field("INTO", format!("`{base}`"), true));
        }
    }
    if let (Some(files), Some(additions), Some(deletions)) = (
        pull.get("changed_files").and_then(Value::as_u64),
        pull.get("additions").and_then(Value::as_u64),
        pull.get("deletions").and_then(Value::as_u64),
    ) {
        spec.fields.push(field(
            "CHANGES",
            format!("{}, +{} / -{}", change_count(files), additions, deletions),
            true,
        ));
    }
    if let Some(author) = pull.pointer("/user/login").and_then(Value::as_str) {
        if !author.is_empty() {
            spec.fields.push(field("AUTHOR", user_link(author), true));
        }
    }
    if let Some(merge_commit_sha) = pull.get("merge_commit_sha").and_then(Value::as_str) {
        if !merge_commit_sha.is_empty() {
            spec.fields
                .push(field("MERGE COMMIT", commit_link(merge_commit_sha), true));
        }
    }
    spec
}

fn issue_labels(issue: &Value) -> Vec<String> {
    let mut labels: Vec<String> = issue
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|label| label.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    labels.sort();
    labels
}

fn issue_track(issue: &Value) -> Option<(String, IssueTrack)> {
    if issue.get("pull_request").is_some() {
        return None;
    }
    let number = issue.get("number").and_then(Value::as_u64)?;
    let title = issue
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let state = issue
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let state_reason = issue
        .get("state_reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let body = issue.get("body").and_then(Value::as_str).unwrap_or("");
    let labels = issue_labels(issue);
    let labels_joined = labels.join(", ");
    let url = issue
        .get("html_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let author = issue
        .pointer("/user/login")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let sig = signature(&[
        title.as_str(),
        state.as_str(),
        state_reason,
        labels_joined.as_str(),
        body,
        url.as_str(),
        author.as_str(),
    ]);
    Some((
        number.to_string(),
        IssueTrack {
            sig,
            title,
            state,
            author,
            labels,
        },
    ))
}

fn issue_action(previous: &IssueTrack, next: &IssueTrack) -> &'static str {
    if previous.state != next.state {
        if next.state == "closed" {
            "closed"
        } else {
            "reopened"
        }
    } else {
        "updated"
    }
}

fn issue_embed(issue: &Value, action: &str) -> EmbedSpec {
    let number = issue.get("number").and_then(Value::as_u64);
    let suffix = number
        .map(|number| format!(": #{number}"))
        .unwrap_or_default();
    let title = format!("Issue {action}{suffix}");
    let color = match action {
        "opened" | "reopened" => COLOR_CREATE,
        "closed" => COLOR_DELETE,
        _ => COLOR_CODE,
    };
    let mut spec = event_embed(title, color);
    if let Some(title) = issue.get("title").and_then(Value::as_str) {
        if !title.is_empty() {
            let body = issue.get("body").and_then(Value::as_str).unwrap_or("");
            spec.description = Some(body_description(title, body, MAX_EVENT_BODY));
        }
    }
    if let Some(url) = issue.get("html_url").and_then(Value::as_str) {
        if !url.is_empty() {
            spec.url = Some(url.to_string());
        }
    }
    if let Some(author) = issue.pointer("/user/login").and_then(Value::as_str) {
        if !author.is_empty() {
            spec.fields.push(field("AUTHOR", user_link(author), true));
        }
    }
    if let Some(state) = issue.get("state").and_then(Value::as_str) {
        if !state.is_empty() {
            spec.fields.push(field("STATE", state, true));
        }
    }
    if let Some(comments) = issue.get("comments").and_then(Value::as_u64) {
        if comments > 0 {
            spec.fields
                .push(field("COMMENTS", comments.to_string(), true));
        }
    }
    let labels = issue_labels(issue);
    let names: Vec<&str> = labels.iter().take(5).map(String::as_str).collect();
    if !names.is_empty() {
        spec.fields.push(field("LABELS", names.join(", "), true));
    }
    spec
}

fn issue_deleted_embed(number: &str, track: &IssueTrack) -> EmbedSpec {
    let mut spec = event_embed(format!("Issue deleted: #{number}"), COLOR_DELETE);
    if !track.title.is_empty() {
        spec.description = Some(track.title.clone());
    }
    if !track.author.is_empty() {
        spec.fields
            .push(field("AUTHOR", user_link(&track.author), true));
    }
    if !track.state.is_empty() {
        spec.fields.push(field("STATE", track.state.as_str(), true));
    }
    let names: Vec<&str> = track.labels.iter().take(5).map(String::as_str).collect();
    if !names.is_empty() {
        spec.fields.push(field("LABELS", names.join(", "), true));
    }
    spec
}

fn generic_activity_embed(activity: &Value, activity_type: &str) -> EmbedSpec {
    let mut spec = event_embed("Repository activity", COLOR_INFO);
    spec.fields.push(field("ACTIVITY", activity_type, true));
    let raw_ref = activity.get("ref").and_then(Value::as_str).unwrap_or("");
    let name = short_ref(raw_ref);
    if !name.is_empty() {
        let label = if raw_ref.starts_with("refs/tags/") {
            "TAG"
        } else {
            "BRANCH"
        };
        spec.fields.push(field(label, format!("`{name}`"), true));
    }
    spec
}

fn embed_json(spec: &EmbedSpec) -> Value {
    let mut author = Map::new();
    match &spec.author {
        Some(custom) => {
            author.insert("name".to_string(), json!(custom.name));
            if let Some(url) = &custom.url {
                author.insert("url".to_string(), json!(url));
            }
            if let Some(icon_url) = &custom.icon_url {
                author.insert("icon_url".to_string(), json!(icon_url));
            }
        }
        None => {
            author.insert("name".to_string(), json!(WATCH_REPO));
            author.insert("url".to_string(), json!(REPO_URL));
            author.insert("icon_url".to_string(), json!(OWNER_AVATAR));
        }
    }

    let mut embed = Map::new();
    embed.insert("title".to_string(), json!(spec.title));
    embed.insert("color".to_string(), json!(spec.color));
    embed.insert("author".to_string(), Value::Object(author));
    if let Some(description) = &spec.description {
        embed.insert("description".to_string(), json!(description));
    }
    if let Some(url) = &spec.url {
        embed.insert("url".to_string(), json!(url));
    }
    let fields: Vec<Value> = spec
        .fields
        .iter()
        .map(|field| {
            json!({
                "name": field.name,
                "value": field.value,
                "inline": field.inline,
            })
        })
        .collect();
    embed.insert("fields".to_string(), Value::Array(fields));
    Value::Object(embed)
}

fn webhook_payload(spec: &EmbedSpec) -> Value {
    webhook_payload_with_image(spec, None)
}

fn webhook_payload_with_image(spec: &EmbedSpec, image_filename: Option<&str>) -> Value {
    let mut embed = embed_json(spec);
    if let (Some(filename), Some(embed)) = (image_filename, embed.as_object_mut()) {
        embed.insert(
            "image".to_string(),
            json!({"url": format!("attachment://{filename}")}),
        );
    }
    let mut payload = json!({
        "embeds": [embed],
        "allowed_mentions": {"parse": []},
    });
    if let (Some(filename), Some(payload)) = (image_filename, payload.as_object_mut()) {
        payload.insert(
            "attachments".to_string(),
            json!([{"id": 0, "filename": filename}]),
        );
    }
    payload
}

fn commit_webhook_payload(spec: &EmbedSpec, image: Option<&CommitImage>) -> Value {
    webhook_payload_with_image(spec, image.map(|image| image.filename.as_str()))
}

#[derive(Debug, Eq, PartialEq)]
struct PostedMessage {
    channel_id: ChannelId,
    message_id: MessageId,
}

fn webhook_wait_url(webhook_url: &str) -> String {
    let separator = if webhook_url.contains('?') { '&' } else { '?' };
    format!("{webhook_url}{separator}wait=true")
}

fn parse_posted_message(value: &Value) -> Option<PostedMessage> {
    let channel_id = parse_snowflake(value.get("channel_id"))?;
    let message_id = parse_snowflake(value.get("id"))?;
    Some(PostedMessage {
        channel_id: ChannelId::new(channel_id),
        message_id: MessageId::new(message_id),
    })
}

fn parse_snowflake(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::String(value) => value.parse().ok(),
        Value::Number(value) => value.as_u64(),
        _ => None,
    }
}

async fn create_comments_thread(http: &Http, posted: &PostedMessage) -> Result<()> {
    http.create_thread_from_message(
        posted.channel_id,
        posted.message_id,
        &json!({"name": THREAD_NAME}),
        None,
    )
    .await
    .with_context(|| format!("create {THREAD_NAME} thread"))?;
    Ok(())
}

async fn post_webhook(
    client: &reqwest::Client,
    webhook_url: &str,
    payload: &Value,
    image: Option<CommitImage>,
) -> Result<Option<PostedMessage>> {
    let request = client.post(webhook_wait_url(webhook_url));
    let response = match image {
        Some(image) => {
            let part = Part::bytes(image.bytes)
                .file_name(image.filename)
                .mime_str("image/png")
                .map_err(|error| anyhow!("set diff image media type: {}", error.without_url()))?;
            let form = Form::new()
                .text("payload_json", payload.to_string())
                .part("files[0]", part);
            request.multipart(form).send().await.map_err(|error| {
                anyhow!("send repository watch webhook: {}", error.without_url())
            })?
        }
        None => {
            request.json(payload).send().await.map_err(|error| {
                anyhow!("send repository watch webhook: {}", error.without_url())
            })?
        }
    };
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!(
            "repository watch webhook returned {}: {}",
            status,
            truncate(body.trim(), 300)
        );
    }
    let message = match response.json::<Value>().await {
        Ok(message) => message,
        Err(error) => {
            warn!(
                event = "repo_watch_webhook_response_invalid",
                error = %error.without_url()
            );
            return Ok(None);
        }
    };
    let Some(posted) = parse_posted_message(&message) else {
        warn!(event = "repo_watch_webhook_message_missing");
        return Ok(None);
    };
    Ok(Some(posted))
}

fn parse_array(value: Option<Value>) -> Result<Vec<Value>> {
    let value = value.ok_or_else(|| anyhow!("github list response has no body"))?;
    value
        .as_array()
        .cloned()
        .ok_or_else(|| anyhow!("github list response is not an array"))
}

fn item_id(value: &Value) -> Option<String> {
    match value.get("id") {
        Some(Value::String(id)) => Some(id.clone()),
        Some(Value::Number(id)) => Some(id.to_string()),
        _ => None,
    }
}

fn activity_field<'a>(activity: &'a Value, name: &str) -> &'a str {
    activity.get(name).and_then(Value::as_str).unwrap_or("")
}

fn activity_timestamp(activity: &Value) -> &str {
    activity
        .get("timestamp")
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn user_link(login: &str) -> String {
    format!("[@{login}](https://github.com/{login})")
}

fn short_ref(value: &str) -> &str {
    value
        .strip_prefix("refs/heads/")
        .or_else(|| value.strip_prefix("refs/tags/"))
        .unwrap_or(value)
}

fn short_sha(value: &str) -> String {
    value.chars().take(7).collect()
}

fn valid_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.chars().all(|character| character.is_ascii_hexdigit())
}

fn is_zero_sha(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|character| character == '0')
}

fn push_url(before: &str, head: &str) -> Option<String> {
    if head.is_empty() {
        return None;
    }
    if before.is_empty() || is_zero_sha(before) || before == head {
        Some(format!("{REPO_URL}/commit/{head}"))
    } else {
        Some(format!("{REPO_URL}/compare/{before}...{head}"))
    }
}

fn signature(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for byte in part.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

fn truncate(value: &str, max: usize) -> String {
    if value.chars().count() <= max {
        return value.to_string();
    }
    let mut output: String = value.chars().take(max.saturating_sub(3)).collect();
    output.push_str("...");
    output
}

async fn sleep_backoff(attempt: usize) {
    let millis = 100u64.saturating_mul(1u64 << attempt.min(4));
    tokio::time::sleep(Duration::from_millis(millis)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event_field<'a>(spec: &'a EmbedSpec, name: &str) -> Option<&'a str> {
        spec.fields
            .iter()
            .find(|field| field.name == name)
            .map(|field| field.value.as_str())
    }

    #[test]
    fn commit_post_builds_embed_with_image_attachment() {
        let commit = json!({
            "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "html_url": "https://github.com/Morethy/gtasa_android_poarthy/commit/bbbbbbb",
            "author": {
                "login": "octocat",
                "html_url": "https://github.com/octocat",
                "avatar_url": "https://example.invalid/octocat.png"
            },
            "commit": {
                "message": "Fix launcher crash\nMore details",
                "author": {"name": "The Octocat"}
            }
        });
        let image = CommitImage {
            filename: "diff-bbbbbbb.png".to_string(),
            bytes: vec![1, 2, 3],
        };
        let post = commit_post(&commit, "refs/heads/launcher-ui-refactor").unwrap();
        let url = "https://github.com/Morethy/gtasa_android_poarthy/commit/bbbbbbb";
        let expected_field = format!("[bbbbbbb]({url})");
        assert_eq!(post.first_line, "Fix launcher crash");
        assert_eq!(post.author_name.as_deref(), Some("octocat"));
        assert_eq!(post.spec.title, "launcher-ui-refactor: Fix launcher crash");
        assert_eq!(post.spec.url.as_deref(), Some(url));
        assert_eq!(post.spec.color, COLOR_CODE);
        assert_eq!(post.spec.description, None);
        assert_eq!(
            event_field(&post.spec, "COMMIT"),
            Some(expected_field.as_str())
        );
        assert_eq!(event_field(&post.spec, "BRANCH"), None);
        assert_eq!(event_field(&post.spec, "FILES"), None);
        assert_eq!(event_field(&post.spec, "DIFF"), None);
        assert_eq!(event_field(&post.spec, "CHANGED FILES"), None);
        let author = post.spec.author.as_ref().unwrap();
        assert_eq!(author.name, "octocat");
        assert_eq!(author.url.as_deref(), Some("https://github.com/octocat"));
        assert_eq!(
            author.icon_url.as_deref(),
            Some("https://example.invalid/octocat.png")
        );

        let payload = commit_webhook_payload(&post.spec, Some(&image));
        assert!(payload.get("content").is_none());
        assert!(payload.get("flags").is_none());
        assert_eq!(payload["allowed_mentions"], json!({"parse": []}));
        assert_eq!(payload["embeds"][0]["title"], post.spec.title);
        assert_eq!(payload["embeds"][0]["url"], url);
        assert_eq!(payload["embeds"][0]["author"]["name"], "octocat");
        assert_eq!(
            payload["embeds"][0]["author"]["url"],
            "https://github.com/octocat"
        );
        assert_eq!(
            payload["embeds"][0]["author"]["icon_url"],
            "https://example.invalid/octocat.png"
        );
        assert_eq!(payload["embeds"][0]["fields"][0]["name"], "COMMIT");
        assert_eq!(
            payload["embeds"][0]["fields"][0]["value"],
            expected_field.as_str()
        );
        assert_eq!(
            payload["embeds"][0]["image"]["url"],
            "attachment://diff-bbbbbbb.png"
        );
        assert_eq!(
            payload["attachments"],
            json!([{"id": 0, "filename": "diff-bbbbbbb.png"}])
        );
    }

    #[test]
    fn commit_post_truncates_title_and_author_without_body() {
        let long = "x".repeat(300);
        let long_author = "a".repeat(150);
        let long_body = "b".repeat(600);
        let commit = json!({
            "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "commit": {
                "message": format!("{long}\n{long_body}"),
                "author": {"name": long_author}
            }
        });
        let post = commit_post(&commit, "refs/heads/main").unwrap();
        let url = format!("{REPO_URL}/commit/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert!(post.spec.title.starts_with("main: "));
        assert!(post.spec.title.chars().count() <= MAX_TITLE_CHARS);
        assert!(post.spec.title.ends_with("..."));
        let expected_author = format!("{}...", "a".repeat(MAX_AUTHOR_CHARS - 3));
        assert_eq!(post.author_name.as_deref(), Some(expected_author.as_str()));
        let author = post.spec.author.as_ref().unwrap();
        assert_eq!(author.name, expected_author);
        assert!(author.url.is_none());
        assert!(author.icon_url.is_none());
        assert!(post.spec.description.is_none());
        let expected_field = format!("[aaaaaaa]({url})");
        assert_eq!(
            event_field(&post.spec, "COMMIT"),
            Some(expected_field.as_str())
        );
    }

    #[test]
    fn commit_post_handles_missing_message_and_no_image_payload() {
        let empty = json!({"sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"});
        let post = commit_post(&empty, "refs/tags/26.1.2").unwrap();
        let url = format!("{REPO_URL}/commit/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        assert_eq!(post.spec.title, "26.1.2: (no message)");
        let expected_field = format!("[bbbbbbb]({url})");
        assert_eq!(
            event_field(&post.spec, "COMMIT"),
            Some(expected_field.as_str())
        );
        assert!(post.author_name.is_none());
        assert!(post.spec.author.is_none());

        let payload = commit_webhook_payload(&post.spec, None);
        assert_eq!(payload["embeds"][0]["author"]["name"], WATCH_REPO);
        assert_eq!(payload["embeds"][0]["author"]["url"], REPO_URL);
        assert_eq!(payload["embeds"][0]["author"]["icon_url"], OWNER_AVATAR);
        assert!(payload["embeds"][0].get("image").is_none());
        assert!(payload.get("attachments").is_none());
        assert!(payload.get("content").is_none());
    }

    #[test]
    fn commit_detail_request_and_clean_title_cover_compare_payloads() {
        let compare = json!({
            "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "commit": {"message": "Subject line\n\nBody line"}
        });
        assert_eq!(
            commit_message_parts(&compare),
            ("Subject line", "Body line")
        );
        assert!(commit_needs_detail(&compare));

        let complete = json!({
            "stats": {"total": 1},
            "files": [{"filename": "src/lib.rs"}]
        });
        assert!(!commit_needs_detail(&complete));

        let empty_files = json!({"stats": {"total": 0}, "files": []});
        assert!(commit_needs_detail(&empty_files));

        let no_stats = json!({"files": [{"filename": "src/lib.rs"}]});
        assert!(commit_needs_detail(&no_stats));

        let no_files = json!({"stats": {"total": 0}});
        assert!(commit_needs_detail(&no_files));

        let empty = json!({});
        assert_eq!(commit_message_parts(&empty), ("(no message)", ""));
    }

    #[test]
    fn webhook_payload_uses_repo_author_without_image() {
        let spec = event_embed("main: Fix".to_string(), COLOR_CODE);
        let payload = webhook_payload(&spec);
        assert_eq!(payload["embeds"][0]["title"], "main: Fix");
        assert_eq!(payload["embeds"][0]["author"]["name"], WATCH_REPO);
        assert_eq!(payload["embeds"][0]["author"]["url"], REPO_URL);
        assert_eq!(payload["embeds"][0]["author"]["icon_url"], OWNER_AVATAR);
        assert!(payload["embeds"][0].get("image").is_none());
        assert!(payload.get("attachments").is_none());
        assert!(payload.get("flags").is_none());
        assert_eq!(payload["allowed_mentions"], json!({"parse": []}));
    }

    #[test]
    fn branch_embeds_show_created_and_deleted() {
        let head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let created = branch_embed("gyro-aiming", head, true);
        assert_eq!(created.title, "Branch created: gyro-aiming");
        assert_eq!(created.color, COLOR_CREATE);
        assert_eq!(event_field(&created, "BRANCH"), Some("`gyro-aiming`"));
        assert!(event_field(&created, "HEAD").is_some_and(|value| value.starts_with("[aaaaaaa](")));
        assert_eq!(
            created.url.as_deref(),
            Some("https://github.com/Morethy/gtasa_android_poarthy/tree/gyro-aiming")
        );
        let deleted = branch_embed("old-branch", head, false);
        assert_eq!(deleted.title, "Branch deleted: old-branch");
        assert_eq!(deleted.color, COLOR_DELETE);
        assert_eq!(deleted.url.as_deref(), Some(REPO_URL));
        assert!(event_field(&deleted, "LAST COMMIT")
            .is_some_and(|value| value.starts_with("[aaaaaaa](")));
        let no_head = branch_embed("old-branch", "", false);
        assert_eq!(event_field(&no_head, "LAST COMMIT"), None);
    }

    #[test]
    fn force_push_uses_compare_url() {
        let before = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let after = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let spec = force_push_embed("launcher-ui-refactor", before, after);
        assert_eq!(spec.title, "Branch force-pushed: launcher-ui-refactor");
        assert_eq!(
            spec.url.as_deref(),
            Some(
                "https://github.com/Morethy/gtasa_android_poarthy/compare/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa...bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            )
        );
        assert!(event_field(&spec, "BEFORE").is_some_and(|value| value.starts_with("[aaaaaaa](")));
        assert!(event_field(&spec, "AFTER").is_some_and(|value| value.starts_with("[bbbbbbb](")));
    }

    #[test]
    fn release_track_and_embeds_use_release_details() {
        let release = json!({
            "id": 485281956,
            "tag_name": "26.1.2",
            "name": "GTA SA Port 26.1.2",
            "body": "Launcher improvements and stability fixes.",
            "html_url": "https://github.com/Morethy/gtasa_android_poarthy/releases/tag/26.1.2",
            "prerelease": false,
            "draft": false,
            "published_at": "2026-12-16T18:40:00Z",
            "target_commitish": "main",
            "author": {"login": "Morethy", "avatar_url": "https://example.invalid/avatar.png"},
            "assets": [
                {
                    "name": "a.apk",
                    "size": 11700000,
                    "browser_download_url": "https://example.invalid/a.apk"
                },
                {"name": "b.zip", "size": 2048}
            ]
        });
        let (id, track) = release_track(&release).unwrap();
        assert_eq!(id, "485281956");
        assert_eq!(track.tag, "26.1.2");
        let spec = release_embed(&release, "published");
        assert_eq!(spec.title, "Release published: GTA SA Port 26.1.2");
        assert_eq!(spec.color, COLOR_RELEASE);
        assert_eq!(
            spec.description.as_deref(),
            Some("Launcher improvements and stability fixes.")
        );
        assert_eq!(event_field(&spec, "TAG"), Some("`26.1.2`"));
        assert_eq!(event_field(&spec, "TARGET"), Some("`main`"));
        assert_eq!(
            event_field(&spec, "AUTHOR"),
            Some("[@Morethy](https://github.com/Morethy)")
        );
        assert_eq!(
            event_field(&spec, "ASSETS"),
            Some("[a.apk](https://example.invalid/a.apk) (11.2 MB)\n`b.zip` (2.0 KB)")
        );
        assert_eq!(event_field(&spec, "ACTOR"), None);
        let deleted = release_deleted_embed(&track);
        assert_eq!(deleted.title, "Release deleted: GTA SA Port 26.1.2");
        assert_eq!(deleted.color, COLOR_DELETE);
    }

    #[test]
    fn draft_release_is_not_baselined() {
        let release = json!({
            "id": 1,
            "draft": true,
            "tag_name": "draft",
            "name": "Draft"
        });
        assert!(release_track(&release).is_none());
    }

    #[test]
    fn pull_embed_tracks_merged_state_and_fields() {
        let open = json!({
            "number": 4,
            "title": "Add launcher layout editor",
            "state": "open",
            "draft": false,
            "body": "Moves the editor into a dedicated layout.",
            "additions": 42,
            "deletions": 7,
            "changed_files": 3,
            "merged_at": null,
            "merge_commit_sha": null,
            "html_url": "https://github.com/Morethy/gtasa_android_poarthy/pull/4",
            "head": {"ref": "launcher-ui-refactor", "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
            "base": {"ref": "main"},
            "user": {"login": "Morethy", "avatar_url": "https://example.invalid/avatar.png"}
        });
        let (number, open_track) = pull_track(&open).unwrap();
        assert_eq!(number, "4");
        let opened = pull_embed(&open, "opened");
        assert_eq!(opened.title, "Pull request opened: #4");
        assert_eq!(opened.color, COLOR_CREATE);
        assert_eq!(
            opened.description.as_deref(),
            Some("Add launcher layout editor\n\nMoves the editor into a dedicated layout.")
        );
        assert_eq!(event_field(&opened, "FROM"), Some("`launcher-ui-refactor`"));
        assert_eq!(event_field(&opened, "INTO"), Some("`main`"));
        assert_eq!(event_field(&opened, "CHANGES"), Some("3 files, +42 / -7"));
        assert_eq!(
            event_field(&opened, "AUTHOR"),
            Some("[@Morethy](https://github.com/Morethy)")
        );
        let merged = json!({
            "number": 4,
            "title": "Add launcher layout editor",
            "state": "closed",
            "draft": false,
            "merged_at": "2026-12-18T22:00:00Z",
            "merge_commit_sha": "1234567890abcdef1234567890abcdef12345678",
            "html_url": "https://github.com/Morethy/gtasa_android_poarthy/pull/4",
            "head": {"ref": "launcher-ui-refactor", "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
            "base": {"ref": "main"},
            "user": {"login": "Morethy"}
        });
        let (_, merged_track) = pull_track(&merged).unwrap();
        assert_eq!(pull_action(&open_track, &merged_track), "merged");
        let spec = pull_embed(&merged, "merged");
        assert_eq!(spec.title, "Pull request #4 merged");
        assert_eq!(spec.color, COLOR_MERGE);
        assert_eq!(
            event_field(&spec, "MERGE COMMIT"),
            Some(
                "[1234567](https://github.com/Morethy/gtasa_android_poarthy/commit/1234567890abcdef1234567890abcdef12345678)"
            )
        );
    }

    #[test]
    fn issue_embed_skips_pull_requests_and_tracks_actions() {
        let pull = json!({"number": 4, "pull_request": {}});
        assert!(issue_track(&pull).is_none());
        let opened = json!({
            "number": 7,
            "title": "Controls overlap on small screens",
            "state": "open",
            "body": "Steps",
            "html_url": "https://github.com/Morethy/gtasa_android_poarthy/issues/7",
            "user": {"login": "Morethy", "avatar_url": "https://example.invalid/avatar.png"},
            "labels": [{"name": "bug"}, {"name": "ui"}],
            "comments": 2
        });
        let (number, open_track) = issue_track(&opened).unwrap();
        assert_eq!(number, "7");
        let spec = issue_embed(&opened, "opened");
        assert_eq!(spec.title, "Issue opened: #7");
        assert_eq!(spec.color, COLOR_CREATE);
        assert_eq!(
            spec.description.as_deref(),
            Some("Controls overlap on small screens\n\nSteps")
        );
        assert_eq!(event_field(&spec, "STATE"), Some("open"));
        assert_eq!(event_field(&spec, "COMMENTS"), Some("2"));
        assert_eq!(event_field(&spec, "LABELS"), Some("bug, ui"));
        let closed = json!({
            "number": 7,
            "title": "Controls overlap on small screens",
            "state": "closed",
            "state_reason": "completed",
            "body": "Steps",
            "html_url": "https://github.com/Morethy/gtasa_android_poarthy/issues/7",
            "user": {"login": "Morethy"},
            "labels": [{"name": "ui"}, {"name": "bug"}]
        });
        let (_, closed_track) = issue_track(&closed).unwrap();
        assert_eq!(issue_action(&open_track, &closed_track), "closed");
        let deleted = issue_deleted_embed("7", &open_track);
        assert_eq!(deleted.title, "Issue deleted: #7");
        assert_eq!(deleted.color, COLOR_DELETE);
        assert_eq!(event_field(&deleted, "LABELS"), Some("bug, ui"));
    }

    #[test]
    fn tag_events_use_tag_names() {
        let tags = parse_tags(&[json!({
            "name": "26.1.2",
            "commit": {"sha": "3f8185ed6c2b7c47f32f1bb325603ccd62f997aa"}
        })]);
        assert_eq!(
            tags.get("26.1.2").map(String::as_str),
            Some("3f8185ed6c2b7c47f32f1bb325603ccd62f997aa")
        );
        let created = tag_embed(
            "26.1.2",
            "3f8185ed6c2b7c47f32f1bb325603ccd62f997aa",
            "created",
            None,
        );
        assert_eq!(created.title, "Tag created: 26.1.2");
        assert_eq!(created.color, COLOR_CREATE);
        assert_eq!(
            created.url.as_deref(),
            Some("https://github.com/Morethy/gtasa_android_poarthy/tree/26.1.2")
        );
        let updated = tag_embed(
            "26.1.2",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "updated",
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        );
        let expected_description = format!(
            "Moved from {} to {}.",
            commit_link("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            commit_link("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert_eq!(
            updated.description.as_deref(),
            Some(expected_description.as_str())
        );
        assert_eq!(
            event_field(&created, "COMMIT"),
            Some(
                "[3f8185e](https://github.com/Morethy/gtasa_android_poarthy/commit/3f8185ed6c2b7c47f32f1bb325603ccd62f997aa)"
            )
        );
        let deleted = tag_embed(
            "26.1.2",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "deleted",
            None,
        );
        assert_eq!(deleted.title, "Tag deleted: 26.1.2");
        assert_eq!(deleted.color, COLOR_DELETE);
        assert_eq!(
            event_field(&deleted, "COMMIT"),
            Some(
                "[bbbbbbb](https://github.com/Morethy/gtasa_android_poarthy/commit/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb)"
            )
        );
    }

    #[test]
    fn watch_state_round_trips_and_trims() {
        let mut state = WatchState::new();
        for index in 0..(SEEN_LIMIT + 5) {
            state.remember_key(format!("{index}"));
        }
        assert_eq!(state.seen_keys.len(), SEEN_LIMIT);
        assert!(!state.contains_key("0"));
        assert!(state.contains_key("2004"));
        let body = state.to_json().unwrap();
        match WatchState::from_json(&body).unwrap() {
            LoadedWatchState::Current(parsed) => assert_eq!(parsed, state),
            LoadedWatchState::Legacy => panic!("unexpected legacy state"),
        }
    }

    #[test]
    fn watch_state_merges_remote_keys() {
        let mut state = WatchState::new();
        state.remember_key("1".to_string());
        state.remember_key("2".to_string());
        let mut remote = WatchState::new();
        remote.remember_key("2".to_string());
        remote.remember_key("3".to_string());
        state.merge(&remote);
        let keys: Vec<String> = state.seen_keys.iter().cloned().collect();
        assert_eq!(keys, vec!["2", "3", "1"]);
    }

    #[test]
    fn watch_state_detects_legacy_and_rejects_unknown_versions() {
        assert!(matches!(
            WatchState::from_json(r#"{"version":1,"seen_event_ids":["1"]}"#).unwrap(),
            LoadedWatchState::Legacy
        ));
        assert!(WatchState::from_json(r#"{"version":3,"seen_keys":[]}"#).is_err());
    }

    #[test]
    fn signature_is_deterministic_and_order_sensitive() {
        assert_eq!(signature(&["a", "b"]), signature(&["a", "b"]));
        assert_ne!(signature(&["a", "b"]), signature(&["b", "a"]));
        assert_ne!(signature(&["a", "bc"]), signature(&["ab", "c"]));
    }

    #[test]
    fn short_ref_strips_known_prefixes() {
        assert_eq!(short_ref("refs/heads/feature/test"), "feature/test");
        assert_eq!(short_ref("refs/tags/26.1.2"), "26.1.2");
        assert_eq!(short_ref("main"), "main");
    }

    #[test]
    fn webhook_wait_url_adds_query_parameter() {
        assert_eq!(
            webhook_wait_url("https://discord.com/api/webhooks/1/token"),
            "https://discord.com/api/webhooks/1/token?wait=true"
        );
        assert_eq!(
            webhook_wait_url("https://discord.com/api/webhooks/1/token?foo=bar"),
            "https://discord.com/api/webhooks/1/token?foo=bar&wait=true"
        );
    }

    #[test]
    fn webhook_response_extracts_message_and_channel() {
        let posted = parse_posted_message(&json!({
            "id": "1583854775232102452",
            "channel_id": "1582049124600119437"
        }))
        .unwrap();
        assert_eq!(posted.channel_id.get(), 1582049124600119437);
        assert_eq!(posted.message_id.get(), 1583854775232102452);
        assert_eq!(
            parse_posted_message(&json!({"id": 1, "channel_id": 2})).unwrap(),
            PostedMessage {
                channel_id: ChannelId::new(2),
                message_id: MessageId::new(1),
            }
        );
        assert!(parse_posted_message(&json!({"id": "bad", "channel_id": "1"})).is_none());
        assert!(parse_posted_message(&json!({"id": "1"})).is_none());
    }
}
