//! Minimal local HTTPS MITM proxy that can rewrite outgoing Discord message
//! bodies. Built as an isolated proof of concept: it only listens on
//! loopback, only intercepts explicitly configured hosts, and everything else
//! is tunnelled untouched.

pub mod ca;
pub mod gateway;
pub mod proxy;
pub mod rewrite;

pub use ca::CertificateAuthority;
pub use proxy::{Proxy, ProxyConfig};
pub use rewrite::{is_message_path, replace_emoji_tags, rewrite_message_body};

/// Error type used across the library.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Every proxy transform: (id, description).
pub const TRANSFORMS: &[(&str, &str)] = &[
    ("silent-typing", "Drop outgoing typing indicators"),
    ("no-reply-mention", "Replies don't ping the replied user"),
    ("silent-send", "Send messages with notifications suppressed"),
    ("clear-urls", "Strip tracking parameters from sent links"),
    ("normalize-links", "Rewrite canary/ptb message links to discord.com"),
    ("reveal-spoilers", "Reveal spoilers in incoming messages"),
    ("no-profile-themes", "Strip profile theme fields from incoming users"),
    ("fix-image-quality", "Use original CDN media instead of resized"),
    ("render-fake-emoji", "Render fake emoji links as native emoji"),
    ("uppercase", "Uppercase outgoing content"),
    ("unindent", "Trim code block indentation"),
    ("reverse", "Reverse outgoing content"),
    ("text-replace", "Literal replacements (text-replace=a=b;c=d)"),
    ("signature", "Append a signature (signature=text)"),
    ("send-timestamps", "Turn backticked times into Discord timestamps"),
    ("deleted-log", "Keep deleted messages with their content in deleted-messages.jsonl"),
    ("sticker-links", "Send stickers as CDN links instead of sticker_ids"),
    ("name-format", "Rewrite author display names (name-format={display} (@{username}))"),
    ("no-avatar-decorations", "Strip avatar decorations from incoming users"),
    ("valid-reply", "Drop reply references whose target message is missing"),
];

/// Where the proxy keeps its own data (logs, config).
pub fn plugin_data_dir() -> Option<std::path::PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(x) if !x.is_empty() => std::path::PathBuf::from(x),
        _ => std::path::PathBuf::from(std::env::var_os("HOME")?).join(".local/share"),
    };
    Some(data.join("catcord/proxy"))
}

/// Maps `transforms.conf` lines (one transform per line, `id` or
/// `id=value`, `#` comments) to the env vars the proxy reads.
pub fn transforms_from_conf(text: &str) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (id, value) = line.split_once('=').unwrap_or((line, ""));
        let id = id.trim();
        let env = match id {
            "silent-typing" => "CATCORD_PROXY_SILENT_TYPING",
            "no-reply-mention" => "CATCORD_PROXY_NO_REPLY_MENTION",
            "silent-send" => "CATCORD_PROXY_SILENT_SEND",
            "clear-urls" => "CATCORD_PROXY_CLEAR_URLS",
            "normalize-links" => "CATCORD_PROXY_NORMALIZE_LINKS",
            "reveal-spoilers" => "CATCORD_PROXY_REVEAL_SPOILERS",
            "no-profile-themes" => "CATCORD_PROXY_NO_PROFILE_THEMES",
            "fix-image-quality" => "CATCORD_PROXY_FIX_IMAGE_QUALITY",
            "render-fake-emoji" => "CATCORD_PROXY_RENDER_FAKE_EMOJI",
            "uppercase" => "CATCORD_PROXY_UPPERCASE",
            "unindent" => "CATCORD_PROXY_UNINDENT",
            "reverse" => "CATCORD_PROXY_REVERSE",
            "text-replace" => "CATCORD_PROXY_TEXT_REPLACE",
            "signature" => "CATCORD_PROXY_SIGNATURE",
            "send-timestamps" => "CATCORD_PROXY_SEND_TIMESTAMPS",
            "render-fake-emoji" => "CATCORD_PROXY_RENDER_FAKE_EMOJI",
            "deleted-log" => "CATCORD_PROXY_DELETED_LOG",
            "sticker-links" => "CATCORD_PROXY_STICKER_LINKS",
            "name-format" => "CATCORD_PROXY_NAME_FORMAT",
            "no-avatar-decorations" => "CATCORD_PROXY_NO_AVATAR_DECORATIONS",
            "valid-reply" => "CATCORD_PROXY_VALID_REPLY",
            _ => continue,
        };
        let value = value.trim();
        out.push((env, if value.is_empty() { "1".to_string() } else { value.to_string() }));
    }
    out
}

#[cfg(test)]
mod conf_tests {
    use super::*;

    #[test]
    fn transforms_conf_lines_map_to_env() {
        let parsed = transforms_from_conf(
            "# comment\nsilent-typing\nsignature=-- cat\ntext-replace=a=b;c=d\nunknown\nclear-urls=\n",
        );
        assert_eq!(
            parsed,
            vec![
                ("CATCORD_PROXY_SILENT_TYPING", "1".to_string()),
                ("CATCORD_PROXY_SIGNATURE", "-- cat".to_string()),
                ("CATCORD_PROXY_TEXT_REPLACE", "a=b;c=d".to_string()),
                ("CATCORD_PROXY_CLEAR_URLS", "1".to_string()),
            ]
        );
    }
}

use std::sync::{Arc, Once};

static CRYPTO_PROVIDER: Once = Once::new();

/// The rustls ring provider, as required by this proof of concept.
#[allow(deprecated)] // ring is intentional; rustls 0.23.48+ nudges towards PQ-capable aws-lc-rs
pub fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Installs rustls' ring crypto provider once per process.
#[allow(deprecated)]
pub fn install_crypto_provider() {
    CRYPTO_PROVIDER.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
