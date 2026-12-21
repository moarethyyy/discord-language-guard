use anyhow::{bail, Context, Result};
use std::time::Duration;

pub(crate) struct Config {
    pub(crate) discord_token: String,
    pub(crate) host: HostConfig,
}

impl Config {
    pub(crate) fn from_env() -> Result<Self> {
        let discord_token = required_env("DISCORD_TOKEN")?;
        if discord_token.trim().is_empty() {
            bail!("DISCORD_TOKEN must not be empty");
        }
        Ok(Self {
            discord_token,
            host: HostConfig::from_env()?,
        })
    }
}

pub(crate) struct HostConfig {
    pub(crate) repo: String,
    pub(crate) gh_token: String,
    pub(crate) run_id: String,
    pub(crate) lifetime: Duration,
    pub(crate) generations_left: Option<u32>,
    pub(crate) predecessor_run_id: Option<String>,
    pub(crate) dry_run: bool,
    pub(crate) repo_watch_webhook_url: String,
    pub(crate) welcome_channel_id: u64,
}

impl HostConfig {
    fn from_env() -> Result<Self> {
        let repo = required_env("GITHUB_REPOSITORY")?;
        let (owner, name) = repo
            .split_once('/')
            .context("GITHUB_REPOSITORY must be owner/repo")?;
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            bail!("GITHUB_REPOSITORY must be owner/repo");
        }

        let gh_token = match std::env::var("GH_TOKEN") {
            Ok(raw) if !raw.trim().is_empty() => raw,
            _ => required_env("GITHUB_TOKEN")?,
        };
        if gh_token.trim().is_empty() {
            bail!("GH_TOKEN or GITHUB_TOKEN must not be empty");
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

        let repo_watch_webhook_url = required_env("REPO_WATCH_WEBHOOK_URL")?.trim().to_string();
        if !repo_watch_webhook_url.starts_with("https://discord.com/api/webhooks/")
            && !repo_watch_webhook_url.starts_with("https://discordapp.com/api/webhooks/")
        {
            bail!("REPO_WATCH_WEBHOOK_URL must be a Discord webhook URL");
        }

        let welcome_channel_id =
            optional_u64("WELCOME_CHANNEL_ID", crate::welcome::WELCOME_CHANNEL_ID)?;
        if welcome_channel_id == 0 {
            bail!("WELCOME_CHANNEL_ID must be a nonzero channel id");
        }

        Ok(Self {
            repo,
            gh_token,
            run_id,
            lifetime: Duration::from_secs(lifetime_minutes * 60),
            generations_left,
            predecessor_run_id,
            dry_run: env_bool("DRY_RUN", false)?,
            repo_watch_webhook_url,
            welcome_channel_id,
        })
    }
}

fn required_env(name: &str) -> Result<String> {
    std::env::var(name).with_context(|| format!("{name} is required"))
}

fn optional_u64(name: &str, default: u64) -> Result<u64> {
    match std::env::var(name) {
        Ok(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse()
            .with_context(|| format!("{name} must be an integer")),
        _ => Ok(default),
    }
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
