use crate::github::{Github, PutStateResult};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serenity::builder::{
    CreateAllowedMentions, CreateAutocompleteResponse, CreateCommand, CreateCommandOption,
    CreateEmbed, CreateInteractionResponse, CreateInteractionResponseFollowup,
    CreateInteractionResponseMessage, CreateMessage,
};
use serenity::http::Http;
use serenity::model::application::{
    CommandDataOption, CommandDataOptionValue, CommandInteraction, CommandOptionType,
};
use serenity::model::channel::Message;
use serenity::model::id::{GuildId, UserId};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;
use tracing::warn;

pub(crate) const TARGET_GUILD_ID: u64 = 1579125540697149615;
const LIST_MANAGER_IDS: [u64; 2] = [1242433299020906568, 1509316121549996042];
const SEED_PROTECTED_IDS: [u64; 4] = [
    1004345494337753160,
    1509316121549996042,
    1030421461770453002,
    1242433299020906568,
];

const STATE_VERSION: u32 = 1;
const STATE_RETRIES: usize = 5;
const MAX_HOURS: i64 = 8760;
const WARNING_TTL_SECS: u64 = 10;
const WARNING_COLOR: u32 = 0xED4245;
const WARNING_TITLE: &str = "Ping blocked";
const WARNING_DESCRIPTION: &str =
    "Pinging admins and key staff members is not allowed. Your message was deleted.";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct BotState {
    version: u32,
    protected_users: BTreeMap<UserId, ProtectionEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ProtectionEntry {
    enabled: bool,
    disabled_until: Option<i64>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Mutation<T> {
    Save(T),
    NoChange(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UpdateOutcome<T> {
    Updated(T),
    Unchanged(String),
}

impl ProtectionEntry {
    fn enabled() -> Self {
        Self {
            enabled: true,
            disabled_until: None,
        }
    }

    fn is_active(&self, now: i64) -> bool {
        if self.enabled {
            true
        } else {
            self.disabled_until.is_some_and(|until| now >= until)
        }
    }

    fn needs_expiry(&self, now: i64) -> bool {
        if self.enabled {
            self.disabled_until.is_some()
        } else {
            self.disabled_until.is_some_and(|until| now >= until)
        }
    }

    fn status_label(&self, now: i64) -> String {
        if self.is_active(now) {
            "Active".to_string()
        } else if let Some(until) = self.disabled_until {
            format!("Disabled until <t:{until}:f> (<t:{until}:R>)")
        } else {
            "Disabled (permanent)".to_string()
        }
    }
}

impl BotState {
    pub(crate) fn seeded() -> Self {
        let protected_users = SEED_PROTECTED_IDS
            .iter()
            .map(|id| (UserId::new(*id), ProtectionEntry::enabled()))
            .collect();
        Self {
            version: STATE_VERSION,
            protected_users,
        }
    }

    pub(crate) fn from_json(body: &str) -> Result<Self> {
        let state: Self = serde_json::from_str(body).context("parse anti-ping state")?;
        if state.version != STATE_VERSION {
            bail!("unsupported anti-ping state version {}", state.version);
        }
        Ok(state)
    }

    pub(crate) fn to_json(&self) -> Result<String> {
        serde_json::to_string(self).context("serialize anti-ping state")
    }

    pub(crate) fn protected_count(&self) -> usize {
        self.protected_users.len()
    }

    pub(crate) fn is_exempt(&self, user_id: UserId) -> bool {
        self.protected_users.contains_key(&user_id)
    }

    pub(crate) fn is_active(&self, user_id: UserId, now: i64) -> bool {
        self.protected_users
            .get(&user_id)
            .is_some_and(|entry| entry.is_active(now))
    }

    pub(crate) fn mentions_active_protected<I>(&self, mention_ids: I, now: i64) -> bool
    where
        I: IntoIterator<Item = UserId>,
    {
        mention_ids
            .into_iter()
            .any(|user_id| self.is_active(user_id, now))
    }

    pub(crate) fn needs_expiry(&self, now: i64) -> bool {
        self.protected_users
            .values()
            .any(|entry| entry.needs_expiry(now))
    }

    pub(crate) fn expire(&mut self, now: i64) -> usize {
        let mut changed = 0;
        for entry in self.protected_users.values_mut() {
            if entry.enabled {
                if entry.disabled_until.take().is_some() {
                    changed += 1;
                }
            } else if entry.disabled_until.is_some_and(|until| now >= until) {
                entry.enabled = true;
                entry.disabled_until = None;
                changed += 1;
            }
        }
        changed
    }

    pub(crate) fn add_protected(&mut self, user_id: UserId) -> Mutation<String> {
        if self.protected_users.contains_key(&user_id) {
            return Mutation::NoChange(format!("`{user_id}` is already on the protected list."));
        }
        self.protected_users
            .insert(user_id, ProtectionEntry::enabled());
        Mutation::Save(format!("Added `{user_id}` to the protected list."))
    }

    pub(crate) fn remove_protected(&mut self, user_id: UserId) -> Mutation<String> {
        if self.protected_users.remove(&user_id).is_some() {
            Mutation::Save(format!("Removed `{user_id}` from the protected list."))
        } else {
            Mutation::NoChange(format!("`{user_id}` is not on the protected list."))
        }
    }

    pub(crate) fn enable_protected(&mut self, user_id: UserId) -> Mutation<String> {
        let Some(entry) = self.protected_users.get_mut(&user_id) else {
            return Mutation::NoChange(format!(
                "`{user_id}` is not on the protected list. Add them first."
            ));
        };
        if entry.enabled && entry.disabled_until.is_none() {
            return Mutation::NoChange(format!("Protection for `{user_id}` is already enabled."));
        }
        entry.enabled = true;
        entry.disabled_until = None;
        Mutation::Save(format!("Protection enabled for `{user_id}`."))
    }

    pub(crate) fn disable_protected(
        &mut self,
        user_id: UserId,
        now: i64,
        hours: Option<i64>,
    ) -> Mutation<String> {
        let Some(entry) = self.protected_users.get_mut(&user_id) else {
            return Mutation::NoChange(format!(
                "`{user_id}` is not on the protected list. Add them first."
            ));
        };
        match hours {
            Some(hours) => {
                let until = now.saturating_add(hours.saturating_mul(3600));
                entry.enabled = false;
                entry.disabled_until = Some(until);
                let unit = if hours == 1 { "hour" } else { "hours" };
                Mutation::Save(format!(
                    "Protection for `{user_id}` disabled for {hours} {unit}; re-enables <t:{until}:f>."
                ))
            }
            None => {
                if !entry.enabled && entry.disabled_until.is_none() {
                    return Mutation::NoChange(format!(
                        "Protection for `{user_id}` is already disabled permanently."
                    ));
                }
                entry.enabled = false;
                entry.disabled_until = None;
                Mutation::Save(format!(
                    "Protection for `{user_id}` disabled permanently. Use `/antiping enable` to restore it."
                ))
            }
        }
    }
}

pub(crate) struct StateStore {
    state: RwLock<BotState>,
    mutation: Mutex<()>,
}

impl Default for StateStore {
    fn default() -> Self {
        Self::new()
    }
}

impl StateStore {
    pub(crate) fn new() -> Self {
        Self {
            state: RwLock::new(BotState::seeded()),
            mutation: Mutex::new(()),
        }
    }

    fn snapshot(&self) -> BotState {
        self.state
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn set_local(&self, state: BotState) {
        *self
            .state
            .write()
            .unwrap_or_else(|error| error.into_inner()) = state;
    }

    pub(crate) fn is_exempt(&self, user_id: UserId) -> bool {
        self.state
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .is_exempt(user_id)
    }

    pub(crate) fn mentions_active_protected<I>(&self, mention_ids: I, now: i64) -> bool
    where
        I: IntoIterator<Item = UserId>,
    {
        self.state
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .mentions_active_protected(mention_ids, now)
    }

    pub(crate) fn status_messages(&self, now: i64) -> Vec<String> {
        status_messages(&self.snapshot(), now)
    }

    pub(crate) async fn load(&self, github: &Github) -> Result<usize> {
        let _guard = self.mutation.lock().await;
        let seed = BotState::seeded();
        for attempt in 0..STATE_RETRIES {
            let (state, sha) = read_remote_or_init(github, &seed).await?;
            if sha.is_some() {
                let count = state.protected_count();
                self.set_local(state);
                return Ok(count);
            }
            let body = state.to_json()?;
            match github.write_bot_state(&body, None).await? {
                PutStateResult::Updated => {
                    let count = state.protected_count();
                    self.set_local(state);
                    return Ok(count);
                }
                PutStateResult::Conflict => sleep_backoff(attempt).await,
            }
        }
        bail!("initializing anti-ping state conflicted repeatedly")
    }

    pub(crate) async fn update<T, F>(
        &self,
        github: &Github,
        mut apply: F,
    ) -> Result<UpdateOutcome<T>>
    where
        F: FnMut(&mut BotState) -> Mutation<T>,
    {
        let _guard = self.mutation.lock().await;
        let fallback = self.snapshot();
        for attempt in 0..STATE_RETRIES {
            let (mut state, sha) = read_remote_or_init(github, &fallback).await?;
            match apply(&mut state) {
                Mutation::NoChange(message) => {
                    self.set_local(state);
                    return Ok(UpdateOutcome::Unchanged(message));
                }
                Mutation::Save(value) => {
                    let body = state.to_json()?;
                    match github.write_bot_state(&body, sha.as_deref()).await? {
                        PutStateResult::Updated => {
                            self.set_local(state);
                            return Ok(UpdateOutcome::Updated(value));
                        }
                        PutStateResult::Conflict => sleep_backoff(attempt).await,
                    }
                }
            }
        }
        bail!("updating anti-ping state conflicted repeatedly")
    }

    pub(crate) async fn expire(&self, github: &Github) -> Result<usize> {
        let now = now_unix();
        let needs_expiry = self
            .state
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .needs_expiry(now);
        if !needs_expiry {
            return Ok(0);
        }
        let outcome = self
            .update(github, |state| {
                let count = state.expire(now);
                if count == 0 {
                    Mutation::NoChange(String::new())
                } else {
                    Mutation::Save(count)
                }
            })
            .await?;
        match outcome {
            UpdateOutcome::Updated(count) => Ok(count),
            UpdateOutcome::Unchanged(_) => Ok(0),
        }
    }

    pub(crate) async fn flush(&self, github: &Github) -> Result<()> {
        let _guard = self.mutation.lock().await;
        let snapshot = self.snapshot();
        for attempt in 0..STATE_RETRIES {
            let (remote, sha) = read_remote_or_init(github, &snapshot).await?;
            if remote == snapshot && sha.is_some() {
                return Ok(());
            }
            let body = snapshot.to_json()?;
            match github.write_bot_state(&body, sha.as_deref()).await? {
                PutStateResult::Updated => return Ok(()),
                PutStateResult::Conflict => sleep_backoff(attempt).await,
            }
        }
        bail!("flushing anti-ping state conflicted repeatedly")
    }
}

async fn read_remote_or_init(
    github: &Github,
    fallback: &BotState,
) -> Result<(BotState, Option<String>)> {
    if let Some(file) = github.read_bot_state().await? {
        let state = BotState::from_json(&file.content)?;
        return Ok((state, Some(file.sha)));
    }
    let body = fallback.to_json()?;
    github.ensure_bot_state_branch(&body).await?;
    if let Some(file) = github.read_bot_state().await? {
        let state = BotState::from_json(&file.content)?;
        return Ok((state, Some(file.sha)));
    }
    Ok((fallback.clone(), None))
}

async fn sleep_backoff(attempt: usize) {
    let millis = 100u64.saturating_mul(1u64 << attempt.min(4));
    tokio::time::sleep(Duration::from_millis(millis)).await;
}

pub(crate) fn command_definitions() -> Vec<CreateCommand> {
    let status = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "status",
        "Show ping protection status",
    );
    let add = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "add",
        "Add a user to the protected list",
    )
    .add_sub_option(
        CreateCommandOption::new(CommandOptionType::User, "user", "User to protect").required(true),
    );
    let remove = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "remove",
        "Remove a user from the protected list",
    )
    .add_sub_option(
        CreateCommandOption::new(CommandOptionType::User, "user", "User to unprotect")
            .required(true),
    );
    let enable = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "enable",
        "Enable ping protection for a user",
    )
    .add_sub_option(
        CreateCommandOption::new(CommandOptionType::User, "user", "User to update").required(true),
    );
    let disable = CreateCommandOption::new(
        CommandOptionType::SubCommand,
        "disable",
        "Disable ping protection for a user",
    )
    .add_sub_option(
        CreateCommandOption::new(CommandOptionType::User, "user", "User to update").required(true),
    )
    .add_sub_option(
        CreateCommandOption::new(
            CommandOptionType::Integer,
            "hours",
            "Temporarily disable protection for this many hours",
        )
        .required(false)
        .set_autocomplete(true)
        .min_int_value(1)
        .max_int_value(MAX_HOURS as u64),
    )
    .add_sub_option(
        CreateCommandOption::new(
            CommandOptionType::Boolean,
            "forever",
            "Disable protection until manually enabled",
        )
        .required(false),
    );

    vec![CreateCommand::new("antiping")
        .description("Manage anti-ping protection")
        .add_option(status)
        .add_option(add)
        .add_option(remove)
        .add_option(enable)
        .add_option(disable)]
}

pub(crate) async fn register_commands(http: &Arc<Http>) -> Result<()> {
    GuildId::new(TARGET_GUILD_ID)
        .set_commands(http.as_ref(), command_definitions())
        .await
        .context("register anti-ping commands")?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum ParsedCommand {
    Status,
    Add(UserId),
    Remove(UserId),
    Enable(UserId),
    Disable {
        user_id: UserId,
        duration: DisableDuration,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum DisableDuration {
    Permanent,
    Hours(i64),
}

fn parse_command(interaction: &CommandInteraction) -> Result<ParsedCommand, String> {
    let Some(first) = interaction.data.options.first() else {
        return Err("Unknown subcommand.".to_string());
    };
    let CommandDataOptionValue::SubCommand(options) = &first.value else {
        return Err("Unknown subcommand.".to_string());
    };
    match first.name.as_str() {
        "status" => Ok(ParsedCommand::Status),
        "add" => option_user(options)
            .map(ParsedCommand::Add)
            .ok_or_else(|| "Missing target user.".to_string()),
        "remove" => option_user(options)
            .map(ParsedCommand::Remove)
            .ok_or_else(|| "Missing target user.".to_string()),
        "enable" => option_user(options)
            .map(ParsedCommand::Enable)
            .ok_or_else(|| "Missing target user.".to_string()),
        "disable" => {
            let user_id = option_user(options).ok_or_else(|| "Missing target user.".to_string())?;
            let hours = option_integer(options, "hours");
            let forever = option_boolean(options, "forever");
            let duration = parse_disable_duration(hours, forever)?;
            Ok(ParsedCommand::Disable { user_id, duration })
        }
        _ => Err("Unknown subcommand.".to_string()),
    }
}

fn option_user(options: &[CommandDataOption]) -> Option<UserId> {
    options.iter().find_map(|option| {
        if option.name != "user" {
            return None;
        }
        match &option.value {
            CommandDataOptionValue::User(user_id) => Some(*user_id),
            _ => None,
        }
    })
}

fn option_integer(options: &[CommandDataOption], name: &str) -> Option<i64> {
    options.iter().find_map(|option| {
        if option.name != name {
            return None;
        }
        match &option.value {
            CommandDataOptionValue::Integer(value) => Some(*value),
            _ => None,
        }
    })
}

fn option_boolean(options: &[CommandDataOption], name: &str) -> Option<bool> {
    options.iter().find_map(|option| {
        if option.name != name {
            return None;
        }
        match &option.value {
            CommandDataOptionValue::Boolean(value) => Some(*value),
            _ => None,
        }
    })
}

fn parse_disable_duration(
    hours: Option<i64>,
    forever: Option<bool>,
) -> Result<DisableDuration, String> {
    if hours.is_some() && forever.is_some() {
        return Err("Provide either `hours` or `forever`, not both.".to_string());
    }
    if let Some(hours) = hours {
        if !(1..=MAX_HOURS).contains(&hours) {
            return Err(format!("`hours` must be between 1 and {MAX_HOURS}."));
        }
        return Ok(DisableDuration::Hours(hours));
    }
    match forever {
        Some(true) | None => Ok(DisableDuration::Permanent),
        Some(false) => {
            Err("Set `hours` for a timed disable, or set `forever` to true.".to_string())
        }
    }
}

fn is_list_manager(user_id: UserId) -> bool {
    LIST_MANAGER_IDS.contains(&user_id.get())
}

pub(crate) async fn handle_command(
    http: Arc<Http>,
    store: &StateStore,
    github: &Github,
    interaction: &CommandInteraction,
) {
    if interaction.guild_id != Some(GuildId::new(TARGET_GUILD_ID)) {
        return;
    }
    if interaction.data.name != "antiping" {
        return;
    }
    let parsed = match parse_command(interaction) {
        Ok(parsed) => parsed,
        Err(message) => {
            send_ephemeral(&http, interaction, message).await;
            return;
        }
    };

    if !matches!(&parsed, ParsedCommand::Status) && !is_list_manager(interaction.user.id) {
        send_ephemeral(
            &http,
            interaction,
            "Only the designated list managers can use this command.".to_string(),
        )
        .await;
        return;
    }

    if let Err(error) = interaction.defer_ephemeral(&http).await {
        warn!(event = "antiping_defer_failed", error = %error);
        return;
    }

    match parsed {
        ParsedCommand::Status => {
            let messages = store.status_messages(now_unix());
            for message in messages {
                if let Err(error) = send_followup(&http, interaction, message).await {
                    warn!(event = "antiping_status_reply_failed", error = %error);
                    break;
                }
            }
        }
        ParsedCommand::Add(user_id) => {
            finish_update(
                &http,
                interaction,
                store
                    .update(github, |state| state.add_protected(user_id))
                    .await,
            )
            .await;
        }
        ParsedCommand::Remove(user_id) => {
            finish_update(
                &http,
                interaction,
                store
                    .update(github, |state| state.remove_protected(user_id))
                    .await,
            )
            .await;
        }
        ParsedCommand::Enable(user_id) => {
            finish_update(
                &http,
                interaction,
                store
                    .update(github, |state| state.enable_protected(user_id))
                    .await,
            )
            .await;
        }
        ParsedCommand::Disable { user_id, duration } => {
            let hours = match duration {
                DisableDuration::Permanent => None,
                DisableDuration::Hours(hours) => Some(hours),
            };
            let now = now_unix();
            finish_update(
                &http,
                interaction,
                store
                    .update(github, |state| state.disable_protected(user_id, now, hours))
                    .await,
            )
            .await;
        }
    }
}

async fn finish_update(
    http: &Arc<Http>,
    interaction: &CommandInteraction,
    result: Result<UpdateOutcome<String>>,
) {
    let message = match result {
        Ok(UpdateOutcome::Updated(message)) | Ok(UpdateOutcome::Unchanged(message)) => message,
        Err(error) => {
            warn!(event = "antiping_state_update_failed", error = %error);
            "Failed to update anti-ping state. Please try again.".to_string()
        }
    };
    if let Err(error) = send_followup(http, interaction, message).await {
        warn!(event = "antiping_command_reply_failed", error = %error);
    }
}

async fn send_ephemeral(http: &Arc<Http>, interaction: &CommandInteraction, content: String) {
    let response = CreateInteractionResponse::Message(
        CreateInteractionResponseMessage::new()
            .content(content)
            .ephemeral(true)
            .allowed_mentions(no_mentions()),
    );
    if let Err(error) = interaction.create_response(http, response).await {
        warn!(event = "antiping_command_reply_failed", error = %error);
    }
}

async fn send_followup(
    http: &Arc<Http>,
    interaction: &CommandInteraction,
    content: String,
) -> serenity::Result<()> {
    let followup = CreateInteractionResponseFollowup::new()
        .content(content)
        .ephemeral(true)
        .allowed_mentions(no_mentions());
    interaction.create_followup(http, followup).await?;
    Ok(())
}

pub(crate) async fn handle_autocomplete(http: Arc<Http>, interaction: &CommandInteraction) {
    if interaction.guild_id != Some(GuildId::new(TARGET_GUILD_ID)) {
        return;
    }
    if interaction.data.name != "antiping" {
        return;
    }
    let mut response = CreateAutocompleteResponse::new();
    if let Some(focused) = interaction.data.autocomplete() {
        if focused.name == "hours" {
            for hours in autocomplete_hours(focused.value) {
                response = response.add_int_choice(hours_label(hours), hours);
            }
        }
    }
    if let Err(error) = interaction
        .create_response(
            http.as_ref(),
            CreateInteractionResponse::Autocomplete(response),
        )
        .await
    {
        warn!(event = "antiping_autocomplete_failed", error = %error);
    }
}

fn autocomplete_hours(input: &str) -> Vec<i64> {
    let raw = input.trim();
    let mut values = Vec::new();
    if let Some(parsed) = raw
        .parse::<i64>()
        .ok()
        .filter(|hours| (1..=MAX_HOURS).contains(hours))
    {
        values.push(parsed);
    }
    for preset in [1i64, 3, 6, 12, 24] {
        if !values.contains(&preset) && (raw.is_empty() || preset.to_string().starts_with(raw)) {
            values.push(preset);
        }
    }
    values.truncate(25);
    values
}

fn hours_label(hours: i64) -> String {
    if hours == 1 {
        "1 hour".to_string()
    } else {
        format!("{hours} hours")
    }
}

pub(crate) async fn handle_message(http: Arc<Http>, store: &StateStore, message: &Message) {
    if message.guild_id != Some(GuildId::new(TARGET_GUILD_ID)) {
        return;
    }
    if message.author.bot || message.webhook_id.is_some() {
        return;
    }
    if store.is_exempt(message.author.id) {
        return;
    }
    let mentions = message.mentions.iter().map(|user| user.id);
    if !store.mentions_active_protected(mentions, now_unix()) {
        return;
    }

    if let Err(error) = message
        .channel_id
        .delete_message(http.as_ref(), message.id)
        .await
    {
        warn!(event = "antiping_message_delete_failed", error = %error);
        return;
    }

    let warning = CreateMessage::new()
        .embed(warning_embed())
        .allowed_mentions(no_mentions());
    match message
        .channel_id
        .send_message(http.as_ref(), warning)
        .await
    {
        Ok(warning) => {
            let http = http.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(WARNING_TTL_SECS)).await;
                if let Err(error) = warning
                    .channel_id
                    .delete_message(http.as_ref(), warning.id)
                    .await
                {
                    warn!(event = "antiping_warning_delete_failed", error = %error);
                }
            });
        }
        Err(error) => warn!(event = "antiping_warning_send_failed", error = %error),
    }
}

fn warning_embed() -> CreateEmbed {
    CreateEmbed::new()
        .color(WARNING_COLOR)
        .title(WARNING_TITLE)
        .description(WARNING_DESCRIPTION)
}

fn no_mentions() -> CreateAllowedMentions {
    CreateAllowedMentions::new()
        .all_users(false)
        .all_roles(false)
        .everyone(false)
}

fn status_messages(state: &BotState, now: i64) -> Vec<String> {
    if state.protected_users.is_empty() {
        return vec!["No users are on the protected list.".to_string()];
    }
    let header = format!("Ping protection — {} user(s):", state.protected_users.len());
    let mut chunks = Vec::new();
    let mut current = header;
    for (user_id, entry) in &state.protected_users {
        let line = format!("• `{user_id}` — {}", entry.status_label(now));
        if current.chars().count() + 1 + line.chars().count() > 1900 {
            chunks.push(current);
            current = "Ping protection (continued):".to_string();
        }
        current.push('\n');
        current.push_str(&line);
    }
    chunks.push(current);
    chunks
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded_id(index: usize) -> UserId {
        UserId::new(SEED_PROTECTED_IDS[index])
    }

    #[test]
    fn seeded_state_matches_schema() {
        let state = BotState::seeded();
        assert_eq!(state.protected_count(), 4);
        let value: serde_json::Value = serde_json::from_str(&state.to_json().unwrap()).unwrap();
        assert_eq!(value["version"], 1);
        for id in SEED_PROTECTED_IDS {
            let entry = &value["protected_users"][id.to_string()];
            assert_eq!(entry["enabled"], true);
            assert!(entry["disabled_until"].is_null());
        }
        let parsed = BotState::from_json(&state.to_json().unwrap()).unwrap();
        assert_eq!(parsed, state);
    }

    #[test]
    fn rejects_unsupported_state_version() {
        let body = r#"{"version":2,"protected_users":{}}"#;
        assert!(BotState::from_json(body).is_err());
    }

    #[test]
    fn disabled_users_remain_exempt() {
        let mut state = BotState::seeded();
        let id = seeded_id(0);
        let _ = state.disable_protected(id, 1000, None);
        assert!(state.is_exempt(id));
        assert!(!state.is_active(id, 1000));
        assert!(!state.mentions_active_protected([id], 1000));
    }

    #[test]
    fn timed_disable_expires_and_reactivates() {
        let mut state = BotState::seeded();
        let id = seeded_id(1);
        let now = 10_000;
        match state.disable_protected(id, now, Some(3)) {
            Mutation::Save(message) => assert!(message.contains("3 hours")),
            Mutation::NoChange(_) => panic!("expected timed disable"),
        }
        assert!(!state.is_active(id, now));
        assert!(!state.is_active(id, now + 10_799));
        assert!(state.is_active(id, now + 10_800));
        assert_eq!(state.expire(now + 10_799), 0);
        assert_eq!(state.expire(now + 10_800), 1);
        assert!(state.is_active(id, now + 10_800));
        assert!(!state.needs_expiry(now + 10_800));
    }

    #[test]
    fn enable_restores_permanent_disable() {
        let mut state = BotState::seeded();
        let id = seeded_id(2);
        let _ = state.disable_protected(id, 1000, None);
        assert!(!state.is_active(id, 1000));
        match state.enable_protected(id) {
            Mutation::Save(_) => {}
            Mutation::NoChange(_) => panic!("expected enable to save"),
        }
        assert!(state.is_active(id, 1000));
    }

    #[test]
    fn add_and_remove_manage_roster() {
        let mut state = BotState::seeded();
        let id = UserId::new(999);
        assert!(matches!(state.add_protected(id), Mutation::Save(_)));
        assert!(state.is_exempt(id));
        assert!(matches!(state.add_protected(id), Mutation::NoChange(_)));
        assert!(matches!(state.remove_protected(id), Mutation::Save(_)));
        assert!(!state.is_exempt(id));
        assert!(matches!(state.remove_protected(id), Mutation::NoChange(_)));
    }

    #[test]
    fn disable_duration_parsing_rejects_conflicts() {
        assert_eq!(
            parse_disable_duration(Some(3), None),
            Ok(DisableDuration::Hours(3))
        );
        assert_eq!(
            parse_disable_duration(None, None),
            Ok(DisableDuration::Permanent)
        );
        assert_eq!(
            parse_disable_duration(None, Some(true)),
            Ok(DisableDuration::Permanent)
        );
        assert!(parse_disable_duration(Some(3), Some(true)).is_err());
        assert!(parse_disable_duration(Some(3), Some(false)).is_err());
        assert!(parse_disable_duration(None, Some(false)).is_err());
        assert!(parse_disable_duration(Some(0), None).is_err());
        assert!(parse_disable_duration(Some(MAX_HOURS + 1), None).is_err());
    }

    #[test]
    fn autocomplete_filters_presets_and_custom_values() {
        assert_eq!(autocomplete_hours(""), vec![1, 3, 6, 12, 24]);
        assert_eq!(autocomplete_hours("12"), vec![12]);
        assert_eq!(autocomplete_hours("48"), vec![48]);
        assert_eq!(autocomplete_hours("2"), vec![2, 24]);
        assert!(autocomplete_hours("0").is_empty());
        assert!(autocomplete_hours("9000").is_empty());
        assert!(autocomplete_hours("abc").is_empty());
    }

    #[test]
    fn status_chunks_stay_under_discord_limit() {
        let mut state = BotState::seeded();
        for offset in 1..=150u64 {
            state
                .protected_users
                .insert(UserId::new(9_000_000 + offset), ProtectionEntry::enabled());
        }
        let now = 1_000_000;
        let chunks = status_messages(&state, now);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 2000);
        }
        let combined = chunks.join("\n");
        for offset in 1..=150u64 {
            assert!(combined.contains(&(9_000_000 + offset).to_string()));
        }
    }
}
