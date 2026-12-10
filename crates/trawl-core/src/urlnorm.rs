//! URL canonicalisation and crawler-trap heuristics.
//!
//! Two URLs that point at the same document should produce the same
//! fingerprint, otherwise the crawler pays for the same page twice. We
//! normalise conservatively: only transformations that are safe on the real
//! web (fragment removal, tracking/session parameter removal, query sorting).

use url::Url;
use xxhash_rust::xxh3::xxh3_64;

/// Query parameters that never change page content but explode the URL space.
const STRIP_PARAMS: &[&str] = &[
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_term",
    "utm_content",
    "utm_id",
    "gclid",
    "fbclid",
    "msclkid",
    "mc_cid",
    "mc_eid",
    "ref",
    "ref_src",
    "sessionid",
    "session_id",
    "sid",
    "phpsessid",
    "jsessionid",
    "aspsessionid",
];

pub const MAX_URL_LEN: usize = 2048;

/// Resolve `href` against `base` and return the canonical form, or `None` if
/// the link is not crawlable (mailto:, javascript:, too long, ...).
pub fn normalize(base: &Url, href: &str) -> Option<Url> {
    let href = href.trim();
    if href.is_empty() || href.starts_with('#') {
        return None;
    }
    let mut url = base.join(href).ok()?;
    canonicalize(&mut url)?;
    Some(url)
}

/// Canonicalise an absolute URL in place. Returns `None` if it is not crawlable.
pub fn canonicalize(url: &mut Url) -> Option<()> {
    match url.scheme() {
        "http" | "https" => {}
        _ => return None,
    }
    url.host_str()?;
    url.set_fragment(None);
    // jsessionid often lives in the path: /page;jsessionid=ABC
    if let Some(idx) = url.path().to_ascii_lowercase().find(";jsessionid=") {
        let p = url.path()[..idx].to_string();
        url.set_path(&p);
    }
    if url.query().is_some() {
        let mut pairs: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| {
                let k = k.to_ascii_lowercase();
                !STRIP_PARAMS.contains(&k.as_str()) && !k.starts_with("utm_")
            })
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if pairs.is_empty() {
            url.set_query(None);
        } else {
            pairs.sort();
            url.query_pairs_mut().clear().extend_pairs(pairs);
        }
    }
    if url.as_str().len() > MAX_URL_LEN {
        return None;
    }
    Some(())
}

/// 64-bit fingerprint of a canonical URL.
#[inline]
pub fn fingerprint(url: &str) -> u64 {
    xxh3_64(url.as_bytes())
}

/// The politeness key for a URL: host plus explicit port. All rate limiting
/// and robots.txt state is keyed by this.
pub fn host_key(url: &Url) -> String {
    let host = url.host_str().unwrap_or("");
    match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    }
}

/// Heuristic probability (0..1) that a URL is part of a crawler trap:
/// infinite calendars, recursive paths, parameter explosions.
pub fn trap_score(url: &Url) -> f32 {
    let mut score: f32 = 0.0;
    let path = url.path();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

    // Deep paths are rarely where the good content lives.
    if segs.len() > 8 {
        score += 0.3 + 0.05 * (segs.len() - 8) as f32;
    }
    // Recursive structure: the same segment repeated (/a/b/a/b/a/b).
    let mut counts = std::collections::HashMap::new();
    for s in &segs {
        *counts.entry(*s).or_insert(0u32) += 1;
    }
    if counts.values().any(|&c| c >= 3) {
        score += 0.5;
    }
    // Calendar pattern: a run of numeric segments that look like y/m(/d).
    let numeric_run = segs
        .windows(2)
        .filter(|w| is_year(w[0]) && is_small_num(w[1]))
        .count();
    if numeric_run > 0 {
        score += 0.25;
        // Years far from the present are almost always generated links.
        if segs
            .iter()
            .filter_map(|s| s.parse::<u32>().ok())
            .any(|y| (1000..=9999).contains(&y) && !(1990..=2035).contains(&y))
        {
            score += 0.5;
        }
    }
    let nparams = url.query_pairs().count();
    if nparams > 3 {
        score += 0.15 * (nparams - 3) as f32;
    }
    if url.as_str().len() > 200 {
        score += 0.2;
    }
    score.min(1.0)
}

fn is_year(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit())
}
fn is_small_num(s: &str) -> bool {
    (1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(base: &str, href: &str) -> Option<String> {
        normalize(&Url::parse(base).unwrap(), href).map(|u| u.to_string())
    }

    #[test]
    fn strips_fragments_tracking_and_sorts_query() {
        assert_eq!(
            n("http://a.com/x", "/p?b=2&utm_source=tw&a=1#top").as_deref(),
            Some("http://a.com/p?a=1&b=2")
        );
        assert_eq!(
            n("http://a.com/x", "/p?sid=123").as_deref(),
            Some("http://a.com/p")
        );
        assert_eq!(
            n("http://A.COM:80/x", "y").as_deref(),
            Some("http://a.com/y")
        );
        assert_eq!(
            n("http://a.com/", "/p;jsessionid=XYZ").as_deref(),
            Some("http://a.com/p")
        );
    }

    #[test]
    fn rejects_non_http() {
        assert!(n("http://a.com/", "mailto:x@y.com").is_none());
        assert!(n("http://a.com/", "javascript:void(0)").is_none());
        assert!(n("http://a.com/", "#frag").is_none());
    }

    #[test]
    fn trap_scores() {
        let t = |u: &str| trap_score(&Url::parse(u).unwrap());
        assert!(t("http://a.com/blog/how-to-build-a-crawler") < 0.1);
        assert!(t("http://a.com/cal/2026/05/") >= 0.25);
        assert!(t("http://a.com/cal/4123/05/") >= 0.7);
        assert!(t("http://a.com/a/b/a/b/a/b/a") >= 0.5);
    }

    #[test]
    fn host_key_keeps_port() {
        let u = Url::parse("http://site1.sim:8800/p").unwrap();
        assert_eq!(host_key(&u), "site1.sim:8800");
    }
}
