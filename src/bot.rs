use crate::config::{Config, HostConfig};
use crate::detect::{ChannelRule, Detector};
use crate::github::Github;
use crate::lock;
use crate::metrics;
use crate::state::{day_string, StateSnapshot};
use anyhow::{anyhow, bail, Result};
use serenity::async_trait;
use serenity::builder::{
    CreateAllowedMentions, CreateCommand, CreateEmbed, CreateEmbedFooter,
    CreateInteractionResponse, CreateInteractionResponseMessage, CreateMessage, GetMessages,
};
use serenity::client::{Context as SerenityContext, EventHandler};
use serenity::http::{Http, HttpError};
use serenity::model::application::Interaction;
use serenity::model::channel::{Channel, Message, MessageType};
use serenity::model::event::MessageUpdateEvent;
use serenity::model::gateway::{GatewayIntents, Ready};
use serenity::model::id::{ChannelId, GuildId, MessageId, UserId, WebhookId};
use serenity::model::user::User;
use serenity::Client;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant as StdInstant};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::time::Instant;
use tracing::{debug, info, warn};

const MESSAGE_CONTENT_INTENT_ERROR: &str = "4014: Message Content intent is not enabled";
const PING_COMMAND: &str = "ping";

type WarningKey = (u64, u64);

pub(crate) struct Runtime {
    pub(crate) config: Config,
    pub(crate) host: HostConfig,
    detector: Detector,
    pub(crate) github: Arc<Github>,
    http: std::sync::Mutex<Option<Arc<Http>>>,
    guild_id: std::sync::Mutex<Option<GuildId>>,
    bot_user_id: AtomicU64,
    pub(crate) active: AtomicBool,
    pub(crate) running: AtomicBool,
    pub(crate) ready_notify: Notify,
    pub(crate) handoff_done: Notify,
    pub(crate) shutdown_notify: Notify,
    pub(crate) shutdown_requested: AtomicBool,
    connected_at: AtomicI64,
    state: std::sync::Mutex<StateSnapshot>,
    last_persisted: std::sync::Mutex<Option<Vec<u8>>>,
    dirty: AtomicBool,
    handled: std::sync::Mutex<HashSet<u64>>,
    warnings: std::sync::Mutex<HashMap<WarningKey, StdInstant>>,
    channel_rules: std::sync::Mutex<HashMap<u64, Option<ChannelRule>>>,
    flush_lock: AsyncMutex<()>,
    pub(crate) hard_deadline: Instant,
    handoff_deadline: Instant,
}

impl Runtime {
    pub(crate) fn new(
        config: Config,
        host: HostConfig,
        detector: Detector,
        github: Arc<Github>,
    ) -> Self {
        let started = Instant::now();
        let hard_deadline = started + host.lifetime;
        let handoff_seconds = if host.lifetime <= Duration::from_secs(30 * 60) {
            host.lifetime.as_secs() / 3
        } else {
            host.lifetime.as_secs().saturating_sub(10 * 60)
        };
        let handoff_deadline = started + Duration::from_secs(handoff_seconds.max(10));
        Self {
            config,
            host,
            detector,
            github,
            http: std::sync::Mutex::new(None),
            guild_id: std::sync::Mutex::new(None),
            bot_user_id: AtomicU64::new(0),
            active: AtomicBool::new(false),
            running: AtomicBool::new(true),
            ready_notify: Notify::new(),
            handoff_done: Notify::new(),
            shutdown_notify: Notify::new(),
            shutdown_requested: AtomicBool::new(false),
            connected_at: AtomicI64::new(0),
            state: std::sync::Mutex::new(StateSnapshot::default()),
            last_persisted: std::sync::Mutex::new(None),
            dirty: AtomicBool::new(false),
            handled: std::sync::Mutex::new(HashSet::new()),
            warnings: std::sync::Mutex::new(HashMap::new()),
            channel_rules: std::sync::Mutex::new(HashMap::new()),
            flush_lock: AsyncMutex::new(()),
            hard_deadline,
            handoff_deadline,
        }
    }

