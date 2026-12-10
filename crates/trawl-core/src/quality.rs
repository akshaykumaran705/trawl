//! Page quality model and expected-value scoring of fetches.
//!
//! The core idea: a crawler has a fixed fetch budget, so every fetch, whether
//! a brand-new URL or a recrawl, should be ranked by the *expected value* it
//! adds to the index:
//!
//! - new URL:  E[value] = predicted_quality(url) * (1 - P(trap))
//! - recrawl:  E[value] = quality(page) * P(page changed since last fetch)
//!
//! Both land in the same priority space, so discovery and freshness compete
//! for budget on equal terms instead of being tuned by hand.

use crate::parse::PageFeatures;

/// Observable-feature quality score in 0..1. Deliberately simple and
/// explainable: long, lexically varied, article-shaped pages with modest link
/// density score high; keyword-stuffed link farms score low.
pub fn page_quality(f: &PageFeatures) -> f32 {
    if f.word_count == 0 {
        return 0.0;
    }
    // Saturating length reward: ~0.5 at 150 words, ~0.9 at 600.
    let length = 1.0 - (-(f.word_count as f32) / 260.0).exp();
    // Lexical variety: stuffed pages repeat the same few words.
    let variety = ((f.unique_word_ratio - 0.15) / 0.35).clamp(0.0, 1.0);
    // Link density: share of visible text that is anchor text.
    let link_density = (f.link_text_len as f32 / f.text_len.max(1) as f32).clamp(0.0, 1.0);
    let density_penalty = ((link_density - 0.25) / 0.5).clamp(0.0, 1.0);
    let spam_penalty = (f.spam_term_ratio * 6.0).clamp(0.0, 1.0);
    let structure = 0.5 + 0.25 * f.has_title as u8 as f32 + 0.25 * f.has_article as u8 as f32;

    let q = length
        * (0.4 + 0.6 * variety)
        * structure
        * (1.0 - 0.8 * density_penalty)
        * (1.0 - spam_penalty);
    q.clamp(0.0, 1.0)
}

/// Inputs for predicting the value of a URL we have never fetched.
#[derive(Debug, Clone, Copy)]
pub struct LinkContext {
    pub parent_quality: f32,
    /// Running mean quality of pages already fetched from the target host,
    /// `None` if we have never fetched from it.
    pub host_quality: Option<f32>,
    pub anchor_words: usize,
    pub trap_score: f32,
    pub depth: u16,
    pub nofollow: bool,
    pub same_host: bool,
}

/// Expected value of fetching a new URL.
pub fn new_url_value(c: &LinkContext) -> f32 {
    // Unknown hosts get an optimistic prior so the crawler keeps exploring.
    let host = c.host_quality.unwrap_or(0.55);
    let anchor = (c.anchor_words as f32 / 4.0).min(1.0);
    // The host's track record dominates: a link farm stays a link farm no
    // matter how enticing the anchor text is.
    let mut v = (0.6 * host + 0.4 * c.parent_quality) * (0.8 + 0.2 * anchor);
    // Cross-host links from good pages are the main discovery channel.
    if !c.same_host && c.parent_quality > 0.5 {
        v += 0.05;
    }
    v *= 0.985f32.powi(c.depth as i32);
    if c.nofollow {
        v *= 0.7;
    }
    (v * (1.0 - c.trap_score)).clamp(0.0, 1.0)
}

/// Expected value of recrawling a page of known quality that changes as a
/// Poisson process with rate `lambda` (changes/sec), `age_s` after last fetch.
pub fn recrawl_value(quality: f32, lambda: f64, age_s: f64) -> f32 {
    let p_changed = 1.0 - (-lambda * age_s).exp();
    (quality as f64 * p_changed) as f32
}

/// Map a 0..1 score to an integer heap key (higher = sooner).
#[inline]
pub fn score_key(v: f32) -> u32 {
    (v.clamp(0.0, 1.0) * 1_000_000.0) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feats(words: usize, uniq: f32, link_text: usize, spam: f32, article: bool) -> PageFeatures {
        PageFeatures {
            word_count: words,
            text_len: words * 6,
            unique_word_ratio: uniq,
            link_text_len: link_text,
            spam_term_ratio: spam,
            has_title: true,
            has_article: article,
            ..Default::default()
        }
    }

    #[test]
    fn good_pages_beat_spam_and_stubs() {
        let article = page_quality(&feats(800, 0.55, 300, 0.0, true));
        let stub = page_quality(&feats(40, 0.8, 60, 0.0, false));
        let farm = page_quality(&feats(300, 0.12, 1500, 0.3, false));
        assert!(article > 0.7, "{article}");
        assert!(stub < 0.3, "{stub}");
        assert!(farm < 0.05, "{farm}");
    }

    #[test]
    fn traps_and_bad_hosts_rank_low() {
        let base = LinkContext {
            parent_quality: 0.8,
            host_quality: Some(0.8),
            anchor_words: 4,
            trap_score: 0.0,
            depth: 2,
            nofollow: false,
            same_host: true,
        };
        let trap = LinkContext {
            trap_score: 0.75,
            ..base
        };
        let spamhost = LinkContext {
            host_quality: Some(0.05),
            parent_quality: 0.1,
            ..base
        };
        assert!(new_url_value(&base) > 2.0 * new_url_value(&trap));
        assert!(new_url_value(&base) > 5.0 * new_url_value(&spamhost));
    }

    #[test]
    fn recrawl_value_grows_with_age_and_rate() {
        assert!(recrawl_value(0.9, 1.0 / 60.0, 120.0) > recrawl_value(0.9, 1.0 / 60.0, 10.0));
        assert!(recrawl_value(0.9, 1.0 / 30.0, 30.0) > recrawl_value(0.9, 1.0 / 3600.0, 30.0));
        assert!(recrawl_value(0.1, 1.0, 1000.0) < 0.11);
    }
}
