use anyhow::{bail, Context, Result};
use lingua::{Language, LanguageDetector, LanguageDetectorBuilder};
use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;
use unicode_script::{Script, UnicodeScript};

const PERSIAN_FUNCTION_WORDS: &str = "است هست نیست بود بودم بودی بودیم بودند شد شدم شدی شدیم شدند شود شوم شوی شویم شوند کرد کردم کردی کردیم کردند کند کنم کنی کنیم کنند دارد دارم داری داریم دارند داشت داشتم داشتی داشتیم داشتند را که این آن برای از به با یک ولی اما اگر وقتی چرا چگونه کجا باید نمی می آنها خود چه دیگر همه خیلی بسیار همین همان پس زیرا چون بلکه هنوز دوباره همیشه گاهی روی زیر بالا پایین جلو اینجا آنجا اینکه آنکه چیزی کسی هیچ بعضی چند امروز دیروز فردا حالا مانند رفتم رفت رفتیم رفتند رفته آمدم آمد آمدیم آمدند آمده میخواهم میخوام میخواهی میخواهد میخواهیم میخواهند میکنم میکنی میکند میکنیم میکنند میگویم میگم میگویی میگوید میگوییم میگویند بگو بگم بگویی بگوید برو برم بروی برود برویم بروند بیا بیام بیایی بیاید بیاییم بیایند هستم هستی هستیم هستند نیستم نیستی نیستیم نیستند";

const FINGLISH_MARKERS: &str = "salam chetori chatori khoobi khubi khobam khubam mikham mikonam mikonim mikonan mishe nemishe mitoonam nemitoonam daneshgah daneshgaah zendegi baraye kheyli khaily bashe chizi dige farda emrooz goftam raftam omadam mifahmam nemifahmam mizanam bekhatere hamishe kodum koja chera chi nadaram daram migi migam mibinam didam miram mirem miran dostam dostet khaneh khane khoone khooneh shab rooz ruz sobh asr khaste khasteh goshne goshneh khoshhal khoshhalam narahat nistam hastam hast bood shod kardam kard gozasht gozashtam bebin bebinam boro berim biya biyad bia miad miyad mikhad migim migan mibini mibine mibinim mibinan fahmidam fahmidi fahmid nist nisti nistim nistan hastim hastan hastid";

const PERSIAN_ONLY_LETTERS: &[char] = &['پ', 'چ', 'ژ', 'گ'];
const URDU_ONLY_LETTERS: &[char] = &['ٹ', 'ڈ', 'ڑ', 'ں', 'ے', 'ھ', 'ۂ', 'ۓ'];

#[derive(Debug, Clone)]
pub struct DetectorConfig {
    pub foreign_script_ratio: f64,
    pub min_letters: usize,
    pub min_words: usize,
    pub lingua_min_confidence: f64,
    pub english_min_confidence: f64,
    pub english_low_confidence: f64,
    pub english_margin: f64,
    pub lingua_margin: f64,
    pub persian_function_word_rate: f64,
}

