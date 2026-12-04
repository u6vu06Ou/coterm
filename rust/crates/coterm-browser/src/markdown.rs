use std::sync::LazyLock;

use regex::{Captures, Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserDocumentSource {
    pub url: String,
    #[serde(rename = "finalUrl")]
    pub final_url: String,
    pub title: String,
    #[serde(rename = "fetchedAt")]
    pub fetched_at: String,
    #[serde(rename = "contentType")]
    pub content_type: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserHeading {
    pub level: i32,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserTextBlock {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserList {
    pub ordered: bool,
    pub items: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserTable {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserLink {
    pub text: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserImage {
    pub alt: String,
    pub src: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserFormSummary {
    pub method: String,
    pub action: String,
    pub fields: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BrowserDocument {
    pub version: u8,
    pub source: BrowserDocumentSource,
    pub metadata: Map<String, Value>,
    pub headings: Vec<BrowserHeading>,
    pub paragraphs: Vec<BrowserTextBlock>,
    pub lists: Vec<BrowserList>,
    pub tables: Vec<BrowserTable>,
    pub links: Vec<BrowserLink>,
    pub images: Vec<BrowserImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forms: Option<Vec<BrowserFormSummary>>,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HtmlToMarkdownResult {
    pub title: String,
    /// Visible text before Markdown interpretation; also the bot-wall input.
    pub text: String,
    pub markdown: String,
}

pub fn document_to_markdown(document: &BrowserDocument) -> String {
    document_to_markdown_with_limit(document, 100_000)
}

pub fn document_to_markdown_with_limit(document: &BrowserDocument, max_chars: usize) -> String {
    let mut lines = vec![
        "---".to_owned(),
        format!("url: {}", yaml(&document.source.final_url)),
        format!("title: {}", yaml(&document.source.title)),
        format!("fetched_at: {}", yaml(&document.source.fetched_at)),
        "---".to_owned(),
        String::new(),
        format!(
            "# {}",
            if document.source.title.is_empty() {
                "Untitled page"
            } else {
                &document.source.title
            }
        ),
        String::new(),
    ];
    for heading in &document.headings {
        lines.push(format!(
            "{} {}",
            "#".repeat(heading.level.clamp(1, 6) as usize),
            heading.text
        ));
        lines.push(String::new());
    }
    for paragraph in &document.paragraphs {
        lines.push(if paragraph.format.as_deref() == Some("code") {
            format!("```\n{}\n```", paragraph.text)
        } else {
            paragraph.text.clone()
        });
        lines.push(String::new());
    }
    for list in &document.lists {
        for (index, item) in list.items.iter().enumerate() {
            lines.push(if list.ordered {
                format!("{}. {item}", index + 1)
            } else {
                format!("- {item}")
            });
        }
        lines.push(String::new());
    }
    for table in &document.tables {
        lines.push(format!("| {} |", table.headers.join(" | ")));
        lines.push(format!(
            "| {} |",
            table
                .headers
                .iter()
                .map(|_| "---")
                .collect::<Vec<_>>()
                .join(" | ")
        ));
        for row in &table.rows {
            lines.push(format!("| {} |", row.join(" | ")));
        }
        lines.push(String::new());
    }
    if !document.links.is_empty() {
        lines.push("## Links".to_owned());
        lines.push(String::new());
        for link in &document.links {
            lines.push(format!(
                "- [{}]({})",
                if link.text.is_empty() {
                    &link.url
                } else {
                    &link.text
                },
                link.url
            ));
        }
        lines.push(String::new());
    }
    truncate_utf16(&lines.join("\n"), max_chars).to_owned()
}

fn yaml(value: &str) -> String {
    static NEWLINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\r\n]+").unwrap());
    serde_json::to_string(NEWLINES.replace_all(value, " ").as_ref())
        .expect("serializing a string cannot fail")
}

/// Deliberately regex-based, non-browser HTML conversion: no JS execution,
/// cookies, subresources, or renderer. Callers bound the input before this.
pub fn html_to_markdown(html: &str, final_url: &str) -> HtmlToMarkdownResult {
    static TITLE: LazyLock<Regex> = LazyLock::new(|| ci_regex(r"<title[^>]*>([\s\S]*?)</title>"));
    static COMMENTS: LazyLock<Regex> = LazyLock::new(|| ci_regex(r"<!--[\s\S]*?-->"));
    static WHITESPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
    static TAGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]+").unwrap());
    static NEWLINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
    static LINK: LazyLock<Regex> =
        LazyLock::new(|| ci_regex(r#"<a\s[^>]*href="([^"]*)"[^>]*>([\s\S]*?)</a>"#));
    static HEADINGS: LazyLock<Vec<(Regex, Regex, String)>> = LazyLock::new(|| {
        (1..=6)
            .rev()
            .map(|level| {
                (
                    ci_regex(&format!(r"<h{level}[^>]*>")),
                    ci_regex(&format!(r"</h{level}>")),
                    "#".repeat(level),
                )
            })
            .collect()
    });
    static REMOVED: LazyLock<Vec<Regex>> = LazyLock::new(|| {
        [
            "script", "style", "noscript", "template", "svg", "head", "iframe", "form", "button",
            "select",
        ]
        .iter()
        .map(|tag| ci_regex(&format!(r"<{tag}[^>]*>[\s\S]*?</{tag}>")))
        .collect()
    });

    let title = TITLE
        .captures(html)
        .and_then(|captures| captures.get(1))
        .map(|value| {
            WHITESPACE
                .replace_all(value.as_str(), " ")
                .trim()
                .to_owned()
        })
        .unwrap_or_default();
    let mut work = COMMENTS.replace_all(html, " ").into_owned();
    for removed in REMOVED.iter() {
        work = removed.replace_all(&work, " ").into_owned();
    }
    for (open, close, marker) in HEADINGS.iter() {
        work = open
            .replace_all(&work, format!("\n\n{marker} "))
            .into_owned();
        work = close.replace_all(&work, "\n").into_owned();
    }
    static LIST_ITEM: LazyLock<Regex> = LazyLock::new(|| ci_regex(r"<li[^>]*>"));
    static BLOCK_OPEN: LazyLock<Regex> = LazyLock::new(|| {
        ci_regex(
            r"<(p|div|section|article|header|footer|nav|main|aside|blockquote|pre|table|tr|ul|ol|dl|figure)[^>]*>",
        )
    });
    static BLOCK_CLOSE: LazyLock<Regex> = LazyLock::new(|| {
        ci_regex(
            r"</(p|div|section|article|header|footer|nav|main|aside|blockquote|pre|table|tr|ul|ol|dl|figure)>",
        )
    });
    static BREAK: LazyLock<Regex> = LazyLock::new(|| ci_regex(r"<br[^>]*\/?>"));
    work = LIST_ITEM.replace_all(&work, "\n- ").into_owned();
    work = BLOCK_OPEN.replace_all(&work, "\n\n").into_owned();
    work = BLOCK_CLOSE.replace_all(&work, "\n").into_owned();
    work = BREAK.replace_all(&work, "\n").into_owned();
    work = LINK
        .replace_all(&work, |captures: &Captures<'_>| {
            let body = captures.get(2).map_or("", |value| value.as_str());
            let text = TAGS.replace_all(body, " ").trim().to_owned();
            let href = captures.get(1).map_or("", |value| value.as_str());
            let target = Url::parse(final_url)
                .and_then(|base| base.join(href))
                .ok()
                .filter(|url| matches!(url.scheme(), "http" | "https"))
                .map(|url| url.to_string());
            match (target, text.is_empty()) {
                (Some(target), false) => format!("[{text}]({target})"),
                _ => text,
            }
        })
        .into_owned();
    work = TAGS.replace_all(&work, " ").into_owned();
    let text = NEWLINES
        .replace_all(
            SPACES
                .replace_all(decode_entities(&work).as_ref(), " ")
                .as_ref(),
            "\n\n",
        )
        .trim()
        .to_owned();
    HtmlToMarkdownResult {
        title: decode_entities(&title),
        markdown: text.clone(),
        text,
    }
}

fn ci_regex(pattern: &str) -> Regex {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .expect("static browser HTML regex is valid")
}

fn decode_entities(value: &str) -> String {
    static HEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&#x([0-9a-fA-F]+);").unwrap());
    static DECIMAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&#(\d+);").unwrap());
    let value = HEX.replace_all(value, |captures: &Captures<'_>| {
        decode_code_point(&captures[1], 16)
    });
    let value = DECIMAL.replace_all(&value, |captures: &Captures<'_>| {
        decode_code_point(&captures[1], 10)
    });
    value
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn decode_code_point(value: &str, radix: u32) -> String {
    u32::from_str_radix(value, radix)
        .ok()
        .and_then(char::from_u32)
        .unwrap_or(char::REPLACEMENT_CHARACTER)
        .to_string()
}

/// JavaScript caps use UTF-16 code units. Stop before a scalar that would
/// cross the cap rather than manufacturing an unpaired surrogate.
fn truncate_utf16(value: &str, max_chars: usize) -> &str {
    let mut units = 0;
    for (index, character) in value.char_indices() {
        let next = units + character.len_utf16();
        if next > max_chars {
            return &value[..index];
        }
        units = next;
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document() -> BrowserDocument {
        BrowserDocument {
            version: 1,
            source: BrowserDocumentSource {
                url: "https://example.com/old".to_owned(),
                final_url: "https://example.com/article".to_owned(),
                title: "Example\r\nArticle".to_owned(),
                fetched_at: "2026-07-24T00:00:00.000Z".to_owned(),
                content_type: Some("text/html".to_owned()),
            },
            metadata: Map::new(),
            headings: vec![
                BrowserHeading {
                    level: 0,
                    text: "First".to_owned(),
                    anchor: None,
                },
                BrowserHeading {
                    level: 9,
                    text: "Last".to_owned(),
                    anchor: Some("last".to_owned()),
                },
            ],
            paragraphs: vec![
                BrowserTextBlock {
                    text: "A searchable browser document.".to_owned(),
                    format: None,
                },
                BrowserTextBlock {
                    text: "let answer = 42;".to_owned(),
                    format: Some("code".to_owned()),
                },
            ],
            lists: vec![
                BrowserList {
                    ordered: true,
                    items: vec!["one".to_owned(), "two".to_owned()],
                },
                BrowserList {
                    ordered: false,
                    items: vec!["other".to_owned()],
                },
            ],
            tables: vec![BrowserTable {
                headers: vec!["Name".to_owned(), "Value".to_owned()],
                rows: vec![vec!["a".to_owned(), "1".to_owned()]],
            }],
            links: vec![
                BrowserLink {
                    text: "Next".to_owned(),
                    url: "https://example.com/next".to_owned(),
                },
                BrowserLink {
                    text: String::new(),
                    url: "https://example.com/fallback".to_owned(),
                },
            ],
            images: Vec::new(),
            forms: None,
            text: "Example Article\nA searchable browser document.".to_owned(),
        }
    }

    #[test]
    fn document_markdown_preserves_front_matter_blocks_tables_and_links() {
        let markdown = document_to_markdown(&document());
        assert!(markdown.starts_with(
            "---\nurl: \"https://example.com/article\"\ntitle: \"Example Article\"\nfetched_at: \"2026-07-24T00:00:00.000Z\"\n---\n\n# Example\r\nArticle\n\n"
        ));
        assert!(markdown.contains("# First\n\n###### Last\n\n"));
        assert!(markdown.contains("```\nlet answer = 42;\n```\n\n1. one\n2. two\n\n- other"));
        assert!(markdown.contains("| Name | Value |\n| --- | --- |\n| a | 1 |"));
        assert!(markdown.ends_with(
            "## Links\n\n- [Next](https://example.com/next)\n- [https://example.com/fallback](https://example.com/fallback)\n"
        ));
    }

    #[test]
    fn document_cap_uses_utf16_units_without_splitting_a_scalar() {
        assert_eq!(truncate_utf16("A😀B", 0), "");
        assert_eq!(truncate_utf16("A😀B", 2), "A");
        assert_eq!(truncate_utf16("A😀B", 3), "A😀");
        assert_eq!(truncate_utf16("A😀B", 4), "A😀B");
    }

    #[test]
    fn html_markdown_drops_active_content_and_resolves_only_http_links() {
        let html = r#"
            <head><title> A &amp; B </title><style>.bad{}</style></head>
            <!-- hidden --><script>alert(1)</script>
            <h2>Heading</h2>
            <p>Hello&nbsp;<a class="x" href="/next">world</a> <a href="javascript:alert(1)">unsafe</a></p>
            <ul><li>First &#65;</li><li>Second &#x1F600;</li></ul>
            <form><button>not visible</button></form>
        "#;
        let result = html_to_markdown(html, "https://example.com/base/index.html");
        assert_eq!(result.title, "A & B");
        assert_eq!(result.text, result.markdown);
        assert!(!result.text.contains("alert(1)"));
        assert!(!result.text.contains("not visible"));
        assert!(result.text.contains("## Heading"));
        assert!(
            result
                .text
                .contains("Hello [world](https://example.com/next) unsafe")
        );
        assert!(result.text.contains("- First A"));
        assert!(result.text.contains("- Second 😀"));
    }

    #[test]
    fn html_links_require_text_and_decode_entities_in_original_order() {
        let result = html_to_markdown(
            r#"<a href="/empty"> </a><p>&amp;lt; &lt; &gt; &quot; &#39; &apos;</p>"#,
            "not a URL",
        );
        assert!(!result.markdown.contains("/empty"));
        assert_eq!(result.markdown, "< < > \" ' '");
    }
}
