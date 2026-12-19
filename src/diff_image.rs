use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::Value;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::time::timeout;

const SHEET_WIDTH: u32 = 2048;
const SHEET_HEIGHT: u32 = 1152;
const SCALE_FACTOR: u32 = 2;
const MAX_FILES: usize = 4;
const ROW_CAPACITY_TALL: usize = 34;
const ROW_CAPACITY_CELL: usize = 15;
const MAX_CODE_CHARS: usize = 100;
const MAX_BLOCK_CHARS: usize = 110;
const CHROME_TIMEOUT: Duration = Duration::from_secs(20);
const NEXT_FONT: &[u8] = include_bytes!("../assets/fonts/AtkinsonHyperlegibleNext.ttf");
const MONO_FONT: &[u8] = include_bytes!("../assets/fonts/AtkinsonHyperlegibleMono.ttf");

const NO_FILE_LIST: &str = "GitHub did not include a file list for this commit.";
const NO_FILE_CHANGES: &str = "No file changes were included in the GitHub response.";
const NO_DISPLAYABLE_FILES: &str = "No named file entries were available to display.";
const MISSING_PATCH: &str = "GitHub did not include an inline patch for this file.";
const NO_DIFF_LINES: &str = "No diff lines were included for this file.";

const RUST_KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "yield",
];

const JAVA_KOTLIN_KEYWORDS: &[&str] = &[
    "abstract",
    "actual",
    "as",
    "assert",
    "boolean",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "class",
    "companion",
    "const",
    "constructor",
    "continue",
    "data",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "expect",
    "extends",
    "false",
    "final",
    "finally",
    "float",
    "for",
    "fun",
    "goto",
    "if",
    "implements",
    "import",
    "in",
    "init",
    "instanceof",
    "int",
    "interface",
    "internal",
    "is",
    "lateinit",
    "long",
    "native",
    "new",
    "null",
    "object",
    "open",
    "operator",
    "out",
    "override",
    "package",
    "private",
    "protected",
    "public",
    "reified",
    "return",
    "sealed",
    "short",
    "static",
    "strictfp",
    "super",
    "suspend",
    "switch",
    "synchronized",
    "this",
    "throw",
    "throws",
    "transient",
    "true",
    "try",
    "typealias",
    "val",
    "var",
    "void",
    "volatile",
    "when",
    "while",
];

const C_LIKE_KEYWORDS: &[&str] = &[
    "alignas",
    "alignof",
    "auto",
    "bool",
    "break",
    "case",
    "catch",
    "char",
    "class",
    "const",
    "constexpr",
    "continue",
    "default",
    "delete",
    "do",
    "double",
    "else",
    "enum",
    "explicit",
    "extern",
    "false",
    "final",
    "float",
    "for",
    "friend",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "mutable",
    "namespace",
    "new",
    "noexcept",
    "nullptr",
    "operator",
    "override",
    "private",
    "protected",
    "public",
    "register",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "struct",
    "switch",
    "template",
    "this",
    "throw",
    "true",
    "try",
    "typedef",
    "typename",
    "union",
    "unsigned",
    "using",
    "virtual",
    "void",
    "volatile",
    "while",
];

const JS_TS_KEYWORDS: &[&str] = &[
    "abstract",
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "declare",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "keyof",
    "let",
    "namespace",
    "new",
    "null",
    "of",
    "private",
    "protected",
    "public",
    "readonly",
    "return",
    "satisfies",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

const GO_KEYWORDS: &[&str] = &[
    "break",
    "case",
    "chan",
    "const",
    "continue",
    "default",
    "defer",
    "else",
    "fallthrough",
    "false",
    "for",
    "func",
    "go",
    "goto",
    "if",
    "import",
    "interface",
    "map",
    "nil",
    "package",
    "range",
    "return",
    "select",
    "struct",
    "switch",
    "true",
    "type",
    "var",
];

const CSHARP_KEYWORDS: &[&str] = &[
    "abstract",
    "as",
    "async",
    "await",
    "base",
    "bool",
    "break",
    "byte",
    "case",
    "catch",
    "char",
    "checked",
    "class",
    "const",
    "continue",
    "decimal",
    "default",
    "delegate",
    "do",
    "double",
    "else",
    "enum",
    "event",
    "explicit",
    "extern",
    "false",
    "finally",
    "fixed",
    "float",
    "for",
    "foreach",
    "get",
    "goto",
    "if",
    "implicit",
    "in",
    "init",
    "int",
    "interface",
    "internal",
    "is",
    "lock",
    "long",
    "namespace",
    "new",
    "null",
    "object",
    "operator",
    "out",
    "override",
    "params",
    "private",
    "protected",
    "public",
    "readonly",
    "record",
    "ref",
    "return",
    "sealed",
    "set",
    "short",
    "sizeof",
    "stackalloc",
    "static",
    "string",
    "struct",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "uint",
    "ulong",
    "unchecked",
    "unsafe",
    "ushort",
    "using",
    "var",
    "virtual",
    "void",
    "volatile",
    "while",
    "yield",
];

const SWIFT_KEYWORDS: &[&str] = &[
    "as",
    "associatedtype",
    "break",
    "case",
    "catch",
    "class",
    "continue",
    "default",
    "defer",
    "deinit",
    "do",
    "else",
    "enum",
    "extension",
    "fallthrough",
    "false",
    "fileprivate",
    "for",
    "func",
    "guard",
    "if",
    "import",
    "in",
    "init",
    "inout",
    "internal",
    "is",
    "let",
    "nil",
    "operator",
    "private",
    "protocol",
    "public",
    "repeat",
    "rethrows",
    "return",
    "self",
    "Self",
    "static",
    "struct",
    "subscript",
    "super",
    "switch",
    "throw",
    "throws",
    "true",
    "try",
    "typealias",
    "var",
    "where",
    "while",
];

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

const SHELL_KEYWORDS: &[&str] = &[
    "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for", "function", "if", "in",
    "select", "then", "time", "true", "false", "until", "while",
];

struct Language {
    keywords: &'static [&'static str],
    line_comment: Option<&'static str>,
    line_comment_needs_boundary: bool,
    block_comment: Option<(&'static str, &'static str)>,
    nested_block_comments: bool,
    quotes_double: bool,
    quotes_single: bool,
    quotes_backtick: bool,
    triple_single: bool,
    triple_double: bool,
    single_is_char: bool,
    multiline_single_double: bool,
}

static PLAIN_LANGUAGE: Language = Language {
    keywords: &[],
    line_comment: None,
    line_comment_needs_boundary: false,
    block_comment: None,
    nested_block_comments: false,
    quotes_double: false,
    quotes_single: false,
    quotes_backtick: false,
    triple_single: false,
    triple_double: false,
    single_is_char: false,
    multiline_single_double: false,
};

static RUST_LANGUAGE: Language = Language {
    keywords: RUST_KEYWORDS,
    line_comment: Some("//"),
    line_comment_needs_boundary: false,
    block_comment: Some(("/*", "*/")),
    nested_block_comments: true,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: false,
    triple_single: false,
    triple_double: false,
    single_is_char: true,
    multiline_single_double: false,
};

static JAVA_LANGUAGE: Language = Language {
    keywords: JAVA_KOTLIN_KEYWORDS,
    line_comment: Some("//"),
    line_comment_needs_boundary: false,
    block_comment: Some(("/*", "*/")),
    nested_block_comments: false,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: false,
    triple_single: false,
    triple_double: true,
    single_is_char: true,
    multiline_single_double: false,
};

static KOTLIN_LANGUAGE: Language = Language {
    keywords: JAVA_KOTLIN_KEYWORDS,
    line_comment: Some("//"),
    line_comment_needs_boundary: false,
    block_comment: Some(("/*", "*/")),
    nested_block_comments: true,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: false,
    triple_single: false,
    triple_double: true,
    single_is_char: true,
    multiline_single_double: false,
};

static C_LIKE_LANGUAGE: Language = Language {
    keywords: C_LIKE_KEYWORDS,
    line_comment: Some("//"),
    line_comment_needs_boundary: false,
    block_comment: Some(("/*", "*/")),
    nested_block_comments: false,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: false,
    triple_single: false,
    triple_double: false,
    single_is_char: true,
    multiline_single_double: false,
};

static JAVASCRIPT_LANGUAGE: Language = Language {
    keywords: JS_TS_KEYWORDS,
    line_comment: Some("//"),
    line_comment_needs_boundary: false,
    block_comment: Some(("/*", "*/")),
    nested_block_comments: false,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: true,
    triple_single: false,
    triple_double: false,
    single_is_char: false,
    multiline_single_double: false,
};

static GO_LANGUAGE: Language = Language {
    keywords: GO_KEYWORDS,
    line_comment: Some("//"),
    line_comment_needs_boundary: false,
    block_comment: Some(("/*", "*/")),
    nested_block_comments: false,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: true,
    triple_single: false,
    triple_double: false,
    single_is_char: true,
    multiline_single_double: false,
};

static CSHARP_LANGUAGE: Language = Language {
    keywords: CSHARP_KEYWORDS,
    line_comment: Some("//"),
    line_comment_needs_boundary: false,
    block_comment: Some(("/*", "*/")),
    nested_block_comments: false,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: false,
    triple_single: false,
    triple_double: false,
    single_is_char: true,
    multiline_single_double: false,
};

