//! Two routing decisions made on every fetched page:
//!
//! 1. Does it need a real browser? Rendering costs 50-100x a plain fetch, so
//!    we only send pages whose static HTML looks like an empty SPA shell.
//! 2. Is it an anti-bot challenge? If so we back off the host and do not
//!    index the page. Trawl does not try to solve or evade challenges.

use crate::parse::PageFeatures;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RenderDecision {
    pub render: bool,
    pub score: f32,
}

/// Score how likely the static HTML is a client-rendered shell.
pub fn needs_render(f: &PageFeatures, raw_html: &str) -> RenderDecision {
    let mut score: f32 = 0.0;
    if f.empty_mount_point {
        score += 0.45;
    }
    if f.noscript_js_hint {
        score += 0.3;
    }
    if f.text_len < 200 {
        score += 0.2;
    }
    if f.script_count > 0 && f.text_len < 500 {
        score += 0.1;
    }
    // Framework hydration payloads.
    let head = &raw_html[..raw_html.len().min(64 * 1024)];
    if head.contains("__NEXT_DATA__")
        || head.contains("window.__NUXT__")
        || head.contains("data-reactroot")
    {
        score += 0.15;
    }
    // Plenty of server-rendered text means the page is already usable.
    if f.text_len > 1500 {
        score -= 0.6;
    }
    let score = score.clamp(0.0, 1.0);
    RenderDecision {
        render: score >= 0.6,
        score,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengeKind {
    /// Interstitial JS/CAPTCHA challenge.
    Interstitial,
    /// Hard block page (403 with a WAF signature).
    Blocked,
}

const MARKERS: &[&str] = &[
    "challenge-platform",
    "cf-chl",
    "just a moment...",
    "checking your browser",
    "captcha",
    "px-captcha",
    "_incapsula_resource",
    "datadome",
    "attention required",
    "access denied",
    "verify you are human",
];

pub fn detect_challenge(status: u16, body: &str) -> Option<ChallengeKind> {
    if !matches!(status, 200 | 403 | 429 | 503) {
        return None;
    }
    // Challenge pages are small; large pages that merely mention "captcha"
    // (e.g. an article about CAPTCHAs) are not.
    if body.len() > 64 * 1024 {
        return None;
    }
    let lower = body.to_ascii_lowercase();
    let hits = MARKERS.iter().filter(|m| lower.contains(*m)).count();
    match (status, hits) {
        (_, 0) => None,
        (403, _) if lower.contains("access denied") || lower.contains("attention required") => {
            Some(ChallengeKind::Blocked)
        }
        (200, 1) => None, // one weak marker on a 200 is not enough
        _ => Some(ChallengeKind::Interstitial),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spa_shell_renders_article_does_not() {
        let shell = PageFeatures {
            empty_mount_point: true,
            noscript_js_hint: true,
            text_len: 30,
            script_count: 2,
            ..Default::default()
        };
        assert!(needs_render(&shell, "<div id=root></div>").render);
        let article = PageFeatures {
            text_len: 5000,
            script_count: 4,
            ..Default::default()
        };
        assert!(!needs_render(&article, "<p>...</p>").render);
    }

    #[test]
    fn challenge_detection() {
        let cf = "<html><title>Just a moment...</title><div id=challenge-platform></div></html>";
        assert_eq!(detect_challenge(503, cf), Some(ChallengeKind::Interstitial));
        assert_eq!(
            detect_challenge(403, "<h1>Access denied</h1>"),
            Some(ChallengeKind::Blocked)
        );
        assert_eq!(detect_challenge(200, "<p>How CAPTCHA works</p>"), None);
        assert_eq!(detect_challenge(404, cf), None);
    }
}
