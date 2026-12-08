//! Turns raw messages into compact text for the reader model.

use chrono::{DateTime, Local};
use mail_parser::MessageParser;

use crate::imap::RawMail;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mail {
    pub account: String,
    pub from: String,
    /// Sender address only: the display name is free text the sender picks.
    pub address: String,
    pub subject: String,
    /// Local time, for sorting and display.
    pub date: Option<DateTime<Local>>,
    pub message_id: Option<String>,
    pub body: String,
}

pub fn parse(raw: &RawMail, body_chars: usize) -> Option<Mail> {
    let msg = MessageParser::default().parse(&raw.raw)?;
    let sender = msg.from().and_then(|list| list.first());
    let address = sender
        .as_ref()
        .and_then(|m| m.address())
        .unwrap_or("")
        .to_string();
    let from = sender
        .map(|m| match (m.name(), m.address()) {
            (Some(n), Some(a)) => format!("{n} <{a}>"),
            (None, Some(a)) => a.to_string(),
            (Some(n), None) => n.to_string(),
            (None, None) => String::new(),
        })
        .unwrap_or_default();
    // The server's arrival time can't be forged by the sender; the Date
    // header is the fallback.
    let date = raw.received.map(|d| d.with_timezone(&Local)).or_else(|| {
        msg.date()
            .and_then(|d| DateTime::parse_from_rfc3339(&d.to_rfc3339()).ok())
            .map(|d| d.with_timezone(&Local))
    });
    let body = msg.body_text(0).map(|b| clean(&b)).unwrap_or_default();
    Some(Mail {
        account: raw.account.clone(),
        from: one_line(&from, 200),
        address: one_line(&address, 200),
        subject: one_line(msg.subject().unwrap_or(""), 300),
        date,
        message_id: msg.message_id().map(str::to_string),
        body: clip(&body, body_chars),
    })
}

/// Collapses whitespace and blank lines, and shortens long links (tracking
/// URLs are most of the bulk of commercial mail).
pub fn clean(text: &str) -> String {
    let mut out = String::new();
    let mut blank = false;
    for line in text.lines() {
        let words: Vec<String> = line.split_whitespace().map(shorten_link).collect();
        if words.is_empty() {
            blank = !out.is_empty();
            continue;
        }
        if blank {
            out.push('\n');
            blank = false;
        }
        out.push_str(&words.join(" "));
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn shorten_link(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"));
    match rest {
        Some(rest) if word.len() > 60 => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            format!("[link: {host}]")
        }
        _ => word.to_string(),
    }
}

fn one_line(s: &str, max: usize) -> String {
    clip(&s.split_whitespace().collect::<Vec<_>>().join(" "), max)
}

pub fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}