static SWIFT_LANGUAGE: Language = Language {
    keywords: SWIFT_KEYWORDS,
    line_comment: Some("//"),
    line_comment_needs_boundary: false,
    block_comment: Some(("/*", "*/")),
    nested_block_comments: true,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: false,
    triple_single: false,
    triple_double: true,
    single_is_char: true,
    multiline_single_double: false,
};

static PYTHON_LANGUAGE: Language = Language {
    keywords: PYTHON_KEYWORDS,
    line_comment: Some("#"),
    line_comment_needs_boundary: false,
    block_comment: None,
    nested_block_comments: false,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: false,
    triple_single: true,
    triple_double: true,
    single_is_char: false,
    multiline_single_double: false,
};

static SHELL_LANGUAGE: Language = Language {
    keywords: SHELL_KEYWORDS,
    line_comment: Some("#"),
    line_comment_needs_boundary: true,
    block_comment: None,
    nested_block_comments: false,
    quotes_double: true,
    quotes_single: true,
    quotes_backtick: true,
    triple_single: false,
    triple_double: false,
    single_is_char: false,
    multiline_single_double: true,
};

const BASE_CSS: &str = r#"
* {
  box-sizing: border-box;
}
html, body {
  margin: 0;
  padding: 0;
  background: #F4F0E6;
}
body {
  width: 2048px;
  color: #1B2329;
  font-family: 'Atkinson Hyperlegible Next', sans-serif;
  -webkit-font-smoothing: antialiased;
}
.sheet {
  width: 2048px;
  height: 1152px;
  padding: 38px 40px 36px;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  background: #F4F0E6;
}
.header {
  height: 172px;
  flex: none;
  display: flex;
  flex-direction: column;
}
.identity {
  height: 26px;
  line-height: 26px;
  display: flex;
  align-items: center;
  gap: 10px;
  overflow: hidden;
  color: #5E666D;
  font-family: 'Atkinson Hyperlegible Mono', monospace;
  font-size: 17px;
  white-space: nowrap;
}
.repo {
  flex: 0 1 auto;
  min-width: 0;
  overflow: hidden;
  color: #1B2329;
  font-weight: 700;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.branch {
  flex: 0 1 auto;
  min-width: 0;
  overflow: hidden;
  color: #315B7A;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.slash {
  flex: none;
  color: #9A9285;
}
.sha {
  flex: none;
}
.title {
  height: 84px;
  max-height: 84px;
  margin: 10px 0 0;
  overflow: hidden;
  color: #1B2329;
  font-size: 36px;
  font-weight: 700;
  line-height: 42px;
  overflow-wrap: anywhere;
  display: -webkit-box;
  -webkit-line-clamp: 2;
  -webkit-box-orient: vertical;
}
.summary {
  height: 28px;
  margin-top: auto;
  display: flex;
  align-items: baseline;
  gap: 22px;
  color: #5E666D;
  font-size: 18px;
  line-height: 28px;
  white-space: nowrap;
}
.summary .add {
  color: #17653A;
  font-family: 'Atkinson Hyperlegible Mono', monospace;
  font-weight: 700;
}
.summary .del {
  color: #9D2F28;
  font-family: 'Atkinson Hyperlegible Mono', monospace;
  font-weight: 700;
}
.author {
  margin-left: auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}
.files {
  flex: none;
  height: 830px;
  margin-top: 22px;
  display: grid;
  gap: 18px;
}
.layout-1 {
  grid-template-columns: minmax(0, 1fr);
  grid-template-rows: minmax(0, 1fr);
}
.layout-2 {
  grid-template-columns: repeat(2, minmax(0, 1fr));
  grid-template-rows: minmax(0, 1fr);
}
.layout-3 {
  grid-template-columns: repeat(2, minmax(0, 1fr));
  grid-template-rows: repeat(2, minmax(0, 1fr));
}
.layout-3 .file:first-child {
  grid-row: 1 / span 2;
}
.layout-4 {
  grid-template-columns: repeat(2, minmax(0, 1fr));
  grid-template-rows: repeat(2, minmax(0, 1fr));
}
.file {
  display: flex;
  flex-direction: column;
  min-width: 0;
  min-height: 0;
  overflow: hidden;
  background: #F4F0E6;
  border: 1px solid #D0C7B7;
}
.file-header {
  height: 42px;
  min-height: 42px;
  flex: none;
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 0 14px;
  background: #EDE8DD;
  border-bottom: 1px solid #D0C7B7;
}
.status {
  width: 24px;
  height: 24px;
  flex: none;
  color: #F9F6EF;
  font-family: 'Atkinson Hyperlegible Mono', monospace;
  font-size: 14px;
  font-weight: 700;
  line-height: 24px;
  text-align: center;
}
.status-added {
  background: #1F6B3B;
}
.status-removed {
  background: #A2332A;
}
.status-modified {
  background: #245B80;
}
.status-other {
  background: #46535C;
}
.filename {
  flex: 1;
  min-width: 0;
  overflow: hidden;
  color: #1B2329;
  font-family: 'Atkinson Hyperlegible Mono', monospace;
  font-size: 15px;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.file-stats {
  flex: none;
  display: flex;
  gap: 10px;
  font-family: 'Atkinson Hyperlegible Mono', monospace;
  font-size: 14px;
}
.file-stats .add {
  color: #17653A;
}
.file-stats .del {
  color: #9D2F28;
}
.rows {
  flex: 1;
  min-height: 0;
  display: flex;
  flex-direction: column;
  overflow: hidden;
  background: #F4F0E6;
}
.row {
  height: 22px;
  min-height: 22px;
  flex: none;
  display: flex;
  align-items: center;
  color: #1B2329;
  font-family: 'Atkinson Hyperlegible Mono', monospace;
  font-size: 13px;
  line-height: 22px;
}
.row.added {
  background: #E5F0E3;
}
.row.removed {
  background: #F6E3DF;
}
.row.context {
  background: #F4F0E6;
}
.ln {
  width: 52px;
  flex: none;
  padding-right: 10px;
  color: #5B666E;
  text-align: right;
  white-space: nowrap;
}
.sign {
  width: 20px;
  flex: none;
  font-weight: 700;
  text-align: center;
}
.row.added .sign {
  color: #17653A;
}
.row.removed .sign {
  color: #9D2F28;
}
.code {
  flex: 1;
  min-width: 0;
  padding-right: 12px;
  overflow: hidden;
  white-space: pre;
}
.row.hunk {
  display: block;
  padding: 0 14px;
  overflow: hidden;
  background: #E9E4D7;
  color: #315B7A;
  white-space: pre;
}
.row.meta {
  display: block;
  padding: 0 14px;
  overflow: hidden;
  background: #F1ECE1;
  color: #5E666D;
  font-size: 12px;
  white-space: pre;
}
.code .k {
  color: #1F4F78;
  font-weight: 600;
}
.code .s {
  color: #8A3C1F;
}
.code .c {
  color: #5E666D;
}
.code .n {
  color: #7A4F16;
}
.file-empty {
  flex: 1;
  display: flex;
  align-items: center;
  padding: 0 16px;
  overflow: hidden;
  background: #F1ECE1;
  color: #5E666D;
  font-size: 14px;
  line-height: 20px;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.file-footer {
  height: 32px;
  min-height: 32px;
  flex: none;
  padding: 0 12px;
  overflow: hidden;
  background: #F1ECE1;
  border-top: 1px solid #D0C7B7;
  color: #5E666D;
  font-size: 12px;
  line-height: 31px;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.empty {
  flex: none;
  height: 830px;
  margin-top: 22px;
  display: flex;
  align-items: center;
  padding: 0 20px;
  overflow: hidden;
  background: #EDE8DD;
  border: 1px solid #D0C7B7;
  color: #5E666D;
  font-size: 18px;
  line-height: 28px;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.footer {
  height: 34px;
  min-height: 34px;
  flex: none;
  margin-top: 20px;
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto minmax(0, 1fr);
  align-items: center;
  gap: 20px;
  border-top: 1px solid #D0C7B7;
  color: #5E666D;
  font-size: 14px;
  line-height: 33px;
  white-space: nowrap;
}
.footer-repo {
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
}
.footer-note {
  text-align: center;
}
.footer-sha {
  min-width: 0;
  overflow: hidden;
  font-family: 'Atkinson Hyperlegible Mono', monospace;
  text-align: right;
  text-overflow: ellipsis;
}
"#;

pub(crate) struct CommitImage {
    pub(crate) filename: String,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
enum FileStatus {
    Added,
    Modified,
    Removed,
    Renamed,
    Copied,
    Other,
}

impl FileStatus {
    fn from_github(value: Option<&str>) -> Self {
        match value {
            Some("added") => Self::Added,
            Some("modified") | Some("changed") => Self::Modified,
            Some("removed") => Self::Removed,
            Some("renamed") => Self::Renamed,
            Some("copied") => Self::Copied,
            _ => Self::Other,
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Modified => "M",
            Self::Removed => "D",
            Self::Renamed => "R",
            Self::Copied => "C",
            Self::Other => "?",
        }
    }

    fn css_class(self) -> &'static str {
        match self {
            Self::Added => "status-added",
            Self::Removed => "status-removed",
            Self::Modified => "status-modified",
            Self::Renamed | Self::Copied | Self::Other => "status-other",
        }
    }
}

struct FileCandidate {
    filename: String,
    status: FileStatus,
    additions: u64,
    deletions: u64,
    changes: u64,
    patch: Option<String>,
}

struct FileSheet {
    filename: String,
    status: FileStatus,
    additions: u64,
    deletions: u64,
    rows: Vec<PatchRow>,
    footer: String,
    empty_message: Option<&'static str>,
}

struct CommitSheet {
    short_sha: String,
    repo: String,
    branch: String,
    title: String,
    author: String,
    additions: u64,
    deletions: u64,
    files_count: usize,
    files_known: bool,
    files: Vec<FileSheet>,
    omitted_files: usize,
    empty_message: Option<&'static str>,
}

pub(crate) async fn render_commit_image(
    commit: &Value,
    title: &str,
    author: Option<&str>,
    repo: &str,
    branch: &str,
) -> Result<Option<CommitImage>> {
    let Some(sheet) = prepare_sheet(commit, title, author, repo, branch) else {
        return Ok(None);
    };
    let html = build_document(&sheet);
    let expected_width = SHEET_WIDTH
        .checked_mul(SCALE_FACTOR)
        .ok_or_else(|| anyhow!("rendered sheet width overflowed"))?;
    let expected_height = SHEET_HEIGHT
        .checked_mul(SCALE_FACTOR)
        .ok_or_else(|| anyhow!("rendered sheet height overflowed"))?;
    let Some(bytes) = capture_png(&html, SHEET_HEIGHT, expected_width, expected_height).await?
    else {
        return Ok(None);
    };
    Ok(Some(CommitImage {
        filename: format!("diff-{}.png", sheet.short_sha),
        bytes,
    }))
}

fn prepare_sheet(
    commit: &Value,
    title: &str,
    author: Option<&str>,
    repo: &str,
    branch: &str,
) -> Option<CommitSheet> {
    let files_array = commit.get("files").and_then(Value::as_array);
    let stats_object = commit.get("stats").and_then(Value::as_object);
    if stats_object.is_none() && files_array.is_none_or(|files| files.is_empty()) {
        return None;
    }

    let mut candidates = Vec::new();
    let mut summed_additions = 0u64;
    let mut summed_deletions = 0u64;
    if let Some(files) = files_array {
        for file in files {
            let additions = file.get("additions").and_then(Value::as_u64).unwrap_or(0);
            let deletions = file.get("deletions").and_then(Value::as_u64).unwrap_or(0);
            summed_additions = summed_additions.saturating_add(additions);
            summed_deletions = summed_deletions.saturating_add(deletions);
            let Some(filename) = file
                .get("filename")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty())
            else {
                continue;
            };
            let changes = file
                .get("changes")
                .and_then(Value::as_u64)
                .unwrap_or(additions.saturating_add(deletions));
            candidates.push(FileCandidate {
                filename: filename.to_owned(),
                status: FileStatus::from_github(file.get("status").and_then(Value::as_str)),
                additions,
                deletions,
                changes,
                patch: file.get("patch").and_then(Value::as_str).map(str::to_owned),
            });
        }
    }

    let additions = stats_object
        .and_then(|stats| stats.get("additions"))
        .and_then(Value::as_u64)
        .unwrap_or(summed_additions);
    let deletions = stats_object
        .and_then(|stats| stats.get("deletions"))
        .and_then(Value::as_u64)
        .unwrap_or(summed_deletions);
    let files_count = files_array.map_or(0, |files| files.len());

    candidates.sort_by(|left, right| {
        right
            .changes
            .cmp(&left.changes)
            .then_with(|| left.filename.cmp(&right.filename))
    });
    candidates.truncate(MAX_FILES);

    let mut parsed_patches: Vec<Vec<PatchRow>> = candidates
        .iter()
        .map(|file| file.patch.as_deref().map(parse_patch).unwrap_or_default())
        .collect();
    if candidates.len() == 3 {
        let mut tall_index = 0;
        for index in 1..parsed_patches.len() {
            if parsed_patches[index].len() > parsed_patches[tall_index].len() {
                tall_index = index;
            }
        }
        if tall_index != 0 {
            candidates.swap(0, tall_index);
            parsed_patches.swap(0, tall_index);
        }
    }
    let requirements: Vec<usize> = parsed_patches.iter().map(|rows| rows.len()).collect();
    let allocations = allocate_rows(&requirements, &row_capacities(candidates.len()));

    let mut files = Vec::with_capacity(candidates.len());
    for ((candidate, mut rows), allocation) in
        candidates.into_iter().zip(parsed_patches).zip(allocations)
    {
        let total_rows = rows.len();
        let shown_rows = allocation.min(total_rows);
        let empty_message = if total_rows == 0 {
            Some(if candidate.patch.is_some() {
                NO_DIFF_LINES
            } else {
                MISSING_PATCH
            })
        } else {
            None
        };
        let footer = file_footer(&rows, shown_rows, candidate.patch.is_some());
        rows.truncate(shown_rows);
        files.push(FileSheet {
            filename: candidate.filename,
            status: candidate.status,
            additions: candidate.additions,
            deletions: candidate.deletions,
            rows,
            footer,
            empty_message,
        });
    }

    let omitted_files = if files.is_empty() {
        0
    } else {
        files_count.saturating_sub(files.len())
    };
    let empty_message = if files.is_empty() {
        Some(match files_array {
            None => NO_FILE_LIST,
            Some(entries) if entries.is_empty() => NO_FILE_CHANGES,
            Some(_) => NO_DISPLAYABLE_FILES,
        })
    } else {
        None
    };

    let sha = commit
        .get("sha")
        .and_then(Value::as_str)
        .map(sanitize_short_sha)
        .unwrap_or_else(|| "unknown".to_owned());
    let title = title.trim();
    let title = if title.is_empty() {
        "Untitled commit"
    } else {
        title
    };
    let author = author
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("Unknown author");
    let repo = repo.trim();
    let repo = if repo.is_empty() {
        "unknown repository"
    } else {
        repo
    };
    let branch = branch.trim();

    Some(CommitSheet {
        short_sha: sha,
        repo: repo.to_owned(),
        branch: branch.to_owned(),
        title: title.to_owned(),
        author: author.to_owned(),
        additions,
        deletions,
        files_count,
        files_known: files_array.is_some(),
        files,
        omitted_files,
        empty_message,
    })
}

fn row_capacities(file_count: usize) -> Vec<usize> {
    match file_count {
        0 => Vec::new(),
        1 => vec![ROW_CAPACITY_TALL],
        2 => vec![ROW_CAPACITY_TALL; 2],
        3 => vec![ROW_CAPACITY_TALL, ROW_CAPACITY_CELL, ROW_CAPACITY_CELL],
        count => vec![ROW_CAPACITY_CELL; count],
    }
}

fn allocate_rows(requirements: &[usize], capacities: &[usize]) -> Vec<usize> {
    let mut allocations = vec![0usize; requirements.len()];
    loop {
        let mut progress = false;
        for (index, requirement) in requirements.iter().enumerate() {
            let capacity = capacities.get(index).copied().unwrap_or(0);
            if allocations[index] < *requirement && allocations[index] < capacity {
                allocations[index] += 1;
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }
    allocations
}

fn file_footer(rows: &[PatchRow], shown_rows: usize, patch_present: bool) -> String {
    if rows.is_empty() {
        return if patch_present {
            NO_DIFF_LINES
        } else {
            MISSING_PATCH
        }
        .to_owned();
    }
    let total_lines = rows
        .iter()
        .filter(|row| matches!(row, PatchRow::Line { .. }))
        .count();
    if shown_rows >= rows.len() {
        return format!(
            "Full patch · {total_lines} diff line{}",
            if total_lines == 1 { "" } else { "s" }
        );
    }
    let shown = &rows[..shown_rows];
    let shown_lines = shown
        .iter()
        .filter(|row| matches!(row, PatchRow::Line { .. }))
        .count();
    let mut footer = format!(
        "Showing {shown_lines} of {total_lines} diff line{}",
        if total_lines == 1 { "" } else { "s" }
    );
    let total_hunks = rows
        .iter()
        .filter(|row| matches!(row, PatchRow::Hunk(_)))
        .count();
    let shown_hunks = shown
        .iter()
        .filter(|row| matches!(row, PatchRow::Hunk(_)))
        .count();
    let hidden_hunks = total_hunks.saturating_sub(shown_hunks);
    if hidden_hunks > 0 {
        let _ = write!(
            footer,
            " · {hidden_hunks} hunk{} hidden",
            if hidden_hunks == 1 { "" } else { "s" }
        );
    }
    let total_notes = rows
        .iter()
        .filter(|row| matches!(row, PatchRow::Meta(_)))
        .count();
    let shown_notes = shown
        .iter()
        .filter(|row| matches!(row, PatchRow::Meta(_)))
        .count();
    let hidden_notes = total_notes.saturating_sub(shown_notes);
    if hidden_notes > 0 {
        let _ = write!(
            footer,
            " · {hidden_notes} note{} hidden",
            if hidden_notes == 1 { "" } else { "s" }
        );
    }
    footer
}

fn sanitize_short_sha(sha: &str) -> String {
    let short: String = sha
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(7)
        .collect();
    if short.is_empty() {
        "unknown".to_owned()
    } else {
        short
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffKind {
    Context,
    Added,
    Removed,
}

enum PatchRow {
    Hunk(String),
    Line {
        kind: DiffKind,
        old_line: Option<usize>,
        new_line: Option<usize>,
        text: String,
    },
    Meta(String),
}

struct HunkRange {
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
}

fn parse_patch(patch: &str) -> Vec<PatchRow> {
    let mut rows = Vec::new();
    let mut old_line = 0usize;
    let mut new_line = 0usize;
    let mut old_remaining = 0usize;
    let mut new_remaining = 0usize;
    let mut in_hunk = false;
    let mut pending_meta = false;

    for raw in patch.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(range) = parse_hunk_range(line) {
            old_line = range.old_start;
            new_line = range.new_start;
            old_remaining = range.old_count;
            new_remaining = range.new_count;
            in_hunk = old_remaining > 0 || new_remaining > 0;
            pending_meta = !in_hunk;
            rows.push(PatchRow::Hunk(line.to_owned()));
            continue;
        }
        if !in_hunk {
            if pending_meta && line.starts_with('\\') {
                let text = line.trim_end();
                if !text.is_empty() {
                    rows.push(PatchRow::Meta(text.to_owned()));
                }
            }
            pending_meta = false;
            continue;
        }
        let mut chars = line.chars();
        let Some(prefix) = chars.next() else {
            continue;
        };
        if prefix == '\\' {
            let text = line.trim_end();
            if !text.is_empty() {
                rows.push(PatchRow::Meta(text.to_owned()));
            }
            continue;
        }
        let content = chars.as_str().to_owned();
        match prefix {
            ' ' if old_remaining > 0 && new_remaining > 0 => {
                rows.push(PatchRow::Line {
                    kind: DiffKind::Context,
                    old_line: Some(old_line),
                    new_line: Some(new_line),
                    text: content,
                });
                old_line += 1;
                new_line += 1;
                old_remaining -= 1;
                new_remaining -= 1;
            }
            '+' if new_remaining > 0 => {
                rows.push(PatchRow::Line {
                    kind: DiffKind::Added,
                    old_line: None,
                    new_line: Some(new_line),
                    text: content,
                });
                new_line += 1;
                new_remaining -= 1;
            }
            '-' if old_remaining > 0 => {
                rows.push(PatchRow::Line {
                    kind: DiffKind::Removed,
                    old_line: Some(old_line),
                    new_line: None,
                    text: content,
                });
                old_line += 1;
                old_remaining -= 1;
            }
            _ => {
                in_hunk = false;
                pending_meta = false;
                continue;
            }
        }
        if old_remaining == 0 && new_remaining == 0 {
            in_hunk = false;
            pending_meta = true;
        }
    }
    rows
}

fn parse_hunk_range(line: &str) -> Option<HunkRange> {
    let rest = line.strip_prefix("@@ -")?;
    let (range_text, _) = rest.split_once(" @@")?;
    let mut parts = range_text.split_whitespace();
    let old_part = parts.next()?;
    let new_part = parts.next()?.strip_prefix('+')?;
    if parts.next().is_some() {
        return None;
    }
    let (old_start, old_count) = parse_range(old_part)?;
    let (new_start, new_count) = parse_range(new_part)?;
    Some(HunkRange {
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

fn parse_range(text: &str) -> Option<(usize, usize)> {
    let (start, count) = match text.split_once(',') {
        Some((start, count)) => (start, count),
        None => (text, "1"),
    };
    if start.is_empty() || count.is_empty() {
        return None;
    }
    Some((start.parse().ok()?, count.parse().ok()?))
}

fn language_for(filename: &str) -> &'static Language {
    let leaf = filename.rsplit('/').next().unwrap_or(filename);
    let lower = leaf.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        ".bashrc" | ".bash_profile" | ".profile" | ".zshrc" | ".zprofile"
    ) {
        return &SHELL_LANGUAGE;
    }
    let extension = lower.rsplit('.').next().unwrap_or("");
    match extension {
        "rs" => &RUST_LANGUAGE,
        "java" => &JAVA_LANGUAGE,
        "kt" | "kts" => &KOTLIN_LANGUAGE,
        "c" | "h" | "cc" | "cp" | "cpp" | "cxx" | "hh" | "hpp" | "hxx" | "m" | "mm" => {
            &C_LIKE_LANGUAGE
        }
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => &JAVASCRIPT_LANGUAGE,
        "go" => &GO_LANGUAGE,
        "cs" => &CSHARP_LANGUAGE,
        "swift" => &SWIFT_LANGUAGE,
        "py" | "pyi" | "pyw" => &PYTHON_LANGUAGE,
        "sh" | "bash" | "zsh" | "ksh" => &SHELL_LANGUAGE,
        _ => &PLAIN_LANGUAGE,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Plain,
    Keyword,
    String,
    Comment,
    Number,
}

impl TokenKind {
    fn css_class(self) -> Option<&'static str> {
        match self {
            Self::Plain => None,
            Self::Keyword => Some("k"),
            Self::String => Some("s"),
            Self::Comment => Some("c"),
            Self::Number => Some("n"),
        }
    }
}

struct Token {
    kind: TokenKind,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuoteKind {
    Single,
    Double,
    Backtick,
    TripleSingle,
    TripleDouble,
}

impl QuoteKind {
    fn closing(self) -> &'static str {
        match self {
            Self::Single => "'",
            Self::Double => "\"",
            Self::Backtick => "`",
            Self::TripleSingle => "'''",
            Self::TripleDouble => "\"\"\"",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LexState {
    block_depth: usize,
    quote: Option<QuoteKind>,
}

fn emit_char(tokens: &mut Vec<Token>, kind: TokenKind, ch: char) {
    if let Some(last) = tokens.last_mut() {
        if last.kind == kind {
            last.text.push(ch);
            return;
        }
    }
    tokens.push(Token {
        kind,
        text: ch.to_string(),
    });
}

fn emit_str(tokens: &mut Vec<Token>, kind: TokenKind, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = tokens.last_mut() {
        if last.kind == kind {
            last.text.push_str(text);
            return;
        }
    }
    tokens.push(Token {
        kind,
        text: text.to_owned(),
    });
}

fn starts_with_chars(chars: &[char], start: usize, needle: &str) -> bool {
    let Some(slice) = chars.get(start..) else {
        return false;
    };
    let mut actual = slice.iter();
    needle
        .chars()
        .all(|expected| actual.next() == Some(&expected))
}

fn is_identifier_start(ch: char) -> bool {
    ch == '_' || ch.is_alphabetic()
}

fn is_identifier_continue(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn looks_like_char_literal(chars: &[char], start: usize) -> bool {
    let Some(next) = chars.get(start + 1).copied() else {
        return false;
    };
    if next == '\\' {
        let mut index = start + 2;
        let limit = (start + 14).min(chars.len());
        while index < limit {
            match chars[index] {
                '\'' => return true,
                ch if ch.is_whitespace() => return false,
                _ => index += 1,
            }
        }
        false
    } else {
        next != '\'' && chars.get(start + 2).copied() == Some('\'')
    }
}

fn consume_quoted(
    chars: &[char],
    index: &mut usize,
    quote: QuoteKind,
    language: &Language,
    state: &mut LexState,
    tokens: &mut Vec<Token>,
) {
    let closing = quote.closing();
    let mut closed = false;
    let mut dangling_escape = false;
    while *index < chars.len() {
        if chars[*index] == '\\' {
            emit_char(tokens, TokenKind::String, '\\');
            *index += 1;
            if *index < chars.len() {
                emit_char(tokens, TokenKind::String, chars[*index]);
                *index += 1;
            } else {
                dangling_escape = true;
            }
            continue;
        }
        if starts_with_chars(chars, *index, closing) {
            for _ in 0..closing.len() {
                emit_char(tokens, TokenKind::String, chars[*index]);
                *index += 1;
            }
            closed = true;
            break;
        }
        emit_char(tokens, TokenKind::String, chars[*index]);
        *index += 1;
    }
    let continues = match quote {
        QuoteKind::Backtick | QuoteKind::TripleSingle | QuoteKind::TripleDouble => true,
        QuoteKind::Single if language.single_is_char => false,
        QuoteKind::Single | QuoteKind::Double => {
            language.multiline_single_double || dangling_escape
        }
    };
    if closed || !continues {
        state.quote = None;
    }
}

fn consume_block_comment(
    chars: &[char],
    index: &mut usize,
    language: &Language,
    state: &mut LexState,
    tokens: &mut Vec<Token>,
) {
    let Some((open, close)) = language.block_comment else {
        state.block_depth = 0;
        return;
    };
    while *index < chars.len() {
        if language.nested_block_comments && starts_with_chars(chars, *index, open) {
            emit_str(tokens, TokenKind::Comment, open);
            *index += open.chars().count();
            state.block_depth += 1;
            continue;
        }
        if starts_with_chars(chars, *index, close) {
            emit_str(tokens, TokenKind::Comment, close);
            *index += close.chars().count();
            state.block_depth = state.block_depth.saturating_sub(1);
            if state.block_depth == 0 {
                break;
            }
            continue;
        }
        emit_char(tokens, TokenKind::Comment, chars[*index]);
        *index += 1;
    }
}

fn tokenize_line(line: &str, language: &Language, state: &mut LexState) -> Vec<Token> {
    let chars: Vec<char> = line.chars().collect();
    let mut tokens = Vec::new();
    let mut index = 0usize;

    while index < chars.len() {
        if state.block_depth > 0 {
            consume_block_comment(&chars, &mut index, language, state, &mut tokens);
            continue;
        }
        if let Some(quote) = state.quote {
            consume_quoted(&chars, &mut index, quote, language, state, &mut tokens);
            continue;
        }
        if let Some((open, _)) = language.block_comment {
            if starts_with_chars(&chars, index, open) {
                emit_str(&mut tokens, TokenKind::Comment, open);
                state.block_depth = 1;
                index += open.chars().count();
                continue;
            }
        }
        if let Some(marker) = language.line_comment {
            if starts_with_chars(&chars, index, marker) {
                let boundary_ok = !language.line_comment_needs_boundary
                    || index == 0
                    || chars[index - 1].is_whitespace();
                if boundary_ok {
                    for &ch in &chars[index..] {
                        emit_char(&mut tokens, TokenKind::Comment, ch);
                    }
                    break;
                }
            }
        }

        let ch = chars[index];
        if ch == '"' && language.quotes_double {
            if language.triple_double && starts_with_chars(&chars, index, "\"\"\"") {
                emit_str(&mut tokens, TokenKind::String, "\"\"\"");
                state.quote = Some(QuoteKind::TripleDouble);
                index += 3;
            } else {
                emit_char(&mut tokens, TokenKind::String, ch);
                state.quote = Some(QuoteKind::Double);
                index += 1;
            }
            continue;
        }
        if ch == '\'' && language.quotes_single {
            if language.triple_single && starts_with_chars(&chars, index, "'''") {
                emit_str(&mut tokens, TokenKind::String, "'''");
                state.quote = Some(QuoteKind::TripleSingle);
                index += 3;
            } else if language.single_is_char && !looks_like_char_literal(&chars, index) {
                emit_char(&mut tokens, TokenKind::Plain, ch);
                index += 1;
            } else {
                emit_char(&mut tokens, TokenKind::String, ch);
                state.quote = Some(QuoteKind::Single);
                index += 1;
            }
            continue;
        }
        if ch == '`' && language.quotes_backtick {
            emit_char(&mut tokens, TokenKind::String, ch);
            state.quote = Some(QuoteKind::Backtick);
            index += 1;
            continue;
        }
        if is_identifier_start(ch) {
            let start = index;
            index += 1;
            while index < chars.len() && is_identifier_continue(chars[index]) {
                index += 1;
            }
            let word: String = chars[start..index].iter().collect();
            let kind = if language.keywords.contains(&word.as_str()) {
                TokenKind::Keyword
            } else {
                TokenKind::Plain
            };
            emit_str(&mut tokens, kind, &word);
            continue;
        }
        if ch.is_ascii_digit()
            || (ch == '.' && index + 1 < chars.len() && chars[index + 1].is_ascii_digit())
        {
            let end = scan_number(&chars, index);
            let text: String = chars[index..end].iter().collect();
            emit_str(&mut tokens, TokenKind::Number, &text);
            index = end;
            continue;
        }
        emit_char(&mut tokens, TokenKind::Plain, ch);
        index += 1;
    }
    tokens
}

fn scan_number(chars: &[char], start: usize) -> usize {
    let len = chars.len();
    let mut index = start;
    if chars[index] == '.' {
        index += 1;
        while index < len && (chars[index].is_ascii_digit() || chars[index] == '_') {
            index += 1;
        }
    } else if chars[index] == '0'
        && index + 1 < len
        && matches!(chars[index + 1], 'x' | 'X' | 'b' | 'B' | 'o' | 'O')
    {
        index += 2;
        while index < len && (chars[index].is_ascii_alphanumeric() || chars[index] == '_') {
            index += 1;
        }
        return index;
    } else {
        while index < len && (chars[index].is_ascii_digit() || chars[index] == '_') {
            index += 1;
        }
        if index + 1 < len && chars[index] == '.' && chars[index + 1].is_ascii_digit() {
            index += 1;
            while index < len && (chars[index].is_ascii_digit() || chars[index] == '_') {
                index += 1;
            }
        }
        if index < len && matches!(chars[index], 'e' | 'E' | 'p' | 'P') {
            let exponent_start = index;
            index += 1;
            if index < len && matches!(chars[index], '+' | '-') {
                index += 1;
            }
            if index < len && chars[index].is_ascii_digit() {
                while index < len && (chars[index].is_ascii_digit() || chars[index] == '_') {
                    index += 1;
                }
            } else {
                index = exponent_start;
            }
        }
    }
    while index < len && chars[index].is_ascii_alphanumeric() {
        index += 1;
    }
    index
}

fn truncate_tokens(tokens: Vec<Token>, max_chars: usize) -> Vec<Token> {
    let total: usize = tokens.iter().map(|token| token.text.chars().count()).sum();
    if total <= max_chars {
        return tokens;
    }
    if max_chars <= 3 {
        let mut result = Vec::new();
        emit_str(&mut result, TokenKind::Plain, &".".repeat(max_chars));
        return result;
    }
    let mut result = Vec::new();
    let mut remaining = max_chars - 3;
    for Token { kind, text } in tokens {
        if remaining == 0 {
            break;
        }
        let count = text.chars().count();
        if count <= remaining {
            remaining -= count;
            emit_str(&mut result, kind, &text);
        } else {
            let prefix: String = text.chars().take(remaining).collect();
            emit_str(&mut result, kind, &prefix);
            break;
        }
    }
    emit_str(&mut result, TokenKind::Plain, "...");
    result
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }
    let mut result: String = text.chars().take(max_chars - 3).collect();
    result.push_str("...");
    result
}

fn fonts_css() -> &'static str {
    static CACHE: OnceLock<String> = OnceLock::new();
    CACHE.get_or_init(|| {
        let next = STANDARD.encode(NEXT_FONT);
        let mono = STANDARD.encode(MONO_FONT);
        format!(
            "@font-face{{font-family:'Atkinson Hyperlegible Next';src:url(data:font/ttf;base64,{next}) format('truetype');font-weight:100 900;font-style:normal;}}@font-face{{font-family:'Atkinson Hyperlegible Mono';src:url(data:font/ttf;base64,{mono}) format('truetype');font-weight:100 900;font-style:normal;}}"
        )
    })
}

fn build_document(sheet: &CommitSheet) -> String {
    let mut document = String::with_capacity(256_000);
    document.push_str(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; font-src data:;\"><style>",
    );
    document.push_str(fonts_css());
    document.push_str(BASE_CSS);
    document.push_str("</style></head><body><main class=\"sheet\">");

    let file_label = if sheet.files_known {
        format!(
            "{} file{} changed",
            sheet.files_count,
            if sheet.files_count == 1 { "" } else { "s" }
        )
    } else {
        "File list unavailable".to_owned()
    };
    let branch_html = if sheet.branch.is_empty() {
        String::new()
    } else {
        format!(
            "<span class=\"slash\">/</span><span class=\"branch\">{}</span>",
            escape_html(&sheet.branch)
        )
    };
    let _ = write!(
        document,
        "<header class=\"header\"><div class=\"identity\"><span class=\"repo\">{}</span>{branch_html}<span class=\"slash\">/</span><span class=\"sha\">{}</span></div><h1 class=\"title\">{}</h1><div class=\"summary\"><span>{}</span><span class=\"add\">+{}</span><span class=\"del\">-{}</span><span class=\"author\">{}</span></div></header>",
        escape_html(&sheet.repo),
        escape_html(&sheet.short_sha),
        escape_html(&sheet.title),
        file_label,
        sheet.additions,
        sheet.deletions,
        escape_html(&sheet.author),
    );

    if sheet.files.is_empty() {
        let message = sheet.empty_message.unwrap_or(NO_FILE_CHANGES);
        let _ = write!(
            document,
            "<div class=\"empty\">{}</div>",
            escape_html(message)
        );
    } else {
        let layout = match sheet.files.len() {
            1 => "layout-1",
            2 => "layout-2",
            3 => "layout-3",
            _ => "layout-4",
        };
        let _ = write!(document, "<div class=\"files {layout}\">");
        for file in &sheet.files {
            render_file(file, &mut document);
        }
        document.push_str("</div>");
    }

    let omitted_note = if sheet.files_known && sheet.omitted_files > 0 {
        format!(
            "Top {} of {} files shown",
            sheet.files.len(),
            sheet.files_count
        )
    } else {
        String::new()
    };
    let _ = write!(
        document,
        "<footer class=\"footer\"><span class=\"footer-repo\">{}</span><span class=\"footer-note\">{}</span><span class=\"footer-sha\">commit {}</span></footer></main></body></html>",
        escape_html(&sheet.repo),
        escape_html(&omitted_note),
        escape_html(&sheet.short_sha),
    );
    document
}

fn render_file(file: &FileSheet, output: &mut String) {
    let _ = write!(
        output,
        "<section class=\"file\"><div class=\"file-header\"><span class=\"status {}\">{}</span><span class=\"filename\">{}</span><span class=\"file-stats\"><span class=\"add\">+{}</span><span class=\"del\">-{}</span></span></div><div class=\"rows\">",
        file.status.css_class(),
        escape_html(file.status.code()),
        escape_html(&file.filename),
        file.additions,
        file.deletions,
    );
    if file.rows.is_empty() {
        let message = file.empty_message.unwrap_or(NO_DIFF_LINES);
        let _ = write!(
            output,
            "<div class=\"file-empty\">{}</div>",
            escape_html(message)
        );
    } else {
        render_rows(file, output);
    }
    let _ = write!(
        output,
        "</div><div class=\"file-footer\">{}</div></section>",
        escape_html(&file.footer),
    );
}

fn render_rows(file: &FileSheet, output: &mut String) {
    let language = language_for(&file.filename);
    let mut old_state = LexState::default();
    let mut new_state = LexState::default();

    for row in &file.rows {
        match row {
            PatchRow::Hunk(header) => {
                old_state = LexState::default();
                new_state = LexState::default();
                let header = truncate_text(&sanitize_code_line(header), MAX_BLOCK_CHARS);
                let _ = write!(
                    output,
                    "<div class=\"row hunk\">{}</div>",
                    escape_html(&header),
                );
            }
            PatchRow::Meta(text) => {
                let text = truncate_text(&sanitize_code_line(text), MAX_BLOCK_CHARS);
                let _ = write!(
                    output,
                    "<div class=\"row meta\">{}</div>",
                    escape_html(&text)
                );
            }
            PatchRow::Line {
                kind,
                old_line,
                new_line,
                text,
            } => {
                let sanitized = sanitize_code_line(text);
                let tokens = match kind {
                    DiffKind::Context => {
                        let context_tokens = tokenize_line(&sanitized, language, &mut old_state);
                        let _ = tokenize_line(&sanitized, language, &mut new_state);
                        context_tokens
                    }
                    DiffKind::Added => tokenize_line(&sanitized, language, &mut new_state),
                    DiffKind::Removed => tokenize_line(&sanitized, language, &mut old_state),
                };
                let tokens = truncate_tokens(tokens, MAX_CODE_CHARS);
                let (class, sign) = match kind {
                    DiffKind::Context => ("context", " "),
                    DiffKind::Added => ("added", "+"),
                    DiffKind::Removed => ("removed", "-"),
                };
                let old_number = old_line.map(|line| line.to_string()).unwrap_or_default();
                let new_number = new_line.map(|line| line.to_string()).unwrap_or_default();
                let code = render_tokens(&tokens);
                let _ = write!(
                    output,
                    "<div class=\"row {class}\"><span class=\"ln\">{old_number}</span><span class=\"ln\">{new_number}</span><span class=\"sign\">{sign}</span><span class=\"code\">{code}</span></div>",
                );
            }
        }
    }
}

fn render_tokens(tokens: &[Token]) -> String {
    let mut output = String::new();
    for token in tokens {
        let escaped = escape_html(&token.text);
        if let Some(class) = token.kind.css_class() {
            output.push_str("<span class=\"");
            output.push_str(class);
            output.push_str("\">");
            output.push_str(&escaped);
            output.push_str("</span>");
        } else {
            output.push_str(&escaped);
        }
    }
    output
}

fn sanitize_code_line(line: &str) -> String {
    let mut output = String::with_capacity(line.len());
    let mut column = 0usize;
    for ch in line.chars() {
        if ch == '\t' {
            let spaces = 4 - (column % 4);
            for _ in 0..spaces {
                output.push(' ');
            }
            column += spaces;
        } else if ch.is_control() {
            output.push(' ');
            column += 1;
        } else {
            output.push(ch);
            column += 1;
        }
    }
    output
}

fn escape_html(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            _ => output.push(ch),
        }
    }
    output
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempWorkspace {
    path: PathBuf,
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn create_temp_workspace() -> Result<TempWorkspace> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..128 {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = base.join(format!("repo-watch-diff-{pid}-{nanos}-{sequence}"));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(TempWorkspace { path }),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to create temporary directory {}", path.display())
                });
            }
        }
    }
    bail!("could not allocate a temporary directory for diff rendering")
}

fn file_url(path: &Path) -> Result<String> {
    let text = path
        .to_str()
        .ok_or_else(|| anyhow!("temporary screenshot path is not valid UTF-8"))?;
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut url = String::from("file://");
    for byte in text.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                url.push(*byte as char);
            }
            other => {
                url.push('%');
                url.push(HEX[(other >> 4) as usize] as char);
                url.push(HEX[(other & 0x0F) as usize] as char);
            }
        }
    }
    Ok(url)
}

fn chrome_candidates() -> Vec<OsString> {
    let mut candidates = Vec::new();
    if let Some(binary) = std::env::var_os("CHROME_BIN") {
        if !binary.is_empty() {
            candidates.push(binary);
        }
    }
    for name in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
    ] {
        candidates.push(OsString::from(name));
    }
    candidates
}

fn png_dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    if bytes.len() < 24 {
        bail!("screenshot is too short to contain a PNG header");
    }
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        bail!("screenshot does not have a PNG signature");
    }
    if !bytes[8..].starts_with(&[0, 0, 0, 13]) || !bytes[12..].starts_with(b"IHDR") {
        bail!("screenshot PNG does not start with a valid IHDR chunk");
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    Ok((width, height))
}

