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
