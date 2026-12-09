//! Render the Markdown that models write into the HTML subset Telegram accepts
//! (`parse_mode = "HTML"`): b, i, s, code, pre, a, blockquote. Anything else
//! (headings, lists, tables, raw HTML) is flattened into text Telegram can show.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Convert Markdown to Telegram HTML. The result always parses as Telegram HTML:
/// every tag is closed and all text is escaped.
pub fn to_telegram_html(md: &str) -> String {
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut out = String::new();
    // One entry per open list: Some(next number) for ordered lists, None for bullets.
    let mut lists: Vec<Option<u64>> = Vec::new();
    // Links Telegram would reject (relative paths etc.) are rendered as text.
    let mut links: Vec<Option<String>> = Vec::new();
    let mut in_code_block = false;

    for event in Parser::new_ext(md, opts) {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {}
                Tag::Heading { .. } => out.push_str("<b>"),
                Tag::BlockQuote(_) => out.push_str("<blockquote>"),
                Tag::CodeBlock(kind) => {
                    in_code_block = true;
                    match kind {
                        CodeBlockKind::Fenced(lang) if is_lang(&lang) => {
                            out.push_str("<pre><code class=\"language-");
                            out.push_str(&lang);
                            out.push_str("\">");
                        }
                        _ => out.push_str("<pre><code>"),
                    }
                }
                Tag::List(start) => {
                    if !lists.is_empty() && !out.ends_with('\n') {
                        out.push('\n');
                    }
                    lists.push(start);
                }
                Tag::Item => {
                    let depth = lists.len().saturating_sub(1);
                    out.push_str(&"  ".repeat(depth));
                    match lists.last_mut() {
                        Some(Some(n)) => {
                            out.push_str(&format!("{n}. "));
                            *n += 1;
                        }
                        _ => out.push_str("• "),
                    }
                }
                Tag::Emphasis => out.push_str("<i>"),
                Tag::Strong => out.push_str("<b>"),
                Tag::Strikethrough => out.push_str("<s>"),
                Tag::Link { dest_url, .. } => {
                    if is_linkable(&dest_url) {
                        out.push_str("<a href=\"");
                        out.push_str(&escape_attr(&dest_url));
                        out.push_str("\">");
                        links.push(None);
                    } else {
                        links.push(Some(dest_url.to_string()));
                    }
                }
                Tag::Image { dest_url, .. } => {
                    // Show the alt text as a link to the image.
                    if is_linkable(&dest_url) {
                        out.push_str("<a href=\"");
                        out.push_str(&escape_attr(&dest_url));
                        out.push_str("\">");
                        links.push(None);
                    } else {
                        links.push(Some(dest_url.to_string()));
                    }
                }
                Tag::Table(_) | Tag::TableHead | Tag::TableRow | Tag::TableCell => {}
                _ => {}
            },
            Event::End(tag) => match tag {
                TagEnd::Paragraph => out.push_str(if lists.is_empty() { "\n\n" } else { "\n" }),
                TagEnd::Heading(level) => {
                    out.push_str("</b>");
                    out.push_str(if level == HeadingLevel::H1 { "\n\n" } else { "\n" });
                }
                TagEnd::BlockQuote(_) => {
                    trim_end_ws(&mut out);
                    out.push_str("</blockquote>\n\n");
                }
                TagEnd::CodeBlock => {
                    in_code_block = false;
                    if out.ends_with('\n') {
                        out.pop();
                    }
                    out.push_str("</code></pre>\n\n");
                }
                TagEnd::List(_) => {
                    lists.pop();
                    if lists.is_empty() {
                        trim_end_ws(&mut out);
                        out.push_str("\n\n");
                    }
                }
                TagEnd::Item => {
                    trim_end_ws(&mut out);
                    out.push('\n');
                }
                TagEnd::Emphasis => out.push_str("</i>"),
                TagEnd::Strong => out.push_str("</b>"),
                TagEnd::Strikethrough => out.push_str("</s>"),
                TagEnd::Link | TagEnd::Image => match links.pop().flatten() {
                    None => out.push_str("</a>"),
                    Some(url) => {
                        if !out.ends_with(&escape(&url)) {
                            out.push_str(" (");
                            out.push_str(&escape(&url));
                            out.push(')');
                        }
                    }
                },
                TagEnd::TableCell => out.push_str(" | "),
                TagEnd::TableHead | TagEnd::TableRow => {
                    if out.ends_with(" | ") {
                        out.truncate(out.len() - 3);
                    }
                    out.push('\n');
                }
                TagEnd::Table => out.push('\n'),
                _ => {}
            },
            Event::Text(t) if in_code_block => out.push_str(&escape(&t)),
            Event::Text(t) => out.push_str(&escape(&replace_shortcodes(&t))),
            Event::Code(t) => {
                out.push_str("<code>");
                out.push_str(&escape(&t));
                out.push_str("</code>");
            }
            Event::Html(t) | Event::InlineHtml(t) => out.push_str(&escape(&t)),
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            Event::Rule => out.push_str("──────────\n\n"),
            Event::TaskListMarker(done) => out.push_str(if done { "☑ " } else { "☐ " }),
            Event::InlineMath(t) | Event::DisplayMath(t) => out.push_str(&escape(&t)),
            Event::FootnoteReference(t) => out.push_str(&escape(&format!("[{t}]"))),
        }
    }
    debug_assert!(!in_code_block);
    out.trim_end().to_string()
}

