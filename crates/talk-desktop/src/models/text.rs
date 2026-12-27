//! Reusable text, date and small formatting projections for the Slint models.

use chrono::{DateTime, Local, NaiveDate, TimeZone, Timelike, Utc};
use pulldown_cmark::{Event, Options, Parser, Tag};
use slint::StyledText;
use std::borrow::Cow;

/// Current Unix time used for relative date labels and sidebar stamps.
pub fn now_timestamp() -> i64 {
    Utc::now().timestamp()
}

fn local_datetime(timestamp: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(timestamp, 0).earliest()
}

/// Collapse runs of Unicode whitespace to single spaces and trim the ends.
pub fn simplified(text: &str) -> String {
    one_line(text, usize::MAX)
}

/// Bound the work and storage for a single elided line in the sidebar,
/// a reply or a menu. Leave the original message available for actions.
pub(crate) fn preview(text: &str) -> String {
    one_line(text, 180)
}

fn one_line(text: &str, mut remaining: usize) -> String {
    let mut result = String::with_capacity(text.len().min(remaining));
    let mut pending = false;
    for character in text.chars() {
        if character.is_whitespace() {
            pending = !result.is_empty();
            continue;
        }
        let needed = 1 + usize::from(pending);
        if remaining < needed {
            if remaining == 0 {
                result.pop();
            }
            result.push('…');
            break;
        }
        remaining -= needed;
        if pending {
            result.push(' ');
            pending = false;
        }
        result.push(character);
    }
    result
}

/// Put the match near the beginning, even in a long multi-line message.
pub(crate) fn search_preview(text: &str, term: &str) -> String {
    let lower = text.to_lowercase();
    let at = lower.find(term).unwrap_or_default();
    // A lowercase expansion like İ -> i + combining dot can shift byte offsets.
    let at = if !text.is_ascii() && at != 0 {
        text.char_indices()
            .flat_map(|(i, c)| c.to_lowercase().map(move |_| i))
            .nth(lower[..at].chars().count())
            .unwrap_or_default()
    } else {
        at
    };
    let start = text[..at]
        .char_indices()
        .rev()
        .nth(13)
        .map_or(0, |(i, _)| i);
    let from = if start == 0 {
        0
    } else {
        text[..start]
            .char_indices()
            .rev()
            .take(10)
            .find(|(_, c)| c.is_whitespace())
            .map_or(start, |(i, _)| i)
    };
    let tail = &text[from..];
    let end = tail.char_indices().nth(100).map_or(tail.len(), |(i, _)| i);
    let mut result = simplified(&tail[..end]);
    if from != 0 {
        result.insert(0, '…');
    }
    if end < tail.len() {
        result.push('…');
    }
    result
}

pub(crate) fn result_details(author: &str, timestamp: Option<i64>) -> String {
    let Some(date) = timestamp.and_then(local_datetime) else {
        return author.to_owned();
    };
    let stamp = date.format("%d %b %Y, %H:%M");
    if author.is_empty() {
        stamp.to_string()
    } else {
        format!("{author} · {stamp}")
    }
}

/// First letter of the simplified display name, plus the last word's first
/// letter, uppercased.
pub fn initials(name: &str) -> String {
    let mut words = name.split_whitespace();
    let mut result = String::new();
    for word in [words.next(), words.next_back()].into_iter().flatten() {
        if let Some(first) = word.chars().next() {
            result.extend(first.to_uppercase());
        }
    }
    result
}

/// Local calendar date for a wire timestamp, or `None` when absent/invalid.
pub fn local_date(timestamp: Option<i64>) -> Option<NaiveDate> {
    timestamp
        .and_then(local_datetime)
        .map(|value| value.date_naive())
}

fn clock_time(value: DateTime<Local>) -> String {
    format!("{:02}:{:02}", value.hour(), value.minute())
}

/// A post's day boundary and clock label use the same local instant.
pub(crate) fn message_time(timestamp: Option<i64>) -> (Option<NaiveDate>, String) {
    let Some(value) = timestamp.and_then(local_datetime) else {
        return (None, String::new());
    };
    (Some(value.date_naive()), clock_time(value))
}