    pub(crate) fn connected_at_or_now(&self) -> i64 {
        let value = self.connected_at.load(Ordering::SeqCst);
        if value == 0 {
            now_unix()
        } else {
            value
        }
    }

    fn http(&self) -> Option<Arc<Http>> {
        lock(&self.http).clone()
    }

    fn guild_id(&self) -> Option<GuildId> {
        *lock(&self.guild_id)
    }

    fn bot_user_id(&self) -> u64 {
        self.bot_user_id.load(Ordering::SeqCst)
    }

    fn set_ready_http(&self, http: Arc<Http>) {
        *lock(&self.http) = Some(http);
    }

    pub(crate) async fn activate(self: &Arc<Self>) -> Result<()> {
        self.load_state().await?;
        self.active.store(true, Ordering::SeqCst);
        self.connected_at.store(now_unix(), Ordering::SeqCst);
        self.spawn_periodic_tasks();
        self.catch_up().await;
        Ok(())
    }

    async fn load_state(&self) -> Result<()> {
        match self.github.load_snapshot().await {
            Ok((mut snapshot, bytes)) => {
                snapshot.normalize(now_unix());
                let last_seen_channels = snapshot.last_seen_message_id.len();
                let daily_stats = snapshot.daily_stats.len();
                *lock(&self.state) = snapshot;
                *lock(&self.last_persisted) = Some(bytes);
                self.dirty.store(false, Ordering::SeqCst);
                info!(event = "state_loaded", last_seen_channels, daily_stats);
            }
            Err(error) => {
                warn!(event = "state_load_failed_open", error = %error);
                *lock(&self.state) = StateSnapshot::default();
                *lock(&self.last_persisted) = None;
                self.dirty.store(false, Ordering::SeqCst);
                info!(event = "state_loaded_empty");
            }
        }
        Ok(())
    }

