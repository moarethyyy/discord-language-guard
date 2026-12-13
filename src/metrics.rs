use std::fs;
use std::time::Duration;

pub(crate) const CPU_SAMPLE_MILLIS: u64 = 120;
const CPU_SAMPLE: Duration = Duration::from_millis(CPU_SAMPLE_MILLIS);

pub(crate) struct HostMetrics {
    pub(crate) resident_bytes: Option<u64>,
    pub(crate) cpu_percent: Option<f64>,
}

pub(crate) async fn sample_host() -> HostMetrics {
    let process_before = read_process_cpu_ticks();
    let total_before = read_total_cpu_ticks();
    tokio::time::sleep(CPU_SAMPLE).await;
    let process_after = read_process_cpu_ticks();
    let total_after = read_total_cpu_ticks();
    let resident_bytes = read_resident_bytes();
    let cpu_percent = match (process_before, process_after, total_before, total_after) {
        (Some(process_before), Some(process_after), Some(total_before), Some(total_after)) => {
            cpu_percent(process_before, process_after, total_before, total_after)
        }
        _ => None,
    };
    HostMetrics {
        resident_bytes,
        cpu_percent,
    }
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let bytes = bytes as f64;
    if bytes >= GIB {
        format!("{:.2} GB", bytes / GIB)
    } else {
        format!("{:.1} MB", bytes / MIB)
    }
}

pub(crate) fn format_percent(percent: f64) -> String {
    if percent <= 0.0 {
        "0.0%".to_string()
    } else if percent < 0.1 {
        "<0.1%".to_string()
    } else {
        format!("{percent:.1}%")
    }
}

fn read_process_cpu_ticks() -> Option<u64> {
    process_cpu_ticks(&fs::read_to_string("/proc/self/stat").ok()?)
}

fn process_cpu_ticks(raw: &str) -> Option<u64> {
    let (_, rest) = raw.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let user = fields.nth(11)?.parse::<u64>().ok()?;
    let system = fields.next()?.parse::<u64>().ok()?;
    user.checked_add(system)
}

fn read_total_cpu_ticks() -> Option<u64> {
    total_cpu_ticks(&fs::read_to_string("/proc/stat").ok()?)
}

fn total_cpu_ticks(raw: &str) -> Option<u64> {
    let mut fields = raw.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    let mut total = 0u64;
    for value in fields.take(8) {
        total = total.checked_add(value.parse::<u64>().ok()?)?;
    }
    Some(total)
}

fn read_resident_bytes() -> Option<u64> {
    resident_bytes(&fs::read_to_string("/proc/self/status").ok()?)
}

fn resident_bytes(raw: &str) -> Option<u64> {
    let value = raw
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?;
    value.checked_mul(1024)
}

fn cpu_percent(
    process_before: u64,
    process_after: u64,
    total_before: u64,
    total_after: u64,
) -> Option<f64> {
    let process_delta = process_after.saturating_sub(process_before);
    let total_delta = total_after.saturating_sub(total_before);
    if total_delta == 0 {
        return None;
    }
    let cores = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(1) as f64;
    Some(process_delta as f64 / total_delta as f64 * cores * 100.0)
}

#[cfg(test)]
mod tests {
    use super::{format_bytes, format_percent, process_cpu_ticks, resident_bytes, total_cpu_ticks};

    #[test]
    fn parses_process_ticks_after_a_spaced_name() {
        let raw = "1234 (bot name) S 1 2 3 4 5 6 7 8 9 10 250 50 0 0";
        assert_eq!(process_cpu_ticks(raw), Some(300));
    }

    #[test]
    fn sums_the_first_eight_cpu_columns() {
        let raw = "cpu  1 2 3 4 5 6 7 8 9 10\ncpu0 1 1 1 1\n";
        assert_eq!(total_cpu_ticks(raw), Some(36));
    }

    #[test]
    fn reads_resident_memory_in_kibibytes() {
        let raw = "Name:\tbot\nVmRSS:\t  2048 kB\n";
        assert_eq!(resident_bytes(raw), Some(2 * 1024 * 1024));
    }

    #[test]
    fn formats_metrics_for_people() {
        assert_eq!(format_bytes(64 * 1024 * 1024), "64.0 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");
        assert_eq!(format_percent(0.0), "0.0%");
        assert_eq!(format_percent(0.04), "<0.1%");
        assert_eq!(format_percent(12.34), "12.3%");
    }
}
