use anyhow::{bail, Context, Result};
use lingua::{Language, LanguageDetector, LanguageDetectorBuilder};
use unicode_normalization::UnicodeNormalization;
use unicode_script::{Script, UnicodeScript};

const PERSIAN_FUNCTION_WORDS: &str = "است هست نیست بود بودم بودی بودیم بودند شد شدم شدی شدیم شدند شود شوم شوی شویم شوند کرد کردم کردی کردیم کردند کند کنم کنی کنیم کنند دارد دارم داری داریم دارند داشت داشتم داشتی داشتیم داشتند را که این آن برای از به با یک ولی اما اگر وقتی چرا چگونه کجا باید نمی می آنها خود چه دیگر همه خیلی بسیار همین همان پس زیرا چون بلکه هنوز دوباره همیشه گاهی روی زیر بالا پایین جلو اینجا آنجا اینکه آنکه چیزی کسی هیچ بعضی چند امروز دیروز فردا حالا مانند رفتم رفت رفتیم رفتند رفته آمدم آمد آمدیم آمدند آمده میخواهم میخوام میخواهی میخواهد میخواهیم میخواهند میکنم میکنی میکند میکنیم میکنند میگویم میگم میگویی میگوید میگوییم میگویند بگو بگم بگویی بگوید برو برم بروی برود برویم بروند بیا بیام بیایی بیاید بیاییم بیایند هستم هستی هستیم هستند نیستم نیستی نیستیم نیستند";

const PERSIAN_ONLY_LETTERS: &[char] = &['پ', 'چ', 'ژ', 'گ'];
const URDU_ONLY_LETTERS: &[char] = &['ٹ', 'ڈ', 'ڑ', 'ں', 'ے', 'ھ', 'ۂ', 'ۓ'];

#[derive(Debug, Clone)]
pub struct DetectorConfig {
    pub foreign_script_ratio: f64,
    pub persian_latin_ratio: f64,
    pub min_letters: usize,
    pub min_words: usize,
    pub lingua_min_confidence: f64,
    pub lingua_margin: f64,
    pub persian_function_word_rate: f64,
}

impl Default for DetectorConfig {
    fn default() -> Self {
        Self {
            foreign_script_ratio: 0.30,
            persian_latin_ratio: 0.60,
            min_letters: 4,
            min_words: 2,
            lingua_min_confidence: 0.85,
            lingua_margin: 0.40,
            persian_function_word_rate: 0.10,
        }
    }
}

impl DetectorConfig {
    pub fn from_env() -> Result<Self> {
        let defaults = Self::default();
        Ok(Self {
            foreign_script_ratio: env_ratio("FOREIGN_SCRIPT_RATIO", defaults.foreign_script_ratio)?,
            persian_latin_ratio: env_ratio("PERSIAN_LATIN_RATIO", defaults.persian_latin_ratio)?,
            min_letters: env_count("MIN_LETTERS", defaults.min_letters)?,
            min_words: env_count("MIN_WORDS", defaults.min_words)?,
            lingua_min_confidence: env_ratio("LINGUA_MIN_CONF", defaults.lingua_min_confidence)?,
            lingua_margin: env_ratio("LINGUA_MARGIN", defaults.lingua_margin)?,
            persian_function_word_rate: env_ratio(
                "PERSIAN_FUNCTION_WORD_RATE",
                defaults.persian_function_word_rate,
            )?,
        })
    }
}

fn env_ratio(name: &str, default: f64) -> Result<f64> {
    let Ok(raw) = std::env::var(name) else {
        return Ok(default);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(default);
    }
    let value: f64 = raw
        .parse()
        .with_context(|| format!("{name} must be a decimal number"))?;
    if !(0.0..=1.0).contains(&value) {
        bail!("{name} must be between 0 and 1");
    }
    Ok(value)
}

