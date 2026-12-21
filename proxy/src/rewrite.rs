//! Discord message-body rewriting.
//!
//! The interesting entry point is [`rewrite_message_body`]. It takes the raw
//! JSON request body of a Discord "send/edit message" call, replaces custom
//! emoji tags (`<:name:id>` / `<a:name:id>`) in `content` with CDN links, and
//! returns the re-serialized body (whose length is then used for
//! `Content-Length` by the proxy).

use serde_json::Value;

use crate::gateway::EmojiSet;

/// Discord's SUPPRESS_NOTIFICATIONS message flag.
const SILENT_FLAG: u64 = 4096;

/// Outgoing-message transforms configured from the environment.
#[derive(Clone, Default)]
pub struct OutgoingOptions {
    /// Do not ping the user you reply to (Vencord noReplyMention).
    pub no_reply_mention: bool,
    /// Send with SUPPRESS_NOTIFICATIONS (silent message toggle).
    pub silent: bool,
    /// Strip tracking parameters from links you send (clearURLs).
    pub clear_urls: bool,
    /// Rewrite canary/ptb message links to discord.com (normalizeMessageLinks).
    pub normalize_links: bool,
    /// Literal find/replace pairs applied to outgoing content (textReplace).
    pub text_replace: Vec<(String, String)>,
    /// Uppercase outgoing content (writeUpperCase).
    pub uppercase: bool,
    /// Trim common indentation inside code blocks (unindent).
    pub unindent: bool,
    /// Text appended to every outgoing message (signature).
    pub signature: Option<String>,
    /// Reverse outgoing content (talkInReverse).
    pub reverse: bool,
    /// Turn backticked times into Discord timestamps (sendTimestamps).
    pub send_timestamps: bool,
    /// Send stickers as CDN links instead of sticker_ids (fakeNitro).
    pub sticker_links: bool,
}

impl OutgoingOptions {
    pub fn from_env() -> Self {
        Self {
            no_reply_mention: std::env::var_os("CATCORD_PROXY_NO_REPLY_MENTION").is_some(),
            silent: std::env::var_os("CATCORD_PROXY_SILENT_SEND").is_some(),
            clear_urls: std::env::var_os("CATCORD_PROXY_CLEAR_URLS").is_some(),
            normalize_links: std::env::var_os("CATCORD_PROXY_NORMALIZE_LINKS").is_some(),
            // "foo=bar;baz=qux" (semicolon-separated so values may contain '=').
            text_replace: std::env::var("CATCORD_PROXY_TEXT_REPLACE")
                .unwrap_or_default()
                .split(';')
                .filter_map(|rule| {
                    let (from, to) = rule.split_once('=')?;
                    (!from.is_empty()).then(|| (from.to_string(), to.to_string()))
                })
                .collect(),
            uppercase: std::env::var_os("CATCORD_PROXY_UPPERCASE").is_some(),
            unindent: std::env::var_os("CATCORD_PROXY_UNINDENT").is_some(),
            signature: std::env::var("CATCORD_PROXY_SIGNATURE").ok().filter(|s| !s.is_empty()),
            reverse: std::env::var_os("CATCORD_PROXY_REVERSE").is_some(),
            send_timestamps: std::env::var_os("CATCORD_PROXY_SEND_TIMESTAMPS").is_some(),
            sticker_links: std::env::var_os("CATCORD_PROXY_STICKER_LINKS").is_some(),
        }
    }

    pub fn is_default(&self) -> bool {
        !self.no_reply_mention && !self.silent && !self.clear_urls && !self.normalize_links
            && self.text_replace.is_empty() && !self.uppercase && !self.unindent
            && self.signature.is_none() && !self.reverse && !self.send_timestamps
            && !self.sticker_links
    }
}

/// Returns true for `/channels/<id>/messages` and
/// `/channels/<id>/messages/<mid>`, optionally with a query string.
///
/// Ids are Discord snowflakes, so only ASCII digits are accepted.
pub fn is_message_path(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    let path = path.trim_end_matches('/');
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();

    let is_id = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());

    matches!(segments.as_slice(),
        ["channels", channel, "messages"] if is_id(channel)
    ) || matches!(segments.as_slice(),
        ["channels", channel, "messages", message] if is_id(channel) && is_id(message)
    )
}