    fn spawn_periodic_tasks(self: &Arc<Self>) {
        let rt = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if !rt.running.load(Ordering::SeqCst) {
                    return;
                }
                if !rt.active.load(Ordering::SeqCst) {
                    continue;
                }
                if let Err(error) = rt.flush_snapshot(false).await {
                    warn!(event = "snapshot_failed", error = %error);
                }
            }
        });

        let rt = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if !rt.running.load(Ordering::SeqCst) {
                    return;
                }
                if !rt.active.load(Ordering::SeqCst) {
                    continue;
                }
                rt.sweep_warnings().await;
            }
        });

        if self.host.generations_left != Some(0) {
            let rt = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep_until(rt.handoff_deadline).await;
                if Instant::now() >= rt.hard_deadline {
                    return;
                }
                if !rt.running.load(Ordering::SeqCst) || !rt.active.load(Ordering::SeqCst) {
                    return;
                }
                match rt.perform_handoff().await {
                    Ok(true) => info!(event = "handoff_finished"),
                    Ok(false) => info!(event = "handoff_not_completed"),
                    Err(error) => warn!(event = "handoff_failed", error = %error),
                }
            });
        }
    }

    async fn perform_handoff(self: &Arc<Self>) -> Result<bool> {
        if self.host.generations_left == Some(0) {
            return Ok(false);
        }

        match self.github.read_lease().await {
            Ok((release, mut lease)) => {
                if lease.ready_run_id.is_some() {
                    lease.ready_run_id = None;
                    if let Err(error) = self.github.patch_lease(release.id, &lease).await {
                        warn!(event = "handoff_clear_ready_failed", error = %error);
                    }
                }
            }
            Err(error) => warn!(event = "handoff_read_failed", error = %error),
        }

        let mut backoff = Duration::from_secs(5);
        loop {
            if Instant::now() >= self.hard_deadline {
                return Ok(false);
            }
            match self.dispatch_successor().await {
                Ok(()) => break,
                Err(error) => {
                    warn!(event = "handoff_dispatch_failed", error = %error);
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
        info!(event = "handoff_dispatched");

        let poll_until = Instant::now() + Duration::from_secs(300);
        loop {
            if Instant::now() >= self.hard_deadline || Instant::now() >= poll_until {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
            if Instant::now() >= self.hard_deadline {
                return Ok(false);
            }
            let Ok((release, lease)) = self.github.read_lease().await else {
                warn!(event = "handoff_poll_failed");
                continue;
            };
            let Some(ready) = lease.ready_run_id.clone() else {
                continue;
            };
            if ready == self.host.run_id {
                continue;
            }

            self.active.store(false, Ordering::SeqCst);
            if let Err(error) = self.flush_snapshot(true).await {
                warn!(event = "handoff_snapshot_failed", error = %error);
            }

            let mut next = lease;
            next.epoch = next.epoch.saturating_add(1);
            next.active_run_id = Some(ready);
            next.ready_run_id = None;
            next.error = None;
            match self.github.patch_lease(release.id, &next).await {
                Ok(()) => {
                    info!(event = "handoff_complete");
                    self.handoff_done.notify_one();
                    return Ok(true);
                }
                Err(error) => {
                    self.active.store(true, Ordering::SeqCst);
                    warn!(event = "handoff_patch_failed", error = %error);
                }
            }
        }
    }

    async fn dispatch_successor(&self) -> Result<()> {
        let lifetime_minutes = self.host.lifetime.as_secs() / 60;
        let generations_left = self
            .host
            .generations_left
            .map(|value| value.saturating_sub(1));
        self.github
            .dispatch_successor(
                lifetime_minutes,
                self.config.dry_run,
                generations_left,
                &self.host.run_id,
            )
            .await
    }

    pub(crate) async fn write_lease_error(&self, message: &str) -> Result<()> {
        let (release, mut lease) = self.github.read_lease().await?;
        lease.error = Some(message.to_string());
        self.github.patch_lease(release.id, &lease).await
    }

    pub(crate) async fn flush_snapshot(&self, force: bool) -> Result<()> {
        if !force && !self.dirty.load(Ordering::SeqCst) {
            return Ok(());
        }
        let _guard = self.flush_lock.lock().await;
        if !force && !self.dirty.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.dirty.store(false, Ordering::SeqCst);

        let snapshot = lock(&self.state).clone();
        let new = snapshot.to_bytes();
        if new.is_empty() {
            self.dirty.store(true, Ordering::SeqCst);
            bail!("failed to serialize state snapshot");
        }
        let previous = lock(&self.last_persisted).clone();
        let result: Result<()> = async {
            let release = self
                .github
                .read_release()
                .await?
                .ok_or_else(|| anyhow!("state release missing"))?;
            self.github
                .publish_snapshot(&release, &new, previous.as_deref())
                .await
        }
        .await;
        match result {
            Ok(()) => {
                *lock(&self.last_persisted) = Some(new);
                debug!(event = "snapshot_written");
                Ok(())
            }
            Err(error) => {
                self.dirty.store(true, Ordering::SeqCst);
                Err(error)
            }
        }
    }

    async fn catch_up(self: &Arc<Self>) {
        let Some(http) = self.http() else {
            return;
        };
        let cutoff = now_unix() - 600;
        let mut targets = self.config.channels();
        targets.extend(self.active_threads(&http).await);
        let mut processed = 0usize;
        for channel_id in targets {
            let Some(rule) = self.rule_for_channel(channel_id).await else {
                continue;
            };
            let last_seen = lock(&self.state).last_seen(channel_id.get());
            let floor = snowflake_from_unix(cutoff);
            let after = last_seen.map_or(floor, |value| value.max(floor));
            let builder = GetMessages::new().after(MessageId::new(after)).limit(100);
            match channel_id.messages(&http, builder).await {
                Ok(mut messages) => {
                    messages.sort_unstable_by_key(|message| message.id.get());
                    for message in messages {
                        if message.timestamp.unix_timestamp() < cutoff
                            || last_seen.is_some_and(|value| message.id.get() <= value)
                        {
                            continue;
                        }
                        self.process_message(message, rule, true).await;
                        processed += 1;
                    }
                }
                Err(error) => warn!(
                    event = "catchup_fetch_failed",
                    channel_id = channel_id.get(),
                    status = ?status_of(&error)
                ),
            }
        }
        info!(event = "catchup_finished", processed);
    }

    async fn active_threads(&self, http: &Arc<Http>) -> Vec<ChannelId> {
        let Some(guild_id) = self.guild_id() else {
            return Vec::new();
        };
        match guild_id.get_active_threads(http.as_ref()).await {
            Ok(threads) => threads
                .threads
                .into_iter()
                .filter_map(|thread| {
                    let parent = thread.parent_id?;
                    self.config.is_monitored(parent).then_some(thread.id)
                })
                .collect(),
            Err(error) => {
                warn!(
                    event = "active_threads_failed",
                    status = ?status_of(&error)
                );
                Vec::new()
            }
        }
    }

    async fn sweep_warnings(&self) {
        if self.config.dry_run {
            debug!(event = "dry_run_sweep_skipped");
            return;
        }
        let Some(http) = self.http() else {
            return;
        };
        let ttl_seconds = self.config.warning_ttl.as_secs() as i64;
        let now = now_unix();
        let mut targets = self.config.channels();
        targets.extend(self.active_threads(&http).await);
        for channel_id in targets {
            match channel_id
                .messages(&http, GetMessages::new().limit(20))
                .await
            {
                Ok(messages) => {
                    for message in messages {
                        if message.author.id.get() != self.bot_user_id()
                            || now - message.timestamp.unix_timestamp() < ttl_seconds
                        {
                            continue;
                        }
                        if let Err(error) = message.delete(&http).await {
                            if status_of(&error) != Some(404) {
                                debug!(
                                    event = "sweep_delete_failed",
                                    channel_id = channel_id.get(),
                                    status = ?status_of(&error)
                                );
                            }
                        }
                    }
                }
                Err(error) => debug!(
                    event = "sweep_fetch_failed",
                    channel_id = channel_id.get(),
                    status = ?status_of(&error)
                ),
            }
        }
    }

    async fn handle_create(self: &Arc<Self>, message: Message) {
        if message.guild_id.is_none() {
            return;
        }
        let Some(rule) = self.rule_for_channel(message.channel_id).await else {
            return;
        };
        self.process_message(message, rule, true).await;
    }

    async fn process_message(
        self: &Arc<Self>,
        message: Message,
        rule: ChannelRule,
        mark_handled: bool,
    ) {
        if mark_handled && !self.mark_handled(message.id) {
            return;
        }
        self.observe_last_seen(message.channel_id, message.id);
        if !self.accept_message(&message.author, message.webhook_id, message.kind) {
            return;
        }
        if message.content.trim().is_empty() {
            return;
        }
        self.process(
            message.channel_id,
            message.id,
            &message.author,
            &message.content,
            rule,
        )
        .await;
    }

    async fn handle_update(self: &Arc<Self>, new: Option<Message>, event: MessageUpdateEvent) {
        if event.guild_id.is_none() && new.as_ref().and_then(|message| message.guild_id).is_none() {
            return;
        }
        let Some(content) = event.content.as_deref() else {
            return;
        };
        if content.trim().is_empty() {
            return;
        }
        let channel_id = event.channel_id;
        let Some(rule) = self.rule_for_channel(channel_id).await else {
            return;
        };
        let author = if let Some(message) = &new {
            Some(message.author.clone())
        } else {
            event.author.clone()
        };
        let Some(author) = self.author_or_fetch(channel_id, event.id, author).await else {
            return;
        };
        let webhook_id = new
            .as_ref()
            .and_then(|message| message.webhook_id)
            .or(event.webhook_id.flatten());
        let kind = new
            .as_ref()
            .map(|message| message.kind)
            .or(event.kind)
            .unwrap_or(MessageType::Regular);
        if !self.accept_message(&author, webhook_id, kind) {
            return;
        }
        self.observe_last_seen(channel_id, event.id);
        self.process(channel_id, event.id, &author, content, rule)
            .await;
    }

    async fn author_or_fetch(
        &self,
        channel_id: ChannelId,
        message_id: MessageId,
        author: Option<User>,
    ) -> Option<User> {
        if let Some(author) = author {
            return Some(author);
        }
        let http = self.http()?;
        channel_id
            .message(&http, message_id)
            .await
            .ok()
            .map(|message| message.author)
    }

    fn accept_message(
        &self,
        author: &User,
        webhook_id: Option<WebhookId>,
        kind: MessageType,
    ) -> bool {
        if author.bot || author.id.get() == self.bot_user_id() {
            return false;
        }
        if webhook_id.is_some() {
            return false;
        }
        matches!(
            kind,
            MessageType::Regular | MessageType::InlineReply | MessageType::ThreadStarterMessage
        )
    }

    async fn process(
        self: &Arc<Self>,
        channel_id: ChannelId,
        message_id: MessageId,
        author: &User,
        content: &str,
        rule: ChannelRule,
    ) {
        let verdict = self.detector.detect(content, rule);
        if !verdict.is_violation() {
            return;
        }
        let reason = verdict.reason;
        self.record_violation(channel_id, reason);

        if self.config.dry_run {
            info!(
                event = "dry_run_violation",
                channel_id = channel_id.get(),
                reason
            );
            return;
        }

        let Some(http) = self.http() else {
            warn!(
                event = "discord_http_unavailable",
                channel_id = channel_id.get()
            );
            return;
        };
        match channel_id.delete_message(&http, message_id).await {
            Ok(()) => {}
            Err(error) => match status_of(&error) {
                Some(404) => debug!(event = "delete_already_gone", channel_id = channel_id.get()),
                Some(403) => warn!(
                    event = "delete_forbidden",
                    channel_id = channel_id.get(),
                    hint = "Manage Messages permission is required"
                ),
                status => warn!(
                    event = "delete_failed",
                    channel_id = channel_id.get(),
                    status = ?status
                ),
            },
        }

        if !self.begin_warning(channel_id, author.id) {
            return;
        }
        self.post_warning(channel_id, author.id).await;
    }

    async fn post_warning(self: &Arc<Self>, channel_id: ChannelId, author_id: UserId) {
        let Some(http) = self.http() else {
            self.clear_warning(channel_id, author_id);
            return;
        };
        let embed = CreateEmbed::new()
            .title("Language warning")
            .description("Please keep this channel in Persian.")
            .color(0xED4245);
        let builder = CreateMessage::new()
            .embed(embed)
            .allowed_mentions(CreateAllowedMentions::new());
        match channel_id.send_message(&http, builder).await {
            Ok(warning) => {
                let rt = self.clone();
                let http = http.clone();
                let ttl = self.config.warning_ttl;
                tokio::spawn(async move {
                    tokio::time::sleep(ttl + Duration::from_secs(1)).await;
                    if let Err(error) = warning.delete(&http).await {
                        if status_of(&error) != Some(404) {
                            debug!(
                                event = "warning_delete_failed",
                                channel_id = channel_id.get(),
                                status = ?status_of(&error)
                            );
                        }
                    }
                    rt.clear_warning(channel_id, author_id);
                });
            }
            Err(error) => {
                warn!(
                    event = "warning_send_failed",
                    channel_id = channel_id.get(),
                    status = ?status_of(&error)
                );
                self.clear_warning(channel_id, author_id);
            }
        }
    }

    fn begin_warning(&self, channel_id: ChannelId, author_id: UserId) -> bool {
        let key = (channel_id.get(), author_id.get());
        let now = StdInstant::now();
        let mut warnings = lock(&self.warnings);
        warnings.retain(|_, expires| *expires > now);
        if warnings.contains_key(&key) {
            return false;
        }
        warnings.insert(key, now + self.config.warning_ttl + Duration::from_secs(5));
        true
    }

    fn clear_warning(&self, channel_id: ChannelId, author_id: UserId) {
        lock(&self.warnings).remove(&(channel_id.get(), author_id.get()));
    }

    fn mark_handled(&self, message_id: MessageId) -> bool {
        let mut handled = lock(&self.handled);
        if handled.len() > 20_000 {
            handled.clear();
        }
        handled.insert(message_id.get())
    }

    fn observe_last_seen(&self, channel_id: ChannelId, message_id: MessageId) {
        let value = message_id.get();
        let mut state = lock(&self.state);
        if state
            .last_seen(channel_id.get())
            .is_none_or(|current| value > current)
        {
            state.set_last_seen(channel_id.get(), value);
            self.dirty.store(true, Ordering::SeqCst);
        }
    }

    fn record_violation(&self, channel_id: ChannelId, reason: &str) {
        let now = now_unix();
        let day = day_string(now);
        let mut state = lock(&self.state);
        state.record_violation(&day, channel_id.get(), reason, now);
        self.dirty.store(true, Ordering::SeqCst);
    }

    async fn rule_for_channel(&self, channel_id: ChannelId) -> Option<ChannelRule> {
        let key = channel_id.get();
        if let Some(cached) = lock(&self.channel_rules).get(&key).copied() {
            return cached;
        }
        let http = self.http()?;
        let rule = self.resolve_rule(&http, channel_id).await;
        lock(&self.channel_rules).insert(key, rule);
        rule
    }

    async fn resolve_rule(&self, http: &Arc<Http>, channel_id: ChannelId) -> Option<ChannelRule> {
        const MAX_DEPTH: usize = 8;
        let mut current = channel_id;
        let mut seen = HashSet::new();
        for _ in 0..MAX_DEPTH {
            if let Some(rule) = self.config.direct_rule(current) {
                return Some(rule);
            }
            if !seen.insert(current.get()) {
                return None;
            }
            let channel = current.to_channel(http).await.ok()?;
            let Channel::Guild(guild_channel) = channel else {
                return None;
            };
            let parent = guild_channel.parent_id?;
            if let Some(rule) = self.config.direct_rule(parent) {
                lock(&self.channel_rules).insert(parent.get(), Some(rule));
                return Some(rule);
            }
            current = parent;
        }
        None
    }
}

pub(crate) async fn create_client(rt: Arc<Runtime>) -> serenity::Result<Client> {
    let intents =
        GatewayIntents::GUILDS | GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT;
    Client::builder(rt.config.discord_token.as_str(), intents)
        .event_handler(Handler { rt })
        .await
}

struct Handler {
    rt: Arc<Runtime>,
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: SerenityContext, ready: Ready) {
        self.rt.set_ready_http(ctx.http.clone());
        self.rt
            .bot_user_id
            .store(ready.user.id.get(), Ordering::SeqCst);
        let guild = ready.guilds.first().map(|guild| guild.id);
        *lock(&self.rt.guild_id) = guild;
        self.rt.connected_at.store(now_unix(), Ordering::SeqCst);
        self.rt.ready_notify.notify_one();
        let mut registered = 0usize;
        for guild in &ready.guilds {
            match ctx
                .http
                .create_guild_command(guild.id, &ping_command())
                .await
            {
                Ok(_) => registered += 1,
                Err(error) => {
                    warn!(event = "ping_command_registration_failed", error = %error)
                }
            }
        }
        info!(event = "ping_command_registered", guilds = registered);
        info!(event = "discord_ready");
    }

    async fn interaction_create(&self, ctx: SerenityContext, interaction: Interaction) {
        let Interaction::Command(command) = interaction else {
            return;
        };
        if command.data.name.as_str() != PING_COMMAND {
            return;
        }
        let http = ctx.http.clone();
        let (ping, host) = tokio::join!(measure_discord(&http), metrics::sample_host());
        let response = CreateInteractionResponse::Message(
            CreateInteractionResponseMessage::new()
                .embed(ping_embed(ping, host))
                .ephemeral(true),
        );
        if let Err(error) = command.create_response(&http, response).await {
            warn!(event = "ping_response_failed", error = %error);
        }
    }

    async fn message(&self, _ctx: SerenityContext, message: Message) {
        if !self.rt.active.load(Ordering::SeqCst) {
            return;
        }
        self.rt.handle_create(message).await;
    }

    async fn message_update(
        &self,
        _ctx: SerenityContext,
        _old: Option<Message>,
        new: Option<Message>,
        event: MessageUpdateEvent,
    ) {
        if !self.rt.active.load(Ordering::SeqCst) {
            return;
        }
        self.rt.handle_update(new, event).await;
    }
}

fn ping_command() -> CreateCommand {
    CreateCommand::new(PING_COMMAND)
        .description("Read the bot's ping, memory, and CPU as three vital signs.")
}

async fn measure_discord(http: &Http) -> Option<Duration> {
    let started = StdInstant::now();
    match http.get_bot_gateway().await {
        Ok(_) => Some(started.elapsed()),
        Err(error) => {
            warn!(event = "ping_probe_failed", error = %error);
            None
        }
    }
}

fn ping_embed(ping: Option<Duration>, host: metrics::HostMetrics) -> CreateEmbed {
    let pulse = match ping {
        Some(duration) => format!("**{}**\nDiscord, round trip.", format_ping(duration)),
        None => "**No answer**\nDiscord did not reply.".to_string(),
    };
    let footprint = match host.resident_bytes {
        Some(bytes) => format!("**{}**\nResident memory.", metrics::format_bytes(bytes)),
        None => "**No reading**\nThe host did not report it.".to_string(),
    };
    let appetite = match host.cpu_percent {
        Some(percent) => format!(
            "**{}** of one core\nOver a {} ms window.",
            metrics::format_percent(percent),
            metrics::CPU_SAMPLE_MILLIS
        ),
        None => "**No sample**\nThe host did not report it.".to_string(),
    };
    CreateEmbed::new()
        .title("A pulse, a footprint, an appetite")
        .description("The bot, read live.")
        .field("Pulse", pulse, true)
        .field("Footprint", footprint, true)
        .field("Appetite", appetite, true)
        .footer(CreateEmbedFooter::new("Sampled on demand."))
}

fn format_ping(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1000 {
        format!("{millis} ms")
    } else {
        format!("{:.2} s", duration.as_secs_f64())
    }
}

pub(crate) fn message_content_intent_error() -> &'static str {
    MESSAGE_CONTENT_INTENT_ERROR
}

fn status_of(error: &serenity::Error) -> Option<u16> {
    match error {
        serenity::Error::Http(HttpError::UnsuccessfulRequest(response)) => {
            Some(response.status_code.as_u16())
        }
        _ => None,
    }
}

fn snowflake_from_unix(seconds: i64) -> u64 {
    let millis = seconds.max(0).saturating_mul(1000);
    let since_discord_epoch = millis.saturating_sub(1_420_070_400_000);
    if since_discord_epoch <= 0 {
        0
    } else {
        (since_discord_epoch as u64) << 22
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{format_ping, ping_embed};
    use crate::metrics::HostMetrics;
    use std::time::Duration;

    #[test]
    fn ping_embed_stays_colorless() {
        let embed = ping_embed(
            Some(Duration::from_millis(42)),
            HostMetrics {
                resident_bytes: Some(64 * 1024 * 1024),
                cpu_percent: Some(0.4),
            },
        );
        let value = serde_json::to_value(embed).expect("serialize ping embed");
        assert!(value.get("color").is_none());
        assert_eq!(value["title"], "A pulse, a footprint, an appetite");
    }

    #[test]
    fn formats_ping_in_seconds_when_needed() {
        assert_eq!(format_ping(Duration::from_millis(42)), "42 ms");
        assert_eq!(format_ping(Duration::from_millis(1500)), "1.50 s");
    }
}
