use discord_language_guard::detect::{ChannelRule, Detector, DetectorConfig};
use serde::Deserialize;
use std::collections::BTreeMap;

const CORPUS: &str = include_str!("corpus/messages.jsonl");

#[derive(Deserialize)]
struct Sample {
    id: String,
    channel: String,
    lang: String,
    text: String,
    label: String,
}

#[test]
#[ignore]
fn accuracy_gate() {
    let detector = Detector::new(DetectorConfig::default());
    let mut lang_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut persian_allow_total = 0usize;
    let mut english_allow_total = 0usize;
    let mut allow_total = 0usize;
    let mut allow_flagged = 0usize;
    let mut flag_total = 0usize;
    let mut flag_flagged = 0usize;
    let mut long_flag_total = 0usize;
    let mut long_flag_flagged = 0usize;
    let mut failures: Vec<String> = Vec::new();

    for line in CORPUS.lines().filter(|line| !line.trim().is_empty()) {
        let sample: Sample = serde_json::from_str(line).expect("valid corpus json");
        let rule = match sample.channel.as_str() {
            "persian" => ChannelRule::Persian,
            "english" => ChannelRule::English,
            other => panic!("{} has unknown channel {other}", sample.id),
        };
        *lang_counts.entry(sample.lang.clone()).or_default() += 1;
        let verdict = detector.detect(&sample.text, rule);
        let actual_violation = verdict.is_violation();
        let words = word_count(&sample.text);

        match sample.label.as_str() {
            "must-allow" => {
                allow_total += 1;
                if rule == ChannelRule::Persian {
                    persian_allow_total += 1;
                } else {
                    english_allow_total += 1;
                }
                if actual_violation {
                    allow_flagged += 1;
                    failures.push(format!(
                        "{} {} must-allow flagged reason={}",
                        sample.id, sample.lang, verdict.reason
                    ));
                }
            }
            "must-flag" => {
                flag_total += 1;
                if actual_violation {
                    flag_flagged += 1;
                }
                if words >= 6 {
                    long_flag_total += 1;
                    if actual_violation {
                        long_flag_flagged += 1;
                    }
                }
                if !actual_violation {
                    failures.push(format!(
                        "{} {} must-flag allowed words={words} reason={}",
                        sample.id, sample.lang, verdict.reason
                    ));
                }
            }
            other => panic!("{} has unknown label {other}", sample.id),
        }
    }

    let long_recall = if long_flag_total == 0 {
        100.0
    } else {
        long_flag_flagged as f64 * 100.0 / long_flag_total as f64
    };
    println!(
        "must_allow total={allow_total} allowed={} flagged={allow_flagged}",
        allow_total - allow_flagged
    );
    println!(
        "must_flag total={flag_total} flagged={flag_flagged} allowed={}",
        flag_total - flag_flagged
    );
    println!(
        "must_flag_6plus total={long_flag_total} flagged={long_flag_flagged} recall={long_recall:.2}%"
    );
    println!("languages {lang_counts:?}");
    for failure in failures.iter().take(80) {
        println!("{failure}");
    }
    if failures.len() > 80 {
        println!("... {} more failures", failures.len() - 80);
    }

    assert!(
        persian_allow_total >= 200,
        "Persian must-allow corpus has {persian_allow_total}, need at least 200"
    );
    assert!(
        english_allow_total >= 25,
        "English must-allow corpus has {english_allow_total}, need at least 25"
    );
    for lang in [
        "ar", "ur", "tr", "ru", "fr", "de", "es", "zh", "ja", "ko", "hi",
    ] {
        let count = lang_counts.get(lang).copied().unwrap_or(0);
        assert!(count >= 25, "{lang} corpus has {count}, need at least 25");
    }
    assert_eq!(
        allow_flagged, 0,
        "{allow_flagged} must-allow messages were flagged"
    );
    assert!(
        long_flag_total == 0 || long_flag_flagged * 100 >= long_flag_total * 95,
        "must-flag recall {long_recall:.2}% is below 95%"
    );
}

fn word_count(text: &str) -> usize {
    let mut count = 0usize;
    let mut in_word = false;
    for character in text.chars() {
        if is_cjk(character) {
            count += 1;
            in_word = false;
        } else if character.is_alphanumeric() {
            if !in_word {
                count += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }
    count
}

fn is_cjk(character: char) -> bool {
    matches!(
        character as u32,
        0x3040..=0x30ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
    )
}
