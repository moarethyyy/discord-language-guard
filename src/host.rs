use crate::bot::{create_client, message_content_intent_error, Runtime};
use crate::config::{Config, HostConfig};
use crate::detect::Detector;
use crate::github::Github;
use crate::state::Lease;
use anyhow::{Context, Result};
use serenity::gateway::{GatewayError, ShardManager};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{error, info, warn};

pub async fn run() -> Result<()> {
    let config = Config::from_env().context("load bot configuration")?;
    let host = HostConfig::from_env().context("load host configuration")?;
    let detector = Detector::new(config.detector.clone());
    let github = Arc::new(Github::new(&host.repo, &host.gh_token)?);
    github.ensure_state_release().await?;

    let rt = Arc::new(Runtime::new(config, host, detector, github));
    let mut client = create_client(rt.clone())
        .await
        .context("create Discord client")?;
    let shard_manager = client.shard_manager.clone();

    spawn_signal_handler(&rt);

    let gateway_rt = rt.clone();
    tokio::spawn(async move {
        let result = client.start().await;
        if gateway_rt.shutdown_requested.load(Ordering::SeqCst) {
            return;
        }
        match result {
            Err(serenity::Error::Gateway(GatewayError::DisallowedGatewayIntents)) => {
                error!(event = "gateway_disallowed_intents");
                if let Err(write_error) = gateway_rt
                    .write_lease_error(message_content_intent_error())
                    .await
                {
                    warn!(event = "lease_error_write_failed", error = %write_error);
                }
                std::process::exit(3);
            }
            Err(error) => {
                error!(event = "gateway_error", error = %error);
                if let Err(write_error) = gateway_rt.write_lease_error("gateway_error").await {
                    warn!(event = "lease_error_write_failed", error = %write_error);
                }
                std::process::exit(1);
            }
            Ok(()) => {
                warn!(event = "gateway_closed");
                if let Err(write_error) = gateway_rt.write_lease_error("gateway_closed").await {
                    warn!(event = "lease_error_write_failed", error = %write_error);
                }
                std::process::exit(1);
            }
        }
    });

    tokio::select! {
        _ = rt.ready_notify.notified() => {
            info!(event = "gateway_ready");
        }
        _ = rt.shutdown_notify.notified() => {
            info!(event = "shutdown_before_ready");
            shutdown(&rt, &shard_manager).await;
            return Ok(());
        }
    }

    let (release, mut lease) = rt.github.read_lease().await.context("read lease")?;
    let active_run = lease.active_run_id.clone();
    if active_run.as_deref() == Some(rt.host.run_id.as_str()) {
        info!(event = "lease_restart");
        claim(&rt, release.id, &mut lease, false).await?;
        activate(&rt).await?;
    } else if rt.host.predecessor_run_id.is_some() {
        if let Some(active) = active_run {
            info!(event = "successor_waiting", active_run_id = active);
        }
        let became_active = passive_successor(&rt).await?;
        if !became_active {
            shutdown(&rt, &shard_manager).await;
            return Ok(());
        }
        activate(&rt).await?;
    } else if let Some(active) = active_run {
        if run_alive(&rt.github, &active).await {
            info!(event = "duplicate_instance", active_run_id = active);
            shutdown(&rt, &shard_manager).await;
            return Ok(());
        }
        info!(event = "taking_over_dead_active", active_run_id = active);
        claim(&rt, release.id, &mut lease, true).await?;
        activate(&rt).await?;
    } else {
        info!(event = "lease_claim");
        claim(&rt, release.id, &mut lease, true).await?;
        activate(&rt).await?;
    }

    info!(event = "host_active");
    tokio::select! {
        _ = rt.shutdown_notify.notified() => {
            info!(event = "shutdown_requested");
        }
        _ = tokio::time::sleep_until(rt.hard_deadline) => {
            info!(event = "hard_deadline");
        }
        _ = rt.handoff_done.notified() => {
            info!(event = "handoff_done");
        }
    }
    shutdown(&rt, &shard_manager).await;
    Ok(())
}

