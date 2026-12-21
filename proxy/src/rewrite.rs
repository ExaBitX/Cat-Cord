//! Discord message-body rewriting.
//!
//! The interesting entry point is [`rewrite_message_body`]. It takes the raw
//! JSON request body of a Discord "send/edit message" call, replaces custom
//! emoji tags (`<:name:id>` / `<a:name:id>`) in `content` with CDN links, and
//! returns the re-serialized body (whose length is then used for
//! `Content-Length` by the proxy).

use serde_json::Value;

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
        format!("https://cdn.discordapp.com/emojis/{id}.{ext}"),
    ))
}

/// Rewrites a message JSON body.
///
/// Returns `None` when the body is not a JSON object with a string `content`
/// field, in which case the caller forwards the original bytes untouched.
pub fn rewrite_message_body(body: &[u8]) -> Option<Vec<u8>> {
    let mut value: Value = serde_json::from_slice(body).ok()?;
    let content = value.get("content")?.as_str()?;
    let rewritten = replace_emoji_tags(content);
    value["content"] = Value::String(rewritten);
    serde_json::to_vec(&value).ok()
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
    fn rewrite_json() {
        let body = br#"{"content":"hi <:cat:12345>","nonce":"1"}"#;
        let out = rewrite_message_body(body).unwrap();
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            value["content"],
            "hi https://cdn.discordapp.com/emojis/12345.png"
        );
        assert_eq!(value["nonce"], "1");

        assert!(rewrite_message_body(b"not json").is_none());
        assert!(rewrite_message_body(br#"{"content":42}"#).is_none());
        assert!(rewrite_message_body(br#"{"foo":"bar"}"#).is_none());
    }
}