impl Default for DetectorConfig {
    fn default() -> Self {
        Self {
            foreign_script_ratio: 0.30,
            min_letters: 4,
            min_words: 2,
            lingua_min_confidence: 0.85,
            english_min_confidence: 0.55,
            english_low_confidence: 0.50,
            english_margin: 0.20,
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
            min_letters: env_count("MIN_LETTERS", defaults.min_letters)?,
            min_words: env_count("MIN_WORDS", defaults.min_words)?,
            lingua_min_confidence: env_ratio("LINGUA_MIN_CONF", defaults.lingua_min_confidence)?,
            english_min_confidence: env_ratio("ENGLISH_MIN_CONF", defaults.english_min_confidence)?,
            english_low_confidence: env_ratio("ENGLISH_LOW_CONF", defaults.english_low_confidence)?,
            english_margin: env_ratio("ENGLISH_MARGIN", defaults.english_margin)?,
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
    English,
}

impl ChannelRule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Persian => "persian",
            Self::English => "english",
        }
    }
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
        let short_letters = if preprocessed.cjk_letters > 0 {
            self.config.min_letters
        } else {
            self.config.min_letters.max(12)
        };
        if preprocessed.letters < short_letters || preprocessed.words < self.config.min_words {
            return Verdict::allow("too_short");
        }
        match rule {
            ChannelRule::Persian => self.detect_persian(&preprocessed),
            ChannelRule::English => self.detect_english(&preprocessed),
        }
    }

    fn detect_persian(&self, preprocessed: &Preprocessed) -> Verdict {
        let total_letters = preprocessed.letters as f64;
        if preprocessed.arabic == 0
            && preprocessed.latin > 0
            && preprocessed.latin as f64 / total_letters >= 0.80
            && finglish_marker_count(&preprocessed.tokens) >= 2
        {
            return Verdict::allow("finglish");
        }

        let foreign_letters = (preprocessed.latin + preprocessed.other) as f64;
        if foreign_letters / total_letters > self.config.foreign_script_ratio {
            return Verdict::violation("foreign_script_persian");
        }

        if preprocessed.arabic == 0 {
            return Verdict::allow("unsure");
        }

        let function_hits = preprocessed
            .tokens
            .iter()
            .filter(|token| is_persian_function(token))
            .count();
        let function_rate = function_hits as f64 / preprocessed.words as f64;
        let confidence = self.confidence(&preprocessed.cleaned);

        if preprocessed.has_urdu_letters
            && confidence.urdu >= self.config.lingua_min_confidence
            && confidence.urdu - confidence.persian >= self.config.lingua_margin
        {
            return Verdict::violation("urdu");
        }

        if preprocessed.has_persian_letters
            || function_rate >= self.config.persian_function_word_rate
            || (confidence.top == Some(Language::Persian) && confidence.top_confidence >= 0.50)
        {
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

    fn detect_english(&self, preprocessed: &Preprocessed) -> Verdict {
        let total_letters = preprocessed.letters as f64;
        let foreign_letters = (preprocessed.arabic + preprocessed.other) as f64;
        if foreign_letters / total_letters > self.config.foreign_script_ratio {
            return Verdict::violation("foreign_script_english");
        }

        if preprocessed.latin == 0 {
            return Verdict::allow("unsure_non_latin");
        }

        let confidence = self.confidence(&preprocessed.cleaned);
        if confidence.top == Some(Language::English) {
            return Verdict::allow("ok");
        }
        if confidence.top_confidence < self.config.english_min_confidence {
            return Verdict::allow("unsure_low_confidence");
        }
        if confidence.english > self.config.english_low_confidence {
            return Verdict::allow("unsure_english_confident");
        }
        if confidence.top_confidence - confidence.english < self.config.english_margin {
            return Verdict::allow("unsure_margin");
        }

        Verdict::violation("other_language")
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
                Language::English => confidence.english = value,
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
    english: f64,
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

fn finglish_marker_count(tokens: &[String]) -> usize {
    tokens
        .iter()
        .filter(|token| {
            FINGLISH_MARKERS
                .split_whitespace()
                .any(|word| word == token.as_str())
        })
        .map(String::as_str)
        .collect::<HashSet<_>>()
        .len()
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
    fn finglish_is_allowed() {
        let verdict = detector().detect(
            "salam man farda ba dostam miram daneshgah",
            ChannelRule::Persian,
        );
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn short_persian_is_allowed() {
        let verdict = detector().detect("سلام", ChannelRule::Persian);
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn english_is_allowed() {
        let verdict = detector().detect(
            "This is a normal English sentence with several words",
            ChannelRule::English,
        );
        assert!(!verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn russian_in_english_channel_is_flagged() {
        let verdict = detector().detect(
            "Сегодня хорошая погода и мы гуляем в парке",
            ChannelRule::English,
        );
        assert!(verdict.is_violation(), "reason={}", verdict.reason);
    }

    #[test]
    fn french_in_english_channel_is_flagged() {
        let verdict = detector().detect(
            "Je pense que cette journée sera très agréable et nous allons nous promener",
            ChannelRule::English,
        );
        assert!(verdict.is_violation(), "reason={}", verdict.reason);
    }
}
