//! profile.rs
//! core::web::profile
//!
//! Browser-emulation profiles for the wreq transport: maps the configured profile to a
//! wreq-util emulation and resolves a coherent request header set with its source recorded.
//!

use std::sync::OnceLock;

use wreq::header::{HeaderMap, HeaderValue};
use wreq_util::{Emulation as UtilEmulation, Platform, Profile as UtilProfile};

use super::http::DEFAULT_USER_AGENT;

// 1. Profiles -----------------------------------------------------------------
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Profile {
    Chrome148,
    Chrome149,
    Safari26,
}
impl Profile {
    pub(super) fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("chrome148") {
            return Self::Chrome148;
        }
        Self::Chrome149
    }
    pub(super) fn alternate(self) -> Self {
        match self {
            Self::Chrome148 => Self::Chrome149,
            Self::Chrome149 => Self::Chrome148,
            Self::Safari26 => Self::Chrome149,
        }
    }
    pub(super) fn util(self) -> UtilProfile {
        match self {
            Self::Chrome148 => UtilProfile::Chrome148,
            Self::Chrome149 => UtilProfile::Chrome149,
            Self::Safari26 => UtilProfile::Safari26_4,
        }
    }
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Chrome148 => "chrome148",
            Self::Chrome149 => "chrome149",
            Self::Safari26 => "safari26",
        }
    }
}

// 2. Header resolution --------------------------------------------------------
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HeaderSource {
    Profile,
    CustomMatched(Profile),
    CustomUnmatched,
}
pub(super) struct ResolvedHeaders {
    pub headers: HeaderMap,
    pub source: HeaderSource,
    pub profile: Profile,
}

// 커스텀 UA가 아는 Chrome 메이저나 Safari 26과 맞으면 그 프로필 힌트를 유지하고,
// 아니면 클라이언트 힌트 세 헤더를 지운다.
pub(super) fn resolve_headers(
    profile: Profile,
    requested_agent: Option<&str>,
) -> Result<ResolvedHeaders, String> {
    let Some(agent) = requested_agent
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Ok(profile_headers(profile));
    };
    let profile_agent = base_headers(profile)
        .get("user-agent")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if agent == DEFAULT_USER_AGENT || agent == profile_agent {
        return Ok(profile_headers(profile));
    }

    // UA 헤더 주입 차단 (CR/LF 포함 값 거부)
    let agent_value =
        HeaderValue::from_str(agent).map_err(|_| "Invalid User-Agent header value".to_string())?;

    // 커스텀 UA 메이저별 힌트 일치 여부
    let matched = match chrome_major(agent) {
        Some(148) => Some(Profile::Chrome148),
        Some(149) => Some(Profile::Chrome149),
        _ => is_desktop_safari26(agent).then_some(Profile::Safari26),
    };
    if let Some(matched) = matched {
        let mut resolved = ResolvedHeaders {
            headers: base_headers(matched).clone(),
            source: HeaderSource::CustomMatched(matched),
            profile: matched,
        };
        resolved.headers.insert("user-agent", agent_value);
        return Ok(resolved);
    }
    let mut resolved = profile_headers(profile);
    resolved.source = HeaderSource::CustomUnmatched;
    resolved.headers.remove("sec-ch-ua");
    resolved.headers.remove("sec-ch-ua-mobile");
    resolved.headers.remove("sec-ch-ua-platform");
    resolved.headers.insert("user-agent", agent_value);
    Ok(resolved)
}
fn chrome_major(agent: &str) -> Option<u16> {
    let lowered = agent.to_ascii_lowercase();
    let other_browser = lowered.contains("edg/")
        || lowered.contains("edga/")
        || lowered.contains("edgios/")
        || lowered.contains("opr/")
        || lowered.contains("edge/");
    if other_browser {
        return None;
    }
    let index = lowered.find("chrome/")?;
    let tail = &lowered[index + "chrome/".len()..];
    let digits: String = tail.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u16>().ok()
}
fn is_desktop_safari26(agent: &str) -> bool {
    agent.starts_with("Mozilla/5.0 (Macintosh;")
        && agent.contains(" Version/26.")
        && agent.contains(" Safari/")
}
pub(super) fn profile_headers(profile: Profile) -> ResolvedHeaders {
    ResolvedHeaders {
        headers: base_headers(profile).clone(),
        source: HeaderSource::Profile,
        profile,
    }
}
static BASE_CHROME148: OnceLock<HeaderMap> = OnceLock::new();
static BASE_CHROME149: OnceLock<HeaderMap> = OnceLock::new();
static BASE_SAFARI26: OnceLock<HeaderMap> = OnceLock::new();

