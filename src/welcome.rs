use crate::antiping::TARGET_GUILD_ID;
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use reqwest::header::CONTENT_TYPE;
use serenity::builder::{CreateAllowedMentions, CreateAttachment, CreateMessage};
use serenity::http::Http;
use serenity::model::guild::Member;
use serenity::model::id::{ChannelId, GuildId};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use tokio::time::timeout;
use tracing::{info, warn};

pub(crate) const WELCOME_CHANNEL_ID: u64 = 1579488866254069914;

const STAGE_WIDTH: u32 = 1200;
const STAGE_HEIGHT: u32 = 400;
const SCALE_FACTOR: u32 = 2;
const BANNER_WIDTH: u32 = STAGE_WIDTH * SCALE_FACTOR;
const BANNER_HEIGHT: u32 = STAGE_HEIGHT * SCALE_FACTOR;
const CHROME_TIMEOUT: Duration = Duration::from_secs(20);
const AVATAR_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_AVATAR_BYTES: usize = 4 * 1024 * 1024;
const DEDUPE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_DISPLAY_NAME_CHARS: usize = 48;
const MAX_SERVER_NAME_CHARS: usize = 80;
const FALLBACK_SERVER_NAME: &str = "our server";
const ATTACHMENT_NAME: &str = "welcome.png";

const DISPLAY_FONT: &[u8] = include_bytes!("../assets/fonts/Anton-Regular.ttf");
const BODY_FONT: &[u8] = include_bytes!("../assets/fonts/Poppins-Regular.ttf");
const BODY_BOLD_FONT: &[u8] = include_bytes!("../assets/fonts/Poppins-SemiBold.ttf");
const BADGE_FONT: &[u8] = include_bytes!("../assets/fonts/Poppins-ExtraBoldItalic.ttf");
const PERSIAN_FONT: &[u8] = include_bytes!("../assets/fonts/Vazirmatn-Variable.ttf");

