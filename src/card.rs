//! The email card: the headers that tell senders and purposes apart, then the
//! body as Markdown with links shortened to their domains. Routing reads it in
//! place of the plain text for accounts with `card = true`.

use std::collections::HashMap;
use std::sync::LazyLock;

use htmd::HtmlToMarkdown;
use htmd::element_handler::{Context, Element, Handlers};
use htmd::node::Node;
use mail_parser::{HeaderForm, HeaderValue, Message, MimeHeaders, PartType};
use regex::Regex;

const BODY_CHARS: usize = 1500;
const LINK_DOMAINS: usize = 6;
/// The converter recurses once per element; deeper documents are stripped to
/// text instead, so a hostile message cannot exhaust a thread's stack.
const MAX_DEPTH: usize = 256;

static HREF: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?i)href=["']?(https?://[^"'\s>]+)"#).expect("static regex"));
static URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://[^\s)\]>]+").expect("static regex"));
static FOOTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)unsubscribe|privacy (policy|notice)|all rights reserved|©|\(c\) 20|view (this email |it )?in (your |a )?browser|manage (your )?(email )?preferences|you (are )?receiv(ed|ing) this|update your preferences|no longer wish")
        .expect("static regex")
});

/// Tables in mail are layout; their cells are written as plain blocks.
static MARKDOWN: LazyLock<HtmlToMarkdown> = LazyLock::new(|| {
    HtmlToMarkdown::builder()
        .skip_tags(vec!["script", "style", "head", "img"])
        .add_handler(
            vec![
                "table", "thead", "tbody", "tfoot", "tr", "td", "th", "caption",
            ],
            |handlers: &dyn Handlers, element: &Element| {
                let content = handlers.walk_children_content(element.node, Context::BLOCK);
                Some(format!("\n\n{}\n\n", content.trim()).into())
            },
        )
        .build()
});

fn deeper_than(root: Node<'_>, limit: usize) -> bool {
    let mut stack = vec![(root, 0)];
    while let Some((node, depth)) = stack.pop() {
        if depth > limit {
            return true;
        }
        let mut child = node.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            stack.push((c, depth + 1));
        }
    }
    false
}

/// Markdown of an HTML body, or its stripped text when nested too deeply.
fn markdown(html: &str) -> String {
    match MARKDOWN.html_to_tree(html) {
        Ok(tree) if !deeper_than(tree.root(), MAX_DEPTH) => {
            MARKDOWN.convert(&tree).unwrap_or_default()
        }
        _ => crate::features::strip_markup(html),
    }
}

/// The host of a URL without `www.`.
fn domain(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or_default();
    let host = host.split(':').next().unwrap_or_default().to_lowercase();
    host.strip_prefix("www.").map(str::to_owned).unwrap_or(host)
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(s: &str, n: usize) -> String {
    let s = one_line(s);
    match s.char_indices().nth(n.saturating_sub(1)) {
        Some((i, _)) if s.chars().count() > n => format!("{}…", &s[..i]),
        _ => s,
    }
}

fn addresses(msg: &Message, name: &str) -> String {
    let mut out = Vec::new();
    for value in msg.header_as(name, HeaderForm::Addresses) {
        if let HeaderValue::Address(a) = value {
            for addr in a.iter() {
                let email = addr.address().unwrap_or_default();
                match addr.name().filter(|n| !n.is_empty()) {
                    Some(n) => out.push(format!("{n} <{email}>")),
                    None if !email.is_empty() => out.push(email.to_owned()),
                    None => {}
                }
            }
        }
    }
    out.join(", ")
}

/// Body as Markdown (or the plain text when there is no HTML part) and the
/// domains it links to, most linked first.
fn body(msg: &Message) -> (String, Vec<(String, usize)>) {
    let html = msg.html_bodies().find_map(|p| match &p.body {
        PartType::Html(t) => Some(t.as_ref()),
        _ => None,
    });
    let mut links: HashMap<String, usize> = HashMap::new();
    let text = match html {
        Some(html) => {
            for c in HREF.captures_iter(html) {
                *links.entry(domain(&c[1])).or_default() += 1;
            }
            markdown(html)
        }
        None => {
            let plain = msg
                .text_bodies()
                .find_map(|p| match &p.body {
                    PartType::Text(t) => Some(t.to_string()),
                    _ => None,
                })
                .unwrap_or_default();
            for m in URL.find_iter(&plain) {
                *links.entry(domain(m.as_str())).or_default() += 1;
            }
            plain
        }
    };
    let text = URL.replace_all(&text, |c: &regex::Captures| domain(&c[0]));
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !FOOTER.is_match(l) && !l.trim_matches([' ', '|', '-']).is_empty())
        .collect();
    let mut links: Vec<(String, usize)> =
        links.into_iter().filter(|(d, _)| !d.is_empty()).collect();
    links.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    (lines.join("\n"), links)
}

