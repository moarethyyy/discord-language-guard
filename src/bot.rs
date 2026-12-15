use crate::config::HostConfig;
use crate::github::Github;
use anyhow::Result;
use serenity::async_trait;
use serenity::client::{Client, Context, EventHandler};
use serenity::model::gateway::{GatewayIntents, Ready};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{info, warn};

pub(crate) struct Runtime {
    pub(crate) host: HostConfig,
    pub(crate) github: Arc<Github>,
    pub(crate) active: AtomicBool,
    pub(crate) running: AtomicBool,
    pub(crate) ready_notify: Notify,
    pub(crate) handoff_done: Notify,
    pub(crate) shutdown_notify: Notify,
    pub(crate) shutdown_requested: AtomicBool,
    pub(crate) hard_deadline: Instant,
    connected_at: AtomicI64,
    handoff_deadline: Instant,
}

impl Runtime {
    pub(crate) fn new(host: HostConfig, github: Arc<Github>) -> Self {
        let started = Instant::now();
        let hard_deadline = started + host.lifetime;
        let handoff_seconds = if host.lifetime <= Duration::from_secs(30 * 60) {
            host.lifetime.as_secs() / 3
        } else {
            host.lifetime.as_secs().saturating_sub(10 * 60)
        };
        let handoff_deadline = started + Duration::from_secs(handoff_seconds.max(10));
        Self {
            host,
            github,
            active: AtomicBool::new(false),
            running: AtomicBool::new(true),
            ready_notify: Notify::new(),
            handoff_done: Notify::new(),
            shutdown_notify: Notify::new(),
            shutdown_requested: AtomicBool::new(false),
            hard_deadline,
            connected_at: AtomicI64::new(0),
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

    pub(crate) fn activate(self: &Arc<Self>) {
        self.active.store(true, Ordering::SeqCst);
        self.connected_at.store(now_unix(), Ordering::SeqCst);
        self.spawn_handoff();
    }

    fn spawn_handoff(self: &Arc<Self>) {
        if self.host.generations_left == Some(0) {
            return;
        }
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
                self.host.dry_run,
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
}

pub(crate) async fn create_client(token: &str, rt: Arc<Runtime>) -> serenity::Result<Client> {
    Client::builder(token, GatewayIntents::empty())
        .event_handler(Handler { rt })
        .await
}

struct Handler {
    rt: Arc<Runtime>,
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _ctx: Context, _ready: Ready) {
        self.rt.connected_at.store(now_unix(), Ordering::SeqCst);
        self.rt.ready_notify.notify_one();
        info!(event = "discord_ready");
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}