const WELCOME_CSS: &str = r##"
*{box-sizing:border-box;}
html,body{margin:0;padding:0;width:1200px;height:400px;overflow:hidden;background:#121016;}
.stage{position:relative;width:1200px;height:400px;overflow:hidden;background:#121016;font-family:'Welcome Body','Welcome Persian',sans-serif;}
.avatar-panel{position:absolute;left:0;top:0;width:462px;height:400px;clip-path:polygon(0 0,455px 0,391px 400px,0 400px);overflow:hidden;background:#121016;z-index:2;}
.avatar-image{display:block;width:100%;height:100%;object-fit:cover;object-position:center 30%;}
.avatar-fallback{display:flex;width:100%;height:100%;align-items:center;justify-content:center;background:#2D2935;color:#EFE8D8;font-family:'Welcome Display','Welcome Persian';font-size:150px;text-shadow:5px 5px 0 #d58a78;}
.band-cream{position:absolute;inset:0;background:#EFE8D8;clip-path:polygon(451px 0,461px 0,401px 400px,391px 400px);z-index:3;}
.band-dark{position:absolute;inset:0;background:#2D2935;clip-path:polygon(469px 0,504px 0,444px 400px,409px 400px);z-index:3;}
.content{position:absolute;left:524px;top:0;width:640px;height:400px;z-index:5;}
.badge{position:absolute;left:0;top:70px;height:46px;padding:0 12px;display:inline-flex;align-items:center;background:#EFE8D8;color:#1b1720;font-family:'Welcome Badge','Welcome Persian';font-weight:800;font-style:italic;font-size:21.5px;letter-spacing:-0.2px;line-height:1;box-shadow:5px 5px 0 #d58a78;white-space:nowrap;}
.name-box{position:absolute;left:0;top:157px;width:640px;height:126px;overflow:hidden;}
.name{font-family:'Welcome Display','Welcome Persian';font-weight:400;font-size:124px;line-height:0.84;color:#EFE8D8;text-shadow:5px 5px 0 #d58a78;letter-spacing:-1.5px;white-space:nowrap;transform-origin:left top;}
.name.rtl{font-family:'Welcome Persian','Welcome Display';font-weight:800;letter-spacing:0;line-height:1.06;text-shadow:4px 4px 0 #d58a78;}
.underline{position:absolute;left:3px;top:290px;width:145px;height:6px;background:#d58a78;clip-path:polygon(3px 0,100% 0,calc(100% - 3px) 100%,0 100%);}
.footer{position:absolute;left:0;top:323px;width:640px;font-size:27px;line-height:1.2;color:#EFE8D8;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;letter-spacing:0.05px;}
.footer .lead{font-weight:400;}
.footer .server{font-weight:600;}
"##;

const FIT_SCRIPT: &str = r##"
<script>
function fit(){
  const box=document.getElementById('name-box');
  const el=document.getElementById('name');
  const rtl=el.classList.contains('rtl');
  let size=rtl?92:124;
  const min=rtl?42:44;
  el.style.display='block';
  el.style.whiteSpace='nowrap';
  el.style.webkitLineClamp='unset';
  el.style.overflow='visible';
  el.style.lineHeight=rtl?'1.06':'0.84';
  el.style.fontSize=size+'px';
  while(el.scrollWidth>box.clientWidth && size>min){size-=1;el.style.fontSize=size+'px';}
  if(el.scrollWidth>box.clientWidth){
    el.style.whiteSpace='normal';
    el.style.display='-webkit-box';
    el.style.webkitBoxOrient='vertical';
    el.style.webkitLineClamp='2';
    el.style.overflow='hidden';
    el.style.lineHeight=rtl?'1.15':'0.86';
  }
  const f=document.getElementById('footer');
  let fs=27;
  f.style.fontSize=fs+'px';
  while(f.scrollWidth>f.clientWidth && fs>18){fs-=0.5;f.style.fontSize=fs+'px';}
}
if(document.fonts && document.fonts.ready){document.fonts.ready.then(fit);}
fit();
</script>
"##;

pub(crate) async fn handle_member_join(http: Arc<Http>, channel_id: ChannelId, member: Member) {
    if member.guild_id != GuildId::new(TARGET_GUILD_ID) || member.user.bot {
        return;
    }
    if !reserve_member(member.user.id.get()) {
        return;
    }

    let display_name = member_display_name(&member);
    let avatar_url = member.face();
    let avatar_future = fetch_avatar(&avatar_url);
    let server_future = server_name_for(http.clone(), member.guild_id);
    let (avatar_result, server_name) = tokio::join!(avatar_future, server_future);
    let avatar_data_url = match avatar_result {
        Ok(data_url) => Some(data_url),
        Err(_) => {
            warn!(
                event = "welcome_avatar_unavailable",
                channel_id = channel_id.get()
            );
            None
        }
    };

    let banner = match render_banner(&display_name, &server_name, avatar_data_url.as_deref()).await
    {
        Ok(Some(bytes)) => Some(bytes),
        Ok(None) => {
            warn!(
                event = "welcome_renderer_unavailable",
                channel_id = channel_id.get()
            );
            None
        }
        Err(error) => {
            warn!(
                event = "welcome_render_failed",
                channel_id = channel_id.get(),
                error = %error
            );
            None
        }
    };

    send_welcome(
        &http,
        channel_id,
        &member,
        &display_name,
        &server_name,
        banner,
    )
    .await;
}

async fn send_welcome(
    http: &Http,
    channel_id: ChannelId,
    member: &Member,
    display_name: &str,
    server_name: &str,
    banner: Option<Vec<u8>>,
) {
    let rendered = banner.is_some();
    let allowed_mentions = CreateAllowedMentions::new().users([member.user.id]);
    let builder = match banner {
        Some(bytes) => CreateMessage::new()
            .content(format!("<@{}> Welcome in!", member.user.id.get()))
            .add_file(CreateAttachment::bytes(bytes, ATTACHMENT_NAME))
            .allowed_mentions(allowed_mentions),
        None => CreateMessage::new()
            .content(format!(
                "<@{}> Welcome in, {display_name}! Pull up a seat in {server_name}.",
                member.user.id.get()
            ))
            .allowed_mentions(allowed_mentions),
    };
    match channel_id.send_message(http, builder).await {
        Ok(_) => {
            info!(
                event = "welcome_sent",
                channel_id = channel_id.get(),
                rendered
            );
        }
        Err(error) => {
            warn!(
                event = "welcome_send_failed",
                channel_id = channel_id.get(),
                status = ?http_status_for_serenity(&error)
            );
        }
    }
}

fn member_display_name(member: &Member) -> String {
    normalized_text(member.display_name(), MAX_DISPLAY_NAME_CHARS, "New Member")
}

fn normalized_text(raw: &str, max_chars: usize, fallback: &str) -> String {
    let mut output = String::new();
    let mut previous_space = false;
    for character in raw.chars() {
        let mapped = if character.is_control() || character.is_whitespace() {
            ' '
        } else {
            character
        };
        if mapped == ' ' {
            if !previous_space && !output.is_empty() {
                output.push(' ');
                previous_space = true;
            }
        } else {
            output.push(mapped);
            previous_space = false;
        }
    }
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let truncated: String = trimmed.chars().take(max_chars).collect();
    let trimmed = truncated.trim_end();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn contains_rtl(name: &str) -> bool {
    name.chars().any(|character| {
        matches!(
            character as u32,
            0x0590..=0x05FF
                | 0x0600..=0x06FF
                | 0x0750..=0x077F
                | 0x08A0..=0x08FF
                | 0xFB50..=0xFDFF
                | 0xFE70..=0xFEFF
        )
    })
}

fn initials(name: &str) -> String {
    let mut letters = Vec::new();
    for word in name.split_whitespace() {
        if let Some(character) = word.chars().find(|character| character.is_alphanumeric()) {
            letters.push(character);
            if letters.len() == 2 {
                break;
            }
        }
    }
    if letters.is_empty() {
        return "W".to_string();
    }
    letters
        .into_iter()
        .flat_map(char::to_uppercase)
        .take(3)
        .collect()
}

fn escape_html(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            _ => output.push(character),
        }
    }
    output
}

fn fonts_css() -> &'static str {
    static CACHE: OnceLock<String> = OnceLock::new();
    CACHE.get_or_init(|| {
        let display = STANDARD.encode(DISPLAY_FONT);
        let body = STANDARD.encode(BODY_FONT);
        let body_bold = STANDARD.encode(BODY_BOLD_FONT);
        let badge = STANDARD.encode(BADGE_FONT);
        let persian = STANDARD.encode(PERSIAN_FONT);
        format!(
            "@font-face{{font-family:'Welcome Display';src:url(data:font/ttf;base64,{display}) format('truetype');font-weight:400;font-style:normal;}}@font-face{{font-family:'Welcome Body';src:url(data:font/ttf;base64,{body}) format('truetype');font-weight:400;font-style:normal;}}@font-face{{font-family:'Welcome Body';src:url(data:font/ttf;base64,{body_bold}) format('truetype');font-weight:600;font-style:normal;}}@font-face{{font-family:'Welcome Badge';src:url(data:font/ttf;base64,{badge}) format('truetype');font-weight:800;font-style:italic;}}@font-face{{font-family:'Welcome Persian';src:url(data:font/ttf;base64,{persian}) format('truetype');font-weight:100 900;font-style:normal;}}"
        )
    })
}

fn build_welcome_document(
    display_name: &str,
    server_name: &str,
    avatar_data_url: Option<&str>,
) -> String {
    let mut document = String::with_capacity(1_600_000);
    document.push_str(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; font-src data:; img-src data:; script-src 'unsafe-inline';\"><style>",
    );
    document.push_str(fonts_css());
    document.push_str(WELCOME_CSS);
    document.push_str("</style></head><body><main class=\"stage\">");
    match avatar_data_url {
        Some(data_url) => {
            let _ = write!(
                document,
                "<div class=\"avatar-panel\"><img class=\"avatar-image\" src=\"{}\" alt=\"\"></div>",
                escape_html(data_url)
            );
        }
        None => {
            let _ = write!(
                document,
                "<div class=\"avatar-panel\"><div class=\"avatar-fallback\"><span>{}</span></div></div>",
                escape_html(&initials(display_name))
            );
        }
    }
    document.push_str(
        "<div class=\"band-cream\"></div><div class=\"band-dark\"></div><div class=\"content\">",
    );
    let name_class = if contains_rtl(display_name) {
        "name rtl"
    } else {
        "name"
    };
    let _ = write!(
        document,
        "<div class=\"badge\">Welcome in,</div><div class=\"name-box\" id=\"name-box\"><div class=\"{name_class}\" id=\"name\">{}</div></div><div class=\"underline\"></div><div class=\"footer\" id=\"footer\"><span class=\"lead\">Pull up a seat in </span><span class=\"server\">{}</span></div>",
        escape_html(display_name),
        escape_html(server_name)
    );
    document.push_str("</div>");
    document.push_str(FIT_SCRIPT);
    document.push_str("</main></body></html>");
    document
}

async fn render_banner(
    display_name: &str,
    server_name: &str,
    avatar_data_url: Option<&str>,
) -> Result<Option<Vec<u8>>> {
    let html = build_welcome_document(display_name, server_name, avatar_data_url);
    let Some(bytes) = capture_png(&html).await? else {
        return Ok(None);
    };
    validate_png(&bytes, BANNER_WIDTH, BANNER_HEIGHT)?;
    Ok(Some(bytes))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn reserve_member(user_id: u64) -> bool {
    static SEEN: OnceLock<Mutex<HashMap<u64, Instant>>> = OnceLock::new();
    let now = Instant::now();
    let mut seen = lock(SEEN.get_or_init(|| Mutex::new(HashMap::new())));
    seen.retain(|_, expiry| *expiry > now);
    if seen.contains_key(&user_id) {
        return false;
    }
    if seen.len() >= 4096 {
        seen.clear();
    }
    seen.insert(user_id, now + DEDUPE_TTL);
    true
}

fn last_server_name() -> &'static Mutex<Option<String>> {
    static NAME: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    NAME.get_or_init(|| Mutex::new(None))
}

async fn server_name_for(http: Arc<Http>, guild_id: GuildId) -> String {
    match http.get_guild(guild_id).await {
        Ok(guild) => {
            let name = normalized_text(&guild.name, MAX_SERVER_NAME_CHARS, FALLBACK_SERVER_NAME);
            *lock(last_server_name()) = Some(name.clone());
            name
        }
        Err(error) => {
            warn!(
                event = "welcome_guild_fetch_failed",
                status = ?http_status_for_serenity(&error)
            );
            lock(last_server_name())
                .clone()
                .unwrap_or_else(|| FALLBACK_SERVER_NAME.to_string())
        }
    }
}

fn http_status_for_serenity(error: &serenity::Error) -> Option<u16> {
    match error {
        serenity::Error::Http(serenity::http::HttpError::UnsuccessfulRequest(response)) => {
            Some(response.status_code.as_u16())
        }
        _ => None,
    }
}

fn avatar_client() -> Result<&'static reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .user_agent("discord-language-guard/0.1.0")
        .build()
        .context("build welcome avatar client")?;
    let _ = CLIENT.set(client);
    CLIENT
        .get()
        .ok_or_else(|| anyhow!("welcome avatar client unavailable"))
}

async fn fetch_avatar(url: &str) -> Result<String> {
    let client = avatar_client()?;
    let request = client.get(url).header(
        "Accept",
        "image/webp,image/png,image/jpeg,image/gif,*/*;q=0.5",
    );
    let response = timeout(AVATAR_TIMEOUT, request.send())
        .await
        .map_err(|_| anyhow!("avatar request timed out"))?
        .context("avatar request")?;
    let status = response.status();
    if !status.is_success() {
        bail!("avatar request status {}", status.as_u16());
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_AVATAR_BYTES as u64)
    {
        bail!("avatar exceeds size limit");
    }
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let mime = match mime.as_str() {
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" => mime,
        _ => bail!("unsupported avatar content type"),
    };
    let bytes = timeout(AVATAR_TIMEOUT, response.bytes())
        .await
        .map_err(|_| anyhow!("avatar body timed out"))?
        .context("avatar body")?;
    if bytes.is_empty() || bytes.len() > MAX_AVATAR_BYTES {
        bail!("avatar body size is invalid");
    }
    Ok(format!("data:{mime};base64,{}", STANDARD.encode(&bytes)))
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
        let path = base.join(format!("discord-welcome-{pid}-{nanos}-{sequence}"));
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
    bail!("could not allocate a temporary directory for welcome rendering")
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

async fn capture_png(html: &str) -> Result<Option<Vec<u8>>> {
    let workspace = create_temp_workspace()?;
    let html_path = workspace.path.join("welcome.html");
    let png_path = workspace.path.join("welcome.png");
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
            .arg(format!("--window-size={STAGE_WIDTH},{STAGE_HEIGHT}"))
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
        match validate_png(&bytes, BANNER_WIDTH, BANNER_HEIGHT) {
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

    #[test]
    fn normalizes_and_truncates_text() {
        assert_eq!(
            normalized_text("  Alice   Example  ", 48, "New Member"),
            "Alice Example"
        );
        assert_eq!(
            normalized_text("line\nbreak\tname", 48, "New Member"),
            "line break name"
        );
        assert_eq!(normalized_text("   ", 48, "New Member"), "New Member");
        assert_eq!(normalized_text("abcdef", 3, "New Member"), "abc");
    }

    #[test]
    fn escapes_html() {
        assert_eq!(
            escape_html("<script>\"x\" & 'y'</script>"),
            "&lt;script&gt;&quot;x&quot; &amp; &#39;y&#39;&lt;/script&gt;"
        );
    }

    #[test]
    fn detects_rtl_names() {
        assert!(contains_rtl("کاربر جدید"));
        assert!(!contains_rtl("New Member"));
    }

    #[test]
    fn builds_initials() {
        assert_eq!(initials("New Member"), "NM");
        assert_eq!(initials("alice"), "A");
        assert_eq!(initials(""), "W");
    }

    #[test]
    fn welcome_document_uses_dynamic_fields() {
        let html = build_welcome_document(
            "Alice <Example>",
            "GTA & SA Ports",
            Some("data:image/png;base64,AAAA"),
        );
        assert!(html.contains("Welcome in,"));
        assert!(html.contains("Pull up a seat in "));
        assert!(html.contains("Alice &lt;Example&gt;"));
        assert!(html.contains("GTA &amp; SA Ports"));
        assert!(html.contains("data:image/png;base64,AAAA"));
        assert!(html.contains("avatar-image"));
        assert!(!html.contains("Alice <Example>"));
        assert!(html.contains("#121016"));
        assert!(html.contains("#EFE8D8"));
        assert!(html.contains("#d58a78"));
        assert!(!html.contains("spark"));
        assert!(!html.contains("radial-gradient"));
        assert!(!html.contains("avatar-shade"));
        assert!(!html.contains("drop-shadow"));
    }

    #[test]
    fn welcome_document_falls_back_to_initials_and_rtl() {
        let html = build_welcome_document("کاربر جدید", "Guild", None);
        assert!(html.contains("class=\"name rtl\""));
        assert!(html.contains("avatar-fallback"));
        assert!(html.contains("<span>کج</span>"));
        assert!(!html.contains("<img class=\"avatar-image\""));
    }

    #[test]
    fn validates_png_dimensions() {
        let mut header = Vec::new();
        header.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        header.extend_from_slice(&[0, 0, 0, 13]);
        header.extend_from_slice(b"IHDR");
        header.extend_from_slice(&BANNER_WIDTH.to_be_bytes());
        header.extend_from_slice(&BANNER_HEIGHT.to_be_bytes());
        validate_png(&header, BANNER_WIDTH, BANNER_HEIGHT).unwrap();
        assert!(validate_png(&header, 100, 100).is_err());
        assert!(validate_png(b"not a png", BANNER_WIDTH, BANNER_HEIGHT).is_err());
    }

    #[tokio::test]
    #[ignore = "requires a headless Chromium binary"]
    async fn renders_welcome_banner_with_chrome() {
        let html = build_welcome_document("New Member", "GTA SA Ports", None);
        let bytes = capture_png(&html)
            .await
            .unwrap()
            .expect("chromium available");
        validate_png(&bytes, BANNER_WIDTH, BANNER_HEIGHT).unwrap();
        if let Some(path) = std::env::var_os("WELCOME_PREVIEW_PATH") {
            fs::write(path, &bytes).unwrap();
        }
    }
}
