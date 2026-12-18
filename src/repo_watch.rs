use crate::bot::Runtime;
use crate::github::{PutStateResult, EVENTS_PER_PAGE};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use serenity::builder::{
    CreateAllowedMentions, CreateEmbed, CreateEmbedAuthor, CreateEmbedFooter, CreateMessage,
};
use serenity::http::Http;
use serenity::model::id::ChannelId;
use serenity::model::Timestamp;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

const WATCH_REPO: &str = "Morethy/gtasa_android_poarthy";
const REPO_URL: &str = "https://github.com/Morethy/gtasa_android_poarthy";
const WATCH_CHANNEL_ID: u64 = 1582049124600119437;
const OWNER_AVATAR: &str = "https://github.com/Morethy.png?size=64";
const WATCH_STATE_VERSION: u32 = 1;
const SEEN_LIMIT: usize = 300;
const POLL_INTERVAL: Duration = Duration::from_secs(60);
const MAX_PAGES: usize = 3;
const MAX_COMMITS: usize = 5;
const MAX_TITLE_CHARS: usize = 256;
const MAX_FIELD_CHARS: usize = 1_024;
const MAX_COMMIT_MESSAGE_CHARS: usize = 80;
const MAX_RELEASE_BODY: usize = 600;
const WATCH_STATE_RETRIES: usize = 5;
const FOOTER: &str = "GTASA Android Poarthy • repository activity";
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
    seen_event_ids: VecDeque<String>,
}

impl WatchState {
    fn new() -> Self {
        Self {
            version: WATCH_STATE_VERSION,
            seen_event_ids: VecDeque::new(),
        }
    }

    fn from_json(body: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(body).context("parse repository watch state")?;
        let version = value
            .get("version")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("repository watch state has no version"))?;
        if version != u64::from(WATCH_STATE_VERSION) {
            bail!("unsupported repository watch state version {version}");
        }
        let mut state: Self =
            serde_json::from_value(value).context("parse repository watch state")?;
        state.trim();
        Ok(state)
    }

    fn to_json(&self) -> Result<String> {
        serde_json::to_string(self).context("serialize repository watch state")
    }

    fn contains(&self, id: &str) -> bool {
        self.seen_event_ids.iter().any(|seen| seen == id)
    }

    fn remember(&mut self, id: String) {
        if !self.contains(&id) {
            self.seen_event_ids.push_back(id);
        }
        self.trim();
    }

    fn trim(&mut self) {
        while self.seen_event_ids.len() > SEEN_LIMIT {
            self.seen_event_ids.pop_front();
        }
    }

    fn merge(&mut self, remote: &WatchState) {
        let mut merged = remote.clone();
        for id in &self.seen_event_ids {
            if !merged.contains(id) {
                merged.seen_event_ids.push_back(id.clone());
            }
        }
        merged.trim();
        *self = merged;
    }
}

struct Watcher {
    rt: Arc<Runtime>,
    http: Arc<Http>,
    state: WatchState,
    watch_sha: Option<String>,
    initialized: bool,
    loaded: bool,
    dirty: bool,
}

pub(crate) fn spawn(rt: &Arc<Runtime>) {
    let rt = rt.clone();
    tokio::spawn(async move {
        let Some(http) = rt.http.get().cloned() else {
            warn!(event = "repo_watch_http_missing");
            return;
        };
        let mut watcher = Watcher::new(rt.clone(), http);
        let mut interval = tokio::time::interval(POLL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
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
            if let Err(error) = watcher.poll_once().await {
                warn!(event = "repo_watch_poll_failed", error = %error);
            }
        }
    });
}

impl Watcher {
    fn new(rt: Arc<Runtime>, http: Arc<Http>) -> Self {
        Self {
            rt,
            http,
            state: WatchState::new(),
            watch_sha: None,
            initialized: false,
            loaded: false,
            dirty: false,
        }
    }

