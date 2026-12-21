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
pub async fn bridge<S>(client: WebSocketStream<S>, mut upstream: WebSocketStream<UpstreamStream>, set: EmojiSet)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut client_tx, mut client_rx) = client.split();
    let (mut up_tx, mut up_rx) = upstream.split();
    let mut inflater = Inflater::default();
    let set2 = set.clone();

    let client_to_up = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            if up_tx.send(msg).await.is_err() {
                break;
            }
        }
    };
    let up_to_client = async {
        while let Some(Ok(msg)) = up_rx.next().await {
            match &msg {
                Message::Binary(data) => {
                    if let Some(json) = inflater.push(data) {
                        observe(&json, &set2);
                    }
                }
                Message::Text(text) => observe(text.as_bytes(), &set2),
                _ => {}
            }
            if client_tx.send(msg).await.is_err() {
                break;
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