/// Replaces every `<:name:id>` / `<a:name:id>` custom emoji tag with a CDN URL.
///
/// Malformed tags are left as written.
pub fn replace_emoji_tags(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find('<') {
        output.push_str(&rest[..start]);
        let candidate = &rest[start..];
        match parse_emoji_tag(candidate) {
            Some((consumed, url)) => {
                output.push_str(&url);
                rest = &candidate[consumed..];
            }
            None => {
                output.push('<');
                rest = &candidate[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

/// Parses a tag at the start of `s` (which must start with `<`).
/// Returns `(bytes_consumed, cdn_url)`.
fn parse_emoji_tag(s: &str) -> Option<(usize, String)> {
    parse_emoji_tag_parts(s).map(|(n, _, _, url)| (n, url))
}

/// Like [`parse_emoji_tag`] but also returns whether it is animated and the id.
fn parse_emoji_tag_parts(s: &str) -> Option<(usize, bool, u64, String)> {
    let (prefix_len, animated) = if s.starts_with("<a:") {
        (3, true)
    } else if s.starts_with("<:") {
        (2, false)
    } else {
        return None;
    };

    let body = &s[prefix_len..];
    let end = body.find('>')?;
    let mut parts = body[..end].split(':');
    let name = parts.next()?;
    let id = parts.next()?;

    if parts.next().is_some()
        || name.is_empty()
        || id.is_empty()
        || !id.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    let ext = if animated { "gif" } else { "png" };
    Some((
        prefix_len + end + 1,
        animated,
        id.parse().ok()?,
        format!("https://cdn.discordapp.com/emojis/{id}.{ext}"),
    ))
}

/// Replaces only emoji the account cannot send: animated ones, or ids
/// not in the guild emoji set observed from the gateway. With an empty
/// set (gateway not seen yet) every custom emoji is converted, which is
/// the old behavior.
pub fn replace_unusable_emoji(input: &str, allowed: &EmojiSet) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('<') {
        output.push_str(&rest[..start]);
        let candidate = &rest[start..];
        match parse_emoji_tag_parts(candidate) {
            Some((consumed, animated, id, url)) => {
                if animated || !allowed.contains(id) {
                    output.push_str(&url);
                } else {
                    output.push_str(&candidate[..consumed]);
                }
                rest = &candidate[consumed..];
            }
            None => {
                output.push('<');
                rest = &candidate[1..];
            }
        }
    }
    output.push_str(rest);
    output
}

/// Rewrites a message JSON body.
///
/// Returns `None` when the body is not a JSON object with a string `content`
/// field, in which case the caller forwards the original bytes untouched.
pub fn rewrite_message_body(body: &[u8]) -> Option<Vec<u8>> {
    rewrite_message_body_with(body, &EmojiSet::default())
}

const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "yclid", "msclkid", "igshid", "mc_eid", "mc_cid", "twclid",
];

fn is_tracking(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.starts_with("utm_") || TRACKING_PARAMS.contains(&key.as_str())
}

fn clean_url(url: &str) -> String {
    let Some((base, rest)) = url.split_once('?') else { return url.to_string() };
    let (query, fragment) = match rest.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (rest, None),
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            let key = pair.split('=').next().unwrap_or("");
            !key.is_empty() && !is_tracking(key)
        })
        .collect();
    let mut out = String::from(base);
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

fn clear_tracking(text: &str) -> String {
    text.split(' ')
        .map(|token| {
            if token.starts_with("https://") || token.starts_with("http://") {
                clean_url(token)
            } else {
                token.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Removes the common leading indentation of each fenced code block.
fn unindent_code_blocks(text: &str) -> String {
    let mut out = Vec::new();
    let mut block: Option<Vec<&str>> = None;
    for line in text.split('\n') {
        if line.trim_start().starts_with("```") {
            match block.take() {
                None => {
                    out.push(line);
                    block = Some(Vec::new());
                }
                Some(lines) => {
                    let indent = lines
                        .iter()
                        .filter(|l| !l.trim().is_empty())
                        .map(|l| l.len() - l.trim_start().len())
                        .min()
                        .unwrap_or(0);
                    for l in lines {
                        out.push(&l[indent.min(l.len())..]);
                    }
                    out.push(line);
                }
            }
        } else if let Some(lines) = block.as_mut() {
            lines.push(line);
        } else {
            out.push(line);
        }
    }
    if let Some(lines) = block {
        out.extend(lines);
    }
    out.join("\n")
}

// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

// "12:30", "3:51", "12:00 AM", "0:13PM", "24:00" -> (hour, minute).
fn parse_time_inner(inner: &str) -> Option<(i64, i64)> {
    let text = inner.trim();
    let lower = text.to_ascii_lowercase();
    let (clock, meridiem) = if lower.ends_with("am") {
        (&text[..text.len() - 2], Some("AM"))
    } else if lower.ends_with("pm") {
        (&text[..text.len() - 2], Some("PM"))
    } else {
        (text, None)
    };
    let clock = clock.trim();
    let (h, m) = clock.split_once(':')?;
    if h.is_empty() || h.len() > 2 || m.len() != 2 || m.parse::<i64>().is_err() {
        return None;
    }
    let mut hour: i64 = h.parse().ok()?;
    let minute: i64 = m.parse().ok()?;
    if minute > 59 {
        return None;
    }
    if let Some(mer) = meridiem {
        if hour > 12 {
            return None;
        }
        hour = (hour % 12) + if mer == "PM" { 12 } else { 0 };
    } else if hour > 24 || (hour == 24 && minute != 0) {
        return None;
    }
    Some((hour, minute))
}

// Local seconds since the epoch for the next occurrence of `inner`
// at or after `now_local`, on `today` = (year, month, day).
fn time_token_local(inner: &str, today: (i64, i64, i64), now_local: i64) -> Option<i64> {
    let (hour, minute) = parse_time_inner(inner)?;
    let (y, m, d) = today;
    let mut secs = days_from_civil(y, m, d) * 86400 + hour * 3600 + minute * 60;
    if secs < now_local {
        secs += 86400;
    }
    Some(secs)
}

fn local_now() -> Option<((i64, i64, i64), i64, i64)> {
    unsafe {
        let now = libc::time(std::ptr::null_mut()) as i64;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&(now as libc::time_t), &mut tm).is_null() {
            return None;
        }
        let today = ((tm.tm_year as i64) + 1900, (tm.tm_mon as i64) + 1, tm.tm_mday as i64);
        let offset = tm.tm_gmtoff as i64;
        Some((today, offset, now))
    }
}

// Replaces `HH:MM` (optionally AM/PM) in backticks with `<t:unix:t>`.
fn replace_time_tokens(text: &str) -> String {
    let Some((today, offset, now)) = local_now() else {
        return text.to_string();
    };
    let now_local = now + offset;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inner = &after[..end];
        match time_token_local(inner, today, now_local) {
            Some(local_secs) => {
                let unix = local_secs - offset;
                out.push_str(&format!("<t:{unix}:t>"));
            }
            None => {
                out.push('`');
                out.push_str(inner);
                out.push('`');
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn normalize_links(text: &str) -> String {
    text.replace("canary.discord.com/channels", "discord.com/channels")
        .replace("ptb.discord.com/channels", "discord.com/channels")
}

/// Applies the outgoing transforms: emoji links plus the optional
/// reply-mention and silent-send edits. Returns `None` when the body
/// would not change (the proxy then forwards the original bytes).
pub fn transform_body(body: &[u8], allowed: &EmojiSet, opts: &OutgoingOptions) -> Option<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    let mut changed = false;

    if let Some(content) = value.get("content").and_then(|c| c.as_str()) {
        let rewritten = replace_unusable_emoji(content, allowed);
        if rewritten != content {
            value["content"] = Value::String(rewritten);
            changed = true;
        }
    }
    if opts.no_reply_mention && value.get("message_reference").is_some() {
        let allowed_mentions = value
            .as_object_mut()
            .map(|o| o.entry("allowed_mentions").or_insert_with(|| serde_json::json!({})));
        if let Some(am) = allowed_mentions.and_then(|v| v.as_object_mut()) {
            if am.get("replied_user") != Some(&Value::Bool(false)) {
                am.insert("replied_user".into(), Value::Bool(false));
                changed = true;
            }
        }
    }
    if value.get("content").and_then(|c| c.as_str()).is_some()
        && (opts.clear_urls
            || opts.normalize_links
            || opts.uppercase
            || opts.unindent
            || opts.reverse
            || opts.send_timestamps
            || opts.signature.is_some()
            || !opts.text_replace.is_empty())
    {
        let content = value["content"].as_str().unwrap_or("").to_string();
        let mut next = content.clone();
        if opts.clear_urls {
            next = clear_tracking(&next);
        }
        if opts.normalize_links {
            next = normalize_links(&next);
        }
        for (from, to) in &opts.text_replace {
            next = next.replace(from.as_str(), to.as_str());
        }
        if opts.unindent {
            next = unindent_code_blocks(&next);
        }
        if opts.uppercase {
            next = next.to_uppercase();
        }
        if opts.reverse {
            next = next.chars().rev().collect();
        }
        if opts.send_timestamps {
            next = replace_time_tokens(&next);
        }
        if let Some(sig) = &opts.signature {
            if !next.ends_with(sig.as_str()) {
                if !next.is_empty() {
                    next.push('\n');
                }
                next.push_str(sig);
            }
        }
        if next != content {
            value["content"] = Value::String(next);
            changed = true;
        }
    }
    if opts.sticker_links {
        let sticker = value
            .get("sticker_ids")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_u64());
        if let Some(id) = sticker {
            let link = format!("https://media.discordapp.net/stickers/{id}.png?size=160");
            let content = value["content"].as_str().unwrap_or("").to_string();
            value["content"] = Value::String(if content.is_empty() {
                link
            } else {
                format!("{content} {link}")
            });
            if let Some(map) = value.as_object_mut() {
                map.remove("sticker_ids");
            }
            changed = true;
        }
    }
    if opts.silent {
        let flags = value.get("flags").and_then(|f| f.as_u64()).unwrap_or(0);
        if flags & SILENT_FLAG == 0 {
            value["flags"] = Value::from(flags | SILENT_FLAG);
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_vec(&value).ok()
}

/// [`rewrite_message_body`] with the set of emoji ids the account can send.
pub fn rewrite_message_body_with(body: &[u8], allowed: &EmojiSet) -> Option<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    let content = value.get("content")?.as_str()?;
    let rewritten = replace_unusable_emoji(content, allowed);
    if rewritten == content {
        return None;
    }
    value["content"] = Value::String(rewritten);
    serde_json::to_vec(&value).ok()
}

#[cfg(test)]
fn set_for_test(set: &EmojiSet, id: u64) {
    // The set is only writable through the gateway observer in production;
    // tests go through the public observe() with a synthetic payload.
    let payload = format!("{{\"op\":0,\"t\":\"GUILD_CREATE\",\"d\":{{\"emojis\":[{{\"id\":\"{id}\"}}]}}}}");
    crate::gateway::observe(payload.as_bytes(), set);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_paths() {
        assert!(is_message_path("/channels/42/messages"));
        assert!(is_message_path("/channels/42/messages/99"));
        assert!(is_message_path("/channels/42/messages?wait=true"));
        assert!(is_message_path("/channels/42/messages/99?x=1"));
        assert!(!is_message_path("/channels/42/messages/99/reactions"));
        assert!(!is_message_path("/channels/abc/messages"));
        assert!(!is_message_path("/channels/42/pins"));
        assert!(!is_message_path("/api/v10/channels/42/messages"));
    }

    #[test]
    fn emoji_tags() {
        assert_eq!(
            replace_emoji_tags("hi <:cat:12345>"),
            "hi https://cdn.discordapp.com/emojis/12345.png"
        );
        assert_eq!(
            replace_emoji_tags("<a:party:777> and <:cat:12345>!"),
            "https://cdn.discordapp.com/emojis/777.gif and https://cdn.discordapp.com/emojis/12345.png!"
        );
        // Malformed tags stay as-is.
        assert_eq!(replace_emoji_tags("<:cat:abc>"), "<:cat:abc>");
        assert_eq!(replace_emoji_tags("<:cat>"), "<:cat>");
        assert_eq!(replace_emoji_tags("1 < 2"), "1 < 2");
        assert_eq!(replace_emoji_tags("<3"), "<3");
    }

    #[test]
    fn outgoing_options_rewrite_reply_mention_and_silent_flag() {
        let set = EmojiSet::default();
        let body = br#"{"content":"hi","message_reference":{"message_id":"1"}}"#;
        let opts = OutgoingOptions { no_reply_mention: true, silent: false, ..Default::default() };
        let out = transform_body(body, &set, &opts).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["allowed_mentions"]["replied_user"], false);
        assert_eq!(v["message_reference"]["message_id"], "1");

        let opts = OutgoingOptions { no_reply_mention: false, silent: true, ..Default::default() };
        let out = transform_body(body, &set, &opts).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["flags"], 4096);
        // Already silent -> no change.
        assert!(transform_body(&out, &set, &opts).is_none());

        // No reply reference -> the reply transform does nothing.
        let opts = OutgoingOptions { no_reply_mention: true, silent: false, ..Default::default() };
        assert!(transform_body(br#"{"content":"hi"}"#, &set, &opts).is_none());
    }

    #[test]
    fn links_are_cleaned_and_normalized() {
        let set = EmojiSet::default();
        let opts = OutgoingOptions { clear_urls: true, ..Default::default() };
        let out = transform_body(br#"{"content":"see https://x.test/a?utm_source=z&id=1"}"#, &set, &opts).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["content"], "see https://x.test/a?id=1");

        let opts = OutgoingOptions { normalize_links: true, ..Default::default() };
        let out = transform_body(br#"{"content":"https://canary.discord.com/channels/1/2"}"#, &set, &opts).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["content"], "https://discord.com/channels/1/2");

        // Already clean -> no change.
        let opts = OutgoingOptions { clear_urls: true, ..Default::default() };
        assert!(transform_body(br#"{"content":"https://x.test/a?id=1"}"#, &set, &opts).is_none());

        let opts = OutgoingOptions { text_replace: vec![("cat".into(), "dog".into())], uppercase: true, ..Default::default() };
        let out = transform_body(br#"{"content":"my cat"}"#, &set, &opts).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["content"], "MY DOG");

        assert_eq!(unindent_code_blocks("```rs\n    fn a() {}\n      let x = 1;\n```"), "```rs\nfn a() {}\n  let x = 1;\n```");

        let opts = OutgoingOptions { signature: Some("-- cat".into()), ..Default::default() };
        let out = transform_body(br#"{"content":"hi"}"#, &set, &opts).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["content"], "hi\n-- cat");
        // The signature is not appended twice.
        assert!(transform_body(&out, &set, &opts).is_none());

        let opts = OutgoingOptions { reverse: true, ..Default::default() };
        let out = transform_body(br#"{"content":"abc"}"#, &set, &opts).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["content"], "cba");
        assert_eq!(unindent_code_blocks("no block\n    indented"), "no block\n    indented");
    }

    #[test]
    fn time_tokens_become_timestamps() {
        assert_eq!(parse_time_inner("12:30"), Some((12, 30)));
        assert_eq!(parse_time_inner("12:00 AM"), Some((0, 0)));
        assert_eq!(parse_time_inner("12:00 PM"), Some((12, 0)));
        assert_eq!(parse_time_inner("0:13PM"), Some((12, 13)));
        assert_eq!(parse_time_inner("24:00"), Some((24, 0)));
        assert_eq!(parse_time_inner("24:01"), None);
        assert_eq!(parse_time_inner("12:75"), None);
        assert_eq!(parse_time_inner("hello"), None);

        // 2026-12-21, now at 10:00 local.
        let today = (2026, 12, 21);
        let now = days_from_civil(2026, 12, 21) * 86400 + 10 * 3600;
        let later = time_token_local("12:30", today, now).unwrap();
        assert_eq!(later, days_from_civil(2026, 12, 21) * 86400 + 12 * 3600 + 30 * 60);
        let passed = time_token_local("09:00", today, now).unwrap();
        assert_eq!(passed, days_from_civil(2026, 12, 22) * 86400 + 9 * 3600);
    }

    #[test]
    fn stickers_become_links_when_enabled() {
        let set = EmojiSet::default();
        let opts = OutgoingOptions { sticker_links: true, ..Default::default() };
        let out = transform_body(br#"{"content":"","sticker_ids":[123]}"#, &set, &opts).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["content"], "https://media.discordapp.net/stickers/123.png?size=160");
        assert!(v.get("sticker_ids").is_none());
        // Existing text is kept before the link.
        let out = transform_body(br#"{"content":"hi","sticker_ids":[9]}"#, &set, &opts).unwrap();
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["content"], "hi https://media.discordapp.net/stickers/9.png?size=160");
        // Disabled: untouched.
        assert!(transform_body(br#"{"sticker_ids":[123]}"#, &set, &OutgoingOptions::default()).is_none());
    }

    #[test]
    fn rewrite_json() {
        let body = br#"{"content":"hi <:cat:12345>","nonce":"1"}"#;
        let out = rewrite_message_body(body).unwrap();
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            value["content"],
            "hi https://cdn.discordapp.com/emojis/12345.png"
        );
        assert_eq!(value["nonce"], "1");

        // With an emoji set, sendable emoji are kept and others converted.
        let set = EmojiSet::default();
        set_for_test(&set, 12345);
        let out = rewrite_message_body_with(
            br#"{"content":"ok <:cat:12345> bad <:dog:999> anim <a:x:12345>"}"#,
            &set,
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            value["content"],
            "ok <:cat:12345> bad https://cdn.discordapp.com/emojis/999.png anim https://cdn.discordapp.com/emojis/12345.gif"
        );
        // Nothing to change -> None (original bytes are forwarded).
        assert!(rewrite_message_body_with(br#"{"content":"ok <:cat:12345>"}"#, &set).is_none());

        assert!(rewrite_message_body(b"not json").is_none());
        assert!(rewrite_message_body(br#"{"content":42}"#).is_none());
        assert!(rewrite_message_body(br#"{"foo":"bar"}"#).is_none());
    }
}