    async fn load(&mut self) -> Result<()> {
        match self.rt.github.read_watch_state().await? {
            Some(file) => {
                self.watch_sha = Some(file.sha);
                match WatchState::from_json(&file.content) {
                    Ok(state) => {
                        info!(
                            event = "repo_watch_state_loaded",
                            seen_events = state.seen_event_ids.len()
                        );
                        self.state = state;
                        self.initialized = true;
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

    async fn poll_once(&mut self) -> Result<()> {
        if !self.initialized {
            return self.seed().await;
        }
        if self.dirty {
            self.save().await?;
        }
        let mut unseen = Vec::new();
        for page in 1..=MAX_PAGES {
            let Some(events) = self.rt.github.repo_events(WATCH_REPO, page).await? else {
                break;
            };
            if events.is_empty() {
                break;
            }
            for event in &events {
                let Some(id) = event_id(event) else {
                    continue;
                };
                if !self.state.contains(&id) {
                    unseen.push(event.clone());
                }
            }
            if events.len() < EVENTS_PER_PAGE {
                break;
            }
        }
        if unseen.is_empty() {
            return Ok(());
        }
        unseen.sort_by(|left, right| created_at(left).cmp(&created_at(right)));
        for mut event in unseen {
            if !self.rt.running.load(Ordering::SeqCst) || !self.rt.active.load(Ordering::SeqCst) {
                return Ok(());
            }
            let Some(id) = event_id(&event) else {
                continue;
            };
            if self.state.contains(&id) {
                continue;
            }
            if let Err(error) = self.enrich(&mut event).await {
                warn!(
                    event = "repo_watch_enrich_failed",
                    event_id = %id,
                    error = %error
                );
            }
            if let Some(spec) = build_embed(&event) {
                if let Err(error) = send_embed(&self.http, &spec).await {
                    return Err(error).with_context(|| format!("post repository event {id}"));
                }
                info!(
                    event = "repo_watch_event_posted",
                    event_id = %id,
                    event_type = event_type(&event).unwrap_or("unknown")
                );
            }
            self.remember(id);
            self.save().await?;
        }
        Ok(())
    }

    async fn seed(&mut self) -> Result<()> {
        let events = self
            .rt
            .github
            .repo_events(WATCH_REPO, 1)
            .await?
            .ok_or_else(|| anyhow!("repository events are unavailable"))?;
        for event in events {
            if let Some(id) = event_id(&event) {
                self.remember(id);
            }
        }
        self.save().await?;
        self.initialized = true;
        info!(
            event = "repo_watch_seeded",
            seen_events = self.state.seen_event_ids.len()
        );
        if let Err(error) = send_embed(&self.http, &connected_spec()).await {
            warn!(event = "repo_watch_connected_send_failed", error = %error);
        } else {
            info!(event = "repo_watch_connected");
        }
        Ok(())
    }

    fn remember(&mut self, id: String) {
        self.state.remember(id);
        self.dirty = true;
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
                                Ok(remote) => self.state.merge(&remote),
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

    async fn enrich(&self, event: &mut Value) -> Result<()> {
        if event_type(event) != Some("PushEvent") {
            return Ok(());
        }
        let payload = event.get("payload").cloned().unwrap_or(Value::Null);
        if payload.get("commits").and_then(Value::as_array).is_some() {
            return Ok(());
        }
        let before = payload.get("before").and_then(Value::as_str).unwrap_or("");
        let head = payload.get("head").and_then(Value::as_str).unwrap_or("");
        if head.is_empty() {
            return Ok(());
        }
        let (commits, total) = if before.is_empty() || is_zero_sha(before) {
            self.head_commit(head).await?
        } else if before != head {
            match self
                .rt
                .github
                .compare_commits(WATCH_REPO, before, head)
                .await?
            {
                Some(compare) => {
                    let commits = compare
                        .get("commits")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let total = compare
                        .get("total_commits")
                        .and_then(Value::as_u64)
                        .unwrap_or(commits.len() as u64);
                    (commits, total)
                }
                None => self.head_commit(head).await?,
            }
        } else {
            (Vec::new(), 0)
        };
        if let Some(payload) = event.get_mut("payload").and_then(Value::as_object_mut) {
            payload.insert("commits".to_string(), Value::Array(commits));
            payload.insert("size".to_string(), Value::from(total));
        }
        Ok(())
    }

    async fn head_commit(&self, head: &str) -> Result<(Vec<Value>, u64)> {
        let commits: Vec<Value> = self
            .rt
            .github
            .commit(WATCH_REPO, head)
            .await?
            .into_iter()
            .collect();
        let total = commits.len() as u64;
        Ok((commits, total))
    }
}

#[derive(Clone, Debug)]
struct EmbedSpec {
    title: String,
    description: Option<String>,
    url: Option<String>,
    color: u32,
    fields: Vec<EmbedField>,
    thumbnail: Option<String>,
    footer: String,
    footer_icon: Option<String>,
    timestamp: Option<String>,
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

fn connected_spec() -> EmbedSpec {
    EmbedSpec {
        title: "Repository watch connected".to_string(),
        description: Some(
            "Future commits, branches, merges, releases, and other repository changes will appear here."
                .to_string(),
        ),
        url: Some(REPO_URL.to_string()),
        color: COLOR_CREATE,
        fields: vec![
            field("REPOSITORY", format!("[{WATCH_REPO}]({REPO_URL})"), true),
            field("CHANNEL", format!("<#{WATCH_CHANNEL_ID}>"), true),
            field("STATUS", "Active", true),
        ],
        thumbnail: Some(OWNER_AVATAR.to_string()),
        footer: FOOTER.to_string(),
        footer_icon: None,
        timestamp: None,
    }
}

fn base_spec(event: &Value, title: impl Into<String>, color: u32) -> EmbedSpec {
    let title = title.into();
    EmbedSpec {
        title: truncate(&title, MAX_TITLE_CHARS),
        description: None,
        url: Some(REPO_URL.to_string()),
        color,
        fields: vec![field("ACTOR", actor_link(event), true)],
        thumbnail: actor_avatar(event),
        footer: FOOTER.to_string(),
        footer_icon: None,
        timestamp: created_at(event).map(str::to_string),
    }
}

fn build_embed(event: &Value) -> Option<EmbedSpec> {
    match event_type(event)? {
        "PushEvent" => Some(push_spec(event)),
        "CreateEvent" => Some(create_spec(event)),
        "DeleteEvent" => Some(delete_spec(event)),
        "PullRequestEvent" => Some(pull_request_spec(event)),
        "ReleaseEvent" => Some(release_spec(event)),
        "IssuesEvent" => Some(issues_spec(event)),
        "WatchEvent"
        | "ForkEvent"
        | "IssueCommentEvent"
        | "PullRequestReviewEvent"
        | "PullRequestReviewCommentEvent"
        | "CommitCommentEvent" => None,
        other => Some(generic_spec(event, other)),
    }
}

fn push_spec(event: &Value) -> EmbedSpec {
    let payload = event.get("payload").unwrap_or(&Value::Null);
    let raw_ref = payload.get("ref").and_then(Value::as_str).unwrap_or("");
    let branch = short_ref(raw_ref);
    let commits = payload.get("commits").and_then(Value::as_array);
    let total = payload
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| commits.map_or(0, |commits| commits.len() as u64));
    let tag = raw_ref.starts_with("refs/tags/");
    let title = if branch.is_empty() {
        "Repository activity".to_string()
    } else if total == 0 {
        format!(
            "{} activity on {branch}",
            if tag { "Tag" } else { "Branch" }
        )
    } else if total == 1 {
        format!("1 commit pushed to {branch}")
    } else {
        format!("{total} commits pushed to {branch}")
    };
    let mut spec = base_spec(event, title, COLOR_CODE);
    if !branch.is_empty() {
        let label = if tag { "TAG" } else { "BRANCH" };
        spec.fields.push(field(label, format!("`{branch}`"), true));
    }
    if total > 0 {
        spec.fields.push(field("COMMITS", total.to_string(), true));
    }
    let before = payload.get("before").and_then(Value::as_str).unwrap_or("");
    let head = payload.get("head").and_then(Value::as_str).unwrap_or("");
    if let Some(url) = push_url(before, head) {
        spec.url = Some(url);
    }
    let lines: Vec<String> = commits
        .into_iter()
        .flatten()
        .take(MAX_COMMITS)
        .filter_map(commit_line)
        .collect();
    let lines = fit_lines(lines, MAX_FIELD_CHARS);
    if !lines.is_empty() {
        spec.fields
            .push(field("LATEST COMMITS", lines.join("\n"), false));
    }
    spec
}

fn create_spec(event: &Value) -> EmbedSpec {
    let payload = event.get("payload").unwrap_or(&Value::Null);
    let ref_type = payload
        .get("ref_type")
        .and_then(Value::as_str)
        .unwrap_or("ref");
    let ref_name = payload.get("ref").and_then(Value::as_str).unwrap_or("");
    let title = if ref_name.is_empty() {
        format!("{} created", ref_type_title(ref_type))
    } else {
        format!("{} created: {ref_name}", ref_type_title(ref_type))
    };
    let mut spec = base_spec(event, title, COLOR_CREATE);
    spec.fields.push(field("TYPE", ref_type, true));
    if !ref_name.is_empty() {
        spec.fields
            .push(field("NAME", format!("`{ref_name}`"), true));
        spec.url = Some(format!("{REPO_URL}/tree/{ref_name}"));
    }
    if let Some(master) = payload.get("master_branch").and_then(Value::as_str) {
        if !master.is_empty() {
            spec.fields
                .push(field("DEFAULT BRANCH", format!("`{master}`"), true));
        }
    }
    spec
}

fn delete_spec(event: &Value) -> EmbedSpec {
    let payload = event.get("payload").unwrap_or(&Value::Null);
    let ref_type = payload
        .get("ref_type")
        .and_then(Value::as_str)
        .unwrap_or("ref");
    let ref_name = payload.get("ref").and_then(Value::as_str).unwrap_or("");
    let title = if ref_name.is_empty() {
        format!("{} deleted", ref_type_title(ref_type))
    } else {
        format!("{} deleted: {ref_name}", ref_type_title(ref_type))
    };
    let mut spec = base_spec(event, title, COLOR_DELETE);
    spec.fields.push(field("TYPE", ref_type, true));
    if !ref_name.is_empty() {
        spec.fields
            .push(field("NAME", format!("`{ref_name}`"), true));
    }
    if let Some(pusher) = payload.get("pusher_type").and_then(Value::as_str) {
        spec.fields.push(field("PUSHER TYPE", pusher, true));
    }
    spec
}

fn pull_request_spec(event: &Value) -> EmbedSpec {
    let payload = event.get("payload").unwrap_or(&Value::Null);
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("updated");
    let pr = payload.get("pull_request").unwrap_or(&Value::Null);
    let number = pr
        .get("number")
        .and_then(Value::as_u64)
        .or_else(|| payload.get("number").and_then(Value::as_u64));
    let merged = pr.get("merged").and_then(Value::as_bool).unwrap_or(false);
    let action_label = action.replace('_', " ");
    let action_label = if action_label == "synchronize" {
        "updated".to_string()
    } else {
        action_label
    };
    let title = match (merged, number) {
        (true, Some(number)) => format!("Pull request #{number} merged"),
        (true, None) => "Pull request merged".to_string(),
        (false, Some(number)) => format!("Pull request {action_label}: #{number}"),
        (false, None) => format!("Pull request {action_label}"),
    };
    let color = if merged {
        COLOR_MERGE
    } else {
        match action {
            "opened" | "reopened" => COLOR_CREATE,
            "closed" => COLOR_DELETE,
            _ => COLOR_CODE,
        }
    };
    let mut spec = base_spec(event, title, color);
    if let Some(title) = pr.get("title").and_then(Value::as_str) {
        if !title.is_empty() {
            spec.description = Some(title.to_string());
        }
    }
    if let Some(url) = pr.get("html_url").and_then(Value::as_str) {
        spec.url = Some(url.to_string());
    }
    if let Some(head) = pr.pointer("/head/ref").and_then(Value::as_str) {
        spec.fields.push(field("FROM", format!("`{head}`"), true));
    }
    if let Some(base) = pr.pointer("/base/ref").and_then(Value::as_str) {
        spec.fields.push(field("INTO", format!("`{base}`"), true));
    }
    if let Some(author) = pr.pointer("/user/login").and_then(Value::as_str) {
        if actor_login(event) != Some(author) {
            spec.fields.push(field("AUTHOR", user_link(author), true));
        }
    }
    if let Some(merge_sha) = pr.get("merge_commit_sha").and_then(Value::as_str) {
        if !merge_sha.is_empty() {
            spec.fields.push(field(
                "MERGE COMMIT",
                format!("`{}`", short_sha(merge_sha)),
                true,
            ));
        }
    }
    spec
}

fn release_spec(event: &Value) -> EmbedSpec {
    let payload = event.get("payload").unwrap_or(&Value::Null);
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("published");
    let release = payload.get("release").unwrap_or(&Value::Null);
    let tag = release
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let name = release
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(tag);
    let prerelease = release
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let action_label = if action == "released" {
        "published"
    } else {
        action
    };
    let color = match action {
        "deleted" => COLOR_DELETE,
        "published" | "released" => COLOR_RELEASE,
        _ => COLOR_CODE,
    };
    let label = if prerelease && action_label == "published" {
        "Prerelease"
    } else {
        "Release"
    };
    let title = if name.is_empty() {
        format!("{label} {action_label}")
    } else {
        format!("{label} {action_label}: {name}")
    };
    let mut spec = base_spec(event, title, color);
    if let Some(body) = release.get("body").and_then(Value::as_str) {
        let body = body.trim();
        if !body.is_empty() {
            spec.description = Some(truncate(body, MAX_RELEASE_BODY));
        }
    }
    if let Some(url) = release.get("html_url").and_then(Value::as_str) {
        spec.url = Some(url.to_string());
    }
    if !tag.is_empty() {
        spec.fields.push(field("TAG", format!("`{tag}`"), true));
    }
    if let Some(assets) = release.get("assets").and_then(Value::as_array) {
        if !assets.is_empty() {
            spec.fields
                .push(field("ASSETS", assets.len().to_string(), true));
        }
    }
    spec
}

fn issues_spec(event: &Value) -> EmbedSpec {
    let payload = event.get("payload").unwrap_or(&Value::Null);
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("updated");
    let issue = payload.get("issue").unwrap_or(&Value::Null);
    let number = issue
        .get("number")
        .and_then(Value::as_u64)
        .or_else(|| payload.get("number").and_then(Value::as_u64));
    let title = match number {
        Some(number) => format!("Issue {action}: #{number}"),
        None => format!("Issue {action}"),
    };
    let color = match action {
        "opened" | "reopened" => COLOR_CREATE,
        "closed" | "deleted" => COLOR_DELETE,
        _ => COLOR_CODE,
    };
    let mut spec = base_spec(event, title, color);
    if let Some(title) = issue.get("title").and_then(Value::as_str) {
        if !title.is_empty() {
            spec.description = Some(title.to_string());
        }
    }
    if let Some(url) = issue.get("html_url").and_then(Value::as_str) {
        spec.url = Some(url.to_string());
    }
    if let Some(author) = issue.pointer("/user/login").and_then(Value::as_str) {
        if actor_login(event) != Some(author) {
            spec.fields.push(field("AUTHOR", user_link(author), true));
        }
    }
    if let Some(state) = issue.get("state").and_then(Value::as_str) {
        spec.fields.push(field("STATE", state, true));
    }
    if let Some(labels) = issue.get("labels").and_then(Value::as_array) {
        let names: Vec<&str> = labels
            .iter()
            .filter_map(|label| label.get("name").and_then(Value::as_str))
            .take(5)
            .collect();
        if !names.is_empty() {
            spec.fields.push(field("LABELS", names.join(", "), true));
        }
    }
    spec
}

fn generic_spec(event: &Value, event_type: &str) -> EmbedSpec {
    let mut spec = base_spec(event, "Repository activity", COLOR_INFO);
    spec.fields.push(field("EVENT", event_type, true));
    if let Some(action) = event.pointer("/payload/action").and_then(Value::as_str) {
        spec.fields.push(field("ACTION", action, true));
    }
    spec
}

async fn send_embed(http: &Arc<Http>, spec: &EmbedSpec) -> Result<()> {
    let mut footer = CreateEmbedFooter::new(spec.footer.as_str());
    if let Some(icon) = &spec.footer_icon {
        footer = footer.icon_url(icon.as_str());
    }
    let mut embed = CreateEmbed::new()
        .author(
            CreateEmbedAuthor::new(WATCH_REPO)
                .url(REPO_URL)
                .icon_url(OWNER_AVATAR),
        )
        .color(spec.color)
        .title(spec.title.as_str())
        .footer(footer);
    if let Some(description) = &spec.description {
        embed = embed.description(description.as_str());
    }
    if let Some(url) = &spec.url {
        embed = embed.url(url.as_str());
    }
    if let Some(thumbnail) = &spec.thumbnail {
        embed = embed.thumbnail(thumbnail.as_str());
    }
    for field in &spec.fields {
        embed = embed.field(field.name.as_str(), field.value.as_str(), field.inline);
    }
    if let Some(raw) = &spec.timestamp {
        if let Ok(timestamp) = Timestamp::parse(raw.as_str()) {
            embed = embed.timestamp(timestamp);
        }
    }
    let message = CreateMessage::new()
        .embed(embed)
        .allowed_mentions(no_mentions());
    ChannelId::new(WATCH_CHANNEL_ID)
        .send_message(http.as_ref(), message)
        .await
        .context("send repository watch embed")?;
    Ok(())
}

fn no_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .all_users(false)
        .all_roles(false)
        .everyone(false)
}

fn event_id(event: &Value) -> Option<String> {
    match event.get("id") {
        Some(Value::String(id)) => Some(id.clone()),
        Some(Value::Number(id)) => Some(id.to_string()),
        _ => None,
    }
}

fn event_type(event: &Value) -> Option<&str> {
    event.get("type").and_then(Value::as_str)
}

fn created_at(event: &Value) -> Option<&str> {
    event.get("created_at").and_then(Value::as_str)
}

fn actor_login(event: &Value) -> Option<&str> {
    event.pointer("/actor/login").and_then(Value::as_str)
}

fn actor_link(event: &Value) -> String {
    actor_login(event)
        .map(user_link)
        .unwrap_or_else(|| "Unknown actor".to_string())
}

fn actor_avatar(event: &Value) -> Option<String> {
    event
        .pointer("/actor/avatar_url")
        .and_then(Value::as_str)
        .map(|url| url.trim_end_matches('?').to_string())
}

fn user_link(login: &str) -> String {
    format!("[@{login}](https://github.com/{login})")
}

fn ref_type_title(value: &str) -> &'static str {
    match value {
        "branch" => "Branch",
        "tag" => "Tag",
        "repository" => "Repository",
        _ => "Ref",
    }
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

fn commit_line(commit: &Value) -> Option<String> {
    let sha = commit
        .get("sha")
        .or_else(|| commit.get("id"))
        .and_then(Value::as_str)?;
    let message = commit
        .pointer("/commit/message")
        .and_then(Value::as_str)
        .or_else(|| commit.get("message").and_then(Value::as_str))
        .unwrap_or("(no message)");
    let first_line = message.lines().next().unwrap_or(message).trim();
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
    Some(format!(
        "[`{}`]({url}) {}",
        short_sha(sha),
        truncate(first_line, MAX_COMMIT_MESSAGE_CHARS)
    ))
}

fn fit_lines(lines: Vec<String>, max: usize) -> Vec<String> {
    let mut output = Vec::new();
    let mut used = 0usize;
    for line in lines {
        let length = line.chars().count();
        let next = if output.is_empty() {
            length
        } else {
            used + 1 + length
        };
        if next > max {
            break;
        }
        used = next;
        output.push(line);
    }
    output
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
    fn connected_spec_has_repository_and_channel_fields() {
        let spec = connected_spec();
        assert_eq!(spec.title, "Repository watch connected");
        assert_eq!(spec.color, COLOR_CREATE);
        assert_eq!(
            event_field(&spec, "REPOSITORY"),
            Some(
                "[Morethy/gtasa_android_poarthy](https://github.com/Morethy/gtasa_android_poarthy)"
            )
        );
        assert!(event_field(&spec, "CHANNEL")
            .unwrap()
            .contains(&WATCH_CHANNEL_ID.to_string()));
        assert_eq!(event_field(&spec, "STATUS"), Some("Active"));
    }

    #[test]
    fn push_embed_includes_branch_and_commits() {
        let event = json!({
            "id": "1",
            "type": "PushEvent",
            "actor": {
                "login": "Morethy",
                "avatar_url": "https://example.invalid/avatar.png"
            },
            "created_at": "2026-12-18T06:52:51Z",
            "payload": {
                "ref": "refs/heads/launcher-ui-refactor",
                "before": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "size": 2,
                "commits": [
                    {
                        "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                        "html_url": "https://github.com/Morethy/gtasa_android_poarthy/commit/bbbbbbb",
                        "commit": {
                            "message": "Fix launcher crash\nMore details",
                            "author": {"name": "Morethy"}
                        }
                    },
                    {
                        "sha": "cccccccccccccccccccccccccccccccccccccccc",
                        "commit": {
                            "message": "Update build",
                            "author": {"name": "Morethy"}
                        }
                    }
                ]
            }
        });
        let spec = build_embed(&event).unwrap();
        assert_eq!(spec.title, "2 commits pushed to launcher-ui-refactor");
        assert_eq!(spec.color, COLOR_CODE);
        assert_eq!(event_field(&spec, "BRANCH"), Some("`launcher-ui-refactor`"));
        assert_eq!(event_field(&spec, "COMMITS"), Some("2"));
        assert_eq!(
            spec.url.as_deref(),
            Some(
                "https://github.com/Morethy/gtasa_android_poarthy/compare/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa...bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            )
        );
        let commits = event_field(&spec, "LATEST COMMITS").unwrap();
        assert!(commits.contains("Fix launcher crash"));
        assert!(commits.contains("Update build"));
        assert!(!commits.contains("More details"));
        assert_eq!(
            spec.thumbnail.as_deref(),
            Some("https://example.invalid/avatar.png")
        );
        assert_eq!(spec.timestamp.as_deref(), Some("2026-12-18T06:52:51Z"));
    }

    #[test]
    fn push_embed_handles_missing_commit_details() {
        let event = json!({
            "type": "PushEvent",
            "payload": {
                "ref": "refs/tags/26.1.2",
                "before": "0000000000000000000000000000000000000000",
                "head": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }
        });
        let spec = build_embed(&event).unwrap();
        assert_eq!(spec.title, "Tag activity on 26.1.2");
        assert_eq!(event_field(&spec, "TAG"), Some("`26.1.2`"));
        assert_eq!(event_field(&spec, "ACTOR"), Some("Unknown actor"));
        assert_eq!(
            spec.url.as_deref(),
            Some(
                "https://github.com/Morethy/gtasa_android_poarthy/commit/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            )
        );
    }

    #[test]
    fn merged_pull_request_uses_merge_color() {
        let event = json!({
            "type": "PullRequestEvent",
            "actor": {"login": "Morethy"},
            "payload": {
                "action": "closed",
                "number": 4,
                "pull_request": {
                    "number": 4,
                    "title": "Add launcher layout editor",
                    "html_url": "https://github.com/Morethy/gtasa_android_poarthy/pull/4",
                    "merged": true,
                    "merge_commit_sha": "1234567890abcdef1234567890abcdef12345678",
                    "head": {"ref": "launcher-ui-refactor"},
                    "base": {"ref": "main"},
                    "user": {"login": "Morethy"}
                }
            }
        });
        let spec = build_embed(&event).unwrap();
        assert_eq!(spec.title, "Pull request #4 merged");
        assert_eq!(spec.color, COLOR_MERGE);
        assert_eq!(
            spec.description.as_deref(),
            Some("Add launcher layout editor")
        );
        assert_eq!(event_field(&spec, "FROM"), Some("`launcher-ui-refactor`"));
        assert_eq!(event_field(&spec, "INTO"), Some("`main`"));
        assert_eq!(event_field(&spec, "MERGE COMMIT"), Some("`1234567`"));
        assert_eq!(
            spec.url.as_deref(),
            Some("https://github.com/Morethy/gtasa_android_poarthy/pull/4")
        );
    }

    #[test]
    fn create_and_delete_branch_embeds() {
        let create = json!({
            "type": "CreateEvent",
            "actor": {"login": "Morethy"},
            "payload": {
                "ref": "diagnostics/new-ui-probe",
                "ref_type": "branch",
                "master_branch": "main"
            }
        });
        let spec = build_embed(&create).unwrap();
        assert_eq!(spec.title, "Branch created: diagnostics/new-ui-probe");
        assert_eq!(spec.color, COLOR_CREATE);
        assert_eq!(
            event_field(&spec, "NAME"),
            Some("`diagnostics/new-ui-probe`")
        );
        assert_eq!(event_field(&spec, "DEFAULT BRANCH"), Some("`main`"));

        let delete = json!({
            "type": "DeleteEvent",
            "actor": {"login": "Morethy"},
            "payload": {
                "ref": "diagnostics/new-ui-probe",
                "ref_type": "branch",
                "pusher_type": "user"
            }
        });
        let spec = build_embed(&delete).unwrap();
        assert_eq!(spec.title, "Branch deleted: diagnostics/new-ui-probe");
        assert_eq!(spec.color, COLOR_DELETE);
        assert_eq!(event_field(&spec, "PUSHER TYPE"), Some("user"));
    }

    #[test]
    fn release_embed_uses_release_details() {
        let event = json!({
            "type": "ReleaseEvent",
            "actor": {"login": "Morethy"},
            "payload": {
                "action": "published",
                "release": {
                    "tag_name": "26.1.2",
                    "name": "GTA SA Port 26.1.2",
                    "body": "Launcher improvements and stability fixes.",
                    "html_url": "https://github.com/Morethy/gtasa_android_poarthy/releases/tag/26.1.2",
                    "prerelease": false,
                    "assets": [{"name": "a.apk"}, {"name": "b.zip"}]
                }
            }
        });
        let spec = build_embed(&event).unwrap();
        assert_eq!(spec.title, "Release published: GTA SA Port 26.1.2");
        assert_eq!(spec.color, COLOR_RELEASE);
        assert_eq!(
            spec.description.as_deref(),
            Some("Launcher improvements and stability fixes.")
        );
        assert_eq!(event_field(&spec, "TAG"), Some("`26.1.2`"));
        assert_eq!(event_field(&spec, "ASSETS"), Some("2"));
    }

    #[test]
    fn issue_embed_includes_issue_details() {
        let event = json!({
            "type": "IssuesEvent",
            "actor": {"login": "Morethy"},
            "payload": {
                "action": "opened",
                "issue": {
                    "number": 7,
                    "title": "Controls overlap on small screens",
                    "html_url": "https://github.com/Morethy/gtasa_android_poarthy/issues/7",
                    "state": "open",
                    "user": {"login": "Morethy"},
                    "labels": [{"name": "bug"}]
                }
            }
        });
        let spec = build_embed(&event).unwrap();
        assert_eq!(spec.title, "Issue opened: #7");
        assert_eq!(spec.color, COLOR_CREATE);
        assert_eq!(event_field(&spec, "STATE"), Some("open"));
        assert_eq!(event_field(&spec, "LABELS"), Some("bug"));
    }

    #[test]
    fn noise_events_are_skipped() {
        for event_type in [
            "WatchEvent",
            "ForkEvent",
            "IssueCommentEvent",
            "PullRequestReviewEvent",
            "PullRequestReviewCommentEvent",
            "CommitCommentEvent",
        ] {
            let event = json!({"type": event_type});
            assert!(
                build_embed(&event).is_none(),
                "{event_type} should be skipped"
            );
        }
    }

    #[test]
    fn unknown_event_uses_generic_embed() {
        let event = json!({
            "type": "GollumEvent",
            "actor": {"login": "Morethy"},
            "payload": {"action": "edited"}
        });
        let spec = build_embed(&event).unwrap();
        assert_eq!(spec.title, "Repository activity");
        assert_eq!(spec.color, COLOR_INFO);
        assert_eq!(event_field(&spec, "EVENT"), Some("GollumEvent"));
        assert_eq!(event_field(&spec, "ACTION"), Some("edited"));
    }

    #[test]
    fn events_without_type_are_skipped() {
        assert!(build_embed(&json!({"id": "1"})).is_none());
    }

    #[test]
    fn event_id_accepts_strings_and_numbers() {
        assert_eq!(event_id(&json!({"id": "123"})), Some("123".to_string()));
        assert_eq!(event_id(&json!({"id": 456})), Some("456".to_string()));
        assert_eq!(event_id(&json!({})), None);
    }

    #[test]
    fn watch_state_round_trips_and_trims() {
        let mut state = WatchState::new();
        for index in 0..(SEEN_LIMIT + 5) {
            state.remember(format!("{index}"));
        }
        assert_eq!(state.seen_event_ids.len(), SEEN_LIMIT);
        assert!(!state.contains("0"));
        assert!(state.contains("304"));
        let body = state.to_json().unwrap();
        let parsed = WatchState::from_json(&body).unwrap();
        assert_eq!(parsed, state);
    }

    #[test]
    fn watch_state_merges_remote_ids() {
        let mut state = WatchState::new();
        state.remember("1".to_string());
        state.remember("2".to_string());
        let mut remote = WatchState::new();
        remote.remember("2".to_string());
        remote.remember("3".to_string());
        state.merge(&remote);
        let ids: Vec<String> = state.seen_event_ids.iter().cloned().collect();
        assert_eq!(ids, vec!["2", "3", "1"]);
    }

    #[test]
    fn watch_state_rejects_unknown_version() {
        assert!(WatchState::from_json(r#"{"version":2,"seen_event_ids":[]}"#).is_err());
    }

    #[test]
    fn long_titles_and_commit_lists_stay_within_embed_limits() {
        let long_branch = "a".repeat(300);
        let commits: Vec<Value> = (0..12)
            .map(|index| {
                json!({
                    "sha": format!("{index:040x}"),
                    "html_url": format!(
                        "https://github.com/Morethy/gtasa_android_poarthy/commit/{index:040x}"
                    ),
                    "commit": {
                        "message": "b".repeat(300),
                        "author": {"name": "Morethy"}
                    }
                })
            })
            .collect();
        let event = json!({
            "type": "PushEvent",
            "payload": {
                "ref": format!("refs/heads/{long_branch}"),
                "size": 12,
                "commits": commits
            }
        });
        let spec = build_embed(&event).unwrap();
        assert!(spec.title.chars().count() <= MAX_TITLE_CHARS);
        let value = event_field(&spec, "LATEST COMMITS").unwrap();
        assert!(value.chars().count() <= MAX_FIELD_CHARS);
        assert_eq!(value.lines().count(), MAX_COMMITS);
    }

    #[test]
    fn short_ref_strips_known_prefixes() {
        assert_eq!(short_ref("refs/heads/feature/test"), "feature/test");
        assert_eq!(short_ref("refs/tags/26.1.2"), "26.1.2");
        assert_eq!(short_ref("main"), "main");
    }
}