/// `HH:MM` for the same local day as `now`, otherwise `DD Mon`.
pub fn stamp(timestamp: Option<i64>, now: i64) -> String {
    let Some(value) = timestamp.and_then(local_datetime) else {
        return String::new();
    };
    let Some(today) = local_datetime(now) else {
        return String::new();
    };
    if value.date_naive() == today.date_naive() {
        clock_time(value)
    } else {
        value.format("%d %b").to_string()
    }
}

/// `Today`, `Yesterday`, or the full English weekday/date.
pub fn day_label(date: NaiveDate, today: NaiveDate) -> String {
    if date == today {
        return "Today".to_owned();
    }
    if today.pred_opt() == Some(date) {
        return "Yesterday".to_owned();
    }
    date.format("%A, %d %B %Y").to_string()
}

/// Human-readable byte size with binary units, or empty for a negative size.
pub fn size_label(bytes: i64) -> String {
    if bytes < 0 {
        return String::new();
    }
    if bytes < 1024 {
        return format!("{bytes} {}", if bytes == 1 { "byte" } else { "bytes" });
    }
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut amount = bytes as f64 / 1024.0;
    let mut unit = 0;
    while amount >= 1024.0 && unit + 1 < UNITS.len() {
        amount /= 1024.0;
        unit += 1;
    }
    format!("{amount:.2} {}", UNITS[unit])
}

/// Keep ordinary chat on the plain-text path. Slint supports lists, but only
/// if their markers reach Markdown, and it collapses blank paragraph lines.
pub fn rich_text(text: &str) -> StyledText {
    let links = text.contains("://")
        || text
            .match_indices('.')
            .any(|(i, _)| www_start(text, i).is_some());
    if !links
        && !text.contains(['*', '_', '`', '~', '['])
        && !text.lines().any(|line| {
            let body = line.trim_start();
            list_item(body) || body.starts_with(['#', '>']) || is_rule(body)
        })
    {
        return StyledText::from_plain_text(text);
    }
    let linked = if links {
        linkify(text)
    } else {
        Cow::Borrowed(text)
    };
    let source = chat_spacing(&linked);
    StyledText::from_markdown(&source).unwrap_or_else(|_| StyledText::from_plain_text(text))
}

fn list_item(line: &str) -> bool {
    let number = line.trim_start_matches(|c: char| c.is_ascii_digit());
    ["- ", "+ ", "* "]
        .iter()
        .any(|marker| line.starts_with(marker))
        || (number.len() < line.len() && (number.starts_with(". ") || number.starts_with(") ")))
}

fn chat_spacing(text: &str) -> Cow<'_, str> {
    if !text.contains('\n') && !text.starts_with([' ', '\t', '#', '>']) && !is_rule(text) {
        return Cow::Borrowed(text);
    }
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0;
    // Slint accepts inline code, but a block would disable formatting and
    // links throughout the post. Use the parser's boundaries and literal text.
    if text.contains(['`', '\t']) || text.contains("~~~") || text.contains("    ") {
        let mut events = Parser::new(text).into_offset_iter();
        while let Some((event, range)) = events.next() {
            // Rewriting block prefixes can pair otherwise literal backticks,
            // or change the contents of an inline span crossing a newline.
            if matches!(&event, Event::Text(t) if t.contains('`'))
                || matches!(event, Event::Code(_) if text[range.clone()].contains('\n'))
            {
                return Cow::Borrowed(text);
            }
            let Event::Start(Tag::CodeBlock(_)) = event else {
                continue;
            };
            let start = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
            // Keep standalone code and nested constructs verbatim.
            if !text[start..range.start].trim().is_empty()
                || (text[..start].trim().is_empty() && text[range.end..].trim().is_empty())
            {
                return Cow::Borrowed(text);
            }
            prose(&mut result, &text[cursor..start]);
            // Keep link brackets and formatting from spanning the sample.
            result.push('\n');
            let mut code = String::new();
            for (event, _) in events.by_ref() {
                let Event::Text(content) = event else { break };
                code.push_str(&content);
            }
            for (i, line) in code.lines().enumerate() {
                if i != 0 {
                    result.push('\n');
                }
                result.push_str("\u{a0}\u{a0}");
                if !line.is_empty() {
                    let ticks = "`".repeat(1 + line.matches('`').count());
                    result.push_str(&format!("{ticks} {line} {ticks}"));
                }
            }
            // A closing fence excludes its line ending from the range.
            cursor = range.end;
            if !text[range].ends_with('\n') {
                let rest = text[cursor..].trim_start_matches([' ', '\t', '\r']);
                cursor = text.len() - rest.len() + usize::from(rest.starts_with('\n'));
            }
            result.push_str("\n\n");
        }
    }
    prose(&mut result, &text[cursor..]);
    Cow::Owned(result)
}

