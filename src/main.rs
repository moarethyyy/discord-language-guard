use anyhow::{bail, Context, Result};
use discord_language_guard::detect::{ChannelRule, Detector, DetectorConfig};
use discord_language_guard::host;
use tracing_subscriber::EnvFilter;

fn main() {
    if let Err(error) = run() {
        eprintln!("fatal: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--detector-check") {
        return detector_check();
    }
    init_tracing();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;
    runtime.block_on(host::run())
}

fn detector_check() -> Result<()> {
    let started = std::time::Instant::now();
    let detector = Detector::new(DetectorConfig::from_env()?);
    let samples = [
        (
            "persian",
            ChannelRule::Persian,
            false,
            "این یک پیام فارسی است و برای بررسی نوشته شده است",
        ),
        (
            "latin-in-persian",
            ChannelRule::Persian,
            true,
            "This is a complete English sentence with enough words",
        ),
        (
            "persian-with-small-latin",
            ChannelRule::Persian,
            false,
            "این یک پیام فارسی است و Discord را دوست دارم",
        ),
        (
            "persian-with-single-tech-word",
            ChannelRule::Persian,
            false,
            "اینو با Rust نوشتم",
        ),
        (
            "persian-with-two-tech-words",
            ChannelRule::Persian,
            false,
            "دارم با Rust و Tokio کار می‌کنم",
        ),
        (
            "persian-with-excessive-latin",
            ChannelRule::Persian,
            true,
            "سلام Discord Discord Discord Discord",
        ),
        (
            "russian-in-persian",
            ChannelRule::Persian,
            true,
            "Сегодня хорошая погода и мы гуляем в парке",
        ),
    ];
    let mut failures = 0usize;
    for (label, rule, expected_violation, text) in samples {
        let verdict = detector.detect(text, rule);
        println!(
            "check={label} violation={} reason={}",
            verdict.is_violation(),
            verdict.reason
        );
        if verdict.is_violation() != expected_violation {
            failures += 1;
        }
    }
    println!("detector_check_ms={}", started.elapsed().as_millis());
    if failures > 0 {
        bail!("detector self-check failed");
    }
    Ok(())
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,serenity=warn"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_target(false)
        .init();
}
