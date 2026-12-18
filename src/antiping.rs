use crate::github::{Github, PutStateResult};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serenity::builder::{
    CreateAllowedMentions, CreateAutocompleteResponse, CreateCommand, CreateCommandOption,
    CreateEmbed, CreateEmbedAuthor, CreateEmbedFooter, CreateInteractionResponse,
    CreateInteractionResponseFollowup, CreateInteractionResponseMessage, CreateMessage, EditMember,
};
use serenity::http::Http;
use serenity::model::application::{
    CommandDataOption, CommandDataOptionValue, CommandInteraction, CommandOptionType,
};
use serenity::model::channel::Message;
use serenity::model::id::{ChannelId, GuildId, UserId};
use serenity::model::user::User;
use serenity::model::Timestamp;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};
use tracing::warn;

pub(crate) const TARGET_GUILD_ID: u64 = 1579125540697149615;
const LOG_CHANNEL_ID: u64 = 1582586619280494632;
const LIST_MANAGER_IDS: [u64; 2] = [1242433299020906568, 1509316121549996042];
const SEED_PROTECTED_IDS: [u64; 4] = [
    1004345494337753160,
    1509316121549996042,
    1030421461770453002,
    1242433299020906568,
];

const STATE_VERSION: u32 = 2;
const STATE_RETRIES: usize = 5;
const MAX_HOURS: i64 = 8760;
const HISTORY_WINDOW_SECS: i64 = 3_600;
const FIRST_TIMEOUT_SECS: i64 = 60;
const ESCALATED_TIMEOUT_SECS: i64 = 3_600;
const MAX_EMBED_FIELD_CHARS: usize = 1_000;
const WARNING_TTL_SECS: u64 = 10;
const WARNING_COLOR: u32 = 0xED4245;
const WARNING_TITLE: &str = "Ping blocked";
const WARNING_DESCRIPTION: &str =
    "Pinging admins and key staff members is not allowed. Your message was deleted.";