fn env_count(name: &str, default: usize) -> Result<usize> {
    let Ok(raw) = std::env::var(name) else {
        return Ok(default);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(default);
    }
    let value: usize = raw
        .parse()
        .with_context(|| format!("{name} must be a non-negative integer"))?;
    if value == 0 || value > 10_000 {
        bail!("{name} must be between 1 and 10000");
    }
    Ok(value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelRule {
    Persian,
}

#[derive(Debug, Clone, Copy)]
pub struct Verdict {
    pub violation: bool,
    pub reason: &'static str,
}

impl Verdict {
    pub fn allow(reason: &'static str) -> Self {
        Self {
            violation: false,
            reason,
        }
    }

    pub fn violation(reason: &'static str) -> Self {
        Self {
            violation: true,
            reason,
        }
    }

    pub fn is_violation(self) -> bool {
        self.violation
    }
}

pub struct Detector {
    detector: LanguageDetector,
    config: DetectorConfig,
}

impl Detector {
    pub fn new(config: DetectorConfig) -> Self {
        let mut builder = LanguageDetectorBuilder::from_all_languages();
        builder.with_preloaded_language_models();
        let detector = builder.build();
        Self { detector, config }
    }

    pub fn detect(&self, text: &str, rule: ChannelRule) -> Verdict {
        let preprocessed = preprocess(text);
        if preprocessed.letters == 0 {
            return Verdict::allow("no_letters");
        }
        match rule {
            ChannelRule::Persian => self.detect_persian(&preprocessed),
        }
    }

    fn detect_persian(&self, preprocessed: &Preprocessed) -> Verdict {
        let total_letters = preprocessed.letters as f64;
        let latin_ratio = preprocessed.latin as f64 / total_letters;
        let function_hits = preprocessed
            .tokens
            .iter()
            .filter(|token| is_persian_function(token))
            .count();
        let function_rate = function_hits as f64 / preprocessed.words as f64;
        let confidence = self.confidence(&preprocessed.cleaned);
        let persian_like = preprocessed.has_persian_letters
            || function_rate >= self.config.persian_function_word_rate
            || (confidence.top == Some(Language::Persian) && confidence.top_confidence >= 0.50);

        if preprocessed.latin > 0 {
            if preprocessed.persian_words == 0 || !persian_like {
                return Verdict::violation("latin_script");
            }
            let latin_word_limit = (1 + preprocessed.persian_words / 3).min(4);
            let too_many_latin_words = preprocessed.latin_words > latin_word_limit;
            let too_many_latin_letters =
                preprocessed.latin_words > 1 && latin_ratio >= self.config.persian_latin_ratio;
            if too_many_latin_words || too_many_latin_letters {
                return Verdict::violation("latin_ratio");
            }
            let other_ratio = preprocessed.other as f64 / total_letters;
            if other_ratio > self.config.foreign_script_ratio {
                return Verdict::violation("foreign_script_persian");
            }
            return Verdict::allow("persian_with_latin");
        }

        let short_letters = if preprocessed.cjk_letters > 0 {
            self.config.min_letters
        } else {
            self.config.min_letters.max(12)
        };
        if preprocessed.letters < short_letters || preprocessed.words < self.config.min_words {
            return Verdict::allow("too_short");
        }

        let other_ratio = preprocessed.other as f64 / total_letters;
        if other_ratio > self.config.foreign_script_ratio {
            return Verdict::violation("foreign_script_persian");
        }

        if preprocessed.arabic == 0 {
            return Verdict::allow("unsure");
        }

        if preprocessed.has_urdu_letters
            && confidence.urdu >= self.config.lingua_min_confidence
            && confidence.urdu - confidence.persian >= self.config.lingua_margin
        {
            return Verdict::violation("urdu");
        }

        if persian_like {
            return Verdict::allow("ok");
        }

        if (preprocessed.has_arabic_features || confidence.top == Some(Language::Arabic))
            && confidence.arabic >= self.config.lingua_min_confidence
            && confidence.arabic - confidence.persian >= self.config.lingua_margin
        {
            return Verdict::violation("arabic");
        }

        Verdict::allow("unsure")
    }

    fn confidence(&self, text: &str) -> Confidence {
        let values = self
            .detector
            .compute_language_confidence_values(text.to_string());
        let mut confidence = Confidence::default();
        if let Some((language, value)) = values.first() {
            confidence.top = Some(*language);
            confidence.top_confidence = *value;
        }
        for (language, value) in values {
            match language {
                Language::Persian => confidence.persian = value,
                Language::Arabic => confidence.arabic = value,
                Language::Urdu => confidence.urdu = value,
                _ => {}
            }
        }
        confidence
    }
}

#[derive(Default)]
struct Confidence {
    top: Option<Language>,
    top_confidence: f64,
    persian: f64,
    arabic: f64,
    urdu: f64,
}

struct Preprocessed {
    cleaned: String,
    tokens: Vec<String>,
    letters: usize,
    words: usize,
    cjk_letters: usize,
    arabic: usize,
    latin: usize,
    other: usize,
    persian_words: usize,
    latin_words: usize,
    has_persian_letters: bool,
    has_urdu_letters: bool,
    has_arabic_features: bool,
}

fn preprocess(text: &str) -> Preprocessed {
    let normalized: String = text.nfkc().collect();
    let (cleaned, harakat_count) = strip_markup(&normalized);

    let mut arabic = 0usize;
    let mut latin = 0usize;
    let mut other = 0usize;
    for character in cleaned
        .chars()
        .filter(|character| character.is_alphabetic())
    {
        match character.script() {
            Script::Arabic => arabic += 1,
            Script::Latin => latin += 1,
            _ => other += 1,
        }
    }

    let has_persian_letters = cleaned
        .chars()
        .any(|character| PERSIAN_ONLY_LETTERS.contains(&character));
    let has_urdu_letters = cleaned
        .chars()
        .any(|character| URDU_ONLY_LETTERS.contains(&character));
    let has_arabic_features = cleaned.contains('ة') || harakat_count >= 2;
    let tokens: Vec<String> = cleaned
        .split_whitespace()
        .map(|token| token.to_lowercase())
        .collect();
    let persian_words = tokens
        .iter()
        .filter(|token| {
            token
                .chars()
                .any(|character| character.script() == Script::Arabic)
        })
        .count();
    let latin_words = tokens
        .iter()
        .filter(|token| {
            token
                .chars()
                .any(|character| character.script() == Script::Latin)
        })
        .count();
    let letters = arabic + latin + other;
    let cjk_letters = cleaned
        .chars()
        .filter(|character| character.is_alphabetic() && is_cjk(*character))
        .count();
    let spaceless_letters = cleaned
        .chars()
        .filter(|character| character.is_alphabetic() && is_spaceless_script(*character))
        .count();
    let words = tokens.len() + cjk_letters + spaceless_letters;

    Preprocessed {
        cleaned,
        tokens,
        letters,
        words,
        cjk_letters,
        arabic,
        latin,
        other,
        persian_words,
        latin_words,
        has_persian_letters,
        has_urdu_letters,
        has_arabic_features,
    }
}

fn strip_markup(input: &str) -> (String, u32) {
    let characters: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut harakat_count = 0u32;
    let mut index = 0usize;
    let mut in_fence = false;
    let mut at_line_start = true;

    while index < characters.len() {
        let character = characters[index];

        if at_line_start {
            let mut probe = index;
            while probe < characters.len() && characters[probe] == ' ' {
                probe += 1;
            }
            if probe + 2 < characters.len()
                && characters[probe] == '`'
                && characters[probe + 1] == '`'
                && characters[probe + 2] == '`'
            {
                in_fence = !in_fence;
                while index < characters.len() && characters[index] != '\n' {
                    index += 1;
                }
                if index < characters.len() {
                    index += 1;
                }
                at_line_start = true;
                continue;
            }
        }

        if in_fence {
            at_line_start = character == '\n';
            index += 1;
            continue;
        }

        if character == '`' {
            index += 1;
            while index < characters.len() && characters[index] != '`' && characters[index] != '\n'
            {
                index += 1;
            }
            if index < characters.len() && characters[index] == '`' {
                index += 1;
            }
            output.push(' ');
            at_line_start = false;
            continue;
        }

        if character == '<' && is_angle_tag(&characters, index) {
            let mut probe = index + 1;
            while probe < characters.len() && characters[probe] != '>' {
                probe += 1;
            }
            index = if probe < characters.len() {
                probe + 1
            } else {
                characters.len()
            };
            output.push(' ');
            at_line_start = false;
            continue;
        }

        if starts_url(&characters, index) {
            while index < characters.len() && !characters[index].is_whitespace() {
                index += 1;
            }
            output.push(' ');
            at_line_start = false;
            continue;
        }

        if is_harakat(character) {
            harakat_count = harakat_count.saturating_add(1);
            index += 1;
            continue;
        }

        if character == '\u{0640}' || character == '\u{200c}' || character == '\u{200d}' {
            index += 1;
            continue;
        }

        if character.is_alphabetic() {
            output.push(character);
            at_line_start = false;
        } else if character == '\n' {
            output.push(' ');
            at_line_start = true;
        } else if character.is_whitespace() {
            output.push(' ');
            at_line_start = false;
        }
        index += 1;
    }

    (output, harakat_count)
}

fn is_angle_tag(characters: &[char], index: usize) -> bool {
    match characters.get(index + 1).copied() {
        Some('@') | Some('#') | Some(':') => true,
        Some('a') => characters.get(index + 2).copied() == Some(':'),
        _ => false,
    }
}

fn starts_url(characters: &[char], index: usize) -> bool {
    starts_with(characters, index, "http://")
        || starts_with(characters, index, "https://")
        || starts_with(characters, index, "www.")
}

fn starts_with(characters: &[char], index: usize, pattern: &str) -> bool {
    for (offset, expected) in pattern.chars().enumerate() {
        let Some(actual) = characters.get(index + offset).copied() else {
            return false;
        };
        if actual.to_ascii_lowercase() != expected {
            return false;
        }
    }
    true
}

fn is_spaceless_script(character: char) -> bool {
    matches!(
        character as u32,
        0x0e00..=0x0eff | 0x1000..=0x109f | 0x1780..=0x17ff
    )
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

fn is_harakat(character: char) -> bool {
    matches!(
        character,
        '\u{0610}'..='\u{061a}'
            | '\u{064b}'..='\u{065f}'
            | '\u{0670}'
            | '\u{06d6}'..='\u{06ed}'
    )
}

fn is_persian_function(token: &str) -> bool {
    PERSIAN_FUNCTION_WORDS
        .split_whitespace()
        .any(|word| word == token)
}

#[cfg(test)]
mod tests {
    use super::{ChannelRule, Detector, DetectorConfig};
    use std::sync::OnceLock;

    fn detector() -> &'static Detector {
        static DETECTOR: OnceLock<Detector> = OnceLock::new();
        DETECTOR.get_or_init(|| Detector::new(DetectorConfig::default()))
    }

    #[test]
    fn persian_is_allowed() {
        let verdict = detector().detect(
            "این یک پیام فارسی است و برای بررسی نوشته شده است",
            ChannelRule::Persian,
        );
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn persian_with_arabic_letters_is_allowed() {
        let verdict = detector().detect("اين يك پيام فارسي است", ChannelRule::Persian);
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn english_in_persian_channel_is_flagged() {
        let verdict = detector().detect(
            "This is a complete English sentence with enough words",
            ChannelRule::Persian,
        );
        assert!(verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn arabic_in_persian_channel_is_flagged() {
        let verdict = detector().detect(
            "هذه الرسالة مكتوبة باللغة العربية ولها معنى واضح",
            ChannelRule::Persian,
        );
        assert!(verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn urdu_in_persian_channel_is_flagged() {
        let verdict = detector().detect(
            "یہ ایک اردو جملہ ہے جو زبان کی سمجھ کے لیے لکھا گیا ہے",
            ChannelRule::Persian,
        );
        assert!(verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn finglish_is_flagged() {
        let verdict = detector().detect(
            "salam man farda ba dostam miram daneshgah",
            ChannelRule::Persian,
        );
        assert!(verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn short_persian_is_allowed() {
        let verdict = detector().detect("سلام", ChannelRule::Persian);
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn short_english_is_flagged() {
        let verdict = detector().detect("hi", ChannelRule::Persian);
        assert!(verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn persian_with_small_latin_is_allowed() {
        let verdict = detector().detect(
            "این یک پیام فارسی است و Discord را دوست دارم",
            ChannelRule::Persian,
        );
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn persian_with_single_short_latin_is_allowed() {
        let verdict = detector().detect("با Rust نوشتم", ChannelRule::Persian);
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn persian_with_single_tech_word_is_allowed() {
        let verdict = detector().detect("اینو با Rust نوشتم", ChannelRule::Persian);
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn persian_with_two_tech_words_is_allowed() {
        let verdict = detector().detect("دارم با Rust و Tokio کار می‌کنم", ChannelRule::Persian);
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn mixed_latin_dominated_is_flagged() {
        let verdict = detector().detect("Rust is good و بس", ChannelRule::Persian);
        assert!(verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn persian_with_excessive_latin_is_flagged() {
        let verdict =
            detector().detect("سلام Discord Discord Discord Discord", ChannelRule::Persian);
        assert!(verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn persian_with_url_is_allowed() {
        let verdict = detector().detect(
            "برای ورود به سایت روی لینک https://example.com کلیک کنید",
            ChannelRule::Persian,
        );
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }
}
