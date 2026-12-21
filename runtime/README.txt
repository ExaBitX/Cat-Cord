Cat-Cord runtime plugin API
===========================

The runtime is a shared library (libcatcord_runtime.so) preloaded into
Discord Phoenix with LD_PRELOAD. Its constructor runs before Discord's
main(), so plugins can register for gateway events without patching the
Discord binary.

Plugin layout
-------------
~/.local/share/catcord/plugins/<id>/plugin.so

`plugin.so` is a cdylib exporting:

    int32_t catcord_plugin_init(const CatcordApi *api);

Return 0 on success. The library stays loaded for the process lifetime.

The API (append-only; check `version` before using newer fields)
----------------------------------------------------------------

    typedef struct RawStr { const uint8_t *ptr; size_t len; } RawStr;

    typedef void (*EventCallback)(const uint8_t *json, size_t len);

    typedef struct CatcordApi {
        uint32_t version;                                  // currently 6
        void (*log)(const uint8_t *text, size_t len);
        void (*on_message_create)(EventCallback);           // v2
        void (*on_event)(const uint8_t *name, size_t name_len,
                         EventCallback);                   // v3
        void (*on_event_rewrite)(const uint8_t *name, size_t name_len,
                                 Rewritten (*cb)(const uint8_t *, size_t)); // v4
        void (*on_event_filter)(const uint8_t *name, size_t name_len,
                                uint32_t (*cb)(const uint8_t *, size_t));  // v5
        void (*on_send_filter)(uint32_t (*cb)(const uint8_t *, size_t));   // v6
    } CatcordApi;

Callbacks run on the gateway thread: keep them quick and never panic
(the runtime contains panics, but a blocked thread stalls events).

- observer:  on_event(name, cb) - cb receives the event's raw JSON.
- rewriter:  on_event_rewrite(name, cb) - return a replacement buffer
              (must stay valid for the duration of the call), or a null
              pointer to keep the event. The event struct is restored
              afterwards.
- filter:    on_event_filter(name, cb) - return 1 to drop the event.
              Only honored when the runtime discovered the Ok
              discriminant from Phoenix's handlers.

The same name must be passed as the gateway event name, e.g.
"MESSAGE_CREATE", "MESSAGE_UPDATE", "MESSAGE_DELETE", "VOICE_STATE_UPDATE",
"RELATIONSHIP_REMOVE", "GUILD_DELETE", "READY", "USER_UPDATE",
"MESSAGE_REACTION_ADD", "MESSAGE_REACTION_REMOVE", "TYPING_START",
"PRESENCE_UPDATE", "CHANNEL_CREATE", "CHANNEL_DELETE",
"GUILD_MEMBER_ADD", "GUILD_MEMBER_REMOVE", "RELATIONSHIP_ADD".

Example plugin
--------------

    // Cargo.toml: [lib] crate-type = ["cdylib"]
    #[repr(C)]
    pub struct Api {
        pub version: u32,
        pub log: unsafe extern "C" fn(*const u8, usize),
        pub on_message_create: unsafe extern "C" fn(unsafe extern "C" fn(*const u8, usize)),
        pub on_event: unsafe extern "C" fn(*const u8, usize, unsafe extern "C" fn(*const u8, usize)),
    }

    unsafe extern "C" fn on_message(ptr: *const u8, len: usize) {
        // parse the JSON here
        let _ = (ptr, len);
    }

    #[no_mangle]
    pub extern "C" fn catcord_plugin_init(api: *const Api) -> i32 {
        unsafe {
            let api = &*api;
            let msg = b"hello from my plugin";
            (api.log)(msg.as_ptr(), msg.len());
            if api.version >= 3 {
                let name = b"MESSAGE_CREATE";
                (api.on_event)(name.as_ptr(), name.len(), on_message);
            }
        }
        0
    }

Runtime switches (environment)
------------------------------
CATCORD_RUNTIME_HOOK_GATEWAY=1        install gateway hooks (required for
                                     on_event / rewrite / filter)
CATCORD_RUNTIME_MESSAGE_ARCHIVE=1     save message events to JSONL
CATCORD_RUNTIME_BLOCK_KEYWORDS="a,b"  drop messages containing keywords
CATCORD_RUNTIME_BLOCK_USERS="id1"     drop messages from user ids
CATCORD_RUNTIME_VOICE_LOG=1           log voice state changes
CATCORD_RUNTIME_RELATIONSHIP_LOG=1    log relationship removals
CATCORD_RUNTIME_REACTION_LOG=1        log reaction events
CATCORD_RUNTIME_SESSION_LOG=1         log READY / USER_UPDATE
CATCORD_RUNTIME_REACTION_LOG=1        log reaction events
CATCORD_RUNTIME_MEMBER_LOG=1          log guild member joins/leaves
CATCORD_RUNTIME_CHANNEL_LOG=1         log channel create/delete
CATCORD_RUNTIME_PRESENCE_LOG=1        log presence updates (can be large)
CATCORD_RUNTIME_CALL_LOG=1            log call create/update/delete
CATCORD_RUNTIME_CLEAN_LINKS=1         strip tracking params from links
CATCORD_RUNTIME_SILENT_TYPING=1       reserved (typing is dropped by the proxy)

Building
--------
    cargo build --release   # in runtime/
The library is shipped in the packages under /usr/lib/catcord/ and
refreshed into ~/.local/share/catcord/tooling by the launcher.