fn validate_png(bytes: &[u8], expected_width: u32, expected_height: u32) -> Result<()> {
    let (width, height) = png_dimensions(bytes)?;
    if width != expected_width || height != expected_height {
        bail!("screenshot was {width}x{height}, expected {expected_width}x{expected_height}");
    }
    Ok(())
}

async fn capture_png(
    html: &str,
    logical_height: u32,
    expected_width: u32,
    expected_height: u32,
) -> Result<Option<Vec<u8>>> {
    let workspace = create_temp_workspace()?;
    let html_path = workspace.path.join("sheet.html");
    let png_path = workspace.path.join("sheet.png");
    fs::write(&html_path, html.as_bytes())
        .with_context(|| format!("failed to write {}", html_path.display()))?;
    let url = file_url(&html_path)?;
    let mut errors = Vec::new();
    let mut launched_any = false;

    for (index, candidate) in chrome_candidates().into_iter().enumerate() {
        let _ = fs::remove_file(&png_path);
        let display = candidate.to_string_lossy().into_owned();
        let profile_path = workspace.path.join(format!("profile-{index}"));
        let mut command = Command::new(&candidate);
        command
            .arg("--headless")
            .arg("--no-sandbox")
            .arg("--disable-gpu")
            .arg("--disable-dev-shm-usage")
            .arg("--hide-scrollbars")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-extensions")
            .arg("--disable-background-networking")
            .arg("--disable-component-update")
            .arg("--disable-sync")
            .arg("--metrics-recording-only")
            .arg("--force-color-profile=srgb")
            .arg(format!("--force-device-scale-factor={SCALE_FACTOR}"))
            .arg(format!("--window-size={SHEET_WIDTH},{logical_height}"))
            .arg("--virtual-time-budget=2000")
            .arg(format!("--user-data-dir={}", profile_path.display()))
            .arg(format!("--screenshot={}", png_path.display()))
            .arg(&url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);

        let status = match timeout(CHROME_TIMEOUT, command.status()).await {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => {
                if error.kind() == std::io::ErrorKind::NotFound {
                    errors.push(format!("{display}: {error}"));
                    continue;
                }
                launched_any = true;
                errors.push(format!("{display}: launch failed: {error}"));
                continue;
            }
            Err(_) => {
                launched_any = true;
                errors.push(format!(
                    "{display}: timed out after {}s",
                    CHROME_TIMEOUT.as_secs()
                ));
                continue;
            }
        };
        launched_any = true;
        if !status.success() {
            errors.push(format!("{display}: browser exited with {status}"));
            continue;
        }
        let bytes = match fs::read(&png_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                errors.push(format!("{display}: could not read screenshot: {error}"));
                continue;
            }
        };
        match validate_png(&bytes, expected_width, expected_height) {
            Ok(()) => return Ok(Some(bytes)),
            Err(error) => errors.push(format!("{display}: {error:#}")),
        }
    }

    if !launched_any {
        return Ok(None);
    }
    Err(anyhow!(
        "no Chromium screenshot succeeded: {}",
        errors.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;

    fn assert_line(
        row: &PatchRow,
        expected_kind: DiffKind,
        expected_old: Option<usize>,
        expected_new: Option<usize>,
        expected_text: &str,
    ) {
        match row {
            PatchRow::Line {
                kind,
                old_line,
                new_line,
                text,
            } => {
                assert_eq!(*kind, expected_kind);
                assert_eq!(*old_line, expected_old);
                assert_eq!(*new_line, expected_new);
                assert_eq!(text, expected_text);
            }
            _ => panic!("expected a patch line row"),
        }
    }

    fn context_patch(line_count: usize) -> String {
        let mut patch = format!("@@ -1,{line_count} +1,{line_count} @@\n");
        for index in 0..line_count {
            patch.push_str(&format!(" line {index}\n"));
        }
        patch
    }

    #[test]
    fn prepare_requires_stats_or_files() {
        let commit = json!({"sha": "abcdef1234567890"});
        assert!(prepare_sheet(&commit, "Title", Some("Dev"), "owner/repo", "main").is_none());
    }

    #[test]
    fn prepare_uses_honest_empty_messages() {
        let stats_only = json!({
            "sha": "abcdef1234567890",
            "stats": {"additions": 55, "deletions": 1, "total": 56}
        });
        let sheet = prepare_sheet(&stats_only, "Title", Some("Dev"), "owner/repo", "main").unwrap();
        assert_eq!(sheet.empty_message, Some(NO_FILE_LIST));
        assert_eq!(sheet.files_count, 0);
        assert!(!sheet.files_known);
        let html = build_document(&sheet);
        assert!(html.contains("File list unavailable"));

        let empty_files = json!({
            "sha": "abcdef1234567890",
            "stats": {"additions": 0, "deletions": 0, "total": 0},
            "files": []
        });
        let sheet =
            prepare_sheet(&empty_files, "Title", Some("Dev"), "owner/repo", "main").unwrap();
        assert_eq!(sheet.empty_message, Some(NO_FILE_CHANGES));
        assert!(sheet.files_known);

        let unnamed_files = json!({
            "sha": "abcdef1234567890",
            "stats": {"additions": 1, "deletions": 0, "total": 1},
            "files": [{"status": "modified"}]
        });
        let sheet =
            prepare_sheet(&unnamed_files, "Title", Some("Dev"), "owner/repo", "main").unwrap();
        assert_eq!(sheet.empty_message, Some(NO_DISPLAYABLE_FILES));
        assert_eq!(sheet.files_count, 1);
    }

    #[test]
    fn prepare_selects_sorts_and_counts_hidden_files() {
        let commit = json!({
            "sha": "ABCDEF1234567890",
            "stats": {"additions": 30, "deletions": 4, "total": 34},
            "files": [
                {"filename": "five.rs", "status": "modified", "changes": 5},
                {"filename": "nine.rs", "status": "added", "changes": 9},
                {"filename": "one.rs", "status": "removed", "changes": 1},
                {"filename": "four.rs", "status": "renamed", "changes": 4},
                {"filename": "seven.rs", "status": "copied", "changes": 7},
                {"filename": "three.rs", "status": "modified", "changes": 3}
            ]
        });
        let sheet = prepare_sheet(
            &commit,
            " Fix ",
            Some(" Dev "),
            " owner/repo ",
            " feature/test ",
        )
        .unwrap();
        assert_eq!(sheet.short_sha, "ABCDEF1");
        assert_eq!(sheet.title, "Fix");
        assert_eq!(sheet.author, "Dev");
        assert_eq!(sheet.repo, "owner/repo");
        assert_eq!(sheet.branch, "feature/test");
        assert_eq!(sheet.files_count, 6);
        assert_eq!(sheet.additions, 30);
        assert_eq!(sheet.deletions, 4);
        assert_eq!(sheet.omitted_files, 2);
        let names: Vec<&str> = sheet
            .files
            .iter()
            .map(|file| file.filename.as_str())
            .collect();
        assert_eq!(names, vec!["nine.rs", "seven.rs", "five.rs", "four.rs"]);
        for file in &sheet.files {
            assert!(file.rows.is_empty());
            assert_eq!(file.footer, MISSING_PATCH);
            assert_eq!(file.empty_message, Some(MISSING_PATCH));
        }
        assert!(build_document(&sheet).contains("Top 4 of 6 files shown"));
    }

    #[test]
    fn prepare_counts_named_and_unnamed_files() {
        let commit = json!({
            "sha": "abc",
            "files": [
                {"filename": "a.rs", "additions": 2, "deletions": 1, "changes": 3},
                {"status": "modified"}
            ]
        });
        let sheet = prepare_sheet(&commit, "Title", None, "", "main").unwrap();
        assert_eq!(sheet.short_sha, "abc");
        assert_eq!(sheet.author, "Unknown author");
        assert_eq!(sheet.repo, "unknown repository");
        assert_eq!(sheet.additions, 2);
        assert_eq!(sheet.deletions, 1);
        assert_eq!(sheet.files_count, 2);
        assert!(sheet.files_known);
        assert_eq!(sheet.files.len(), 1);
        assert_eq!(sheet.omitted_files, 1);
        assert_eq!(sheet.files[0].footer, MISSING_PATCH);
        assert!(build_document(&sheet).contains("Top 1 of 2 files shown"));
    }

    #[test]
    fn allocate_rows_round_robins_within_slot_capacities() {
        assert_eq!(
            allocate_rows(&[40], &[ROW_CAPACITY_TALL]),
            vec![ROW_CAPACITY_TALL]
        );
        assert_eq!(
            allocate_rows(&[40, 40], &[ROW_CAPACITY_CELL; 2]),
            vec![ROW_CAPACITY_CELL; 2]
        );
        assert_eq!(
            allocate_rows(&[2, 40], &[ROW_CAPACITY_TALL, ROW_CAPACITY_CELL]),
            vec![2, ROW_CAPACITY_CELL]
        );
        assert_eq!(
            allocate_rows(
                &[40, 2, 40],
                &[ROW_CAPACITY_TALL, ROW_CAPACITY_CELL, ROW_CAPACITY_CELL]
            ),
            vec![ROW_CAPACITY_TALL, 2, ROW_CAPACITY_CELL]
        );
        assert_eq!(allocate_rows(&[0, 3, 50], &[34, 15, 15]), vec![0, 3, 15]);
        assert_eq!(allocate_rows(&[], &[]), Vec::<usize>::new());
    }

    #[test]
    fn prepare_allocates_diff_rows_fairly() {
        let commit = json!({
            "sha": "abc1234",
            "stats": {"total": 2},
            "files": [
                {"filename": "a.rs", "changes": 10, "patch": context_patch(100)},
                {"filename": "b.rs", "changes": 20, "patch": context_patch(100)}
            ]
        });
        let sheet = prepare_sheet(&commit, "Title", None, "owner/repo", "main").unwrap();
        assert_eq!(sheet.files[0].filename, "b.rs");
        for file in &sheet.files {
            assert_eq!(file.rows.len(), ROW_CAPACITY_TALL);
            assert_eq!(file.footer, "Showing 33 of 100 diff lines");
            assert_eq!(file.empty_message, None);
        }
    }

    #[test]
    fn prepare_caps_landscape_slots_and_gives_three_file_tall_slot_to_largest_patch() {
        let four = json!({
            "sha": "abc1234",
            "stats": {"total": 10},
            "files": [
                {"filename": "a.rs", "changes": 4, "patch": context_patch(100)},
                {"filename": "b.rs", "changes": 3, "patch": context_patch(100)},
                {"filename": "c.rs", "changes": 2, "patch": context_patch(100)},
                {"filename": "d.rs", "changes": 1, "patch": context_patch(100)}
            ]
        });
        let sheet = prepare_sheet(&four, "Title", None, "owner/repo", "main").unwrap();
        assert_eq!(
            sheet
                .files
                .iter()
                .map(|file| file.rows.len())
                .collect::<Vec<_>>(),
            vec![ROW_CAPACITY_CELL; 4]
        );
        for file in &sheet.files {
            assert_eq!(file.footer, "Showing 14 of 100 diff lines");
        }

        let three = json!({
            "sha": "abc1234",
            "stats": {"total": 10},
            "files": [
                {"filename": "a.rs", "changes": 100, "patch": context_patch(5)},
                {"filename": "b.rs", "changes": 90, "patch": context_patch(100)},
                {"filename": "c.rs", "changes": 80, "patch": context_patch(90)}
            ]
        });
        let sheet = prepare_sheet(&three, "Title", None, "owner/repo", "main").unwrap();
        let names: Vec<&str> = sheet
            .files
            .iter()
            .map(|file| file.filename.as_str())
            .collect();
        assert_eq!(names, vec!["b.rs", "a.rs", "c.rs"]);
        let row_counts: Vec<usize> = sheet.files.iter().map(|file| file.rows.len()).collect();
        assert_eq!(row_counts, vec![ROW_CAPACITY_TALL, 6, ROW_CAPACITY_CELL]);
        assert_eq!(sheet.files[0].footer, "Showing 33 of 100 diff lines");
        assert_eq!(sheet.files[1].footer, "Full patch · 5 diff lines");
        assert_eq!(sheet.files[2].footer, "Showing 14 of 90 diff lines");
        let html = build_document(&sheet);
        assert!(html.contains("files layout-3"));

        let one = json!({
            "sha": "abc1234",
            "files": [{"filename": "a.rs", "patch": context_patch(100)}]
        });
        let sheet = prepare_sheet(&one, "Title", None, "owner/repo", "main").unwrap();
        assert_eq!(sheet.files[0].rows.len(), ROW_CAPACITY_TALL);
        assert!(build_document(&sheet).contains("files layout-1"));
    }

    #[test]
    fn file_footer_reports_omitted_lines_hunks_and_notes() {
        let patch =
            "@@ -1,1 +1,1 @@\n keep\n\\ No newline at end of file\n@@ -5,1 +5,1 @@\n-old\n+new\n";
        let rows = parse_patch(patch);
        assert_eq!(
            file_footer(&rows, rows.len(), true),
            "Full patch · 3 diff lines"
        );
        assert_eq!(
            file_footer(&rows, 2, true),
            "Showing 1 of 3 diff lines · 1 hunk hidden · 1 note hidden"
        );
        assert_eq!(
            file_footer(&rows[2..3], 1, true),
            "Full patch · 0 diff lines"
        );
        assert_eq!(file_footer(&[], 0, false), MISSING_PATCH);
        assert_eq!(file_footer(&[], 0, true), NO_DIFF_LINES);
    }

    #[test]
    fn parse_patch_tracks_lines_hunks_and_metadata() {
        let patch = "diff --git a/a.rs b/a.rs\nindex 1..2 100644\n--- a/a.rs\n+++ b/a.rs\n@@ -10,3 +10,4 @@ fn main() {\n let a = 1;\n-let b = 2;\n+let b = 3;\n+let c = 4;\n }\n\\ No newline at end of file\n@@ -30 +31 @@\n-old\n+new\n";
        let rows = parse_patch(patch);
        assert_eq!(rows.len(), 10);
        assert!(matches!(&rows[0], PatchRow::Hunk(text) if text.contains("-10,3 +10,4")));
        assert_line(
            &rows[1],
            DiffKind::Context,
            Some(10),
            Some(10),
            "let a = 1;",
        );
        assert_line(&rows[2], DiffKind::Removed, Some(11), None, "let b = 2;");
        assert_line(&rows[3], DiffKind::Added, None, Some(11), "let b = 3;");
        assert_line(&rows[4], DiffKind::Added, None, Some(12), "let c = 4;");
        assert_line(&rows[5], DiffKind::Context, Some(12), Some(13), "}");
        assert!(matches!(&rows[6], PatchRow::Meta(text) if text == "\\ No newline at end of file"));
        assert!(matches!(&rows[7], PatchRow::Hunk(text) if text.contains("-30 +31")));
        assert_line(&rows[8], DiffKind::Removed, Some(30), None, "old");
        assert_line(&rows[9], DiffKind::Added, None, Some(31), "new");
        assert!(parse_patch("diff --git a/a b/a\nBinary files differ\n").is_empty());
    }

    #[test]
    fn png_header_dimensions_are_validated() {
        assert_eq!((SHEET_WIDTH, SHEET_HEIGHT), (2048, 1152));
        assert_eq!(
            (SHEET_WIDTH * SCALE_FACTOR, SHEET_HEIGHT * SCALE_FACTOR),
            (4096, 2304)
        );
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[8..12].copy_from_slice(&[0, 0, 0, 13]);
        png[12..16].copy_from_slice(b"IHDR");
        png[16..20].copy_from_slice(&4096u32.to_be_bytes());
        png[20..24].copy_from_slice(&2304u32.to_be_bytes());
        assert_eq!(png_dimensions(&png).unwrap(), (4096, 2304));
        assert!(validate_png(&png, 4096, 2304).is_ok());
        assert!(validate_png(&png, 4096, 2303).is_err());
        png[0] = 0;
        assert!(png_dimensions(&png).is_err());
        assert!(png_dimensions(&[0u8; 12]).is_err());
    }

    #[test]
    fn file_url_percent_encodes_reserved_bytes() {
        let url = file_url(Path::new("/tmp/a b/#x.html")).unwrap();
        assert_eq!(url, "file:///tmp/a%20b/%23x.html");
    }

    fn token_has(tokens: &[Token], kind: TokenKind, text: &str) -> bool {
        tokens
            .iter()
            .any(|token| token.kind == kind && token.text == text)
    }

    fn token_text(tokens: &[Token]) -> String {
        tokens.iter().map(|token| token.text.as_str()).collect()
    }

    #[test]
    fn tokenizer_handles_rust_tokens_and_block_comment_state() {
        let mut state = LexState::default();
        let first = tokenize_line("let x = 1; /* start", &RUST_LANGUAGE, &mut state);
        assert!(token_has(&first, TokenKind::Keyword, "let"));
        assert!(token_has(&first, TokenKind::Number, "1"));
        assert!(token_has(&first, TokenKind::Comment, "/* start"));
        assert_eq!(token_text(&first), "let x = 1; /* start");
        assert_eq!(state.block_depth, 1);

        let second = tokenize_line(
            "still */ let y = \"ok\"; // end",
            &RUST_LANGUAGE,
            &mut state,
        );
        assert_eq!(state.block_depth, 0);
        assert!(token_has(&second, TokenKind::Comment, "still */"));
        assert!(token_has(&second, TokenKind::Keyword, "let"));
        assert!(token_has(&second, TokenKind::String, "\"ok\""));
        assert!(token_has(&second, TokenKind::Comment, "// end"));
        assert_eq!(token_text(&second), "still */ let y = \"ok\"; // end");
    }

    #[test]
    fn tokenizer_handles_escapes_lifetimes_and_char_literals() {
        let mut state = LexState::default();
        let escaped = tokenize_line(r#"let s = "a\"b";"#, &RUST_LANGUAGE, &mut state);
        assert!(token_has(&escaped, TokenKind::String, r#""a\"b""#));

        let lifetimes = tokenize_line(
            "fn f<'a>(x: &'a str) {}",
            &RUST_LANGUAGE,
            &mut LexState::default(),
        );
        assert!(!lifetimes
            .iter()
            .any(|token| token.kind == TokenKind::String));

        let chars = tokenize_line("let c = 'x';", &RUST_LANGUAGE, &mut LexState::default());
        assert!(token_has(&chars, TokenKind::String, "'x'"));
    }

    #[test]
    fn tokenizer_preserves_python_triple_quotes_and_shell_comments() {
        let mut state = LexState::default();
        let first = tokenize_line("\"\"\"start", &PYTHON_LANGUAGE, &mut state);
        assert!(state.quote == Some(QuoteKind::TripleDouble));
        assert_eq!(token_text(&first), "\"\"\"start");

        let second = tokenize_line("end\"\"\" # note", &PYTHON_LANGUAGE, &mut state);
        assert!(state.quote.is_none());
        assert!(token_has(&second, TokenKind::String, "end\"\"\""));
        assert!(token_has(&second, TokenKind::Comment, "# note"));

        let shell = tokenize_line(
            "echo foo#bar # tail",
            &SHELL_LANGUAGE,
            &mut LexState::default(),
        );
        assert!(token_has(&shell, TokenKind::Comment, "# tail"));
        assert!(token_text(&shell).contains("foo#bar"));
    }

    #[test]
    fn sanitizer_expands_tabs_and_replaces_controls() {
        assert_eq!(sanitize_code_line("a\tb\tc\u{0007}"), "a   b   c ");
        assert_eq!(sanitize_code_line("\tx"), "    x");
    }

    #[test]
    fn truncation_adds_ellipsis_only_when_needed() {
        let exact = "x".repeat(MAX_CODE_CHARS);
        let exact_tokens = tokenize_line(&exact, &PLAIN_LANGUAGE, &mut LexState::default());
        assert_eq!(
            token_text(&truncate_tokens(exact_tokens, MAX_CODE_CHARS)),
            exact
        );

        let long = "x".repeat(MAX_CODE_CHARS + 1);
        let long_tokens = tokenize_line(&long, &PLAIN_LANGUAGE, &mut LexState::default());
        let rendered = token_text(&truncate_tokens(long_tokens, MAX_CODE_CHARS));
        assert_eq!(rendered.chars().count(), MAX_CODE_CHARS);
        assert_eq!(rendered, format!("{}...", "x".repeat(MAX_CODE_CHARS - 3)));
        assert_eq!(truncate_text(&long, MAX_CODE_CHARS), rendered);
        assert_eq!(truncate_text(&exact, MAX_CODE_CHARS), exact);
        assert_eq!(truncate_text("abcd", 3), "...");
    }

    #[test]
    fn html_escaping_covers_all_reserved_characters() {
        assert_eq!(
            escape_html("<a href=\"x\">Tom & 'Jerry'</a>"),
            "&lt;a href=&quot;x&quot;&gt;Tom &amp; &#39;Jerry&#39;&lt;/a&gt;"
        );
    }

    #[test]
    fn language_selection_maps_extensions_and_dotfiles() {
        assert!(std::ptr::eq(language_for("src/main.rs"), &RUST_LANGUAGE));
        assert!(std::ptr::eq(language_for("README.md"), &PLAIN_LANGUAGE));
        assert!(std::ptr::eq(language_for(".bashrc"), &SHELL_LANGUAGE));
        assert!(std::ptr::eq(
            language_for("types.d.ts"),
            &JAVASCRIPT_LANGUAGE
        ));
        assert!(std::ptr::eq(language_for("Main.java"), &JAVA_LANGUAGE));
        assert!(std::ptr::eq(
            language_for("build.gradle.kts"),
            &KOTLIN_LANGUAGE
        ));
        assert!(std::ptr::eq(language_for("main.py"), &PYTHON_LANGUAGE));
    }

    #[test]
    fn document_escapes_content_and_embeds_fonts_with_csp() {
        let commit = json!({
            "sha": "abc1234",
            "stats": {"additions": 1, "deletions": 0, "total": 1},
            "files": [{
                "filename": "x<&>.rs",
                "status": "added",
                "additions": 1,
                "deletions": 0,
                "changes": 1,
                "patch": "@@ -0,0 +1,1 @@\n+let x = \"<tag>\";"
            }]
        });
        let sheet = prepare_sheet(
            &commit,
            "Fix <x> & \"y\"",
            Some("A&B"),
            "own<er>/repo",
            "feature/<one>",
        )
        .unwrap();
        let html = build_document(&sheet);
        assert!(html.contains("Fix &lt;x&gt; &amp; &quot;y&quot;"));
        assert!(html.contains("x&lt;&amp;&gt;.rs"));
        assert!(html.contains("A&amp;B"));
        assert!(html.contains("own&lt;er&gt;/repo"));
        assert!(html.contains("feature/&lt;one&gt;"));
        assert!(html.contains("&lt;tag&gt;"));
        assert!(!html.contains("<tag>"));
        assert!(html.contains("Content-Security-Policy"));
        assert!(html.contains("@font-face"));
        assert!(html.contains("width: 2048px"));
        assert!(html.contains("height: 1152px"));
        assert!(html.contains("files layout-1"));
        assert!(html.contains("Full patch · 1 diff line"));
    }
}