fn is_rule(line: &str) -> bool {
    matches!(line, "---" | "***" | "___")
}

fn prose(result: &mut String, text: &str) {
    for raw in text.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        let body = line.trim_start_matches([' ', '\t']);
        let indent = &line[..line.len() - body.len()];
        let title = body.trim_start_matches('#');
        // One non-breaking space preserves blank lines and short indents.
        // Leave list indentation for the Markdown parser.
        if body.is_empty() {
            result.push('\u{a0}');
        } else if let Some(quote) = body.strip_prefix("> ") {
            result.push_str("▎ ");
            result.push_str(quote);
        } else if (1..=6).contains(&(body.len() - title.len())) && title.starts_with(' ') {
            result.push_str("**");
            result.push_str(title.trim());
            result.push_str("**");
        } else if is_rule(body) {
            result.push_str("────────");
        } else if !indent.is_empty() && !list_item(body) {
            result.push('\u{a0}');
            result.push_str(&line[1..]);
        } else {
            result.push_str(line);
        }
        if raw.ends_with('\n') {
            result.push('\n');
        }
    }
}

/// A short address starts a token, never the tail of an email or file path.
fn www_start(text: &str, dot: usize) -> Option<usize> {
    let start = dot.checked_sub(3)?;
    if !text.get(start..=dot)?.eq_ignore_ascii_case("www.") {
        return None;
    }
    let before = text[..start].trim_end_matches(['*', '_', '~']);
    (before.is_empty()
        || before.ends_with(char::is_whitespace)
        || before.ends_with(['(', '[', '{', '"', '\'', '“', '‘']))
    .then_some(start)
}

/// Reuse Slint's Markdown parser to skip code, HTML and existing links.
/// Scan the original source so punctuation inside a URL survives intact.
fn linkify(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    let mut skip = 0;
    let parser = Parser::new_ext(text, Options::ENABLE_STRIKETHROUGH);
    for (event, range) in parser.into_offset_iter() {
        if range.end <= skip {
            continue;
        }
        match event {
            Event::Start(Tag::Link { .. } | Tag::Image { .. } | Tag::CodeBlock(_)) => {
                skip = range.end;
                continue;
            }
            Event::Text(_) => {}
            _ => continue,
        }
        for (offset, _) in text[range.clone()].match_indices([':', '.']) {
            let at = range.start + offset;
            if at < skip {
                continue;
            }
            let start = if text[at..].starts_with("://") {
                text[..at]
                    .trim_end_matches(|c: char| c.is_alphanumeric())
                    .len()
            } else if let Some(start) = www_start(text, at) {
                start
            } else {
                continue;
            };
            if start < skip || text[..start].ends_with('@') {
                continue;
            }
            let mut url = url_token(&text[start..]);
            for delimiter in ["**", "__", "~~", "*", "_"] {
                if text[..start].ends_with(delimiter)
                    && let Some(inner) = url.strip_suffix(delimiter)
                {
                    url = inner;
                    break;
                }
            }
            // Skip even rejected candidates, including any URL in the query.
            skip = start + url.len();
            if let Some(url) = talk_core::composer::web_link(url) {
                out.push_str(&text[copied..start]);
                out.push('<');
                out.push_str(&url);
                out.push('>');
                copied = skip;
            }
        }
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// Keep balanced parentheses in paths and brackets in IPv6 addresses.
fn url_token(text: &str) -> &str {
    let (mut parens, mut brackets) = (0, 0);
    let mut end = text.len();
    for (offset, c) in text.char_indices() {
        match c {
            '(' => parens += 1,
            ')' if parens > 0 => parens -= 1,
            '[' => brackets += 1,
            ']' if brackets > 0 => brackets -= 1,
            c if !c.is_whitespace() && !")]}<>\"`“”’".contains(c) => continue,
            _ => {
                end = offset;
                break;
            }
        }
    }
    text[..end].trim_end_matches(['.', ',', '!', '?', ';', ':', '\'', '…'])
}
