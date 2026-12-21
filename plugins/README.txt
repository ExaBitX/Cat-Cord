Cat-Cord plugins.

Each plugin lives in plugins/<id>/plugin.json.
Status:
- available: shipped in Cat-Cord
- partial: partly implemented
- planned: mapped/ported in catalog, not implemented for Phoenix yet
- not-applicable: web-client plugin that does not map to native Phoenix

Cat-Cord is a Phoenix binary patcher (not a web/Electron mod), so Equicord/Vencord
web plugins are ported as catalog entries with honest status; only plugins that can
be implemented for Phoenix/Cat-Cord are marked available.

Hook plugins (user-installed):
- A folder with plugin.json and an executable hook.sh.
- Install: catcord-patch --install-plugin <folder>
- Remove:  catcord-patch --remove-plugin <id>
- The launcher wrapper runs hook.sh with an event name ($1):
  pre-launch, post-update, update-failed, bounded to 5s, failures ignored.
- Env: CATCORD_EVENT, CATCORD_INSTALL_DIR, CATCORD_REAL_BINARY.
- `enabled: false` in plugin.json disables a hook plugin without removing it
  (catcord-patch --disable-plugin <id> / --enable-plugin <id> toggles it).
- catcord-patch --list-plugins --json prints the built-in and hook plugins as JSON.

Proxy transforms (catcord-proxy, enabled with env vars on the proxy process;
the installer's "Route Discord through Cat-Cord proxy" checkbox starts it):
- emoji links (always): un-sendable custom emoji become CDN links on send,
  and fake emoji link messages lose their auto embeds/attachments.
- CATCORD_PROXY_SILENT_TYPING=1     drop outgoing typing indicators
- CATCORD_PROXY_NO_REPLY_MENTION=1  replies don't ping the replied user
- CATCORD_PROXY_SILENT_SEND=1       send with SUPPRESS_NOTIFICATIONS
- CATCORD_PROXY_CLEAR_URLS=1        strip tracking params from sent links
- CATCORD_PROXY_NORMALIZE_LINKS=1   canary/ptb links -> discord.com
- CATCORD_PROXY_REVEAL_SPOILERS=1   reveal ||spoilers|| in incoming messages
- CATCORD_PROXY_NO_PROFILE_THEMES=1 strip profile theme fields
- CATCORD_PROXY_FIX_IMAGE_QUALITY=1 use original CDN media instead of resized
- CATCORD_PROXY_TEXT_REPLACE="a=b;c=d" literal outgoing replacements
- CATCORD_PROXY_UPPERCASE=1         uppercase outgoing content
- CATCORD_PROXY_UNINDENT=1          trim code block indentation
- CATCORD_PROXY_SIGNATURE="text"    append a signature
- CATCORD_PROXY_REVERSE=1           reverse outgoing content
- CATCORD_PROXY_SEND_TIMESTAMPS=1   backticked times -> Discord timestamps
- CATCORD_PROXY_RENDER_FAKE_EMOJI=1 render fake emoji links as native emoji

Runtime plugins (libcatcord_runtime.so, env vars):
- CATCORD_RUNTIME_MESSAGE_ARCHIVE=1   save gateway message events to JSONL
- CATCORD_RUNTIME_BLOCK_KEYWORDS="a,b" drop messages by keyword
- CATCORD_RUNTIME_BLOCK_USERS="id1"   drop messages by author id
- CATCORD_RUNTIME_VOICE_LOG=1         log voice state changes
- CATCORD_RUNTIME_RELATIONSHIP_LOG=1  log removals
- CATCORD_RUNTIME_CLEAN_LINKS=1       strip tracking params from incoming links
- CATCORD_RUNTIME_SILENT_TYPING=1     (reserved: typing is dropped by the proxy)

Proxy transform config file: put one transform per line in
~/.local/share/catcord/proxy/transforms.conf (read when the proxy starts;
explicit env vars still win). Same ids as above, e.g.:
  silent-typing
  no-reply-mention
  signature=-- sent from Cat-Cord
  text-replace=foo=bar;baz=qux
