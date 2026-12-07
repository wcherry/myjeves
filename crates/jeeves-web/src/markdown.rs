//! Markdown to HTML for model output. Answers and reports can quote web
//! pages, so they are treated as untrusted: raw HTML is shown as text, links
//! are limited to http(s) and mailto, and images become plain links (nothing
//! is loaded from elsewhere when a page is viewed).

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag, TagEnd, html};

pub fn render(markdown: &str) -> String {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let events = Parser::new_ext(markdown, options).map(|event| match event {
        Event::Html(raw) | Event::InlineHtml(raw) => Event::Text(raw),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        })
        | Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: safe_url(dest_url),
            title,
            id,
        }),
        Event::End(TagEnd::Image) => Event::End(TagEnd::Link),
        other => other,
    });
    let mut out = String::with_capacity(markdown.len() * 3 / 2);
    html::push_html(&mut out, events);
    out
}

fn safe_url(url: CowStr<'_>) -> CowStr<'_> {
    let lower = url.trim().to_ascii_lowercase();
    let allowed = ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme));
    if allowed { url } else { CowStr::Borrowed("#") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_ordinary_markdown() {
        let html = render("# Malta\n\n- **Day 1**: Valletta\n\n| a | b |\n|---|---|\n| 1 | 2 |");
        assert!(html.contains("<h1>Malta</h1>"));
        assert!(html.contains("<strong>Day 1</strong>"));
        assert!(html.contains("<table>"));
    }

    #[test]
    fn raw_html_is_escaped() {
        let html = render("hi <script>alert(1)</script>\n\n<img src=x onerror=alert(1)>");
        assert!(!html.contains("<script"));
        assert!(!html.contains("<img"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn only_safe_link_schemes() {
        let html = render(
            "[ok](https://visitmalta.com) [mail](mailto:a@b.c) [bad](javascript:alert(1)) \
             [bad2]( JAVASCRIPT:alert(1)) [data](data:text/html,x)",
        );
        assert!(html.contains(r#"href="https://visitmalta.com""#));
        assert!(html.contains(r#"href="mailto:a@b.c""#));
        assert!(!html.to_lowercase().contains("javascript:"));
        assert!(!html.contains("data:text"));
        assert_eq!(html.matches(r##"href="#""##).count(), 3);
    }

    #[test]
    fn images_become_links() {
        let html = render("![tracking pixel](https://evil.example/p.png)");
        assert!(!html.contains("<img"));
        assert!(html.contains(r#"<a href="https://evil.example/p.png">tracking pixel</a>"#));
    }

    #[test]
    fn attribute_injection_is_escaped() {
        let html = render(r#"[x](https://a.test/"onmouseover="alert(1))"#);
        assert!(!html.contains(r#"" onmouseover"#));
        assert!(!html.contains(r#""onmouseover="alert"#));
    }
}
