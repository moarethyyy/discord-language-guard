use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const SCHEMA_VERSION: u32 = 1;
pub const STATS_RETENTION_DAYS: i64 = 90;
pub const MAX_DAILY_STATS: usize = 20_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSnapshot {
    pub schema_version: u32,
    #[serde(default)]
    pub last_seen_message_id: BTreeMap<String, String>,
    #[serde(default)]
    pub daily_stats: Vec<DailyStat>,
}

impl Default for StateSnapshot {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            last_seen_message_id: BTreeMap::new(),
            daily_stats: Vec::new(),
        }
    }
}

impl StateSnapshot {
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let snapshot: Self = serde_json::from_slice(bytes).ok()?;
        if snapshot.schema_version != SCHEMA_VERSION {
            return None;
        }
        Some(snapshot)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn last_seen(&self, channel_id: u64) -> Option<u64> {
        self.last_seen_message_id
            .get(&channel_id.to_string())
            .and_then(|value| value.parse().ok())
    }

    pub fn set_last_seen(&mut self, channel_id: u64, message_id: u64) {
        self.last_seen_message_id
            .insert(channel_id.to_string(), message_id.to_string());
    }

    pub fn record_violation(&mut self, day: &str, channel_id: u64, reason: &str, now_unix: i64) {
        let channel = channel_id.to_string();
        if let Some(stat) = self
            .daily_stats
            .iter_mut()
            .find(|stat| stat.day == day && stat.channel_id == channel && stat.reason == reason)
        {
            stat.count = stat.count.saturating_add(1);
        } else {
            self.daily_stats.push(DailyStat {
                day: day.to_string(),
                channel_id: channel,
                reason: reason.to_string(),
                count: 1,
            });
        }
        self.normalize(now_unix);
    }

    pub fn normalize(&mut self, now_unix: i64) {
        let cutoff = day_string(now_unix - STATS_RETENTION_DAYS * 86_400);
        self.daily_stats.retain(|stat| stat.day >= cutoff);
        self.daily_stats.sort_unstable_by(|a, b| {
            (a.day.as_str(), a.channel_id.as_str(), a.reason.as_str()).cmp(&(
                b.day.as_str(),
                b.channel_id.as_str(),
                b.reason.as_str(),
            ))
        });
        if self.daily_stats.len() > MAX_DAILY_STATS {
            let excess = self.daily_stats.len() - MAX_DAILY_STATS;
            self.daily_stats.drain(0..excess);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DailyStat {
    pub day: String,
    pub channel_id: String,
    pub reason: String,
    pub count: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Lease {
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub active_run_id: Option<String>,
    #[serde(default)]
    pub ready_run_id: Option<String>,
    #[serde(default)]
    pub connected_at: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
}

impl Lease {
    pub fn from_body(body: &str) -> Self {
        serde_json::from_str(body).unwrap_or_default()
    }

    pub fn to_body(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

pub fn day_string(unix_seconds: i64) -> String {
    let z = unix_seconds.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += if month <= 2 { 1 } else { 0 };
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::day_string;

    #[test]
    fn formats_utc_days() {
        assert_eq!(day_string(0), "1970-01-01");
        assert_eq!(day_string(86_400), "1970-01-02");
        assert_eq!(day_string(1_704_067_200), "2024-01-01");
    }
}