fn base_headers(profile: Profile) -> &'static HeaderMap {
    let bucket = match profile {
        Profile::Chrome148 => &BASE_CHROME148,
        Profile::Chrome149 => &BASE_CHROME149,
        Profile::Safari26 => &BASE_SAFARI26,
    };
    bucket.get_or_init(|| {
        let emulation = UtilEmulation::builder()
            .profile(profile.util())
            .platform(Platform::Windows)
            .http2(true)
            .headers(true)
            .build();
        profile.util().match_emulation(emulation).headers
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::web::fallback::SECOND_USER_AGENT;

    #[test]
    fn profile_headers_match_chrome_major_hints() {
        for (profile, major, sec_ch_ua) in [
            (
                Profile::Chrome149,
                "149",
                "\"Google Chrome\";v=\"149\", \"Chromium\";v=\"149\", \"Not)A;Brand\";v=\"24\"",
            ),
            (
                Profile::Chrome148,
                "148",
                "\"Chromium\";v=\"148\", \"Google Chrome\";v=\"148\", \"Not/A)Brand\";v=\"99\"",
            ),
        ] {
            let resolved = profile_headers(profile);
            assert_eq!(resolved.source, HeaderSource::Profile);
            assert_eq!(resolved.profile, profile);
            let headers = &resolved.headers;
            let agent = headers.get("user-agent").unwrap().to_str().unwrap();
            assert!(
                agent.starts_with("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/"),
                "{agent}"
            );
            assert!(
                agent.contains(&format!("Chrome/{major}.0.0.0 Safari/537.36")),
                "{agent}"
            );
            assert_eq!(
                headers.get("sec-ch-ua").unwrap().to_str().unwrap(),
                sec_ch_ua
            );
            assert_eq!(
                headers.get("sec-ch-ua-mobile").unwrap().to_str().unwrap(),
                "?0"
            );
            assert_eq!(
                headers.get("sec-ch-ua-platform").unwrap().to_str().unwrap(),
                "\"Windows\""
            );
            assert_eq!(
                headers.get("accept-language").unwrap().to_str().unwrap(),
                "en-US,en;q=0.9"
            );
            assert_eq!(
                headers.get("accept-encoding").unwrap().to_str().unwrap(),
                "gzip, deflate, br, zstd"
            );
            assert_eq!(
                headers
                    .get("upgrade-insecure-requests")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "1"
            );
            assert_eq!(
                headers.get("sec-fetch-mode").unwrap().to_str().unwrap(),
                "navigate"
            );
            assert_eq!(
                headers.get("sec-fetch-dest").unwrap().to_str().unwrap(),
                "document"
            );
            assert_eq!(
                headers.get("sec-fetch-site").unwrap().to_str().unwrap(),
                "none"
            );
            assert_eq!(
                headers.get("sec-fetch-user").unwrap().to_str().unwrap(),
                "?1"
            );
            assert!(
                headers
                    .get("accept")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .starts_with("text/html,application/xhtml+xml,application/xml;q=0.9")
            );
            assert_eq!(headers.get("priority").unwrap().to_str().unwrap(), "u=0, i");
        }
    }
    #[test]
    fn sentinel_and_profile_user_agents_use_profile_headers() {
        let profile_agent = profile_headers(Profile::Chrome149)
            .headers
            .get("user-agent")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        for requested in [
            None,
            Some(""),
            Some("   "),
            Some(DEFAULT_USER_AGENT),
            Some(profile_agent.as_str()),
        ] {
            let resolved = resolve_headers(Profile::Chrome149, requested).unwrap();
            assert_eq!(resolved.source, HeaderSource::Profile);
            assert_eq!(resolved.profile, Profile::Chrome149);
            assert_eq!(
                resolved
                    .headers
                    .get("user-agent")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                profile_agent
            );
            assert!(resolved.headers.contains_key("sec-ch-ua"));
        }
    }
    #[test]
    fn custom_unknown_user_agent_drops_client_hints() {
        for agent in [
            "MyCustomAgent/2.0",
            "Mozilla/5.0 (X11; Linux x86_64; rv:130.0) Gecko/20100101 Firefox/130.0",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36 Edg/149.0.0.0",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
        ] {
            let resolved = resolve_headers(Profile::Chrome149, Some(agent)).unwrap();
            assert_eq!(resolved.source, HeaderSource::CustomUnmatched, "{agent}");
            assert_eq!(resolved.profile, Profile::Chrome149);
            assert_eq!(
                resolved
                    .headers
                    .get("user-agent")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                agent
            );
            assert!(
                resolved
                    .headers
                    .keys()
                    .all(|key| !key.as_str().starts_with("sec-ch-ua")),
                "{agent}"
            );
            assert!(resolved.headers.contains_key("accept-language"), "{agent}");
            assert!(resolved.headers.contains_key("sec-fetch-mode"), "{agent}");
        }
    }
    #[test]
    fn edge_android_and_ios_user_agents_drop_client_hints() {
        for agent in [
            "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Mobile Safari/537.36 EdgA/149.0.0.0",
            "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1 EdgiOS/149.0.0.0",
        ] {
            let resolved = resolve_headers(Profile::Chrome149, Some(agent)).unwrap();
            assert_eq!(resolved.source, HeaderSource::CustomUnmatched, "{agent}");
            assert_eq!(resolved.profile, Profile::Chrome149);
            assert!(
                resolved
                    .headers
                    .keys()
                    .all(|key| !key.as_str().starts_with("sec-ch-ua")),
                "{agent}"
            );
        }
    }
    #[test]
    fn custom_chrome_user_agent_keeps_matching_profile_hints() {
        let agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.7000.10 Safari/537.36";
        let resolved = resolve_headers(Profile::Chrome149, Some(agent)).unwrap();
        assert_eq!(
            resolved.source,
            HeaderSource::CustomMatched(Profile::Chrome148)
        );
        assert_eq!(resolved.profile, Profile::Chrome148);
        assert_eq!(
            resolved
                .headers
                .get("user-agent")
                .unwrap()
                .to_str()
                .unwrap(),
            agent
        );
        assert_eq!(
            resolved.headers.get("sec-ch-ua").unwrap().to_str().unwrap(),
            "\"Chromium\";v=\"148\", \"Google Chrome\";v=\"148\", \"Not/A)Brand\";v=\"99\""
        );
        assert_eq!(
            resolved
                .headers
                .get("sec-ch-ua-platform")
                .unwrap()
                .to_str()
                .unwrap(),
            "\"Windows\""
        );
    }
    #[test]
    fn second_identity_is_a_coherent_safari() {
        let resolved = resolve_headers(Profile::Chrome149, Some(SECOND_USER_AGENT)).unwrap();
        assert_eq!(
            resolved.source,
            HeaderSource::CustomMatched(Profile::Safari26)
        );
        assert_eq!(resolved.profile, Profile::Safari26);
        let base_agent = base_headers(Profile::Safari26).get("user-agent").unwrap();
        assert_eq!(base_agent, SECOND_USER_AGENT);
        assert_eq!(resolved.headers.get("user-agent").unwrap(), base_agent);
        assert!(
            resolved
                .headers
                .keys()
                .all(|key| !key.as_str().starts_with("sec-ch-ua"))
        );
        // iPhone Safari와 다른 메이저는 데스크톱 Safari 26으로 보지 않는다
        for agent in [
            "Mozilla/5.0 (iPhone; CPU iPhone OS 26_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.1 Mobile/15E148 Safari/604.1",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.2 Safari/605.1.15",
        ] {
            let resolved = resolve_headers(Profile::Chrome149, Some(agent)).unwrap();
            assert_eq!(resolved.source, HeaderSource::CustomUnmatched, "{agent}");
        }
    }
    #[test]
    fn rejects_user_agent_header_injection() {
        assert!(resolve_headers(Profile::Chrome149, Some("bad\r\nX-Injected: 1")).is_err());
        assert!(resolve_headers(Profile::Chrome149, Some("bad\u{0}agent")).is_err());
    }
    #[test]
    fn parses_profile_names_and_alternates() {
        assert_eq!(Profile::parse("chrome148"), Profile::Chrome148);
        assert_eq!(Profile::parse("  CHROME148 "), Profile::Chrome148);
        assert_eq!(Profile::parse("chrome149"), Profile::Chrome149);
        assert_eq!(Profile::parse("chrome150"), Profile::Chrome149);
        assert_eq!(Profile::parse(""), Profile::Chrome149);
        assert_eq!(Profile::Chrome149.alternate(), Profile::Chrome148);
        assert_eq!(Profile::Chrome148.alternate(), Profile::Chrome149);
        assert_eq!(Profile::Chrome149.key(), "chrome149");
        assert_eq!(Profile::Chrome148.key(), "chrome148");
    }
}
