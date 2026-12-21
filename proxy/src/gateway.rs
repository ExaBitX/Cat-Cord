//! Gateway bridge: relays Discord's websocket frames untouched while
//! observing them, and keeps the set of guild emoji ids the account can
//! already send, so the message rewriter only converts the rest.
//!
//! The relay never re-encodes a frame: compression contexts stay the
//! client's, and a decode failure only means we observe nothing.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio_tungstenite::WebSocketStream;
use tungstenite::Message;

/// Emoji ids seen in READY / GUILD_CREATE (all guilds the user is in).
#[derive(Clone, Default)]
pub struct EmojiSet(Arc<Mutex<HashSet<u64>>>);

impl EmojiSet {
    pub fn contains(&self, id: u64) -> bool {
        self.0.lock().map(|s| s.contains(&id)).unwrap_or(false)
    }

    pub fn len(&self) -> usize {
        self.0.lock().map(|s| s.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn insert(&self, id: u64) {
        if let Ok(mut set) = self.0.lock() {
            set.insert(id);
        }
    }
}

/// Streaming zlib inflater for Discord's `zlib-stream` transport.
pub struct Inflater {
    decompress: flate2::Decompress,
}

impl Default for Inflater {
    fn default() -> Self {
        Self { decompress: flate2::Decompress::new(true) }
    }
}

impl Inflater {
    /// Feeds one gateway frame; returns any complete JSON payload.
    /// Discord flushes each message with the 00 00 ff ff marker.
    pub fn push(&mut self, chunk: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(chunk.len() * 4 + 64);
        let before = self.decompress.total_in();
        let status = self
            .decompress
            .decompress_vec(chunk, &mut out, flate2::FlushDecompress::Sync)
            .ok()?;
        if self.decompress.total_in() == before && chunk.is_empty() {
            return None;
        }
        if matches!(status, flate2::Status::Ok | flate2::Status::BufError) && out.is_empty() {
            return None;
        }
        // A zlib-stream message ends with the sync-flush marker.
        if chunk.ends_with(&[0x00, 0x00, 0xff, 0xff]) {
            Some(out)
        } else {
            None
        }
    }
}

/// Streaming zlib compressor for re-encoded frames once we modify one.
pub struct Deflater {
    compress: flate2::Compress,
}

impl Default for Deflater {
    fn default() -> Self {
        Self { compress: flate2::Compress::new(flate2::Compression::default(), true) }
    }
}

impl Deflater {
    /// Deflates one JSON payload into a zlib-stream frame. One sync
    /// flush is enough with a buffer sized for the worst case; a full
    /// buffer is retried once with more space (never re-flushed in a
    /// loop: each flush would emit another marker).
    pub fn frame(&mut self, json: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(json.len() + 512);
        if let Ok(flate2::Status::BufError) =
            self.compress.compress_vec(json, &mut out, flate2::FlushCompress::Sync)
        {
            out.reserve(4096);
            let _ = self.compress.compress_vec(&[], &mut out, flate2::FlushCompress::Sync);
        }
        // A sync flush already ends with the marker; add it only if the
        // flush couldn't finish (full buffer).
        if !out.ends_with(&[0x00, 0x00, 0xff, 0xff]) {
            out.extend_from_slice(&[0x00, 0x00, 0xff, 0xff]);
        }
        out
    }
}

/// Turns a fake emoji CDN link back into a native emoji tag so
/// Phoenix's own renderer draws it: `<:name:id>` / `<a:name:id>`.
fn link_to_emoji_tag(url: &str) -> Option<String> {
    let rest = url.strip_prefix("https://cdn.discordapp.com/emojis/")?;
    let (id, tail) = rest.split_once('.')?;
    if !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let animated = tail.starts_with("gif");
    let name = url
        .split_once("name=")
        .map(|(_, n)| n.split('&').next().unwrap_or("emoji"))
        .filter(|n| !n.is_empty())
        .unwrap_or("emoji");
    Some(if animated {
        format!("<a:{name}:{id}>")
    } else {
        format!("<:{name}:{id}>")
    })
}

/// Replaces fake emoji links in `content` with native tags.
fn render_fake_emojis(content: &str) -> String {
    content
        .split(' ')
        .map(|token| {
            let trimmed = token.trim_matches(|c| c == '(' || c == ')' || c == '<' || c == '>');
            match link_to_emoji_tag(trimmed) {
                Some(tag) => token.replace(trimmed, &tag),
                None => token.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Recognized fake emoji/sticker link URLs in a message's content.
fn fake_link_urls(content: &str) -> Vec<String> {
    let mut urls = Vec::new();
    for token in content.split_whitespace() {
        let token = token.trim_matches(|c| c == '(' || c == ')' || c == '<' || c == '>');
        if !token.starts_with("https://cdn.discordapp.com/") {
            continue;
        }
        if token.contains("/emojis/") || token.contains("/stickers/") || token.contains("/avatars/") {
            urls.push(token.to_string());
        }
    }
    urls
}

/// Reveals spoilers in a message's content: `||text||` -> `text`.
fn reveal_spoilers(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(start) = rest.find("||") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("||") {
            Some(end) => {
                out.push_str(&after[..end]);
                rest = &after[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// Removes embeds and attachments that Discord generated for fake
/// emoji/sticker links, and optionally reveals spoilers. Returns the
/// re-encoded JSON when changed.
pub fn strip_fake_embeds(json: &[u8]) -> Option<Vec<u8>> {
    transform_incoming(json, false)
}

/// Removes `keys` from every object in the tree, returning whether
/// anything was removed.
fn strip_fields(v: &mut serde_json::Value, keys: &[&str]) -> bool {
    match v {
        serde_json::Value::Object(map) => {
            let mut changed = false;
            for key in keys {
                changed |= map.remove(*key).is_some();
            }
            for child in map.values_mut() {
                changed |= strip_fields(child, keys);
            }
            changed
        }
        serde_json::Value::Array(items) => {
            items.iter_mut().fold(false, |acc, x| strip_fields(x, keys) | acc)
        }
        _ => false,
    }
}

/// Removes profile-theme fields from every user object (Vencord
/// noProfileThemes) - the client then has nothing to render.
fn strip_profile_themes(v: &mut serde_json::Value) -> bool {
    strip_fields(v, &["theme_colors", "display_name_styles"])
}

/// Drops a reply reference whose target message is missing, so the
/// client doesn't render "Message could not be loaded" (Vencord
/// validReply concept).
pub fn fix_broken_replies(json: &[u8]) -> Option<Vec<u8>> {
    let mut v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let event = v["t"].as_str().unwrap_or("");
    if event != "MESSAGE_CREATE" && event != "MESSAGE_UPDATE" {
        return None;
    }
    v["d"].get("message_reference")?;
    let referenced = v["d"].get("referenced_message").map(|r| !r.is_null()).unwrap_or(false);
    if referenced {
        return None;
    }
    v["d"].as_object_mut()?.remove("message_reference");
    serde_json::to_vec(&v).ok()
}

/// Removes avatar decorations from every user object (Vencord declutter).
pub fn strip_avatar_decorations(json: &[u8]) -> Option<Vec<u8>> {
    let mut v: serde_json::Value = serde_json::from_slice(json).ok()?;
    if strip_fields(&mut v, &["avatar_decoration_data"]) {
        serde_json::to_vec(&v).ok()
    } else {
        None
    }
}

/// Applies a name format template to every message author:
/// "{display}" is the display name (or username) and "{username}" the
/// handle (Vencord showMeYourName).
fn format_author_names(v: &mut serde_json::Value, template: &str) -> bool {
    let Some(author) = v["d"]["author"].as_object_mut() else {
        return false;
    };
    let username = author.get("username").and_then(|u| u.as_str()).unwrap_or("").to_string();
    if username.is_empty() {
        return false;
    }
    let display = author
        .get("global_name")
        .and_then(|n| n.as_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(&username)
        .to_string();
    let formatted = template.replace("{display}", &display).replace("{username}", &username);
    if formatted == display {
        return false;
    }
    author.insert("global_name".into(), serde_json::Value::String(formatted));
    true
}

/// Rewrites Discord's media proxy URLs to the original CDN ones
/// (Vencord fixImagesQuality): drops the width/height resize params.
fn upscale_media_urls(v: &mut serde_json::Value) -> bool {
    match v {
        serde_json::Value::String(s) => {
            let Some(rest) = s.strip_prefix("https://media.discordapp.net/") else {
                return false;
            };
            let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
            let kept: Vec<&str> = query
                .split('&')
                .filter(|p| !p.starts_with("width=") && !p.starts_with("height="))
                .collect();
            let mut out = format!("https://cdn.discordapp.com/{path}");
            if !kept.is_empty() {
                out.push('?');
                out.push_str(&kept.join("&"));
            }
            *s = out;
            true
        }
        serde_json::Value::Array(items) => {
            items.iter_mut().fold(false, |acc, x| upscale_media_urls(x) | acc)
        }
        serde_json::Value::Object(map) => {
            map.values_mut().fold(false, |acc, x| upscale_media_urls(x) | acc)
        }
        _ => false,
    }
}

/// [`strip_fake_embeds`] with spoiler revealing toggled.
pub fn transform_incoming(json: &[u8], spoilers: bool) -> Option<Vec<u8>> {
    transform_incoming_with(json, spoilers, false, false)
}

/// Full incoming transform: spoilers and profile-theme stripping.
pub fn transform_incoming_with(
    json: &[u8],
    spoilers: bool,
    no_profile_themes: bool,
    upscale_media: bool,
) -> Option<Vec<u8>> {
    transform_incoming_full(json, spoilers, no_profile_themes, upscale_media, false)
}

/// Full incoming transform including turning fake emoji links back into
/// native emoji tags so Phoenix renders them.
pub fn transform_incoming_full(
    json: &[u8],
    spoilers: bool,
    no_profile_themes: bool,
    upscale_media: bool,
    render_emojis: bool,
) -> Option<Vec<u8>> {
    transform_incoming_names(json, spoilers, no_profile_themes, upscale_media, render_emojis, None)
}

/// Full incoming transform plus an optional author name template.
#[allow(clippy::too_many_arguments)]
pub fn transform_incoming_names(
    json: &[u8],
    spoilers: bool,
    no_profile_themes: bool,
    upscale_media: bool,
    render_emojis: bool,
    name_format: Option<&str>,
) -> Option<Vec<u8>> {
    let mut v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let event = v["t"].as_str().unwrap_or("");
    let is_message = event == "MESSAGE_CREATE" || event == "MESSAGE_UPDATE";
    let mut changed = false;

    if no_profile_themes {
        changed |= strip_profile_themes(&mut v);
    }
    if upscale_media {
        changed |= upscale_media_urls(&mut v);
    }
    if is_message {
        if let Some(template) = name_format {
            changed |= format_author_names(&mut v, template);
        }
        if spoilers {
            if let Some(content) = v["d"]["content"].as_str() {
                let revealed = reveal_spoilers(content);
                if revealed != content {
                    v["d"]["content"] = serde_json::Value::String(revealed);
                    changed = true;
                }
            }
        }
        // Embeds/attachments Discord generated for fake emoji/sticker links.
        let urls = v["d"]["content"].as_str().map(fake_link_urls).unwrap_or_default();
        if render_emojis {
            if let Some(content) = v["d"]["content"].as_str() {
                let rendered = render_fake_emojis(content);
                if rendered != content {
                    v["d"]["content"] = serde_json::Value::String(rendered);
                    changed = true;
                }
            }
        }
        if !urls.is_empty() {
            if let Some(embeds) = v["d"]["embeds"].as_array_mut() {
                let before = embeds.len();
                embeds.retain(|e| !urls.iter().any(|u| e["url"].as_str() == Some(u.as_str())));
                changed |= embeds.len() != before;
            }
            if let Some(attachments) = v["d"]["attachments"].as_array_mut() {
                let before = attachments.len();
                attachments.retain(|a| !urls.iter().any(|u| a["url"].as_str() == Some(u.as_str())));
                changed |= attachments.len() != before;
            }
        }
    }
    if changed {
        serde_json::to_vec(&v).ok()
    } else {
        None
    }
}

/// Whether an outgoing gateway payload is a typing indicator (op 3).
pub fn is_typing_payload(json: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(json)
        .map(|v| v["op"].as_i64() == Some(3))
        .unwrap_or(false)
}

/// Keeps the last messages by id so a later MESSAGE_DELETE can be paired
/// with the content that is gone from Discord. Bounded on purpose.
pub const DELETED_CACHE_MAX: usize = 5000;

/// Updates the cache with a gateway payload. Returns a JSON line to
/// append when a cached message is deleted.
pub fn track_deleted(
    cache: &mut std::collections::VecDeque<(u64, Vec<u8>)>,
    json: &[u8],
    own_id: &mut Option<u64>,
) -> Option<Vec<u8>> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    if v["op"].as_i64() != Some(0) {
        return None;
    }
    match v["t"].as_str()? {
        "READY" => {
            *own_id = v["d"]["user"]["id"].as_str().and_then(|x| x.parse().ok());
            None
        }
        "MESSAGE_CREATE" => {
            let id = v["d"]["id"].as_str()?.parse::<u64>().ok()?;
            if cache.len() >= DELETED_CACHE_MAX {
                cache.pop_front();
            }
            cache.push_back((id, json.to_vec()));
            None
        }
        "MESSAGE_UPDATE" => {
            let id = v["d"]["id"].as_str()?.parse::<u64>().ok()?;
            let new_content = v["d"]["content"].as_str()?;
            let index = cache.iter().position(|(cached, _)| *cached == id)?;
            let mut cached: serde_json::Value = serde_json::from_slice(&cache[index].1).ok()?;
            let old_content = cached["d"]["content"].as_str().unwrap_or("").to_string();
            if old_content == new_content {
                return None;
            }
            cached["d"]["content"] = serde_json::Value::String(new_content.to_string());
            cache[index].1 = serde_json::to_vec(&cached).ok()?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            // A mention of us that an edit removes is a ghost ping.
            let ghost = own_id.is_some_and(|me| {
                let mentioned = |text: &str| text.contains(&format!("<@{me}>")) || text.contains(&format!("<@!{me}>"));
                mentioned(&old_content) && !mentioned(new_content)
            });
            let record = serde_json::json!({
                "edited_at": now,
                "message_id": id,
                "before": old_content,
                "after": new_content,
                "ghost_ping": ghost,
            });
            Some(format!("{record}\n").into_bytes())
        }
        "MESSAGE_DELETE_BULK" => {
            let ids = v["d"]["ids"].as_array()?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            let mut out = Vec::new();
            for id in ids {
                let Some(id) = id.as_str().and_then(|x| x.parse::<u64>().ok()) else { continue };
                let Some(index) = cache.iter().position(|(cached, _)| *cached == id) else { continue };
                let Some((_, message)) = cache.remove(index) else { continue };
                out.extend_from_slice(format!("{{\"deleted_at\":{now},\"message\":").as_bytes());
                out.extend_from_slice(&message);
                out.extend_from_slice(b"}\n");
            }
            if out.is_empty() {
                None
            } else {
                Some(out)
            }
        }
        "MESSAGE_DELETE" => {
            let id = v["d"]["id"].as_str()?.parse::<u64>().ok()?;
            let index = cache.iter().position(|(cached, _)| *cached == id)?;
            let (_, message) = cache.remove(index)?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            let mut record = format!("{{\"deleted_at\":{now},\"message\":").into_bytes();
            record.extend_from_slice(&message);
            record.extend_from_slice(b"}\n");
            Some(record)
        }
        _ => None,
    }
}

/// Records emoji ids from a dispatch payload (READY or GUILD_CREATE).
pub fn observe(json: &[u8], set: &EmojiSet) {
    let Ok(v) = serde_json::from_slice::<Value>(json) else { return };
    if v["op"].as_i64() != Some(0) {
        return;
    }
    let d = &v["d"];
    // READY: d.guilds[].emojis[]; GUILD_CREATE: d.emojis[]
    if let Some(guilds) = d["guilds"].as_array() {
        for g in guilds {
            collect_emojis(&g["emojis"], set);
        }
    }
    collect_emojis(&d["emojis"], set);
}

fn collect_emojis(emojis: &Value, set: &EmojiSet) {
    let Some(list) = emojis.as_array() else { return };
    for e in list {
        if let Some(id) = e["id"].as_str().and_then(|s| s.parse::<u64>().ok()) {
            set.insert(id);
        }
    }
}

/// Relays frames both ways, observing server frames on the way past.
pub async fn bridge<S>(client: WebSocketStream<S>, upstream: WebSocketStream<UpstreamStream>, set: EmojiSet)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut client_tx, mut client_rx) = client.split();
    let (mut up_tx, mut up_rx) = upstream.split();
    let mut inflater = Inflater::default();
    let mut deflater = Deflater::default();
    // Once a frame is modified, every later frame to the client must be
    // recompressed with our context: the client's inflater state has
    // diverged from the upstream's.
    let mut reencoding = false;
    let set2 = set.clone();

    let silent_typing = std::env::var_os("CATCORD_PROXY_SILENT_TYPING").is_some();
    let reveal = std::env::var_os("CATCORD_PROXY_REVEAL_SPOILERS").is_some();
    let no_themes = std::env::var_os("CATCORD_PROXY_NO_PROFILE_THEMES").is_some();
    let upscale = std::env::var_os("CATCORD_PROXY_FIX_IMAGE_QUALITY").is_some();
    let render_emojis = std::env::var_os("CATCORD_PROXY_RENDER_FAKE_EMOJI").is_some();
    let no_decorations = std::env::var_os("CATCORD_PROXY_NO_AVATAR_DECORATIONS").is_some();
    let valid_reply = std::env::var_os("CATCORD_PROXY_VALID_REPLY").is_some();
    let name_format = std::env::var("CATCORD_PROXY_NAME_FORMAT").ok().filter(|s| !s.is_empty());
    let deleted_log = std::env::var_os("CATCORD_PROXY_DELETED_LOG").is_some();
    let mut deleted_fd = -1;
    if deleted_log {
        if let Some(dir) = crate::plugin_data_dir() {
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("deleted-messages.jsonl"))
            {
                use std::os::unix::io::IntoRawFd;
                deleted_fd = f.into_raw_fd();
            }
        }
    }
    let mut deleted_cache: std::collections::VecDeque<(u64, Vec<u8>)> = std::collections::VecDeque::new();
    let mut own_id: Option<u64> = None;
    let client_to_up = async {
        // Outgoing frames are compressed with the client's own context;
        // we only ever *drop* whole frames, never modify them, so the
        // upstream inflater stays in sync.
        let mut cinflater = Inflater::default();
        while let Some(Ok(msg)) = client_rx.next().await {
            let mut forward = true;
            if silent_typing {
                if let Message::Binary(data) = &msg {
                    if let Some(json) = cinflater.push(data) {
                        if is_typing_payload(&json) {
                            forward = false;
                        }
                    }
                }
            }
            if forward && up_tx.send(msg).await.is_err() {
                break;
            }
        }
    };
    let up_to_client = async {
        while let Some(Ok(msg)) = up_rx.next().await {
            let mut outgoing = Some(msg);
            match &outgoing {
                Some(Message::Binary(data)) => {
                    if let Some(json) = inflater.push(data) {
                        observe(&json, &set2);
                        if deleted_fd >= 0 {
                            if let Some(record) = track_deleted(&mut deleted_cache, &json, &mut own_id) {
                                unsafe {
                                    libc::write(deleted_fd, record.as_ptr() as *const libc::c_void, record.len());
                                }
                            }
                        }
                        let mut transformed = transform_incoming_names(&json, reveal, no_themes, upscale, render_emojis, name_format.as_deref());
                        if no_decorations {
                            transformed = match transformed {
                                Some(modified) => strip_avatar_decorations(&modified).or(Some(modified)),
                                None => strip_avatar_decorations(&json),
                            };
                        }
                        if valid_reply {
                            transformed = match transformed {
                                Some(modified) => fix_broken_replies(&modified).or(Some(modified)),
                                None => fix_broken_replies(&json),
                            };
                        }
                        if transformed.is_some() || reencoding {
                            reencoding = true;
                            let payload = transformed.unwrap_or(json);
                            outgoing = Some(Message::Binary(deflater.frame(&payload).into()));
                        }
                    }
                }
                Some(Message::Text(text)) => observe(text.as_bytes(), &set2),
                _ => {}
            }
            if let Some(msg) = outgoing {
                if client_tx.send(msg).await.is_err() {
                    break;
                }
            }
        }
    };
    tokio::join!(client_to_up, up_to_client);
}

pub type UpstreamStream = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ready_and_guild_create_emoji_ids_are_collected() {
        let set = EmojiSet::default();
        observe(
            br#"{"op":0,"t":"READY","d":{"guilds":[{"emojis":[{"id":"11","name":"a"}]},{"emojis":[{"id":"22"}]}]}}"#,
            &set,
        );
        observe(br#"{"op":0,"t":"GUILD_CREATE","d":{"emojis":[{"id":"33"}]}}"#, &set);
        // Non-dispatch or malformed payloads change nothing.
        observe(br#"{"op":11,"d":{}}"#, &set);
        observe(b"not json", &set);
        assert_eq!(set.len(), 3);
        assert!(set.contains(11) && set.contains(22) && set.contains(33));
        assert!(!set.contains(44));
    }

    #[test]
    fn fake_links_strip_their_embeds_and_attachments() {
        let msg = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"content":"hi https://cdn.discordapp.com/emojis/123.png","embeds":[{"url":"https://cdn.discordapp.com/emojis/123.png"},{"url":"https://example.com"}],"attachments":[{"url":"https://cdn.discordapp.com/emojis/123.png"}]}}"#;
        let out = strip_fake_embeds(msg).expect("changed");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["d"]["embeds"].as_array().unwrap().len(), 1);
        assert_eq!(v["d"]["embeds"][0]["url"], "https://example.com");
        assert_eq!(v["d"]["attachments"].as_array().unwrap().len(), 0);
        // Nothing recognized -> untouched.
        assert!(strip_fake_embeds(br#"{"op":0,"t":"MESSAGE_CREATE","d":{"content":"plain","embeds":[{"url":"https://cdn.discordapp.com/emojis/1.png"}]}}"#).is_none());
        // Other events are untouched.
        assert!(strip_fake_embeds(br#"{"op":0,"t":"PRESENCE_UPDATE","d":{"content":"https://cdn.discordapp.com/emojis/1.png"}}"#).is_none());
    }

    #[test]
    fn spoilers_are_revealed_on_request() {
        let msg = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"content":"a ||secret|| b"}}"#;
        assert!(strip_fake_embeds(msg).is_none());
        let out = transform_incoming(msg, true).expect("changed");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["d"]["content"], "a secret b");
        assert_eq!(reveal_spoilers("||x|| ||y||"), "x y");
        assert_eq!(reveal_spoilers("unclosed ||x"), "unclosed ||x");
    }

    #[test]
    fn deleted_messages_keep_their_content() {
        let mut cache = std::collections::VecDeque::new();
        let create = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"id":"123","content":"secret"}}"#;
        assert!(track_deleted(&mut cache, create, &mut None).is_none());
        assert_eq!(cache.len(), 1);
        let delete = br#"{"op":0,"t":"MESSAGE_DELETE","d":{"id":"123","channel_id":"9"}}"#;
        let record = track_deleted(&mut cache, delete, &mut None).expect("record");
        let text = String::from_utf8(record).unwrap();
        assert!(text.contains("\"deleted_at\":"));
        assert!(text.contains("secret"));
        assert!(cache.is_empty());
        // Deleting something unknown yields nothing.
        assert!(track_deleted(&mut cache, delete, &mut None).is_none());
    }

    #[test]
    fn bulk_deletes_log_every_cached_message() {
        let mut cache = std::collections::VecDeque::new();
        for (id, text) in [("1", "one"), ("2", "two"), ("3", "three")] {
            let create = format!("{{\"op\":0,\"t\":\"MESSAGE_CREATE\",\"d\":{{\"id\":\"{id}\",\"content\":\"{text}\"}}}}");
            track_deleted(&mut cache, create.as_bytes(), &mut None);
        }
        let record = track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_DELETE_BULK","d":{"ids":["1","3","99"]}}"#, &mut None)
            .expect("records");
        let text = String::from_utf8(record).unwrap();
        assert_eq!(text.matches("deleted_at").count(), 2);
        assert!(text.contains("one") && text.contains("three") && !text.contains("two"));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn ghost_pings_are_flagged() {
        let mut cache = std::collections::VecDeque::new();
        let mut own = None;
        track_deleted(&mut cache, br#"{"op":0,"t":"READY","d":{"user":{"id":"555"}}}"#, &mut own);
        assert_eq!(own, Some(555));
        track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_CREATE","d":{"id":"1","content":"hey <@555> look"}}"#, &mut own);
        let record = track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_UPDATE","d":{"id":"1","content":"hey look"}}"#, &mut own).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&record[..record.len()-1]).unwrap();
        assert_eq!(v["ghost_ping"], true);
        // Keeping the mention is not a ghost ping.
        track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_CREATE","d":{"id":"2","content":"<@555> hi"}}"#, &mut own);
        let record = track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_UPDATE","d":{"id":"2","content":"<@555> hi there"}}"#, &mut own).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&record[..record.len()-1]).unwrap();
        assert_eq!(v["ghost_ping"], false);
    }

    #[test]
    fn edits_are_logged_and_update_the_cache() {
        let mut cache = std::collections::VecDeque::new();
        track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_CREATE","d":{"id":"7","content":"first"}}"#, &mut None);
        let edit = track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_UPDATE","d":{"id":"7","content":"second"}}"#, &mut None)
            .expect("edit record");
        let text = String::from_utf8(edit).unwrap();
        assert!(text.contains("\"before\":\"first\""));
        assert!(text.contains("\"after\":\"second\""));
        // The delete record now carries the edited content.
        let record = track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_DELETE","d":{"id":"7"}}"#, &mut None).unwrap();
        assert!(String::from_utf8(record).unwrap().contains("second"));
        // An update without a content change is not logged.
        track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_CREATE","d":{"id":"8","content":"same"}}"#, &mut None);
        assert!(track_deleted(&mut cache, br#"{"op":0,"t":"MESSAGE_UPDATE","d":{"id":"8","content":"same"}}"#, &mut None).is_none());
    }

    #[test]
    fn author_names_follow_the_template() {
        let msg = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"author":{"username":"cat","global_name":"Kitty"},"content":"hi"}}"#;
        let out = transform_incoming_names(msg, false, false, false, false, Some("{display} (@{username})")).expect("changed");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["d"]["author"]["global_name"], "Kitty (@cat)");
        // Falls back to the username when there is no display name.
        let msg2 = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"author":{"username":"cat"},"content":"hi"}}"#;
        let out = transform_incoming_names(msg2, false, false, false, false, Some("{display} (@{username})")).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["d"]["author"]["global_name"], "cat (@cat)");
        // Without a template nothing changes.
        assert!(transform_incoming_names(msg, false, false, false, false, None).is_none());
    }

    #[test]
    fn fake_emoji_links_become_native_tags() {
        assert_eq!(link_to_emoji_tag("https://cdn.discordapp.com/emojis/123.png").unwrap(), "<:emoji:123>");
        assert_eq!(
            link_to_emoji_tag("https://cdn.discordapp.com/emojis/123.gif?size=48&name=party").unwrap(),
            "<a:party:123>"
        );
        assert!(link_to_emoji_tag("https://example.com/emojis/123.png").is_none());
        assert_eq!(render_fake_emojis("hi <:x:1> https://cdn.discordapp.com/emojis/9.png"), "hi <:x:1> <:emoji:9>");
    }

    #[test]
    fn media_urls_are_upscaled_on_request() {
        let msg = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"attachments":[{"url":"https://media.discordapp.net/attachments/1/2/a.png?width=100&height=50&format=webp"}],"content":"x"}}"#;
        let out = transform_incoming_with(msg, false, false, true).expect("changed");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["d"]["attachments"][0]["url"],
            "https://cdn.discordapp.com/attachments/1/2/a.png?format=webp"
        );
        // Other hosts are untouched.
        let msg2 = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"content":"https://example.com/a.png?width=1"}}"#;
        assert!(transform_incoming_with(msg2, false, false, true).is_none());
    }

    #[test]
    fn broken_reply_references_are_dropped() {
        let broken = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"id":"1","message_reference":{"message_id":"9"},"referenced_message":null}}"#;
        let out = fix_broken_replies(broken).expect("changed");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(v["d"].get("message_reference").is_none());
        // A resolvable reply is left alone.
        let ok = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"id":"1","message_reference":{"message_id":"9"},"referenced_message":{"id":"9"}}}"#;
        assert!(fix_broken_replies(ok).is_none());
        // No reference -> nothing.
        assert!(fix_broken_replies(br#"{"op":0,"t":"MESSAGE_CREATE","d":{"id":"1"}}"#).is_none());
    }

    #[test]
    fn avatar_decorations_are_stripped_on_request() {
        let msg = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"author":{"avatar_decoration_data":{"asset":"a"},"username":"x"}}}"#;
        let out = strip_avatar_decorations(msg).expect("changed");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(v["d"]["author"].get("avatar_decoration_data").is_none());
        assert_eq!(v["d"]["author"]["username"], "x");
        assert!(strip_avatar_decorations(br#"{"op":0,"d":{"author":{"username":"x"}}}"#).is_none());
    }

    #[test]
    fn profile_themes_are_stripped_on_request() {
        let msg = br#"{"op":0,"t":"USER_UPDATE","d":{"theme_colors":[1,2],"display_name_styles":{"a":1},"username":"x"}}"#;
        let out = transform_incoming_with(msg, false, true, false).expect("changed");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert!(v["d"].get("theme_colors").is_none());
        assert!(v["d"].get("display_name_styles").is_none());
        assert_eq!(v["d"]["username"], "x");
        assert!(transform_incoming_with(msg, false, false, false).is_none());
    }

    #[test]
    fn typing_payloads_are_recognized() {
        assert!(is_typing_payload(br#"{"op":3,"d":{"channel_id":"1"}}"#));
        assert!(!is_typing_payload(br#"{"op":0,"t":"MESSAGE_CREATE","d":{}}"#));
        assert!(!is_typing_payload(b"not json"));
    }

    #[test]
    fn deflate_then_inflate_roundtrips() {
        let payload = br#"{"op":0,"t":"MESSAGE_CREATE","d":{"content":"x"}}"#;
        let mut deflater = Deflater::default();
        let mut inflater = Inflater::default();
        let frame = deflater.frame(payload);
        assert_eq!(inflater.push(&frame).expect("complete"), payload.to_vec());
        // A second frame in the same stream context also roundtrips.
        let frame2 = deflater.frame(payload);
        assert_eq!(inflater.push(&frame2).expect("complete"), payload.to_vec());
    }

    #[test]
    fn inflater_decodes_a_zlib_stream_message() {
        use std::io::Write;
        let payload = br#"{"op":0,"t":"GUILD_CREATE","d":{"emojis":[{"id":"77"}]}}"#;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(payload).unwrap();
        let mut chunk = enc.finish().unwrap();
        chunk.extend_from_slice(&[0x00, 0x00, 0xff, 0xff]);
        let mut inflater = Inflater::default();
        let out = inflater.push(&chunk).expect("complete message");
        assert_eq!(out, payload.to_vec());
    }
}