pub fn build(msg: &Message, subject: &str, esp: &[String]) -> String {
    let header = |k: &str| one_line(msg.header_raw(k).unwrap_or_default());
    let from = addresses(msg, "From");
    let to = addresses(msg, "To");
    let mut out = vec![
        format!("# {}", clip(subject, 200)),
        format!("From: {from}"),
        format!("To: {}", clip(&to, 200)),
    ];
    let delivered = addresses(msg, "Delivered-To");
    if !delivered.is_empty() && !to.to_lowercase().contains(&delivered.to_lowercase()) {
        out.push(format!("Delivered-To: {delivered}"));
    }
    let reply = addresses(msg, "Reply-To");
    if !reply.is_empty() && !from.to_lowercase().contains(&reply.to_lowercase()) {
        out.push(format!("Reply-To: {reply}"));
    }
    out.push(format!("Date: {}", header("Date")));
    let bulk = msg.header_raw("List-Unsubscribe").is_some()
        || msg.header_raw("List-Id").is_some()
        || matches!(
            header("Precedence").to_lowercase().as_str(),
            "bulk" | "list"
        );
    let mut meta = format!("Bulk: {}", if bulk { "yes" } else { "no" });
    if !esp.is_empty() {
        meta.push_str(&format!("   Sent via: {}", esp.join(", ")));
    }
    out.push(meta);
    let attachments: Vec<String> = msg
        .attachments()
        .filter_map(|p| {
            p.attachment_name().map(str::to_owned).or_else(|| {
                p.content_type()
                    .map(|ct| format!("{}/{}", ct.ctype(), ct.subtype().unwrap_or_default()))
            })
        })
        .take(5)
        .collect();
    if !attachments.is_empty() {
        out.push(format!("Attachments: {}", attachments.join(", ")));
    }
    let (text, links) = body(msg);
    if !links.is_empty() {
        let shown: Vec<String> = links
            .iter()
            .take(LINK_DOMAINS)
            .map(|(d, n)| {
                if *n > 1 {
                    format!("{d} ({n})")
                } else {
                    d.clone()
                }
            })
            .collect();
        out.push(format!("Links to: {}", shown.join(", ")));
    }
    out.push("---".into());
    out.push(
        text.char_indices()
            .nth(BODY_CHARS)
            .map_or(text.as_str(), |(i, _)| &text[..i])
            .to_owned(),
    );
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use mail_parser::MessageParser;

    #[test]
    fn deeply_nested_html_is_stripped_not_converted() {
        let nested = |n: usize| format!("{}text{}", "<div>".repeat(n), "</div>".repeat(n));
        assert_eq!(super::markdown(&nested(12_000)), "text");
        // Just under the limit converts on a default 2 MiB thread stack.
        let html = nested(super::MAX_DEPTH - 4);
        let out = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || super::markdown(&html))
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(out, "text");
    }

    #[test]
    fn card_has_headers_and_markdown_body() {
        let raw = b"From: Shop <orders@shop.example>\r\nTo: me@example.com\r\nDelivered-To: alias@example.com\r\n\
Subject: Your order\r\nDate: Mon, 1 Jun 2026 10:00:00 +0000\r\nList-Unsubscribe: <https://shop.example/u>\r\n\
Content-Type: text/html\r\n\r\n<table><tr><td><h1>Thanks</h1><p>See <a href=\"https://www.shop.example/o/1?x=2\">your order</a>.</p></td></tr></table>\
<p>Unsubscribe here</p>";
        let msg = MessageParser::default().parse(&raw[..]).unwrap();
        let card = super::build(&msg, "Your order", &["ses".into()]);
        assert_eq!(
            card,
            "# Your order\nFrom: Shop <orders@shop.example>\nTo: me@example.com\nDelivered-To: alias@example.com\n\
Date: Mon, 1 Jun 2026 10:00:00 +0000\nBulk: yes   Sent via: ses\nLinks to: shop.example\n---\n# Thanks\nSee [your order](shop.example)."
        );
    }
}