/// Rebalance code fences across chunks split from one Markdown text, so each
/// chunk renders on its own: a chunk that ends inside a fence gets it closed,
/// and the next chunk reopens it with the same info string.
pub fn balance_fences(chunks: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(chunks.len());
    let mut carry: Option<String> = None; // the opening fence line still open
    for chunk in chunks {
        let mut text = match &carry {
            Some(open) => format!("{open}\n{chunk}"),
            None => chunk,
        };
        carry = None;
        for line in text.lines() {
            let l = line.trim_start();
            if l.starts_with("```") || l.starts_with("~~~") {
                carry = match carry {
                    None => Some(l.to_string()),
                    Some(_) => None,
                };
            }
        }
        if let Some(open) = &carry {
            let marker = if open.starts_with('~') { "~~~" } else { "```" };
            text.push('\n');
            text.push_str(marker);
        }
        out.push(text);
    }
    out
}

fn is_lang(lang: &str) -> bool {
    !lang.is_empty() && lang.chars().all(|c| c.is_ascii_alphanumeric() || "+-_#.".contains(c))
}

fn is_linkable(url: &str) -> bool {
    ["http://", "https://", "tg://", "mailto:"]
        .iter()
        .any(|p| url.starts_with(p))
}

fn trim_end_ws(s: &mut String) {
    let len = s.trim_end().len();
    s.truncate(len);
}

/// Common `:shortcode:` emoji, in case the model writes them instead of the emoji itself.
const SHORTCODES: &[(&str, &str)] = &[
    ("joy", "😂"),
    ("rocket", "🚀"),
    ("smile", "😄"),
    ("grin", "😁"),
    ("laughing", "😆"),
    ("rofl", "🤣"),
    ("wink", "😉"),
    ("blush", "😊"),
    ("thinking", "🤔"),
    ("sweat_smile", "😅"),
    ("sob", "😭"),
    ("cry", "😢"),
    ("heart", "❤️"),
    ("fire", "🔥"),
    ("tada", "🎉"),
    ("sparkles", "✨"),
    ("star", "⭐"),
    ("eyes", "👀"),
    ("+1", "👍"),
    ("thumbsup", "👍"),
    ("-1", "👎"),
    ("thumbsdown", "👎"),
    ("clap", "👏"),
    ("pray", "🙏"),
    ("muscle", "💪"),
    ("wave", "👋"),
    ("ok_hand", "👌"),
    ("100", "💯"),
    ("bulb", "💡"),
    ("warning", "⚠️"),
    ("x", "❌"),
    ("white_check_mark", "✅"),
    ("heavy_check_mark", "✔️"),
    ("check", "✅"),
    ("bug", "🐛"),
    ("wrench", "🔧"),
    ("hammer", "🔨"),
    ("gear", "⚙️"),
    ("lock", "🔒"),
    ("key", "🔑"),
    ("memo", "📝"),
    ("package", "📦"),
    ("zap", "⚡"),
    ("boom", "💥"),
    ("construction", "🚧"),
    ("skull", "💀"),
    ("sunglasses", "😎"),
    ("party", "🥳"),
    ("partying_face", "🥳"),
    ("crab", "🦀"),
    ("robot", "🤖"),
];

