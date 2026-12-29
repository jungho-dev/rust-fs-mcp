//! settings.rs
//! core::config::settings
//!
//! Server settings loaded once per process from `~/.config/rust-fs-mcp/config.toml`.
//! RUST_FS_MCP_CONFIG overrides the path; an empty value or `none` skips the file.
//! Parses the TOML subset the file needs: `[section]`, `key = "string" | integer | bool`, `#` comments.
//! A missing file, unreadable file, or invalid key keeps the built-in defaults (warnings go to stderr).
//! An unset output.compress leaves the choice to the detected MCP host (core::client).
//! `[mysql]` with host and user turns on the query-mysql-readonly tool; the password comes from password_env, password_dpapi, or password.
//! `[redis]` and `[redis.<name>]` sections with a host turn on the run-redis-command tool (core::config::redis).
//! `[web]` sets web transport (`wreq` default or `ureq`), chrome profile, proxy, identity retry, and the browser step.
//! `[tools]` defer names tools that a schema-deferring host should load on demand.
//!

use super::redis::RedisSections;
use crate::core::config::{home_dir, resolve_path};
use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::OnceLock;

pub use super::redis::RedisTarget;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CompressMode {
    // 기존 envelope (structuredContent JSON)
    #[default]
    Off,
    // 본문 평문 + 메타 한 줄
    Lossless,
}
impl CompressMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Lossless => "lossless",
        }
    }
}
// 비밀번호 출처 (우선순위 Env > Dpapi > Plain)
#[derive(Clone, Default, Eq, PartialEq)]
pub enum PasswordSource {
    #[default]
    Unset,
    Env(String),
    Dpapi(PathBuf),
    Plain(String),
}
// 평문 비노출 Debug
impl fmt::Debug for PasswordSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unset => formatter.write_str("Unset"),
            Self::Env(name) => write!(formatter, "Env({name:?})"),
            Self::Dpapi(path) => write!(formatter, "Dpapi({path:?})"),
            Self::Plain(_) => formatter.write_str("Plain(<redacted>)"),
        }
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MysqlSettings {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: Option<String>,
    pub password: PasswordSource,
    pub connect_timeout_ms: u64,
    // 호출 인자 상한 겸용
    pub query_timeout_ms: u64,
    pub max_rows: usize,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebSettings {
    pub transport: String,
    pub profile: String,
    pub proxy: Option<String>,
    pub identity_retry: bool,
    // 막힌 페이지용 브라우저 (페이지 스크립트 실행)
    pub browser: bool,
}
impl Default for WebSettings {
    fn default() -> Self {
        Self {
            transport: DEFAULT_WEB_TRANSPORT.to_string(),
            profile: DEFAULT_WEB_PROFILE.to_string(),
            proxy: None,
            identity_retry: true,
            browser: false,
        }
    }
}
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Settings {
    // None = 호스트 기본값
    pub compress: Option<CompressMode>,
    pub max_output_bytes: Option<usize>,
    // None = query-mysql-readonly 끔
    pub mysql: Option<MysqlSettings>,
    // 비어 있으면 run-redis-command 끔
    pub redis: Vec<RedisTarget>,
    pub web: WebSettings,
    // 처음부터 싣지 않을 도구 이름
    pub deferred_tools: Vec<String>,
}
const DEFAULT_MYSQL_PORT: u64 = 3306;
const DEFAULT_MYSQL_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_MYSQL_MAX_ROWS: u64 = 1_000;
const DEFAULT_WEB_TRANSPORT: &str = "wreq";
const DEFAULT_WEB_PROFILE: &str = "chrome149";
static SETTINGS: OnceLock<Settings> = OnceLock::new();

// 1. Settings access ----------------------------------------------------------
pub fn settings() -> &'static Settings {
    SETTINGS.get_or_init(load_settings)
}
pub fn config_path() -> Option<PathBuf> {
    let Some(raw_path) = env::var_os("RUST_FS_MCP_CONFIG") else {
        return home_dir().map(|home| home.join(".config").join("rust-fs-mcp").join("config.toml"));
    };
    let raw_path = raw_path.to_string_lossy();
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return None;
    }
    resolve_path(trimmed).ok()
}
fn load_settings() -> Settings {
    let Some(path) = config_path() else {
        return Settings::default();
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Settings::default(),
        Err(error) => {
            eprintln!(
                "rust-fs-mcp: config read failed ({}): {error}",
                path.display()
            );
            return Settings::default();
        }
    };
    let (settings, warnings) = parse_settings(&text);
    for warning in warnings {
        eprintln!("rust-fs-mcp: {}: {warning}", path.display());
    }
    settings
}

