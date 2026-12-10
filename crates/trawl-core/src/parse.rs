//! HTML -> visible text, outlinks, meta directives and page features.

use crate::urlnorm;
use ego_tree::NodeRef;
use scraper::{Html, Node, Selector};
use std::sync::LazyLock;
use url::Url;

static SEL_A: LazyLock<Selector> = LazyLock::new(|| Selector::parse("a[href]").unwrap());
static SEL_TITLE: LazyLock<Selector> = LazyLock::new(|| Selector::parse("title").unwrap());
static SEL_META_ROBOTS: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"meta[name="robots" i]"#).unwrap());
static SEL_CANON: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse(r#"link[rel="canonical" i][href]"#).unwrap());
static SEL_BASE: LazyLock<Selector> = LazyLock::new(|| Selector::parse("base[href]").unwrap());
static SEL_SCRIPT: LazyLock<Selector> = LazyLock::new(|| Selector::parse("script").unwrap());

const SKIP_TAGS: &[&str] = &[
    "script", "style", "noscript", "template", "svg", "head", "iframe",
];
const MOUNT_IDS: &[&str] = &["root", "app", "__next", "__nuxt", "svelte", "main-app"];
pub const MAX_TEXT_CHARS: usize = 64 * 1024;

#[derive(Debug, Clone, Default)]
pub struct PageFeatures {
    pub html_len: usize,
    pub text_len: usize,
    pub word_count: usize,
    pub unique_word_ratio: f32,
    pub link_count: usize,
    pub link_text_len: usize,
    pub script_count: usize,
    pub has_title: bool,
    pub has_article: bool,
    pub spam_term_ratio: f32,
    /// An SPA mount point (`<div id="root"></div>`) with nothing inside it.
    pub empty_mount_point: bool,
    /// `<noscript>` asking the user to enable JavaScript.
    pub noscript_js_hint: bool,
}

#[derive(Debug, Clone)]
pub struct Link {
    pub url: Url,
    pub anchor: String,
    pub nofollow: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Parsed {
    pub title: String,
    pub text: String,
    pub links: Vec<Link>,
    pub canonical: Option<Url>,
    pub noindex: bool,
    pub nofollow: bool,
    pub features: PageFeatures,
}

const SPAM_TERMS: &[&str] = &[
    "casino", "viagra", "cheap", "bonus", "free", "winner", "pills", "loan", "crypto", "jackpot",
    "bet", "discount", "click", "buy", "replica", "earn", "cash", "deal",
];

pub fn parse(html: &str, base: &Url) -> Parsed {
    let doc = Html::parse_document(html);
    let mut out = Parsed::default();
    out.features.html_len = html.len();

    let base = doc
        .select(&SEL_BASE)
        .next()
        .and_then(|b| b.value().attr("href"))
        .and_then(|h| base.join(h).ok())
        .unwrap_or_else(|| base.clone());

    if let Some(t) = doc.select(&SEL_TITLE).next() {
        out.title = collapse_ws(&t.text().collect::<String>());
        out.features.has_title = !out.title.is_empty();
    }
    for m in doc.select(&SEL_META_ROBOTS) {
        let c = m.value().attr("content").unwrap_or("").to_ascii_lowercase();
        out.noindex |= c.contains("noindex") || c.contains("none");
        out.nofollow |= c.contains("nofollow") || c.contains("none");
    }
    out.canonical = doc
        .select(&SEL_CANON)
        .next()
        .and_then(|l| l.value().attr("href"))
        .and_then(|h| urlnorm::normalize(&base, h));

    let mut link_text_len = 0;
    for a in doc.select(&SEL_A) {
        let href = a.value().attr("href").unwrap_or("");
        let anchor = collapse_ws(&a.text().collect::<String>());
        link_text_len += anchor.len();
        if let Some(url) = urlnorm::normalize(&base, href) {
            let nofollow = a
                .value()
                .attr("rel")
                .map(|r| r.to_ascii_lowercase().contains("nofollow"))
                .unwrap_or(false);
            out.links.push(Link {
                url,
                anchor,
                nofollow,
            });
        }
    }
    out.features.link_count = out.links.len();
    out.features.link_text_len = link_text_len;

    let mut text = String::with_capacity(html.len() / 3);
    let mut st = WalkState::default();
    walk(doc.tree.root(), &mut text, &mut st);
    out.text = collapse_ws(&text);
    if out.text.len() > MAX_TEXT_CHARS {
        let mut cut = MAX_TEXT_CHARS;
        while !out.text.is_char_boundary(cut) {
            cut -= 1;
        }
        out.text.truncate(cut);
    }
    out.features.script_count = doc.select(&SEL_SCRIPT).count();
    out.features.has_article = st.article;
    out.features.empty_mount_point = st.empty_mount;
    out.features.noscript_js_hint = st.noscript_js;
    out.features.text_len = out.text.len();

    let words: Vec<&str> = out.text.split_whitespace().take(4000).collect();
    out.features.word_count = out.text.split_whitespace().count();
    if !words.is_empty() {
        let mut uniq: Vec<String> = words.iter().map(|w| w.to_ascii_lowercase()).collect();
        let spam = uniq
            .iter()
            .filter(|w| SPAM_TERMS.contains(&w.trim_matches(|c: char| !c.is_alphanumeric())))
            .count();
        uniq.sort_unstable();
        uniq.dedup();
        out.features.unique_word_ratio = uniq.len() as f32 / words.len() as f32;
        out.features.spam_term_ratio = spam as f32 / words.len() as f32;
    }
    out
}

#[derive(Default)]
struct WalkState {
    article: bool,
    empty_mount: bool,
    noscript_js: bool,
}

fn walk(node: NodeRef<'_, Node>, out: &mut String, st: &mut WalkState) {
    match node.value() {
        Node::Text(t) => {
            out.push_str(t);
            out.push(' ');
        }
        Node::Element(e) => {
            let name = e.name();
            match name {
                "script" => return,
                "noscript" => {
                    let t: String = node
                        .descendants()
                        .filter_map(|n| n.value().as_text().map(|t| t.to_string()))
                        .collect();
                    if t.to_ascii_lowercase().contains("enable javascript") {
                        st.noscript_js = true;
                    }
                    return;
                }
                "article" | "main" => st.article = true,
                _ => {}
            }
            if SKIP_TAGS.contains(&name) {
                return;
            }
            if let Some(id) = e.id()
                && MOUNT_IDS.contains(&id)
            {
                let has_content = node.children().any(|c| match c.value() {
                    Node::Element(_) => true,
                    Node::Text(t) => !t.trim().is_empty(),
                    _ => false,
                });
                if !has_content {
                    st.empty_mount = true;
                }
            }
            for c in node.children() {
                walk(c, out, st);
            }
            if matches!(
                name,
                "p" | "div" | "li" | "h1" | "h2" | "h3" | "br" | "tr" | "section"
            ) {
                out.push('\n');
            }
        }
        _ => {
            for c in node.children() {
                walk(c, out, st);
            }
        }
    }
}

fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for c in s.chars() {
        if c.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(c);
            last_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_text_links_and_directives() {
        let html = r#"<html><head><title> Hello  World </title>
            <meta name="ROBOTS" content="noindex">
            <link rel="canonical" href="/canon?utm_source=x">
            <script>var hidden = "nope";</script><style>.x{}</style></head>
            <body><article><h1>Heading</h1><p>Some <b>body</b> text.</p>
            <a href="/a#x">A link</a> <a href="mailto:x@y">mail</a>
            <a rel="nofollow" href="http://other.com/b">B</a></article></body></html>"#;
        let p = parse(html, &Url::parse("http://site.com/dir/page").unwrap());
        assert_eq!(p.title, "Hello World");
        assert!(p.noindex && !p.nofollow);
        assert_eq!(p.canonical.unwrap().as_str(), "http://site.com/canon");
        assert!(p.text.contains("Some body text."));
        assert!(!p.text.contains("nope"));
        assert_eq!(p.links.len(), 2);
        assert_eq!(p.links[0].url.as_str(), "http://site.com/a");
        assert!(p.links[1].nofollow);
        assert!(p.features.has_article);
        assert_eq!(p.features.script_count, 1);
    }

    #[test]
    fn detects_spa_shell() {
        let html = r#"<html><body><div id="root"></div>
            <noscript>You need to enable JavaScript to run this app.</noscript>
            <script src="/bundle.js"></script></body></html>"#;
        let p = parse(html, &Url::parse("http://spa.com/").unwrap());
        assert!(p.features.empty_mount_point);
        assert!(p.features.noscript_js_hint);
        assert!(p.features.text_len < 10);
    }
}
