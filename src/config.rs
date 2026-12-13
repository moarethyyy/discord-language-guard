use crate::detect::{ChannelRule, DetectorConfig};
use anyhow::{bail, Context, Result};
use serenity::model::id::ChannelId;
use std::time::Duration;

pub(crate) struct Config {
    pub(crate) discord_token: String,
    pub(crate) persian_channels: Vec<ChannelId>,
    pub(crate) english_channels: Vec<ChannelId>,
    pub(crate) warning_ttl: Duration,
    pub(crate) dry_run: bool,
    pub(crate) detector: DetectorConfig,
}

impl Config {
    pub(crate) fn from_env() -> Result<Self> {
        let discord_token = required_env("DISCORD_TOKEN")?;
        if discord_token.trim().is_empty() {
            bail!("DISCORD_TOKEN must not be empty");
        }
        let persian_channels = parse_channels("PERSIAN_CHANNEL_IDS")?;
        let english_channels = parse_channels("ENGLISH_CHANNEL_IDS")?;
        if let Some(channel) = persian_channels
            .iter()
            .find(|channel| english_channels.contains(channel))
        {
            bail!("channel {channel} appears in both PERSIAN_CHANNEL_IDS and ENGLISH_CHANNEL_IDS");
        }

        let warning_ttl = match std::env::var("WARNING_TTL_SECS") {
            Ok(raw) if !raw.trim().is_empty() => {
                let seconds: u64 = raw
                    .trim()
                    .parse()
                    .context("WARNING_TTL_SECS must be an integer")?;
                if !(5..=3600).contains(&seconds) {
                    bail!("WARNING_TTL_SECS must be between 5 and 3600");
                }
                Duration::from_secs(seconds)
            }
            _ => Duration::from_secs(30),
        };

        Ok(Self {
            discord_token,
            persian_channels,
            english_channels,
            warning_ttl,
            dry_run: env_bool("DRY_RUN", false)?,
            detector: DetectorConfig::from_env()?,
        })
    }

    pub(crate) fn channels(&self) -> Vec<ChannelId> {
        let mut channels = self.persian_channels.clone();
        channels.extend(self.english_channels.iter().copied());
        channels
    }

    pub(crate) fn is_monitored(&self, channel_id: ChannelId) -> bool {
        self.persian_channels.contains(&channel_id) || self.english_channels.contains(&channel_id)
    }

    pub(crate) fn direct_rule(&self, channel_id: ChannelId) -> Option<ChannelRule> {
        if self.persian_channels.contains(&channel_id) {
            Some(ChannelRule::Persian)
        } else if self.english_channels.contains(&channel_id) {
            Some(ChannelRule::English)
        } else {
            None
        }
    }
}

pub(crate) struct HostConfig {
    pub(crate) repo: String,
    pub(crate) gh_token: String,
    pub(crate) run_id: String,
    pub(crate) lifetime: Duration,
    pub(crate) generations_left: Option<u32>,
    pub(crate) predecessor_run_id: Option<String>,
}

impl HostConfig {
    pub(crate) fn from_env() -> Result<Self> {
        let repo = required_env("GITHUB_REPOSITORY")?;
        let (owner, name) = repo
            .split_once('/')
            .context("GITHUB_REPOSITORY must be owner/repo")?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            bail!("GITHUB_REPOSITORY must be owner/repo");
        }

        let gh_token = required_env("GH_TOKEN")?;
        if gh_token.trim().is_empty() {
            bail!("GH_TOKEN must not be empty");
        }

        let run_id = required_env("GITHUB_RUN_ID")?;
        if !run_id.chars().all(|character| character.is_ascii_digit()) {
            bail!("GITHUB_RUN_ID must be numeric");
        }

        let lifetime_minutes = match std::env::var("LIFETIME_MINUTES") {
            Ok(raw) if !raw.trim().is_empty() => raw
                .trim()
                .parse()
                .context("LIFETIME_MINUTES must be an integer")?,
            _ => 330u64,
        };
        if lifetime_minutes == 0 || lifetime_minutes > 350 {
            bail!("LIFETIME_MINUTES must be between 1 and 350");
        }

        let generations_left = match std::env::var("GENERATIONS_LEFT") {
            Ok(raw) if !raw.trim().is_empty() => Some(
                raw.trim()
                    .parse()
                    .context("GENERATIONS_LEFT must be an integer")?,
            ),
            _ => None,
        };

        let predecessor_run_id = match std::env::var("PREDECESSOR_RUN_ID") {
            Ok(raw) if !raw.trim().is_empty() => {
                let value = raw.trim().to_string();
                if !value.chars().all(|character| character.is_ascii_digit()) {
                    bail!("PREDECESSOR_RUN_ID must be numeric");
                }
                Some(value)
            }
            _ => None,
        };

        Ok(Self {
            repo,
            gh_token,
            run_id,
            lifetime: Duration::from_secs(lifetime_minutes * 60),
            generations_left,
            predecessor_run_id,
        })
    }
}

fn required_env(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("{name} is required"))
}

fn parse_channels(name: &str) -> Result<Vec<ChannelId>> {
    let raw = required_env(name)?;
    let mut channels = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let id: u64 = part
            .parse()
            .with_context(|| format!("{name} contains an invalid channel id"))?;
        let channel = ChannelId::new(id);
        if !channels.contains(&channel) {
            channels.push(channel);
        }
    }
    if channels.is_empty() {
        bail!("{name} must contain at least one channel id");
    }
    Ok(channels)
}

fn env_bool(name: &str, default: bool) -> Result<bool> {
    let Ok(raw) = std::env::var(name) else {
        return Ok(default);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => Ok(default),
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => bail!("{name} must be true or false"),
    }
}