fn replace_shortcodes(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.contains(':') {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(':') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let name_len = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '+' || c == '-'))
            .unwrap_or(after.len());
        let emoji = (name_len > 0 && after[name_len..].starts_with(':'))
            .then(|| SHORTCODES.iter().find(|(n, _)| *n == &after[..name_len]))
            .flatten();
        match emoji {
            Some((_, e)) => {
                out.push_str(e);
                rest = &after[name_len + 1..];
            }
            None => {
                out.push(':');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn escape_attr(s: &str) -> String {
    escape(s).replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_formatting() {
        assert_eq!(
            to_telegram_html("**bold** _it_ ~~gone~~ `a<b>` & more"),
            "<b>bold</b> <i>it</i> <s>gone</s> <code>a&lt;b&gt;</code> &amp; more"
        );
    }

    #[test]
    fn headings_lists_and_code() {
        let md = "# Title\n\nSome text.\n\n- one\n- two\n  1. nested\n\n```rust\nfn main() {}\n```\n";
        assert_eq!(
            to_telegram_html(md),
            "<b>Title</b>\n\nSome text.\n\n• one\n• two\n  1. nested\n\n<pre><code class=\"language-rust\">fn main() {}</code></pre>"
        );
    }

    #[test]
    fn links_only_for_absolute_urls() {
        assert_eq!(
            to_telegram_html("[docs](https://x.y/?a=1&b=\"2\") and [main](src/main.rs)"),
            "<a href=\"https://x.y/?a=1&amp;b=&quot;2&quot;\">docs</a> and main (src/main.rs)"
        );
    }

    #[test]
    fn raw_html_is_escaped() {
        assert_eq!(to_telegram_html("<script>x</script>"), "&lt;script&gt;x&lt;/script&gt;");
    }

    #[test]
    fn tables_become_rows() {
        let md = "| a | b |\n|---|---|\n| 1 | **2** |\n";
        assert_eq!(to_telegram_html(md), "a | b\n1 | <b>2</b>");
    }

    #[test]
    fn fences_are_rebalanced_across_chunks() {
        let chunks = vec![
            "intro\n```rust\nlet a = 1;".to_string(),
            "let b = 2;\n```\ndone".to_string(),
        ];
        let out = balance_fences(chunks);
        assert_eq!(out[0], "intro\n```rust\nlet a = 1;\n```");
        assert_eq!(out[1], "```rust\nlet b = 2;\n```\ndone");
        for c in &out {
            let html = to_telegram_html(c);
            assert_eq!(html.matches("<pre>").count(), html.matches("</pre>").count());
        }
    }

    #[test]
    fn shortcodes_become_emoji_outside_code() {
        assert_eq!(to_telegram_html("ship it :rocket: :joy:"), "ship it 🚀 😂");
        assert_eq!(
            to_telegram_html("time 12:30:45 and :unknown: and a:b"),
            "time 12:30:45 and :unknown: and a:b"
        );
        assert!(to_telegram_html("`:joy:`").contains(":joy:"));
        assert!(to_telegram_html("```\n:rocket:\n```").contains(":rocket:"));
    }
}