const COLOR_OFFENSE: u32 = 0xFAA61A;
const COLOR_ESCALATED: u32 = 0xED4245;
const COLOR_RESTORED: u32 = 0x57F287;
const LOG_AUTHOR_GUARD: &str = "ANTI-PING / MESSAGE GUARD";
const LOG_AUTHOR_MANAGEMENT: &str = "ANTI-PING / MANAGEMENT";
const LOG_AUTHOR_SYSTEM: &str = "ANTI-PING / AUTOMATION";
const LOG_FOOTER: &str = "Anti-Ping • action log";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct BotState {
    version: u32,
    protected_users: BTreeMap<UserId, ProtectionEntry>,
    #[serde(default)]
    violations: BTreeMap<UserId, ViolationEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ProtectionEntry {
    enabled: bool,
    disabled_until: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct ViolationEntry {
    offense_level: u8,
    last_violation_at: i64,
    timeout_expires_at: i64,
    history_resets_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ViolationReset {
    pub(crate) user_id: UserId,
    pub(crate) offense_level: u8,
    pub(crate) last_violation_at: i64,
    pub(crate) history_resets_at: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OffenseRecord {
    pub(crate) level: u8,
    pub(crate) timeout_secs: i64,
    pub(crate) timeout_expires_at: i64,
    pub(crate) reset: Option<ViolationReset>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct MaintenanceOutcome {
    pub(crate) protections_restored: Vec<UserId>,
    pub(crate) violations_reset: Vec<ViolationReset>,
    pub(crate) normalized: usize,
}

impl MaintenanceOutcome {
    fn is_empty(&self) -> bool {
        self.protections_restored.is_empty()
            && self.violations_reset.is_empty()
            && self.normalized == 0
    }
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
            violations: BTreeMap::new(),
        }
    }

    pub(crate) fn from_json(body: &str) -> Result<Self> {
        let mut value: serde_json::Value =
            serde_json::from_str(body).context("parse anti-ping state")?;
        let object = value
            .as_object_mut()
            .context("anti-ping state must be a JSON object")?;
        let version = object
            .get("version")
            .and_then(serde_json::Value::as_u64)
            .context("anti-ping state version must be an unsigned integer")?;
        match version {
            1 => {
                object.insert(
                    "version".to_string(),
                    serde_json::Value::from(STATE_VERSION),
                );
                object.insert(
                    "violations".to_string(),
                    serde_json::Value::Object(Default::default()),
                );
            }
            value if value == u64::from(STATE_VERSION) => {}
            _ => bail!("unsupported anti-ping state version {version}"),
        }
        let mut state: Self = serde_json::from_value(value).context("parse anti-ping state")?;
        state.clamp_history_windows();
        Ok(state)
    }

    fn clamp_history_windows(&mut self) {
        for entry in self.violations.values_mut() {
            let max_reset = entry.last_violation_at.saturating_add(HISTORY_WINDOW_SECS);
            entry.history_resets_at = entry.history_resets_at.min(max_reset);
        }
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

    fn needs_maintenance(&self, now: i64) -> bool {
        self.protected_users
            .values()
            .any(|entry| entry.needs_expiry(now))
            || self
                .violations
                .values()
                .any(|entry| now >= entry.history_resets_at)
    }

    fn maintain(&mut self, now: i64) -> MaintenanceOutcome {
        let mut outcome = MaintenanceOutcome::default();
        for (user_id, entry) in &mut self.protected_users {
            if entry.enabled {
                if entry.disabled_until.take().is_some() {
                    outcome.normalized += 1;
                }
            } else if entry.disabled_until.is_some_and(|until| now >= until) {
                entry.enabled = true;
                entry.disabled_until = None;
                outcome.protections_restored.push(*user_id);
            }
        }

        let expired: Vec<UserId> = self
            .violations
            .iter()
            .filter(|(_, entry)| now >= entry.history_resets_at)
            .map(|(user_id, _)| *user_id)
            .collect();
        for user_id in expired {
            if let Some(entry) = self.violations.remove(&user_id) {
                outcome.violations_reset.push(ViolationReset {
                    user_id,
                    offense_level: entry.offense_level,
                    last_violation_at: entry.last_violation_at,
                    history_resets_at: entry.history_resets_at,
                });
            }
        }
        outcome
    }

    pub(crate) fn record_violation(
        &mut self,
        user_id: UserId,
        now: i64,
    ) -> Mutation<OffenseRecord> {
        let stale = self
            .violations
            .get(&user_id)
            .filter(|entry| now >= entry.history_resets_at)
            .cloned();
        if stale.is_some() {
            self.violations.remove(&user_id);
        }

        let level = if self.violations.contains_key(&user_id) {
            2
        } else {
            1
        };
        let timeout_secs = if level == 1 {
            FIRST_TIMEOUT_SECS
        } else {
            ESCALATED_TIMEOUT_SECS
        };
        let timeout_expires_at = now.saturating_add(timeout_secs);
        let history_resets_at = now.saturating_add(HISTORY_WINDOW_SECS);
        self.violations.insert(
            user_id,
            ViolationEntry {
                offense_level: level,
                last_violation_at: now,
                timeout_expires_at,
                history_resets_at,
            },
        );

        Mutation::Save(OffenseRecord {
            level,
            timeout_secs,
            timeout_expires_at,
            reset: stale.map(|entry| ViolationReset {
                user_id,
                offense_level: entry.offense_level,
                last_violation_at: entry.last_violation_at,
                history_resets_at: entry.history_resets_at,
            }),
        })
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
    guard_action: Mutex<()>,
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
            guard_action: Mutex::new(()),
        }
    }

    pub(crate) async fn lock_guard_action(&self) -> MutexGuard<'_, ()> {
        self.guard_action.lock().await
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

    pub(crate) fn is_active(&self, user_id: UserId, now: i64) -> bool {
        self.state
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .is_active(user_id, now)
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
                PutStateResult::Updated { .. } => {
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
                        PutStateResult::Updated { .. } => {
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

    pub(crate) async fn record_violation(
        &self,
        github: &Github,
        user_id: UserId,
        now: i64,
    ) -> Result<OffenseRecord> {
        let outcome = self
            .update(github, |state| state.record_violation(user_id, now))
            .await?;
        match outcome {
            UpdateOutcome::Updated(record) => Ok(record),
            UpdateOutcome::Unchanged(_) => bail!("anti-ping violation update was not persisted"),
        }
    }

    pub(crate) async fn maintain(&self, github: &Github) -> Result<MaintenanceOutcome> {
        let now = now_unix();
        let needs_maintenance = self
            .state
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .needs_maintenance(now);
        if !needs_maintenance {
            return Ok(MaintenanceOutcome::default());
        }
        let outcome = self
            .update(github, |state| {
                let outcome = state.maintain(now);
                if outcome.is_empty() {
                    Mutation::NoChange(String::new())
                } else {
                    Mutation::Save(outcome)
                }
            })
            .await?;
        match outcome {
            UpdateOutcome::Updated(outcome) => Ok(outcome),
            UpdateOutcome::Unchanged(_) => Ok(MaintenanceOutcome::default()),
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
                PutStateResult::Updated { .. } => return Ok(()),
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

#[derive(Clone, Debug, Eq, PartialEq)]
struct ManagementEvent {
    user_id: UserId,
    title: &'static str,
    description: &'static str,
    action: &'static str,
    color: u32,
    expires_at: Option<i64>,
    occurred_at: i64,
}

fn management_event(parsed: &ParsedCommand, now: i64) -> Option<ManagementEvent> {
    match parsed {
        ParsedCommand::Status => None,
        ParsedCommand::Add(user_id) => Some(ManagementEvent {
            user_id: *user_id,
            title: "Protection added",
            description: "Target is protected and exempt from the message guard.",
            action: "Added to protected list",
            color: COLOR_RESTORED,
            expires_at: None,
            occurred_at: now,
        }),
        ParsedCommand::Remove(user_id) => Some(ManagementEvent {
            user_id: *user_id,
            title: "Protection removed",
            description: "Target is no longer exempt from the message guard.",
            action: "Removed from protected list",
            color: COLOR_ESCALATED,
            expires_at: None,
            occurred_at: now,
        }),
        ParsedCommand::Enable(user_id) => Some(ManagementEvent {
            user_id: *user_id,
            title: "Protection enabled",
            description: "Target can trigger anti-ping protection again.",
            action: "Protection enabled",
            color: COLOR_RESTORED,
            expires_at: None,
            occurred_at: now,
        }),
        ParsedCommand::Disable { user_id, duration } => {
            let expires_at = match duration {
                DisableDuration::Permanent => None,
                DisableDuration::Hours(hours) => {
                    Some(now.saturating_add(hours.saturating_mul(3_600)))
                }
            };
            let (title, description, action) = if expires_at.is_some() {
                (
                    "Protection disabled",
                    "Protection is off until the expiry.",
                    "Protection disabled",
                )
            } else {
                (
                    "Protection disabled permanently",
                    "Protection is off until manually enabled.",
                    "Protection disabled permanently",
                )
            };
            Some(ManagementEvent {
                user_id: *user_id,
                title,
                description,
                action,
                color: COLOR_OFFENSE,
                expires_at,
                occurred_at: now,
            })
        }
    }
}

async fn send_management_log(
    http: &Arc<Http>,
    interaction: &CommandInteraction,
    event: &ManagementEvent,
) {
    let target_avatar = match interaction.data.resolved.users.get(&event.user_id) {
        Some(user) => Some(user.static_face()),
        None => http
            .get_user(event.user_id)
            .await
            .ok()
            .as_ref()
            .map(User::static_face),
    };
    let mut embed = CreateEmbed::new()
        .author(CreateEmbedAuthor::new(LOG_AUTHOR_MANAGEMENT))
        .color(event.color)
        .title(event.title)
        .description(event.description)
        .field("TARGET", user_reference(event.user_id), true)
        .field("ACTOR", user_reference(interaction.user.id), true)
        .field("ACTION", event.action, true)
        .field("EXPIRY", expiry_text(event.expires_at), true)
        .timestamp(timestamp_or_now(event.occurred_at))
        .footer(CreateEmbedFooter::new(LOG_FOOTER));
    if let Some(url) = target_avatar {
        embed = embed.thumbnail(url);
    }
    send_log_embed(http, embed).await;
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

    let now = now_unix();
    let log_event = management_event(&parsed, now);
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
            let changed = finish_update(
                &http,
                interaction,
                store
                    .update(github, |state| state.add_protected(user_id))
                    .await,
            )
            .await;
            if let (true, Some(event)) = (changed, &log_event) {
                send_management_log(&http, interaction, event).await;
            }
        }
        ParsedCommand::Remove(user_id) => {
            let changed = finish_update(
                &http,
                interaction,
                store
                    .update(github, |state| state.remove_protected(user_id))
                    .await,
            )
            .await;
            if let (true, Some(event)) = (changed, &log_event) {
                send_management_log(&http, interaction, event).await;
            }
        }
        ParsedCommand::Enable(user_id) => {
            let changed = finish_update(
                &http,
                interaction,
                store
                    .update(github, |state| state.enable_protected(user_id))
                    .await,
            )
            .await;
            if let (true, Some(event)) = (changed, &log_event) {
                send_management_log(&http, interaction, event).await;
            }
        }
        ParsedCommand::Disable { user_id, duration } => {
            let hours = match duration {
                DisableDuration::Permanent => None,
                DisableDuration::Hours(hours) => Some(hours),
            };
            let changed = finish_update(
                &http,
                interaction,
                store
                    .update(github, |state| state.disable_protected(user_id, now, hours))
                    .await,
            )
            .await;
            if let (true, Some(event)) = (changed, &log_event) {
                send_management_log(&http, interaction, event).await;
            }
        }
    }
}

async fn finish_update(
    http: &Arc<Http>,
    interaction: &CommandInteraction,
    result: Result<UpdateOutcome<String>>,
) -> bool {
    let (message, changed) = match result {
        Ok(UpdateOutcome::Updated(message)) => (message, true),
        Ok(UpdateOutcome::Unchanged(message)) => (message, false),
        Err(error) => {
            warn!(event = "antiping_state_update_failed", error = %error);
            (
                "Failed to update anti-ping state. Please try again.".to_string(),
                false,
            )
        }
    };
    if let Err(error) = send_followup(http, interaction, message).await {
        warn!(event = "antiping_command_reply_failed", error = %error);
    }
    changed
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

pub(crate) async fn handle_message(
    http: Arc<Http>,
    store: &StateStore,
    github: &Github,
    message: &Message,
) {
    if message.guild_id != Some(GuildId::new(TARGET_GUILD_ID)) {
        return;
    }
    if message.author.bot || message.webhook_id.is_some() {
        return;
    }
    if store.is_exempt(message.author.id) {
        return;
    }
    let now = now_unix();
    if !store.mentions_active_protected(message.mentions.iter().map(|user| user.id), now) {
        return;
    }
    let protected: Vec<&User> = message
        .mentions
        .iter()
        .filter(|user| store.is_active(user.id, now))
        .collect();
    if protected.is_empty() {
        return;
    }
    let _guard = store.lock_guard_action().await;

    if let Err(error) = message
        .channel_id
        .delete_message(http.as_ref(), message.id)
        .await
    {
        warn!(event = "antiping_message_delete_failed", error = %error);
        let log = GuardLog {
            offense: None,
            timeout_state: TimeoutState::NotAttempted,
            action: "Deletion failed; no timeout applied".to_string(),
            occurred_at: now,
        };
        send_guard_log(&http, message, &protected, &log).await;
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

    let occurred_at = now_unix();
    let offense = match store
        .record_violation(github, message.author.id, occurred_at)
        .await
    {
        Ok(offense) => offense,
        Err(error) => {
            warn!(event = "antiping_violation_record_failed", error = %error);
            let log = GuardLog {
                offense: None,
                timeout_state: TimeoutState::NotAttempted,
                action: "Message deleted; state update failed".to_string(),
                occurred_at,
            };
            send_guard_log(&http, message, &protected, &log).await;
            return;
        }
    };

    if let Some(reset) = &offense.reset {
        log_violation_reset(&http, reset, Some(&message.author)).await;
    }

    let timeout_state = if apply_timeout(&http, message.author.id, &offense).await {
        TimeoutState::Applied
    } else {
        TimeoutState::Failed
    };
    let action = match timeout_state {
        TimeoutState::Applied => format!(
            "Message deleted + {} timeout",
            timeout_label(offense.timeout_secs)
        ),
        TimeoutState::Failed => "Message deleted; timeout failed".to_string(),
        TimeoutState::NotAttempted => "Message deleted; timeout not applied".to_string(),
    };
    let log = GuardLog {
        offense: Some(&offense),
        timeout_state,
        action,
        occurred_at,
    };
    send_guard_log(&http, message, &protected, &log).await;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TimeoutState {
    Applied,
    Failed,
    NotAttempted,
}

struct GuardLog<'a> {
    offense: Option<&'a OffenseRecord>,
    timeout_state: TimeoutState,
    action: String,
    occurred_at: i64,
}

async fn apply_timeout(http: &Arc<Http>, user_id: UserId, offense: &OffenseRecord) -> bool {
    let expires = match Timestamp::from_unix_timestamp(offense.timeout_expires_at) {
        Ok(expires) => expires,
        Err(error) => {
            warn!(event = "antiping_timeout_timestamp_invalid", error = %error);
            return false;
        }
    };
    let reason = format!(
        "Anti-ping: protected-user mention, offense level {}",
        offense.level
    );
    let builder = EditMember::new()
        .disable_communication_until_datetime(expires)
        .audit_log_reason(&reason);
    match GuildId::new(TARGET_GUILD_ID)
        .edit_member(http.as_ref(), user_id, builder)
        .await
    {
        Ok(_) => true,
        Err(error) => {
            warn!(event = "antiping_timeout_failed", error = %error);
            false
        }
    }
}

async fn send_guard_log(
    http: &Arc<Http>,
    message: &Message,
    protected: &[&User],
    log: &GuardLog<'_>,
) {
    let color = match log.offense {
        Some(offense) if offense.level == 1 => COLOR_OFFENSE,
        Some(_) | None => COLOR_ESCALATED,
    };
    let title = match log.offense {
        Some(offense) if offense.level == 1 => "Ping blocked",
        Some(_) => "Ping blocked: repeated offense",
        None => "Ping blocked: action failed",
    };
    let description = match (log.offense, log.timeout_state) {
        (Some(offense), TimeoutState::Applied) if offense.level == 1 => {
            "Message deleted. 1-minute timeout applied."
        }
        (Some(_), TimeoutState::Applied) => {
            "Repeat offense within 1 hour. Message deleted. 1-hour timeout applied."
        }
        (Some(_), TimeoutState::Failed) => "Message deleted. Timeout failed.",
        (Some(_), TimeoutState::NotAttempted) => "Message deleted. Timeout not applied.",
        (None, _) => "Message guard action failed.",
    };

    let mut embed = CreateEmbed::new()
        .author(CreateEmbedAuthor::new(LOG_AUTHOR_GUARD))
        .color(color)
        .title(title)
        .description(description)
        .thumbnail(message.author.static_face());
    let protected_lines: Vec<String> = protected
        .iter()
        .map(|user| format!("<@{}> `{}`", user.id, user.id))
        .collect();
    embed = add_line_fields(embed, "PROTECTED PINGED", &protected_lines, true);
    embed = embed.field("ACTION", log.action.as_str(), true);
    if let Some(offense) = log.offense {
        embed = embed.field("OFFENSE LEVEL", offense_label(offense.level), true);
    }
    embed = embed.field("CHANNEL", channel_reference(message.channel_id), true);
    let content = if message.content.is_empty() {
        "(empty)"
    } else {
        message.content.as_str()
    };
    embed = add_text_fields(embed, "MESSAGE CONTENT", content, false);
    embed = embed
        .timestamp(timestamp_or_now(log.occurred_at))
        .footer(CreateEmbedFooter::new(LOG_FOOTER));
    send_log_embed(http, embed).await;
}

fn warning_embed() -> CreateEmbed {
    CreateEmbed::new()
        .color(WARNING_COLOR)
        .title(WARNING_TITLE)
        .description(WARNING_DESCRIPTION)
}

pub(crate) async fn log_violation_reset(
    http: &Arc<Http>,
    reset: &ViolationReset,
    user: Option<&User>,
) {
    let avatar = match user {
        Some(user) => Some(user.static_face()),
        None => http
            .get_user(reset.user_id)
            .await
            .ok()
            .as_ref()
            .map(User::static_face),
    };
    let mut embed = CreateEmbed::new()
        .author(CreateEmbedAuthor::new(LOG_AUTHOR_SYSTEM))
        .color(COLOR_RESTORED)
        .title("Violation history reset")
        .description("1 hour passed without a new violation. Offense level cleared.")
        .field("USER", user_reference(reset.user_id), true)
        .field("PREVIOUS LEVEL", offense_label(reset.offense_level), true)
        .field(
            "LAST VIOLATION",
            timestamp_detail(reset.last_violation_at),
            true,
        )
        .field("RESET AT", timestamp_detail(reset.history_resets_at), true)
        .field("ACTION", "Offense history cleared", true)
        .field("SOURCE", "1-hour clean window", true)
        .timestamp(timestamp_or_now(reset.history_resets_at))
        .footer(CreateEmbedFooter::new(LOG_FOOTER));
    if let Some(url) = avatar {
        embed = embed.thumbnail(url);
    }
    send_log_embed(http, embed).await;
}

pub(crate) async fn log_protection_restored(http: &Arc<Http>, user_id: UserId) {
    let avatar = http
        .get_user(user_id)
        .await
        .ok()
        .as_ref()
        .map(User::static_face);
    let now = now_unix();
    let mut embed = CreateEmbed::new()
        .author(CreateEmbedAuthor::new(LOG_AUTHOR_SYSTEM))
        .color(COLOR_RESTORED)
        .title("Protection restored")
        .description("Scheduled disable expired. Target is protected again.")
        .field("USER", user_reference(user_id), true)
        .field("ACTION", "Protection restored", true)
        .field("SOURCE", "Scheduled disable expiry", true)
        .field("OCCURRED", timestamp_detail(now), true)
        .timestamp(timestamp_or_now(now))
        .footer(CreateEmbedFooter::new(LOG_FOOTER));
    if let Some(url) = avatar {
        embed = embed.thumbnail(url);
    }
    send_log_embed(http, embed).await;
}

async fn send_log_embed(http: &Arc<Http>, embed: CreateEmbed) {
    let message = CreateMessage::new()
        .embed(embed)
        .allowed_mentions(no_mentions());
    if let Err(error) = ChannelId::new(LOG_CHANNEL_ID)
        .send_message(http.as_ref(), message)
        .await
    {
        warn!(event = "antiping_log_send_failed", error = %error);
    }
}

fn add_text_fields(mut embed: CreateEmbed, name: &str, value: &str, inline: bool) -> CreateEmbed {
    for (index, chunk) in chunk_text(value, MAX_EMBED_FIELD_CHARS).iter().enumerate() {
        let field_name = if index == 0 {
            name.to_string()
        } else {
            format!("{name} (CONT.)")
        };
        embed = embed.field(field_name, chunk.as_str(), inline);
    }
    embed
}

fn add_line_fields(
    mut embed: CreateEmbed,
    name: &str,
    lines: &[String],
    inline: bool,
) -> CreateEmbed {
    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    for line in lines {
        let line_len = line.chars().count();
        let current_len = current.chars().count();
        if !current.is_empty()
            && current_len.saturating_add(1).saturating_add(line_len) > MAX_EMBED_FIELD_CHARS
        {
            chunks.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
    }
    if !current.is_empty() || chunks.is_empty() {
        chunks.push(current);
    }
    for (index, chunk) in chunks.iter().enumerate() {
        let field_name = if index == 0 {
            name.to_string()
        } else {
            format!("{name} (CONT.)")
        };
        embed = embed.field(field_name, chunk.as_str(), inline);
    }
    embed
}

fn chunk_text(value: &str, max: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_len = 0;
    for character in value.chars() {
        if current_len >= max {
            chunks.push(std::mem::take(&mut current));
            current_len = 0;
        }
        current.push(character);
        current_len += 1;
    }
    if !current.is_empty() || chunks.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn timestamp_detail(unix: i64) -> String {
    format!("<t:{unix}:f> (<t:{unix}:R>)\n`{unix}`")
}

fn timestamp_or_now(unix: i64) -> Timestamp {
    Timestamp::from_unix_timestamp(unix).unwrap_or_else(|_| Timestamp::now())
}

fn expiry_text(expires_at: Option<i64>) -> String {
    match expires_at {
        Some(unix) => timestamp_detail(unix),
        None => "None".to_string(),
    }
}

fn user_reference(user_id: UserId) -> String {
    format!("<@{}>\n`{}`", user_id.get(), user_id.get())
}

fn channel_reference(channel_id: ChannelId) -> String {
    format!("<#{}>\n`{}`", channel_id.get(), channel_id.get())
}

fn offense_label(level: u8) -> &'static str {
    if level == 1 {
        "1st"
    } else {
        "2nd"
    }
}

fn timeout_label(seconds: i64) -> String {
    if seconds == FIRST_TIMEOUT_SECS {
        "1-minute".to_string()
    } else if seconds == ESCALATED_TIMEOUT_SECS {
        "1-hour".to_string()
    } else {
        format!("{seconds}-second")
    }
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
        assert_eq!(value["version"], 2);
        assert!(value["violations"].as_object().unwrap().is_empty());
        for id in SEED_PROTECTED_IDS {
            let entry = &value["protected_users"][id.to_string()];
            assert_eq!(entry["enabled"], true);
            assert!(entry["disabled_until"].is_null());
        }
        let parsed = BotState::from_json(&state.to_json().unwrap()).unwrap();
        assert_eq!(parsed, state);
    }

    #[test]
    fn migrates_version_one_state() {
        let body = r#"{"version":1,"protected_users":{"1004345494337753160":{"enabled":true,"disabled_until":null}}}"#;
        let state = BotState::from_json(body).unwrap();
        assert_eq!(state.version, 2);
        assert_eq!(state.protected_count(), 1);
        assert!(state.violations.is_empty());
        assert!(state.to_json().unwrap().contains(r#""version":2"#));
    }

    #[test]
    fn rejects_unsupported_state_version() {
        let body = r#"{"version":3,"protected_users":{}}"#;
        assert!(BotState::from_json(body).is_err());
    }

    #[test]
    fn clamps_legacy_history_window_on_load() {
        let body = r#"{"version":2,"protected_users":{},"violations":{"999":{"offense_level":2,"last_violation_at":1000,"timeout_expires_at":4600,"history_resets_at":87400}}}"#;
        let state = BotState::from_json(body).unwrap();
        let entry = state
            .violations
            .get(&UserId::new(999))
            .expect("violation parsed");
        assert_eq!(entry.history_resets_at, 1000 + HISTORY_WINDOW_SECS);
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
        assert!(state.maintain(now + 10_799).is_empty());
        let outcome = state.maintain(now + 10_800);
        assert_eq!(outcome.protections_restored, vec![id]);
        assert!(outcome.violations_reset.is_empty());
        assert!(state.is_active(id, now + 10_800));
        assert!(!state.needs_maintenance(now + 10_800));
    }

    #[test]
    fn violation_history_escalates_and_expires() {
        let mut state = BotState::seeded();
        let id = UserId::new(999);
        let now = 1_000_000;
        let first = match state.record_violation(id, now) {
            Mutation::Save(record) => record,
            Mutation::NoChange(_) => panic!("expected first violation to save"),
        };
        assert_eq!(first.level, 1);
        assert_eq!(first.timeout_secs, 60);
        assert_eq!(first.timeout_expires_at, now + 60);
        assert!(first.reset.is_none());
        assert_eq!(
            state
                .violations
                .get(&id)
                .expect("violation saved")
                .history_resets_at,
            now + HISTORY_WINDOW_SECS
        );

        let second_at = now + 30;
        let second = match state.record_violation(id, second_at) {
            Mutation::Save(record) => record,
            Mutation::NoChange(_) => panic!("expected second violation to save"),
        };
        assert_eq!(second.level, 2);
        assert_eq!(second.timeout_secs, 3_600);
        assert_eq!(second.timeout_expires_at, second_at + 3_600);
        assert!(second.reset.is_none());

        let stale_at = second_at + HISTORY_WINDOW_SECS;
        let stale = match state.record_violation(id, stale_at) {
            Mutation::Save(record) => record,
            Mutation::NoChange(_) => panic!("expected stale violation to save"),
        };
        assert_eq!(stale.level, 1);
        let reset = stale.reset.expect("expired history should be reported");
        assert_eq!(reset.user_id, id);
        assert_eq!(reset.offense_level, 2);
        assert_eq!(reset.last_violation_at, second_at);
        assert_eq!(reset.history_resets_at, second_at + HISTORY_WINDOW_SECS);
    }

    #[test]
    fn maintenance_resets_history_and_restores_protection() {
        let mut state = BotState::seeded();
        let offender = UserId::new(999);
        let protected = seeded_id(1);
        let now = 2_000_000;
        let _ = state.record_violation(offender, now);
        let _ = state.disable_protected(protected, now, Some(1));
        let outcome = state.maintain(now + HISTORY_WINDOW_SECS);
        assert_eq!(outcome.protections_restored, vec![protected]);
        assert_eq!(outcome.violations_reset.len(), 1);
        let reset = &outcome.violations_reset[0];
        assert_eq!(reset.user_id, offender);
        assert_eq!(reset.offense_level, 1);
        assert!(state.violations.is_empty());
        assert!(state.is_active(protected, now + HISTORY_WINDOW_SECS));
    }

    #[test]
    fn text_chunks_stay_within_embed_limits() {
        let chunks = chunk_text(&"a".repeat(2_500), MAX_EMBED_FIELD_CHARS);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].chars().count(), MAX_EMBED_FIELD_CHARS);
        assert_eq!(chunks[1].chars().count(), MAX_EMBED_FIELD_CHARS);
        assert_eq!(chunks[2].chars().count(), 500);
        assert_eq!(chunks.concat(), "a".repeat(2_500));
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