fn spawn_signal_handler(rt: &Arc<Runtime>) {
    let rt = rt.clone();
    tokio::spawn(async move {
        wait_for_signal().await;
        if rt.shutdown_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        info!(event = "shutdown_signal");
        rt.shutdown_notify.notify_one();
    });
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
            }
            Err(error) => {
                warn!(event = "sigterm_handler_failed", error = %error);
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn claim(
    rt: &Arc<Runtime>,
    release_id: u64,
    lease: &mut Lease,
    bump_epoch: bool,
) -> Result<()> {
    if bump_epoch {
        lease.epoch = lease.epoch.saturating_add(1);
    }
    lease.active_run_id = Some(rt.host.run_id.clone());
    lease.ready_run_id = None;
    lease.connected_at = Some(rt.connected_at_or_now());
    lease.error = None;
    rt.github.patch_lease(release_id, lease).await
}

async fn activate(rt: &Arc<Runtime>) -> Result<()> {
    if let Err(error) = rt.activate().await {
        if let Err(write_error) = rt.write_lease_error("state_load_failed").await {
            warn!(event = "lease_error_write_failed", error = %write_error);
        }
        return Err(error);
    }
    info!(event = "bot_active");
    Ok(())
}

async fn passive_successor(rt: &Arc<Runtime>) -> Result<bool> {
    let (release, mut lease) = rt.github.read_lease().await?;
    lease.ready_run_id = Some(rt.host.run_id.clone());
    lease.connected_at = Some(rt.connected_at_or_now());
    lease.error = None;
    rt.github.patch_lease(release.id, &lease).await?;
    info!(event = "successor_ready");

    let first_phase_end = Instant::now() + Duration::from_secs(300);
    let mut last_dead_check = Instant::now();
    loop {
        if rt.shutdown_requested.load(Ordering::SeqCst) || Instant::now() >= rt.hard_deadline {
            return Ok(false);
        }
        let poll = if Instant::now() < first_phase_end {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(60)
        };
        tokio::select! {
            _ = rt.shutdown_notify.notified() => return Ok(false),
            _ = tokio::time::sleep(poll) => {}
        }
        if rt.shutdown_requested.load(Ordering::SeqCst) || Instant::now() >= rt.hard_deadline {
            return Ok(false);
        }

        let (release, lease) = match rt.github.read_lease().await {
            Ok(value) => value,
            Err(error) => {
                warn!(event = "successor_lease_read_failed", error = %error);
                continue;
            }
        };

        if lease.active_run_id.as_deref() == Some(rt.host.run_id.as_str()) {
            info!(event = "successor_activated");
            return Ok(true);
        }

        if lease.ready_run_id.as_deref() != Some(rt.host.run_id.as_str()) {
            let mut next = lease;
            next.ready_run_id = Some(rt.host.run_id.clone());
            next.connected_at = Some(rt.connected_at_or_now());
            next.error = None;
            match rt.github.patch_lease(release.id, &next).await {
                Ok(()) => info!(event = "successor_ready_reasserted"),
                Err(error) => warn!(event = "successor_ready_failed", error = %error),
            }
            continue;
        }

        if last_dead_check.elapsed() < Duration::from_secs(60) {
            continue;
        }
        last_dead_check = Instant::now();

        let Some(active) = lease.active_run_id.clone() else {
            take_over(rt, release.id, lease).await?;
            return Ok(true);
        };
        if !run_alive(&rt.github, &active).await {
            tokio::time::sleep(Duration::from_secs(15)).await;
            if !run_alive(&rt.github, &active).await {
                let release_id = release.id;
                take_over(rt, release_id, lease).await?;
                return Ok(true);
            }
        }
    }
}

async fn take_over(rt: &Arc<Runtime>, release_id: u64, mut lease: Lease) -> Result<()> {
    lease.epoch = lease.epoch.saturating_add(1);
    lease.active_run_id = Some(rt.host.run_id.clone());
    lease.ready_run_id = None;
    lease.connected_at = Some(rt.connected_at_or_now());
    lease.error = None;
    rt.github.patch_lease(release_id, &lease).await?;
    info!(event = "successor_takeover");
    Ok(())
}

async fn run_alive(github: &Github, run_id: &str) -> bool {
    match github.run_status(run_id).await {
        Ok(status) => status == "in_progress",
        Err(error) => {
            warn!(event = "run_status_failed", error = %error);
            true
        }
    }
}

async fn release_ready(rt: &Arc<Runtime>) -> Result<()> {
    let (release, mut lease) = rt.github.read_lease().await?;
    if lease.active_run_id.as_deref() == Some(rt.host.run_id.as_str()) {
        return Ok(());
    }
    if lease.ready_run_id.as_deref() == Some(rt.host.run_id.as_str()) {
        lease.ready_run_id = None;
        rt.github.patch_lease(release.id, &lease).await?;
        info!(event = "successor_ready_released");
    }
    Ok(())
}

async fn shutdown(rt: &Arc<Runtime>, shard_manager: &Arc<ShardManager>) {
    rt.shutdown_requested.store(true, Ordering::SeqCst);
    let was_active = rt.active.swap(false, Ordering::SeqCst);
    rt.running.store(false, Ordering::SeqCst);
    if was_active {
        if let Err(error) = rt.flush_snapshot(true).await {
            warn!(event = "final_snapshot_failed", error = %error);
        }
    } else if rt.host.predecessor_run_id.is_some() {
        if let Err(error) = release_ready(rt).await {
            warn!(event = "ready_release_failed", error = %error);
        }
    }
    shard_manager.shutdown_all().await;
    info!(event = "host_stopped");
}