// 2. TOML subset parser -------------------------------------------------------
pub fn parse_settings(text: &str) -> (Settings, Vec<String>) {
    let mut settings = Settings::default();
    let mut warnings = Vec::new();
    let mut section = String::new();
    let mut mysql_listed = false;
    let mut mysql_texts: BTreeMap<&str, String> = BTreeMap::new();
    let mut mysql_numbers: BTreeMap<&str, u64> = BTreeMap::new();
    let mut redis_sections = RedisSections::default();
    for (index, raw_line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line_no = index + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(name) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            section = name.trim().to_string();
            continue;
        }
        let Some((key, raw_value)) = line.split_once('=') else {
            warnings.push(format!("line {line_no}: expected `key = value`"));
            continue;
        };
        let key = key.trim();
        // 오타 줄의 값 조각 비노출
        let is_plain_key = key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
        let key = if is_plain_key { key } else { "<hidden>" };
        let raw_value = raw_value.trim();
        match (section.as_str(), key) {
            ("output", "compress") => match parse_string(raw_value) {
                Some("off") => settings.compress = Some(CompressMode::Off),
                Some("lossless") => settings.compress = Some(CompressMode::Lossless),
                _ => warnings.push(format!(
                    "line {line_no}: output.compress must be \"off\" or \"lossless\""
                )),
            },
            ("output", "max_bytes") => match raw_value.replace('_', "").parse::<usize>() {
                Ok(bytes) => settings.max_output_bytes = Some(bytes),
                Err(_) => warnings.push(format!(
                    "line {line_no}: output.max_bytes must be a positive integer"
                )),
            },
            (
                "mysql",
                "host" | "user" | "database" | "password_env" | "password_dpapi" | "password",
            ) => {
                mysql_listed = true;
                // 비밀번호 공백 보존
                match parse_string(raw_value) {
                    Some(text) if key == "password" => {
                        mysql_texts.insert(key, text.to_string());
                    }
                    Some(text) if !text.trim().is_empty() => {
                        mysql_texts.insert(key, text.trim().to_string());
                    }
                    _ => warnings.push(format!(
                        "line {line_no}: mysql.{key} must be a non-empty string"
                    )),
                }
            }
            ("mysql", "port" | "connect_timeout_ms" | "query_timeout_ms" | "max_rows") => {
                mysql_listed = true;
                match raw_value.replace('_', "").parse::<u64>() {
                    Ok(number) if number > 0 => {
                        mysql_numbers.insert(key, number);
                    }
                    _ => warnings.push(format!(
                        "line {line_no}: mysql.{key} must be a positive integer"
                    )),
                }
            }
            ("web", "transport") => match parse_string(raw_value) {
                Some("wreq") => settings.web.transport = "wreq".to_string(),
                Some("ureq") => settings.web.transport = "ureq".to_string(),
                _ => warnings.push(format!(
                    "line {line_no}: web.transport must be \"wreq\" or \"ureq\""
                )),
            },
            ("web", "profile") => match parse_string(raw_value) {
                Some(text)
                    if text.strip_prefix("chrome").is_some_and(|digits| {
                        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
                    }) =>
                {
                    settings.web.profile = text.to_string();
                }
                _ => warnings.push(format!(
                    "line {line_no}: web.profile must be chrome<digits> such as chrome148 or chrome149"
                )),
            },
            ("web", "proxy") => match parse_string(raw_value) {
                Some(text) if !text.trim().is_empty() => {
                    settings.web.proxy = Some(text.trim().to_string());
                }
                Some(_) => settings.web.proxy = None,
                None => warnings.push(format!("line {line_no}: web.proxy must be a string")),
            },
            ("web", "identity_retry") => match raw_value {
                "true" => settings.web.identity_retry = true,
                "false" => settings.web.identity_retry = false,
                _ => warnings.push(format!(
                    "line {line_no}: web.identity_retry must be true or false"
                )),
            },
            ("web", "browser") => match raw_value {
                "true" => settings.web.browser = true,
                "false" => settings.web.browser = false,
                _ => warnings.push(format!("line {line_no}: web.browser must be true or false")),
            },
            ("tools", "defer") => match parse_string_list(raw_value) {
                Some(names) => settings.deferred_tools = names,
                None => warnings.push(format!(
                    "line {line_no}: tools.defer must be a one-line list such as [\"show-git-revision\", \"compare-two-files\"]"
                )),
            },
            (name, _) if RedisSections::claims(name) => {
                redis_sections.accept(name, key, raw_value, line_no, &mut warnings);
            }
            _ => warnings.push(format!(
                "line {line_no}: unknown key `{section}.{key}` ignored"
            )),
        }
    }
    if mysql_listed {
        // 1. 비밀번호 출처
        let password = if let Some(name) = mysql_texts.remove("password_env") {
            PasswordSource::Env(name)
        } else if let Some(sealed_text) = mysql_texts.remove("password_dpapi") {
            match resolve_path(&sealed_text) {
                Ok(sealed_path) => PasswordSource::Dpapi(sealed_path),
                Err(error) => {
                    warnings.push(format!(
                        "mysql.password_dpapi `{sealed_text}` unresolved: {error}"
                    ));
                    PasswordSource::Unset
                }
            }
        } else {
            mysql_texts
                .remove("password")
                .map_or(PasswordSource::Unset, PasswordSource::Plain)
        };

        // 2. 필수 키와 범위
        let number_or =
            |key: &str, default: u64| mysql_numbers.get(key).copied().unwrap_or(default);
        let port = u16::try_from(number_or("port", DEFAULT_MYSQL_PORT));
        match (mysql_texts.remove("host"), mysql_texts.remove("user"), port) {
            (Some(host), Some(user), Ok(port)) => {
                settings.mysql = Some(MysqlSettings {
                    host,
                    port,
                    user,
                    database: mysql_texts.remove("database"),
                    password,
                    connect_timeout_ms: number_or("connect_timeout_ms", DEFAULT_MYSQL_TIMEOUT_MS),
                    query_timeout_ms: number_or("query_timeout_ms", DEFAULT_MYSQL_TIMEOUT_MS),
                    max_rows: usize::try_from(number_or("max_rows", DEFAULT_MYSQL_MAX_ROWS))
                        .unwrap_or(usize::MAX),
                });
            }
            (_, _, Err(_)) => {
                warnings.push("mysql.port must be between 1 and 65535".to_string());
            }
            _ => warnings.push(
                "mysql.host and mysql.user are required; query-mysql-readonly stays off"
                    .to_string(),
            ),
        }
    }
    settings.redis = redis_sections.finish(&mut warnings);
    (settings, warnings)
}
// 따옴표 밖 `#` 이후 제거
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (offset, ch) in line.char_indices() {
        match (quote, ch) {
            (None, '"' | '\'') => quote = Some(ch),
            (Some(open), _) if ch == open => quote = None,
            (None, '#') => return &line[..offset],
            _ => {}
        }
    }
    line
}
pub(super) fn parse_string(raw_value: &str) -> Option<&str> {
    let inner = raw_value
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'));
    inner.or_else(|| {
        raw_value
            .strip_prefix('\'')
            .and_then(|rest| rest.strip_suffix('\''))
    })
}
// 한 줄 문자열 배열 (끝 쉼표 허용)
fn parse_string_list(raw_value: &str) -> Option<Vec<String>> {
    let inner = raw_value.strip_prefix('[')?.strip_suffix(']')?.trim();
    let inner = inner.strip_suffix(',').unwrap_or(inner);
    if inner.is_empty() {
        return Some(Vec::new());
    }
    inner
        .split(',')
        .map(|entry| parse_string(entry.trim()).map(|name| name.trim().to_string()))
        .collect()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_deferred_tools() {
        let text = "[tools]\ndefer = [\"show-git-revision\", 'compare-two-files',] # on demand\n";
        let (settings, warnings) = parse_settings(text);
        assert_eq!(
            settings.deferred_tools,
            ["show-git-revision", "compare-two-files"]
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let (settings, warnings) = parse_settings("[tools]\ndefer = []\n");
        assert!(settings.deferred_tools.is_empty() && warnings.is_empty());
        for broken in [
            "\"show-git-revision\"",
            "[show-git-revision]",
            "[\"show-git-revision\"",
            "[\"a\",,\"b\"]",
        ] {
            let (settings, warnings) = parse_settings(&format!("[tools]\ndefer = {broken}\n"));
            assert!(settings.deferred_tools.is_empty(), "{broken}");
            assert_eq!(warnings.len(), 1, "{broken} {warnings:?}");
        }
    }
    #[test]
    fn parses_output_section() {
        let text = "\u{feff}# rust-fs-mcp\n[output]\ncompress = \"lossless\" # 본문 평문\nmax_bytes = 40_000\n";
        let (settings, warnings) = parse_settings(text);
        assert_eq!(settings.compress, Some(CompressMode::Lossless));
        assert_eq!(settings.max_output_bytes, Some(40_000));
        assert!(warnings.is_empty(), "{warnings:?}");
    }
    #[test]
    fn keeps_defaults_and_warns_on_invalid_entries() {
        let text = "[output]\ncompress = \"max\"\nmax_bytes = -1\nbroken line\n[other]\nkey = 1\n";
        let (settings, warnings) = parse_settings(text);
        assert_eq!(settings, Settings::default());
        assert_eq!(warnings.len(), 4, "{warnings:?}");
    }
    #[test]
    fn unknown_key_warning_hides_text_that_is_not_a_plain_key() {
        // 주소에 로그인 정보가 든 글자를 소스에 남기지 않는다
        let login = "DUMMY:DUMMY";
        let text = format!(
            "[web]\nproxy : \"http://{login}@h/?x=1\"\ntimeout-ms_2 = 1\n[redis]\npassword : DUMMY==\n"
        );
        let (_, warnings) = parse_settings(&text);
        assert!(
            warnings.iter().all(|warning| !warning.contains("DUMMY")),
            "{warnings:?}"
        );
        assert_eq!(
            warnings[..2],
            [
                "line 2: unknown key `web.<hidden>` ignored",
                "line 3: unknown key `web.timeout-ms_2` ignored",
            ]
        );
    }
    #[test]
    fn empty_text_uses_defaults() {
        let (settings, warnings) = parse_settings("");
        assert!(settings.compress.is_none());
        assert!(settings.max_output_bytes.is_none());
        assert!(warnings.is_empty());
    }
    #[test]
    fn explicit_off_differs_from_unset() {
        let (settings, warnings) = parse_settings("[output]\ncompress = \"off\"\n");
        assert_eq!(settings.compress, Some(CompressMode::Off));
        assert!(warnings.is_empty(), "{warnings:?}");
    }
    #[test]
    fn parses_mysql_section() {
        let text = "[mysql]\nhost = \"db.example.invalid\"\nport = 3307\nuser = 'reader'\ndatabase = \"sample\"\npassword_env = \"SAMPLE_DB_PASS\"\npassword = \"ignored\"\nquery_timeout_ms = 5_000\nmax_rows = 200\n";
        let (settings, warnings) = parse_settings(text);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            settings.mysql,
            Some(MysqlSettings {
                host: "db.example.invalid".to_string(),
                port: 3307,
                user: "reader".to_string(),
                database: Some("sample".to_string()),
                password: PasswordSource::Env("SAMPLE_DB_PASS".to_string()),
                connect_timeout_ms: 10_000,
                query_timeout_ms: 5_000,
                max_rows: 200,
            })
        );
    }
    #[test]
    fn mysql_needs_host_and_user() {
        let (settings, warnings) = parse_settings("[mysql]\nhost = \"db.example.invalid\"\n");
        assert!(settings.mysql.is_none());
        assert_eq!(warnings.len(), 1, "{warnings:?}");

        let text = "[mysql]\nhost = \"h\"\nuser = \"u\"\nport = 70000\nmax_rows = 0\n";
        let (settings, warnings) = parse_settings(text);
        assert!(settings.mysql.is_none());
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }
    #[test]
    fn plain_password_stays_out_of_debug_output() {
        let text = "[mysql]\nhost = \"h\"\nuser = \"u\"\npassword = ' dummy-sentinel '\n";
        let (settings, warnings) = parse_settings(text);
        assert!(warnings.is_empty(), "{warnings:?}");
        let mysql = settings.mysql.clone().unwrap();
        assert_eq!(
            mysql.password,
            PasswordSource::Plain(" dummy-sentinel ".to_string())
        );
        assert!(!format!("{settings:?}").contains("dummy-sentinel"));
    }
    #[test]
    fn web_defaults_without_section() {
        let (settings, warnings) = parse_settings("");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            settings.web,
            WebSettings {
                transport: "wreq".to_string(),
                profile: "chrome149".to_string(),
                proxy: None,
                identity_retry: true,
                browser: false,
            }
        );
    }
    #[test]
    fn parses_web_section() {
        let text = "[web]\ntransport = \"ureq\"\nprofile = \"chrome148\"\nproxy = \"http://127.0.0.1:8080\"\nidentity_retry = false\nbrowser = true\n";
        let (settings, warnings) = parse_settings(text);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            settings.web,
            WebSettings {
                transport: "ureq".to_string(),
                profile: "chrome148".to_string(),
                proxy: Some("http://127.0.0.1:8080".to_string()),
                identity_retry: false,
                browser: true,
            }
        );
    }
    #[test]
    fn web_proxy_empty_is_none() {
        let (settings, warnings) = parse_settings("[web]\nproxy = \"\"\n");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(settings.web.proxy, None);

        let (settings, warnings) = parse_settings("[web]\nproxy = \"   \"\n");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(settings.web.proxy, None);

        let (settings, warnings) = parse_settings("[web]\nproxy = ' socks5://127.0.0.1:1080 '\n");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            settings.web.proxy,
            Some("socks5://127.0.0.1:1080".to_string())
        );
    }
    #[test]
    fn web_invalid_values_keep_defaults_and_warn() {
        let text = "[web]\ntransport = \"curl\"\nprofile = \"safari\"\nproxy = 8080\nidentity_retry = \"yes\"\nbrowser = 1\n";
        let (settings, warnings) = parse_settings(text);
        assert_eq!(settings.web, WebSettings::default());
        assert_eq!(warnings.len(), 5, "{warnings:?}");
        assert!(warnings[0].contains("web.transport"), "{warnings:?}");
        assert!(warnings[1].contains("web.profile"), "{warnings:?}");
        assert!(warnings[2].contains("web.proxy"), "{warnings:?}");
        assert!(warnings[3].contains("web.identity_retry"), "{warnings:?}");
        assert!(warnings[4].contains("web.browser"), "{warnings:?}");
    }
    #[test]
    fn web_profile_accepts_chrome_digits() {
        let (settings, warnings) = parse_settings("[web]\nprofile = \"chrome159\"\n");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(settings.web.profile, "chrome159");

        let (settings, warnings) = parse_settings("[web]\nprofile = \"chrome\"\n");
        assert_eq!(settings.web.profile, "chrome149");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }
}
