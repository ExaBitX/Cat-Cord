//! Cat-Cord runtime: preloaded into Discord Phoenix with LD_PRELOAD.
//!
//! The constructor runs before Discord's main(), so Cat-Cord can
//! inspect the process and load plugins without patching the binary.
//!
//! Plugin API (append-only, see `CatcordApi`): native plugins are
//! cdylibs exporting `catcord_plugin_init(*const CatcordApi) -> i32`.
//! They can log and register gateway event callbacks.
//!
//! The gateway hooks are opt-in until verified against a real session:
//! `CATCORD_RUNTIME_HOOK_GATEWAY=1`.
//!
//! The registries are `static mut` on purpose: they are only mutated from
//! the single-threaded constructor and afterwards read-only from the
//! gateway thread. The lint is allowed crate-wide with that contract.
#![allow(static_mut_refs)]

use std::io::Write;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

fn plugin_dir() -> Option<std::path::PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME") {
        Some(x) if !x.is_empty() => std::path::PathBuf::from(x),
        _ => std::path::PathBuf::from(std::env::var_os("HOME")?).join(".local/share"),
    };
    Some(data.join("catcord/plugins"))
}

fn log(msg: &str) {
    let Some(dir) = plugin_dir().and_then(|d| d.parent().map(|p| p.to_path_buf())) else {
        return;
    };
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("runtime.log"))
    {
        let _ = writeln!(f, "{msg}");
    }
}

// --- native plugin ABI ---------------------------------------------
pub type EventCallback = unsafe extern "C" fn(*const u8, usize);

#[repr(C)]
pub struct CatcordApi {
    pub version: u32,
    pub log: unsafe extern "C" fn(*const u8, usize),
    /// v2: registers a MESSAGE_CREATE callback.
    pub on_message_create: unsafe extern "C" fn(EventCallback),
    /// v3: registers a callback for gated gateway events by name
    /// (e.g. b"MESSAGE_CREATE"). Callbacks run on the gateway thread,
    /// must be quick, and a panic is caught and ignored.
    pub on_event: unsafe extern "C" fn(*const u8, usize, EventCallback),
    /// v4: registers a rewriter that may replace an event's JSON before
    /// Phoenix handles it (return a null pointer to keep it). The
    /// returned buffer must stay valid for the duration of the call.
    pub on_event_rewrite: unsafe extern "C" fn(*const u8, usize, RewriteCallback),
    /// v5: registers a filter; returning 1 drops the event (Phoenix's
    /// handler is not called and a well-formed Ok result is returned).
    /// Only active when the Ok discriminant was discovered.
    pub on_event_filter: unsafe extern "C" fn(*const u8, usize, FilterCallback),
}

#[repr(C)]
pub struct Rewritten {
    pub ptr: *const u8,
    pub len: usize,
}

pub type RewriteCallback = unsafe extern "C" fn(*const u8, usize) -> Rewritten;

static mut REWRITERS: Vec<(Vec<u8>, RewriteCallback)> = Vec::new();

type PluginInit = unsafe extern "C" fn(*const CatcordApi) -> i32;

static mut CALLBACKS: Vec<(Vec<u8>, EventCallback)> = Vec::new();

unsafe extern "C" fn api_on_message_create(cb: EventCallback) {
    CALLBACKS.push((b"MESSAGE_CREATE".to_vec(), cb));
}

unsafe extern "C" fn api_on_event_filter(name: *const u8, len: usize, cb: FilterCallback) {
    if name.is_null() {
        return;
    }
    let name = std::slice::from_raw_parts(name, len).to_vec();
    FILTERS.push((name, cb));
}

unsafe extern "C" fn api_on_event_rewrite(name: *const u8, len: usize, cb: RewriteCallback) {
    if name.is_null() {
        return;
    }
    let name = std::slice::from_raw_parts(name, len).to_vec();
    REWRITERS.push((name, cb));
}

unsafe extern "C" fn api_on_event(name: *const u8, len: usize, cb: EventCallback) {
    if name.is_null() {
        return;
    }
    let name = std::slice::from_raw_parts(name, len).to_vec();
    CALLBACKS.push((name, cb));
}

unsafe extern "C" fn api_log(ptr: *const u8, len: usize) {
    if ptr.is_null() {
        return;
    }
    let bytes = std::slice::from_raw_parts(ptr, len);
    if let Ok(text) = std::str::from_utf8(bytes) {
        log(&format!("plugin: {text}"));
    }
}

// --- built-in message archive plugin ------------------------------
// Kept as a plugin (same registry as native plugins), enabled with
// CATCORD_RUNTIME_MESSAGE_ARCHIVE=1: appends gateway message events
// to a JSONL file so messageLogger-style history survives restarts.

static ARCHIVE_FD: AtomicI32 = AtomicI32::new(-1);
static VOICE_FD: AtomicI32 = AtomicI32::new(-1);
static REACTION_FD: AtomicI32 = AtomicI32::new(-1);
static SESSION_FD: AtomicI32 = AtomicI32::new(-1);
static MEMBER_FD: AtomicI32 = AtomicI32::new(-1);
static CHANNEL_FD: AtomicI32 = AtomicI32::new(-1);
static PRESENCE_FD: AtomicI32 = AtomicI32::new(-1);
static CALL_FD: AtomicI32 = AtomicI32::new(-1);
static INTERACTION_FD: AtomicI32 = AtomicI32::new(-1);
static THREAD_FD: AtomicI32 = AtomicI32::new(-1);
static GUILD_FD: AtomicI32 = AtomicI32::new(-1);
static INVITE_FD: AtomicI32 = AtomicI32::new(-1);
static RELATION_FD: AtomicI32 = AtomicI32::new(-1);

fn open_record_log(name: &str) -> i32 {
    let Some(dir) = plugin_dir().and_then(|d| d.parent().map(|p| p.to_path_buf())) else { return -1 };
    let _ = std::fs::create_dir_all(&dir);
    match std::fs::OpenOptions::new().create(true).append(true).open(dir.join(name)) {
        Ok(f) => {
            use std::os::unix::io::IntoRawFd;
            f.into_raw_fd()
        }
        Err(_) => -1,
    }
}

unsafe fn write_record(fd: i32, tag: &str, data: &[u8]) {
    if fd < 0 { return; }
    let rec = archive_record(tag, data);
    libc::write(fd, rec.as_ptr() as *const libc::c_void, rec.len());
}

unsafe extern "C" fn voice_log_cb(p: *const u8, l: usize) {
    write_record(VOICE_FD.load(Ordering::Relaxed), "VOICE_STATE_UPDATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn interaction_cb(p: *const u8, l: usize) {
    write_record(INTERACTION_FD.load(Ordering::Relaxed), "INTERACTION_CREATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn call_create_cb(p: *const u8, l: usize) {
    write_record(CALL_FD.load(Ordering::Relaxed), "CALL_CREATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn call_update_cb(p: *const u8, l: usize) {
    write_record(CALL_FD.load(Ordering::Relaxed), "CALL_UPDATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn call_delete_cb(p: *const u8, l: usize) {
    write_record(CALL_FD.load(Ordering::Relaxed), "CALL_DELETE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn presence_cb(p: *const u8, l: usize) {
    write_record(PRESENCE_FD.load(Ordering::Relaxed), "PRESENCE_UPDATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn channel_create_cb(p: *const u8, l: usize) {
    write_record(CHANNEL_FD.load(Ordering::Relaxed), "CHANNEL_CREATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn channel_delete_cb(p: *const u8, l: usize) {
    write_record(CHANNEL_FD.load(Ordering::Relaxed), "CHANNEL_DELETE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn member_add_cb(p: *const u8, l: usize) {
    write_record(MEMBER_FD.load(Ordering::Relaxed), "GUILD_MEMBER_ADD", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn member_remove_cb(p: *const u8, l: usize) {
    write_record(MEMBER_FD.load(Ordering::Relaxed), "GUILD_MEMBER_REMOVE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn session_ready_cb(p: *const u8, l: usize) {
    write_record(SESSION_FD.load(Ordering::Relaxed), "READY", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn session_user_cb(p: *const u8, l: usize) {
    write_record(SESSION_FD.load(Ordering::Relaxed), "USER_UPDATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn reaction_add_cb(p: *const u8, l: usize) {
    write_record(REACTION_FD.load(Ordering::Relaxed), "MESSAGE_REACTION_ADD", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn reaction_remove_cb(p: *const u8, l: usize) {
    write_record(REACTION_FD.load(Ordering::Relaxed), "MESSAGE_REACTION_REMOVE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn invite_create_cb(p: *const u8, l: usize) {
    write_record(INVITE_FD.load(Ordering::Relaxed), "INVITE_CREATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn invite_delete_cb(p: *const u8, l: usize) {
    write_record(INVITE_FD.load(Ordering::Relaxed), "INVITE_DELETE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn guild_update_cb(p: *const u8, l: usize) {
    write_record(GUILD_FD.load(Ordering::Relaxed), "GUILD_UPDATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn channel_update_cb(p: *const u8, l: usize) {
    write_record(GUILD_FD.load(Ordering::Relaxed), "CHANNEL_UPDATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn role_create_cb(p: *const u8, l: usize) {
    write_record(GUILD_FD.load(Ordering::Relaxed), "GUILD_ROLE_CREATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn role_update_cb(p: *const u8, l: usize) {
    write_record(GUILD_FD.load(Ordering::Relaxed), "GUILD_ROLE_UPDATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn role_delete_cb(p: *const u8, l: usize) {
    write_record(GUILD_FD.load(Ordering::Relaxed), "GUILD_ROLE_DELETE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn relationship_add_cb(p: *const u8, l: usize) {
    write_record(RELATION_FD.load(Ordering::Relaxed), "RELATIONSHIP_ADD", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn thread_create_cb(p: *const u8, l: usize) {
    write_record(THREAD_FD.load(Ordering::Relaxed), "THREAD_CREATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn thread_update_cb(p: *const u8, l: usize) {
    write_record(THREAD_FD.load(Ordering::Relaxed), "THREAD_UPDATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn thread_delete_cb(p: *const u8, l: usize) {
    write_record(THREAD_FD.load(Ordering::Relaxed), "THREAD_DELETE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn relationship_remove_cb(p: *const u8, l: usize) {
    write_record(RELATION_FD.load(Ordering::Relaxed), "RELATIONSHIP_REMOVE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn guild_delete_cb(p: *const u8, l: usize) {
    write_record(RELATION_FD.load(Ordering::Relaxed), "GUILD_DELETE", std::slice::from_raw_parts(p, l));
}

// Observer plugins enabled from the environment (no UI).
fn observer_init() {
    if std::env::var_os("CATCORD_RUNTIME_VOICE_LOG").is_some() {
        let fd = open_record_log("voice-log.jsonl");
        if fd >= 0 {
            VOICE_FD.store(fd, Ordering::Relaxed);
            unsafe { CALLBACKS.push((b"VOICE_STATE_UPDATE".to_vec(), voice_log_cb)); }
            log("voice log enabled -> voice-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_INVITE_LOG").is_some() {
        let fd = open_record_log("invite-log.jsonl");
        if fd >= 0 {
            INVITE_FD.store(fd, Ordering::Relaxed);
            unsafe {
                CALLBACKS.push((b"INVITE_CREATE".to_vec(), invite_create_cb));
                CALLBACKS.push((b"INVITE_DELETE".to_vec(), invite_delete_cb));
            }
            log("invite log enabled -> invite-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_GUILD_LOG").is_some() {
        let fd = open_record_log("guild-log.jsonl");
        if fd >= 0 {
            GUILD_FD.store(fd, Ordering::Relaxed);
            unsafe {
                CALLBACKS.push((b"GUILD_UPDATE".to_vec(), guild_update_cb));
                CALLBACKS.push((b"CHANNEL_UPDATE".to_vec(), channel_update_cb));
                CALLBACKS.push((b"GUILD_ROLE_CREATE".to_vec(), role_create_cb));
                CALLBACKS.push((b"GUILD_ROLE_UPDATE".to_vec(), role_update_cb));
                CALLBACKS.push((b"GUILD_ROLE_DELETE".to_vec(), role_delete_cb));
            }
            log("guild log enabled -> guild-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_THREAD_LOG").is_some() {
        let fd = open_record_log("thread-log.jsonl");
        if fd >= 0 {
            THREAD_FD.store(fd, Ordering::Relaxed);
            unsafe {
                CALLBACKS.push((b"THREAD_CREATE".to_vec(), thread_create_cb));
                CALLBACKS.push((b"THREAD_UPDATE".to_vec(), thread_update_cb));
                CALLBACKS.push((b"THREAD_DELETE".to_vec(), thread_delete_cb));
            }
            log("thread log enabled -> thread-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_INTERACTION_LOG").is_some() {
        let fd = open_record_log("interaction-log.jsonl");
        if fd >= 0 {
            INTERACTION_FD.store(fd, Ordering::Relaxed);
            unsafe { CALLBACKS.push((b"INTERACTION_CREATE".to_vec(), interaction_cb)); }
            log("interaction log enabled -> interaction-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_CALL_LOG").is_some() {
        let fd = open_record_log("call-log.jsonl");
        if fd >= 0 {
            CALL_FD.store(fd, Ordering::Relaxed);
            unsafe {
                CALLBACKS.push((b"CALL_CREATE".to_vec(), call_create_cb));
                CALLBACKS.push((b"CALL_UPDATE".to_vec(), call_update_cb));
                CALLBACKS.push((b"CALL_DELETE".to_vec(), call_delete_cb));
            }
            log("call log enabled -> call-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_PRESENCE_LOG").is_some() {
        let fd = open_record_log("presence-log.jsonl");
        if fd >= 0 {
            PRESENCE_FD.store(fd, Ordering::Relaxed);
            unsafe { CALLBACKS.push((b"PRESENCE_UPDATE".to_vec(), presence_cb)); }
            log("presence log enabled -> presence-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_CHANNEL_LOG").is_some() {
        let fd = open_record_log("channel-log.jsonl");
        if fd >= 0 {
            CHANNEL_FD.store(fd, Ordering::Relaxed);
            unsafe {
                CALLBACKS.push((b"CHANNEL_CREATE".to_vec(), channel_create_cb));
                CALLBACKS.push((b"CHANNEL_DELETE".to_vec(), channel_delete_cb));
            }
            log("channel log enabled -> channel-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_MEMBER_LOG").is_some() {
        let fd = open_record_log("member-log.jsonl");
        if fd >= 0 {
            MEMBER_FD.store(fd, Ordering::Relaxed);
            unsafe {
                CALLBACKS.push((b"GUILD_MEMBER_ADD".to_vec(), member_add_cb));
                CALLBACKS.push((b"GUILD_MEMBER_REMOVE".to_vec(), member_remove_cb));
            }
            log("member log enabled -> member-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_SESSION_LOG").is_some() {
        let fd = open_record_log("session-log.jsonl");
        if fd >= 0 {
            SESSION_FD.store(fd, Ordering::Relaxed);
            unsafe {
                CALLBACKS.push((b"READY".to_vec(), session_ready_cb));
                CALLBACKS.push((b"USER_UPDATE".to_vec(), session_user_cb));
            }
            log("session log enabled -> session-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_REACTION_LOG").is_some() {
        let fd = open_record_log("reaction-log.jsonl");
        if fd >= 0 {
            REACTION_FD.store(fd, Ordering::Relaxed);
            unsafe {
                CALLBACKS.push((b"MESSAGE_REACTION_ADD".to_vec(), reaction_add_cb));
                CALLBACKS.push((b"MESSAGE_REACTION_REMOVE".to_vec(), reaction_remove_cb));
            }
            log("reaction log enabled -> reaction-log.jsonl");
        }
    }
    if std::env::var_os("CATCORD_RUNTIME_RELATIONSHIP_LOG").is_some() {
        let fd = open_record_log("relationship-log.jsonl");
        if fd >= 0 {
            RELATION_FD.store(fd, Ordering::Relaxed);
            unsafe {
                CALLBACKS.push((b"RELATIONSHIP_ADD".to_vec(), relationship_add_cb));
                CALLBACKS.push((b"RELATIONSHIP_REMOVE".to_vec(), relationship_remove_cb));
                CALLBACKS.push((b"GUILD_DELETE".to_vec(), guild_delete_cb));
            }
            log("relationship log enabled -> relationship-log.jsonl");
        }
    }
}

fn archive_record(tag: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(tag.len() + data.len() + 16);
    out.extend_from_slice(b"{\"event\":\"");
    out.extend_from_slice(tag.as_bytes());
    out.extend_from_slice(b"\",\"data\":");
    out.extend_from_slice(data);
    out.extend_from_slice(b"}\n");
    out
}

unsafe fn archive_write(tag: &str, data: &[u8]) {
    let fd = ARCHIVE_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let rec = archive_record(tag, data);
    libc::write(fd, rec.as_ptr() as *const libc::c_void, rec.len());
}

unsafe extern "C" fn archive_create(p: *const u8, l: usize) {
    archive_write("MESSAGE_CREATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn archive_update(p: *const u8, l: usize) {
    archive_write("MESSAGE_UPDATE", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn archive_bulk(p: *const u8, l: usize) {
    archive_write("MESSAGE_DELETE_BULK", std::slice::from_raw_parts(p, l));
}
unsafe extern "C" fn archive_delete(p: *const u8, l: usize) {
    archive_write("MESSAGE_DELETE", std::slice::from_raw_parts(p, l));
}

fn archive_init() {
    if std::env::var_os("CATCORD_RUNTIME_MESSAGE_ARCHIVE").is_none() {
        return;
    }
    let Some(dir) = plugin_dir().and_then(|d| d.parent().map(|p| p.to_path_buf())) else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("message-archive.jsonl");
    let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) else { return };
    use std::os::unix::io::IntoRawFd;
    ARCHIVE_FD.store(f.into_raw_fd(), Ordering::Relaxed);
    unsafe {
        CALLBACKS.push((b"MESSAGE_CREATE".to_vec(), archive_create));
        CALLBACKS.push((b"MESSAGE_UPDATE".to_vec(), archive_update));
        CALLBACKS.push((b"MESSAGE_DELETE".to_vec(), archive_delete));
        CALLBACKS.push((b"MESSAGE_DELETE_BULK".to_vec(), archive_bulk));
    }
    log(&format!("message archive enabled -> {}", path.display()));
}

fn load_native_plugins() {
    let Some(dir) = plugin_dir() else { return };
    let Ok(entries) = std::fs::read_dir(&dir) else { return };
    for entry in entries.flatten() {
        let so = entry.path().join("plugin.so");
        if !so.is_file() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        let Ok(cpath) = std::ffi::CString::new(so.to_string_lossy().as_bytes()) else { continue };
        unsafe {
            let handle = libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if handle.is_null() {
                log(&format!("native plugin {id}: dlopen failed"));
                continue;
            }
            let sym = libc::dlsym(handle, c"catcord_plugin_init".as_ptr());
            if sym.is_null() {
                log(&format!("native plugin {id}: no catcord_plugin_init export"));
                continue;
            }
            let init: PluginInit = std::mem::transmute(sym);
            let api = CatcordApi {
                version: 5,
                log: api_log,
                on_message_create: api_on_message_create,
                on_event: api_on_event,
                on_event_rewrite: api_on_event_rewrite,
                on_event_filter: api_on_event_filter,
            };
            let rc = init(&api);
            log(&format!("native plugin {id}: loaded (init -> {rc})"));
            // The handle stays open on purpose: the plugin lives for
            // the rest of the process.
        }
    }
}

// Function bounds from .eh_frame_hdr (same table layout the patcher
// uses: udata4 count, datarel sdata4 entries).
struct EhHdr {
    addr: usize,
    table: usize,
    count: usize,
}

impl EhHdr {
    fn new(img: &ImageInfo) -> Option<Self> {
        let (start, len) = img.eh_frame?;
        if len < 12 {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        if bytes[0] != 1 || bytes[2] != 0x03 || bytes[3] != 0x3B {
            return None;
        }
        let count = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
        Some(Self { addr: start, table: start + 12, count })
    }

    fn init_at(&self, idx: usize) -> Option<u64> {
        if idx >= self.count {
            return None;
        }
        unsafe {
            let p = (self.table + idx * 8) as *const u8;
            let raw = i32::from_le_bytes(std::slice::from_raw_parts(p, 4).try_into().ok()?);
            Some((self.addr as i64 + raw as i64) as u64)
        }
    }

    fn find(&self, va: u64) -> Option<(u64, u64)> {
        let (mut lo, mut hi) = (0usize, self.count);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.init_at(mid)? <= va {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            return None;
        }
        let start = self.init_at(lo - 1)?;
        let end = self.init_at(lo).unwrap_or(start + 0x100000);
        Some((start, end))
    }
}

// RIP-relative LEA/MOV references in executable segments to any of
// `targets`, as (pc, target) pairs.
fn lea_refs(img: &ImageInfo, targets: &std::collections::HashSet<u64>) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for &(start, len, flags) in &img.segs {
        if flags & libc::PF_X as i32 == 0 {
            continue;
        }
        let code = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        for i in memchr::memchr2_iter(0x48, 0x4C, code) {
            if i + 7 > code.len() {
                break;
            }
            let opcode = code[i + 1];
            if (opcode != 0x8D && opcode != 0x8B) || code[i + 2] & 0xC7 != 5 {
                continue;
            }
            let pc = start as u64 + i as u64;
            let disp = i32::from_le_bytes(code[i + 3..i + 7].try_into().unwrap()) as i64;
            if let Some(target) = pc.checked_add_signed(7 + disp) {
                if targets.contains(&target) {
                    out.push((pc, target));
                }
            }
        }
    }
    out
}

// Direct `call rel32` sites (E8) in executable segments to `target`.
// Immediates can look like a call opcode, so these are candidates.
fn call_sites(img: &ImageInfo, target: u64) -> Vec<u64> {
    let mut out = Vec::new();
    for &(start, len, flags) in &img.segs {
        if flags & libc::PF_X as i32 == 0 {
            continue;
        }
        let code = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        for i in memchr::memchr_iter(0xE8, code) {
            if i + 5 > code.len() {
                break;
            }
            let pc = start as u64 + i as u64;
            let rel = i32::from_le_bytes(code[i + 1..i + 5].try_into().unwrap()) as i64;
            if pc.checked_add_signed(5 + rel) == Some(target) {
                out.push(pc);
            }
        }
    }
    out
}

// Current protection of `addr` from /proc/self/maps: (start, end, prot).
fn mapping_protection(addr: usize) -> Option<(usize, usize, i32)> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    for line in maps.lines() {
        let mut parts = line.split_whitespace();
        let range = parts.next()?;
        let perms = parts.next()?;
        let (a, b) = range.split_once('-')?;
        let a = usize::from_str_radix(a, 16).ok()?;
        let b = usize::from_str_radix(b, 16).ok()?;
        if addr >= a && addr < b {
            let mut prot = 0;
            if perms.contains('r') {
                prot |= libc::PROT_READ;
            }
            if perms.contains('w') {
                prot |= libc::PROT_WRITE;
            }
            if perms.contains('x') {
                prot |= libc::PROT_EXEC;
            }
            return Some((a, b, prot));
        }
    }
    None
}

// Writes a pointer-sized value, relaxing page protection if needed.
unsafe fn write_pointer(slot: usize, value: u64) {
    log(&format!("probe: write_pointer {slot:#x}"));
    let (start, end, prot) = mapping_protection(slot).unwrap_or((slot, slot + 8, libc::PROT_READ | libc::PROT_WRITE));
    log(&format!("probe: mapping {start:#x}-{end:#x} prot={prot:#x}"));
    let relaxed = prot & libc::PROT_WRITE == 0;
    let mut rc = 0;
    if relaxed {
        rc = libc::mprotect(start as *mut libc::c_void, end - start, prot | libc::PROT_WRITE);
    }
    log(&format!(
        "probe: write {slot:#x} prot={prot:#x} range={start:#x}-{end:#x} relaxed={relaxed} mprotect={rc}"
    ));
    std::ptr::write_volatile(slot as *mut u64, value);
    if relaxed {
        libc::mprotect(start as *mut libc::c_void, end - start, prot);
    }
    log(&format!("probe: wrote {slot:#x}"));
}

// Diagnostic SIGSEGV handler for the probe: logs the fault address and
// instruction pointer, then exits.
static mut CRASH_FD: i32 = -1;

unsafe extern "C" fn segv_handler(_sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    let addr = if info.is_null() { 0 } else { (*info).si_addr() as usize };
    #[cfg(target_arch = "x86_64")]
    let rip = if ctx.is_null() {
        0
    } else {
        let uc = ctx as *mut libc::ucontext_t;
        (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize
    };
    #[cfg(not(target_arch = "x86_64"))]
    let rip = {
        let _ = ctx;
        0usize
    };
    let msg = format!("probe: SIGSEGV addr={addr:#x} rip={rip:#x}\n");
    if CRASH_FD >= 0 {
        libc::write(CRASH_FD, msg.as_ptr() as *const libc::c_void, msg.len());
    }
    libc::_exit(139);
}

fn install_crash_handler(fd: i32) {
    unsafe {
        CRASH_FD = fd;
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = segv_handler as usize;
        action.sa_flags = libc::SA_SIGINFO;
        libc::sigaction(libc::SIGSEGV, &action, std::ptr::null_mut());
    }
}

// Every aligned pointer-sized word in readable segments equal to
// `target` (GOT slots, vtables, function-pointer tables).
fn pointer_slots(img: &ImageInfo, target: u64) -> Vec<u64> {
    let mut out = Vec::new();
    for &(start, len, flags) in &img.segs {
        if flags & libc::PF_R as i32 == 0 {
            continue;
        }
        let mut addr = start;
        let end = start + len;
        while addr + 8 <= end {
            let v = unsafe { std::ptr::read_unaligned(addr as *const u64) };
            if v == target {
                out.push(addr as u64);
            }
            addr += 8;
        }
    }
    out
}

// --- gateway handler ABI (Phoenix's Rust layout, x86-64) -----------
// The validated registry record is {name_ptr, name_len, handler}.
// The event is {name, data, rest} and the desktop handler returns a
// 96-byte result we only ever relay unchanged.

#[repr(C)]
#[derive(Clone, Copy)]
struct RawStr {
    ptr: *const u8,
    len: usize,
}

#[repr(C)]
struct GatewayEvent {
    name: RawStr,
    data: RawStr,
    rest: [u64; 4],
}

#[repr(C)]
struct HandlerResult {
    words: [u64; 12],
}

type GatewayHandler = unsafe extern "C" fn(*mut libc::c_void, *const GatewayEvent, *mut libc::c_void) -> HandlerResult;

struct HookEntry {
    name: Vec<u8>,
    original: GatewayHandler,
}

static mut HOOKS: Vec<HookEntry> = Vec::new();
// Discovered Ok discriminant of HandlerResult; 0 = not (yet) known.
static OK_WORD: AtomicUsize = AtomicUsize::new(0);
// Filter callbacks: return 1 to drop the event.
type FilterCallback = unsafe extern "C" fn(*const u8, usize) -> u32;
static mut FILTERS: Vec<(Vec<u8>, FilterCallback)> = Vec::new();
static CALLS: AtomicUsize = AtomicUsize::new(0);
static LOG_FD: AtomicI32 = AtomicI32::new(-1);

unsafe fn slice_of(raw: RawStr) -> &'static [u8] {
    if raw.ptr.is_null() {
        return &[];
    }
    std::slice::from_raw_parts(raw.ptr, raw.len)
}

// Pass-through detour: dispatches callbacks by event name, then
// returns exactly what Phoenix's own handler returned.
unsafe extern "C" fn detour(
    ctx: *mut libc::c_void,
    event: *const GatewayEvent,
    arg: *mut libc::c_void,
) -> HandlerResult {
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    if n < 8 {
        let fd = LOG_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let line = b"detour: gateway handler called\n";
            libc::write(fd, line.as_ptr() as *const libc::c_void, line.len());
        }
    }
    let mut original: Option<GatewayHandler> = None;
    let mut saved: Option<RawStr> = None;
    if !event.is_null() {
        let name = slice_of((*event).name);
        for entry in &*std::ptr::addr_of!(HOOKS) {
            if entry.name == name {
                original = Some(entry.original);
                break;
            }
        }
        let data = (*event).data;
        if !data.ptr.is_null() {
            for (cb_name, cb) in &*std::ptr::addr_of!(CALLBACKS) {
                if cb_name == name {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(data.ptr, data.len)));
                }
            }
        }
        // Rewriters may replace the event JSON for the duration of the
        // original call; the event struct is restored afterwards.
        let mut current = data;
        for (cb_name, cb) in &*std::ptr::addr_of!(REWRITERS) {
            if cb_name != name {
                continue;
            }
            let rewritten = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(current.ptr, current.len)));
            if let Ok(r) = rewritten {
                if !r.ptr.is_null() && r.len > 0 {
                    current = RawStr { ptr: r.ptr, len: r.len };
                }
            }
        }
        if current.ptr != data.ptr || current.len != data.len {
            saved = Some(data);
            (*(event as *mut GatewayEvent)).data = current;
        }
    }
    // Filters decide whether Phoenix's handler runs at all. Dropping is
    // only allowed once the Ok discriminant is known: a wrong one crashes
    // the client.
    let mut drop = false;
    if !event.is_null() {
        let ok = OK_WORD.load(Ordering::Relaxed);
        if ok != 0 {
            let name = slice_of((*event).name);
            let data = (*event).data;
            for (cb_name, cb) in &*std::ptr::addr_of!(FILTERS) {
                if cb_name == name {
                    if let Ok(verdict) =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(data.ptr, data.len)))
                    {
                        if verdict == 1 {
                            drop = true;
                            break;
                        }
                    }
                }
            }
        }
    }
    let result = if drop {
        let mut words = [0u64; 12];
        words[0] = OK_WORD.load(Ordering::Relaxed) as u64;
        HandlerResult { words }
    } else {
        match original {
            Some(orig) => orig(ctx, event, arg),
            None => HandlerResult { words: [0; 12] },
        }
    };
    if let Some(data) = saved {
        (*(event as *mut GatewayEvent)).data = data;
    }
    result
}

// Protection of `addr` from /proc/self/maps: (start, end, writable).
fn mapping_of(addr: usize) -> Option<(usize, usize, bool)> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    for line in maps.lines() {
        let mut parts = line.split_whitespace();
        let range = parts.next()?;
        let perms = parts.next()?;
        let (a, b) = range.split_once('-')?;
        let a = usize::from_str_radix(a, 16).ok()?;
        let b = usize::from_str_radix(b, 16).ok()?;
        if addr >= a && addr < b {
            return Some((a, b, perms.contains('w')));
        }
    }
    None
}

// Swaps the handler pointer in `slot` for our detour and returns
// Phoenix's original. Restores page protection if it had to relax it.
unsafe fn swap_slot(slot: usize) -> Option<GatewayHandler> {
    let (start, end, writable) = mapping_of(slot)?;
    let page = 4096;
    let page_start = start & !(page - 1);
    let len = end - page_start;
    if !writable
        && libc::mprotect(page_start as *mut libc::c_void, len, libc::PROT_READ | libc::PROT_WRITE) != 0
    {
        return None;
    }
    let original = std::ptr::read_volatile(slot as *const GatewayHandler);
    std::ptr::write_volatile(slot as *mut GatewayHandler, detour as GatewayHandler);
    if !writable {
        libc::mprotect(page_start as *mut libc::c_void, len, libc::PROT_READ);
    }
    Some(original)
}

// --- built-in message filter plugin --------------------------------
// Drops MESSAGE_CREATE events whose content matches a keyword or whose
// author is blocked. Configured with comma-separated env vars (no UI):
// CATCORD_RUNTIME_BLOCK_KEYWORDS, CATCORD_RUNTIME_BLOCK_USERS.

static mut BLOCK_WORDS: Vec<String> = Vec::new();
static mut BLOCK_IDS: Vec<String> = Vec::new();

fn should_block(content: &str, author: &str, words: &[String], ids: &[String]) -> bool {
    if ids.iter().any(|id| id == author) {
        return true;
    }
    let lower = content.to_lowercase();
    words.iter().any(|w| lower.contains(w.as_str()))
}

unsafe extern "C" fn message_filter(ptr: *const u8, len: usize) -> u32 {
    let data = std::slice::from_raw_parts(ptr, len);
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(data) else {
        return 0;
    };
    let content = v["content"].as_str().unwrap_or("");
    let author = v["author"]["id"].as_str().unwrap_or("");
    let words = &*std::ptr::addr_of!(BLOCK_WORDS);
    let ids = &*std::ptr::addr_of!(BLOCK_IDS);
    if should_block(content, author, words, ids) {
        log(&format!("message filter: dropped a message from {author}"));
        1
    } else {
        0
    }
}

// --- built-in keyword notifier -------------------------------------
// Writes messages matching your keywords to keyword-hits.jsonl.
// Configured with CATCORD_RUNTIME_NOTIFY_KEYWORDS="a,b" (needs the
// gateway hooks enabled).

static KEYWORD_FD: AtomicI32 = AtomicI32::new(-1);
static mut NOTIFY_WORDS: Vec<String> = Vec::new();

fn keyword_hit(content: &str, words: &[String]) -> bool {
    let lower = content.to_lowercase();
    words.iter().any(|w| lower.contains(w.as_str()))
}

unsafe extern "C" fn keyword_cb(p: *const u8, l: usize) {
    let data = std::slice::from_raw_parts(p, l);
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(data) else { return };
    let content = v["content"].as_str().unwrap_or("");
    let words = &*std::ptr::addr_of!(NOTIFY_WORDS);
    if !keyword_hit(content, words) {
        return;
    }
    let record = serde_json::json!({
        "id": v["id"],
        "channel_id": v["channel_id"],
        "author": v["author"]["username"],
        "content": content,
    });
    let line = format!("{record}\n");
    let fd = KEYWORD_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        libc::write(fd, line.as_ptr() as *const libc::c_void, line.len());
    }
}

fn keyword_notify_init() {
    let words: Vec<String> = std::env::var("CATCORD_RUNTIME_NOTIFY_KEYWORDS")
        .unwrap_or_default()
        .split(',')
        .map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return;
    }
    let fd = open_record_log("keyword-hits.jsonl");
    if fd < 0 {
        return;
    }
    KEYWORD_FD.store(fd, Ordering::Relaxed);
    unsafe {
        NOTIFY_WORDS = words.clone();
        CALLBACKS.push((b"MESSAGE_CREATE".to_vec(), keyword_cb));
    }
    log(&format!("keyword notifier enabled ({} keywords) -> keyword-hits.jsonl", words.len()));
}

// Keeps deleted messages visible in chat by dropping the delete events
// before Phoenix's store sees them (no "deleted" marker; opt-in).
unsafe extern "C" fn keep_deleted_filter(_ptr: *const u8, _len: usize) -> u32 {
    1
}

fn keep_deleted_init() {
    if std::env::var_os("CATCORD_RUNTIME_KEEP_DELETED").is_none() {
        return;
    }
    unsafe {
        FILTERS.push((b"MESSAGE_DELETE".to_vec(), keep_deleted_filter));
        FILTERS.push((b"MESSAGE_DELETE_BULK".to_vec(), keep_deleted_filter));
    }
    log("keep deleted messages enabled (delete events dropped)");
}

fn filter_init() {
    let words: Vec<String> = std::env::var("CATCORD_RUNTIME_BLOCK_KEYWORDS")
        .unwrap_or_default()
        .split(',')
        .map(|w| w.trim().to_lowercase())
        .filter(|w| !w.is_empty())
        .collect();
    let ids: Vec<String> = std::env::var("CATCORD_RUNTIME_BLOCK_USERS")
        .unwrap_or_default()
        .split(',')
        .map(|w| w.trim().to_string())
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() && ids.is_empty() {
        return;
    }
    unsafe {
        BLOCK_WORDS = words.clone();
        BLOCK_IDS = ids.clone();
        FILTERS.push((b"MESSAGE_CREATE".to_vec(), message_filter));
    }
    log(&format!(
        "message filter enabled ({} keywords, {} users)",
        words.len(),
        ids.len()
    ));
}

// --- built-in link cleaner plugin --------------------------------
// Rewrites incoming MESSAGE_CREATE content, stripping tracking
// parameters from links (clearURLs concept). Enable with
// CATCORD_RUNTIME_CLEAN_LINKS=1.

const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "yclid", "msclkid", "igshid", "mc_eid", "mc_cid", "twclid",
];
static mut CLEAN_BUF: Vec<u8> = Vec::new();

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

fn clean_tracking(text: &str) -> String {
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

unsafe extern "C" fn clean_rewrite(ptr: *const u8, len: usize) -> Rewritten {
    let keep = Rewritten { ptr: std::ptr::null(), len: 0 };
    let data = std::slice::from_raw_parts(ptr, len);
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(data) else { return keep };
    let Some(content) = v["content"].as_str() else { return keep };
    let cleaned = clean_tracking(content);
    if cleaned == content {
        return keep;
    }
    v["content"] = serde_json::Value::String(cleaned);
    let Ok(encoded) = serde_json::to_vec(&v) else { return keep };
    let buf = &mut *std::ptr::addr_of_mut!(CLEAN_BUF);
    *buf = encoded;
    Rewritten { ptr: buf.as_ptr(), len: buf.len() }
}

fn clean_links_init() {
    if std::env::var_os("CATCORD_RUNTIME_CLEAN_LINKS").is_none() {
        return;
    }
    unsafe {
        REWRITERS.push((b"MESSAGE_CREATE".to_vec(), clean_rewrite));
    }
    log("link cleaner enabled (incoming tracking parameters)");
}

// --- image parsing -------------------------------------------------

#[derive(Default)]
struct ImageInfo {
    base: usize,
    // (start, len, flags)
    segs: Vec<(usize, usize, i32)>,
    // PT_DYNAMIC (start, len)
    dynamic: Option<(usize, usize)>,
    // PT_GNU_EH_FRAME (start, len)
    eh_frame: Option<(usize, usize)>,
}

unsafe extern "C" fn collect_segments(
    info: *mut libc::dl_phdr_info,
    _size: libc::size_t,
    data: *mut libc::c_void,
) -> libc::c_int {
    let out = &mut *(data as *mut ImageInfo);
    out.base = (*info).dlpi_addr as usize;
    let phdrs = std::slice::from_raw_parts((*info).dlpi_phdr, (*info).dlpi_phnum as usize);
    for ph in phdrs {
        let start = out.base + ph.p_vaddr as usize;
        match ph.p_type {
            libc::PT_LOAD => out.segs.push((start, ph.p_memsz as usize, ph.p_flags as i32)),
            libc::PT_DYNAMIC => out.dynamic = Some((start, ph.p_memsz as usize)),
            libc::PT_GNU_EH_FRAME => out.eh_frame = Some((start, ph.p_memsz as usize)),
            _ => {}
        }
    }
    1 // only the main executable
}

fn main_image() -> ImageInfo {
    let mut out = ImageInfo::default();
    unsafe {
        libc::dl_iterate_phdr(
            Some(collect_segments),
            &mut out as *mut ImageInfo as *mut libc::c_void,
        );
    }
    out
}

fn main_segments() -> ImageInfo {
    main_image()
}

// Applies the loader's RELATIVE relocations: returns (slot, target)
// pairs as final in-memory addresses.
fn relative_relocations(img: &ImageInfo) -> Vec<(u64, u64)> {
    const DT_NULL: i64 = 0;
    const DT_RELA: i64 = 7;
    const DT_RELASZ: i64 = 8;
    const DT_RELAENT: i64 = 9;
    let Some((start, len)) = img.dynamic else { return Vec::new() };
    let words = unsafe { std::slice::from_raw_parts(start as *const u64, len / 8) };
    let (mut rela, mut relasz, mut relaent) = (0u64, 0u64, 24u64);
    let mut i = 0;
    while i + 1 < words.len() {
        let tag = words[i] as i64;
        let val = words[i + 1];
        match tag {
            DT_NULL => break,
            DT_RELA => rela = val,
            DT_RELASZ => relasz = val,
            DT_RELAENT => relaent = val,
            _ => {}
        }
        i += 2;
    }
    if rela == 0 || relasz == 0 || relaent < 24 {
        return Vec::new();
    }
    // d_ptr values are relocated by the loader for PIE, but tolerate
    // images where they are still base-relative.
    let addr = if rela < img.base as u64 { img.base as u64 + rela } else { rela };
    let mut out = Vec::with_capacity((relasz / relaent) as usize);
    let mut off = 0u64;
    while off + 24 <= relasz {
        let mut e = [0u8; 24];
        unsafe {
            std::ptr::copy_nonoverlapping((addr + off) as *const u8, e.as_mut_ptr(), 24);
        }
        let r_offset = u64::from_le_bytes(e[0..8].try_into().unwrap());
        let r_info = u64::from_le_bytes(e[8..16].try_into().unwrap());
        let r_addend = i64::from_le_bytes(e[16..24].try_into().unwrap()) as u64;
        if r_info & 0xffff_ffff == 8 {
            out.push((img.base as u64 + r_offset, img.base as u64 + r_addend));
        }
        off += relaent;
    }
    out
}

fn segment_with(segs: &[(usize, usize, i32)], addr: usize) -> Option<(usize, usize, i32)> {
    segs.iter()
        .copied()
        .find(|&(start, len, _)| addr >= start && addr < start + len)
}

// All occurrences of `needle` in readable segments.
fn find_bytes(segs: &[(usize, usize, i32)], needle: &[u8]) -> Vec<usize> {
    let mut hits = Vec::new();
    for &(start, len, flags) in segs {
        if flags & libc::PF_R as i32 == 0 {
            continue;
        }
        let hay = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        hits.extend(memchr::memmem::find_iter(hay, needle).map(|i| start + i));
    }
    hits
}

const WORD: usize = std::mem::size_of::<usize>();

// Pointer slots in writable data that point at `target` and look like
// a gateway record: {name_ptr, name_len, handler}.
fn gateway_records(segs: &[(usize, usize, i32)], target: usize, name_len: usize) -> Vec<usize> {
    let mut slots = Vec::new();
    for &(start, len, flags) in segs {
        if flags & libc::PF_W as i32 == 0 {
            continue;
        }
        let mut addr = (start + WORD - 1) & !(WORD - 1);
        while addr + 3 * WORD <= start + len {
            unsafe {
                let read = |off: usize| std::ptr::read_unaligned((addr + off) as *const usize);
                if read(0) == target {
                    let n = read(WORD);
                    let handler = read(2 * WORD);
                    if n == name_len
                        && segment_with(segs, handler)
                            .map(|(_, _, f)| f & libc::PF_X as i32 != 0)
                            .unwrap_or(false)
                    {
                        slots.push(addr);
                    }
                }
            }
            addr += WORD;
        }
    }
    slots
}

// Finds and hooks every record for one event name. Returns the
// number of installed detours.
unsafe fn install_event(segs: &ImageInfo, name: &[u8]) -> usize {
    let mut slots = Vec::new();
    for hit in find_bytes(&segs.segs, name) {
        for slot in gateway_records(&segs.segs, hit, name.len()) {
            if !slots.contains(&slot) {
                slots.push(slot);
            }
        }
    }
    let mut installed = 0;
    for slot in slots {
        let handler_slot = slot + 2 * WORD;
        if let Some(original) = swap_slot(handler_slot) {
            HOOKS.push(HookEntry { name: name.to_vec(), original });
            installed += 1;
        }
    }
    installed
}

// --- Ok-niche discovery -------------------------------------------
// HandlerResult is a Rust Result: word 0 is the discriminant. Its Ok
// value is build-specific, so decode the gateway handlers and collect
// the constant they store at [sret] offset 0, then vote. Nothing is
// dropped until this has been cross-checked.

fn find_ok_word(handlers: &[usize]) -> Option<u64> {
    use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic, OpKind, Register};
    use std::collections::HashMap;

    let mut votes: HashMap<u64, usize> = HashMap::new();
    let mut unique: Vec<usize> = handlers.to_vec();
    unique.sort_unstable();
    unique.dedup();

    for &addr in &unique {
        // Linear sweep, generous bound: Phoenix handlers can span tens
        // of KB between their success exits.
        let code = unsafe { std::slice::from_raw_parts(addr as *const u8, 65536) };
        let mut decoder = Decoder::with_ip(64, code, addr as u64, DecoderOptions::NONE);
        let mut instr = Instruction::default();
        // sret arrives in RDI (SysV hidden pointer for a 96-byte result).
        // `alive` is the set of registers currently holding it; a spill
        // map remembers stack slots that held it.
        let mut alive: Vec<Register> = vec![Register::RDI];
        let mut spills: Vec<(Register, i64)> = Vec::new();
        let mut seen: Vec<u64> = Vec::new();
        while decoder.can_decode() {
            decoder.decode_out(&mut instr);
            if instr.is_invalid() {
                break;
            }
            if instr.mnemonic() == Mnemonic::Mov && instr.op_count() == 2 {
                match (instr.op0_kind(), instr.op1_kind()) {
                    (OpKind::Register, OpKind::Register) => {
                        let (dst, src) = (instr.op0_register(), instr.op1_register());
                        if alive.contains(&src) {
                            if !alive.contains(&dst) {
                                alive.push(dst);
                            }
                        } else {
                            alive.retain(|r| *r != dst);
                        }
                    }
                    (OpKind::Memory, OpKind::Register) => {
                        let src = instr.op1_register();
                        if alive.contains(&src) && matches!(instr.memory_base(), Register::RSP | Register::RBP) {
                            spills.push((instr.memory_base(), instr.memory_displacement64() as i64));
                        }
                    }
                    (OpKind::Register, OpKind::Memory) => {
                        let dst = instr.op0_register();
                        let hit = matches!(instr.memory_base(), Register::RSP | Register::RBP)
                            && spills.contains(&(instr.memory_base(), instr.memory_displacement64() as i64));
                        if hit {
                            if !alive.contains(&dst) {
                                alive.push(dst);
                            }
                        } else {
                            alive.retain(|r| *r != dst);
                        }
                    }
                    (OpKind::Memory, kind) => {
                        if instr.memory_base() != Register::None
                            && alive.contains(&instr.memory_base())
                            && instr.memory_displacement64() == 0
                        {
                            let stored = match kind {
                                OpKind::Immediate64 => Some(instr.immediate64()),
                                OpKind::Immediate32 => Some(instr.immediate32() as i32 as i64 as u64),
                                OpKind::Immediate32to64 => Some(instr.immediate32to64() as u64),
                                _ => None,
                            };
                            if let Some(v) = stored {
                                seen.push(v);
                            }
                        }
                    }
                    _ => {}
                }
            } else if instr.op_count() > 0 && instr.op0_kind() == OpKind::Register {
                // Any other write to a register kills its sret alias.
                let dst = instr.op0_register();
                alive.retain(|r| *r != dst);
            }
        }
        let mut distinct = seen.clone();
        distinct.sort_unstable();
        distinct.dedup();
        log(&format!(
            "niche: handler {addr:#x} stores {}",
            distinct
                .iter()
                .map(|v| format!("{v:#x}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        if distinct.len() == 1 && distinct[0] != 0 {
            *votes.entry(distinct[0]).or_default() += 1;
        }
    }
    let mut ranked: Vec<(u64, usize)> = votes.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1));
    match ranked.as_slice() {
        [(word, count), rest @ ..] if *count >= 2 && rest.first().map(|(_, c)| *count >= 2 * c).unwrap_or(true) => Some(*word),
        _ => None,
    }
}

// GOT-slot probe: swaps a relocated function pointer with a detour
// that logs and forwards the arguments unchanged.
// The hooked functions are Rust internals: arguments arrive in
// rdi/rsi/rdx and the result (a word or the first half of a fat
// pointer) in rax. Forwarding all three args and returning the word
// keeps both sret-style and register-return callees intact.
type ProbeFn = unsafe extern "C" fn(usize, usize, usize) -> usize;
static mut PROBE_ORIGINAL: Option<ProbeFn> = None;
static PROBE_CALLS: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn probe_detour(a: usize, b: usize, c: usize) -> usize {
    let n = PROBE_CALLS.fetch_add(1, Ordering::Relaxed);
    if n < 8 {
        log(&format!("probe: swapped function called (#{n})"));
    }
    match PROBE_ORIGINAL {
        Some(original) => original(a, b, c),
        None => 0,
    }
}

extern "C" fn init() {
    let pid = std::process::id();
    let plugins = plugin_dir()
        .filter(|d| d.is_dir())
        .and_then(|d| std::fs::read_dir(d).ok())
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().join("hook.sh").is_file() || e.path().join("plugin.so").is_file())
                .count()
        })
        .unwrap_or(0);
    log(&format!("runtime loaded into pid {pid} ({plugins} plugins found)"));

    // UI probe (opt-in): parse the loader relocations, report the
    // Location slots of the message-row / send / picker anchors, and
    // optionally swap one relocated function pointer.
    let probe_swap = std::env::var("CATCORD_RUNTIME_PROBE_SWAP")
        .ok()
        .and_then(|v| u64::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok());
    if std::env::var_os("CATCORD_RUNTIME_PROBE").is_some() || probe_swap.is_some() {
        let img = main_image();
        let relocs = relative_relocations(&img);
        log(&format!("probe: base {:#x}, {} RELATIVE relocation(s)", img.base, relocs.len()));
        if let Ok(v) = std::env::var("CATCORD_RUNTIME_PROBE_POINTERS") {
            if let Ok(target) = u64::from_str_radix(v.trim().trim_start_matches("0x"), 16) {
                let slots = pointer_slots(&img, target);
                log(&format!(
                    "probe: {target:#x}: {} pointer slot(s){}",
                    slots.len(),
                    slots.iter().take(8).map(|s| format!(" {s:#x}")).collect::<String>()
                ));
            }
        }
        if let Ok(v) = std::env::var("CATCORD_RUNTIME_PROBE_SWAP_SLOT") {
            if let Ok(slot) = u64::from_str_radix(v.trim().trim_start_matches("0x"), 16) {
                unsafe {
                    let original = std::ptr::read_volatile(slot as *const ProbeFn);
                    write_pointer(slot as usize, probe_detour as usize as u64);
                    PROBE_ORIGINAL = Some(original);
                }
                log(&format!("probe: swapped slot {slot:#x} directly"));
            }
        }
        if let Ok(v) = std::env::var("CATCORD_RUNTIME_PROBE_CALLS") {
            if let Ok(target) = u64::from_str_radix(v.trim().trim_start_matches("0x"), 16) {
                let sites = call_sites(&img, target);
                let eh = EhHdr::new(&img);
                let mut funcs: Vec<u64> = sites
                    .iter()
                    .filter_map(|pc| eh.as_ref().and_then(|e| e.find(*pc)).map(|(start, _)| start))
                    .collect();
                funcs.sort_unstable();
                funcs.dedup();
                log(&format!(
                    "probe: {target:#x}: {} call site(s) in {} function(s): {}",
                    sites.len(),
                    funcs.len(),
                    sites.iter().take(6).map(|p| format!("{p:#x}")).collect::<Vec<_>>().join(", ")
                ));
            }
        }
        if let Ok(v) = std::env::var("CATCORD_RUNTIME_PROBE_SLOT") {
            if let Ok(slot) = u64::from_str_radix(v.trim().trim_start_matches("0x"), 16) {
                match relocs.iter().find(|(s, _)| *s == slot) {
                    Some((_, addend)) => log(&format!("probe: slot {slot:#x} -> {addend:#x}")),
                    None => log(&format!("probe: slot {slot:#x} not relocated")),
                }
            }
        }
        if let Some(target) = probe_swap {
            if let Some(dir) = plugin_dir().and_then(|d| d.parent().map(|p| p.to_path_buf())) {
                if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("runtime.log")) {
                    use std::os::unix::io::IntoRawFd;
                    install_crash_handler(f.into_raw_fd());
                }
            }
            log("probe: swap block start");
            let mut swapped = 0;
            for (slot, addend) in &relocs {
                if *addend != target {
                    continue;
                }
                unsafe {
                    let original = std::ptr::read_volatile(*slot as *const ProbeFn);
                    write_pointer(*slot as usize, probe_detour as usize as u64);
                    PROBE_ORIGINAL = Some(original);
                }
                log(&format!("probe: swapped slot {slot:#x} (was {target:#x})"));
                swapped += 1;
            }
            if swapped == 0 {
                // Not a RELATIVE reloc: swap the live pointer slot(s).
                for slot in pointer_slots(&img, target) {
                    unsafe {
                        log(&format!("probe: reading slot {slot:#x}"));
                        let original = std::ptr::read_volatile(slot as *const ProbeFn);
                        log("probe: read ok");
                        write_pointer(slot as usize, probe_detour as usize as u64);
                        PROBE_ORIGINAL = Some(original);
                    }
                    log(&format!("probe: swapped live slot {slot:#x} (was {target:#x})"));
                    swapped += 1;
                }
            }
            log(&format!("probe: swap {target:#x}: {swapped} slot(s)"));
        }
        let full_probe = std::env::var_os("CATCORD_RUNTIME_PROBE").is_some();
        for needle in [b"row_body.rs".as_slice(), b"ops/messages.rs", b"ops/emoji_picker.rs"] {
            if !full_probe {
                break;
            }
            let hits = find_bytes(&img.segs, needle);
            let mut slots = Vec::new();
            for hit in &hits {
                for (slot, target) in &relocs {
                    if *target <= *hit as u64 && *hit as u64 - *target < 400 {
                        slots.push(format!("{slot:#x}"));
                    }
                }
            }
            slots.sort();
            slots.dedup();
            let slot_set: std::collections::HashSet<u64> =
                slots.iter().filter_map(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()).collect();
            let refs = lea_refs(&img, &slot_set);
            let eh = EhHdr::new(&img);
            let mut funcs: Vec<u64> = refs
                .iter()
                .filter_map(|(pc, _)| eh.as_ref().and_then(|e| e.find(*pc)).map(|(start, _)| start))
                .collect();
            funcs.sort_unstable();
            funcs.dedup();
            log(&format!(
                "probe: {}: {} string(s), {} Location slot(s), {} code ref(s), {} function(s){}",
                String::from_utf8_lossy(needle),
                hits.len(),
                slots.len(),
                refs.len(),
                funcs.len(),
                funcs.iter().take(6).map(|f| format!(" {f:#x}")).collect::<String>()
            ));
        }
    }

    // Gateway hooks are opt-in until verified against a real session.
    if std::env::var_os("CATCORD_RUNTIME_HOOK_GATEWAY").is_some() {
        if let Some(dir) = plugin_dir().and_then(|d| d.parent().map(|p| p.to_path_buf())) {
            if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("runtime.log")) {
                use std::os::unix::io::IntoRawFd;
                LOG_FD.store(f.into_raw_fd(), Ordering::Relaxed);
            }
        }
        let segs = main_segments();
        for name in [
            b"MESSAGE_CREATE".as_slice(),
            b"MESSAGE_UPDATE",
            b"MESSAGE_DELETE",
            b"MESSAGE_REACTION_ADD",
            b"MESSAGE_REACTION_REMOVE",
            b"TYPING_START",
            b"PRESENCE_UPDATE",
            b"CHANNEL_CREATE",
            b"CHANNEL_DELETE",
            b"GUILD_MEMBER_ADD",
            b"GUILD_MEMBER_REMOVE",
            b"VOICE_STATE_UPDATE",
            b"RELATIONSHIP_ADD",
            b"RELATIONSHIP_REMOVE",
            b"GUILD_DELETE",
            b"READY",
            b"USER_UPDATE",
            b"CALL_CREATE",
            b"CALL_UPDATE",
            b"CALL_DELETE",
            b"MESSAGE_DELETE_BULK",
            b"INTERACTION_CREATE",
            b"THREAD_CREATE",
            b"THREAD_UPDATE",
            b"THREAD_DELETE",
            b"GUILD_UPDATE",
            b"CHANNEL_UPDATE",
            b"GUILD_ROLE_CREATE",
            b"GUILD_ROLE_UPDATE",
            b"GUILD_ROLE_DELETE",
            b"INVITE_CREATE",
            b"INVITE_DELETE",
        ] {
            let n = unsafe { install_event(&segs, name) };
            log(&format!(
                "hook: {} detour(s) installed for {}",
                n,
                String::from_utf8_lossy(name)
            ));
        }
    }

    archive_init();
    keyword_notify_init();
    clean_links_init();
    observer_init();
    filter_init();
    keep_deleted_init();
    load_native_plugins();

    // Drop verdicts need the Ok discriminant; discover it whenever hooks
    // and at least one filter are in play (cheap: a few handlers).
    let has_hooks = unsafe { !(*std::ptr::addr_of!(HOOKS)).is_empty() };
    let has_filters = unsafe { !(*std::ptr::addr_of!(FILTERS)).is_empty() };
    if has_hooks && has_filters {
        let handlers: Vec<usize> = unsafe {
            (*std::ptr::addr_of!(HOOKS))
                .iter()
                .map(|h| h.original as usize)
                .collect()
        };
        match find_ok_word(&handlers) {
            Some(word) => {
                OK_WORD.store(word as usize, Ordering::Relaxed);
                log(&format!("ok niche: {word:#x} (drop verdicts enabled)"));
            }
            None => log("ok niche: no consensus; drop verdicts stay disabled"),
        }
    }
}

// Runs the constructor when the library is preloaded.
#[used]
#[link_section = ".init_array"]
static INIT: extern "C" fn() = init;

/// Version of the runtime ABI, for plugins to check.
#[no_mangle]
pub extern "C" fn catcord_runtime_version() -> u32 {
    5
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn fake_handler(
        _ctx: *mut libc::c_void,
        _event: *const GatewayEvent,
        _arg: *mut libc::c_void,
    ) -> HandlerResult {
        HandlerResult { words: [7; 12] }
    }

    static mut SEEN: Vec<u8> = Vec::new();

    // The tests below share the process-wide hook registries, so they
    // must not run in parallel.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    unsafe extern "C" fn record(ptr: *const u8, len: usize) {
        SEEN = std::slice::from_raw_parts(ptr, len).to_vec();
    }

    fn event(name: &'static [u8], data: &'static [u8]) -> GatewayEvent {
        GatewayEvent {
            name: RawStr { ptr: name.as_ptr(), len: name.len() },
            data: RawStr { ptr: data.as_ptr(), len: data.len() },
            rest: [0; 4],
        }
    }

    #[test]
    fn abi_sizes_match_phoenix() {
        assert_eq!(std::mem::size_of::<HandlerResult>(), 96);
        assert_eq!(std::mem::size_of::<GatewayEvent>(), 64);
    }

    #[test]
    fn detour_dispatches_by_event_name_and_relays_the_result() {
        let _guard = serial();
        unsafe {
            HOOKS.clear();
            CALLBACKS.clear();
            HOOKS.push(HookEntry { name: b"MESSAGE_CREATE".to_vec(), original: fake_handler });
            CALLBACKS.push((b"MESSAGE_CREATE".to_vec(), record));
            let ev = event(b"MESSAGE_CREATE", b"{\"content\":\"hi\"}");
            let result = detour(std::ptr::null_mut(), &ev, std::ptr::null_mut());
            assert_eq!(result.words, [7; 12]);
            assert_eq!(SEEN, b"{\"content\":\"hi\"}".to_vec());

            // A different event gets neither the callback nor the handler.
            SEEN.clear();
            let other = event(b"MESSAGE_UPDATE", b"x");
            let result = detour(std::ptr::null_mut(), &other, std::ptr::null_mut());
            assert_eq!(result.words, [0; 12]);
            assert!(SEEN.is_empty());
            HOOKS.clear();
            CALLBACKS.clear();
        }
    }

    #[test]
    fn archive_records_are_json_lines() {
        let rec = archive_record("MESSAGE_CREATE", b"{\"id\":\"1\"}");
        assert_eq!(rec, b"{\"event\":\"MESSAGE_CREATE\",\"data\":{\"id\":\"1\"}}\n".to_vec());
        assert_eq!(archive_record("MESSAGE_DELETE", b"{}"), b"{\"event\":\"MESSAGE_DELETE\",\"data\":{}}\n".to_vec());
    }

    unsafe extern "C" fn capture_handler(
        _ctx: *mut libc::c_void,
        event: *const GatewayEvent,
        _arg: *mut libc::c_void,
    ) -> HandlerResult {
        SEEN = slice_of((*event).data).to_vec();
        HandlerResult { words: [9; 12] }
    }

    unsafe extern "C" fn rewrite_to_static(ptr: *const u8, len: usize) -> Rewritten {
        let _ = (ptr, len);
        static REPLACED: &[u8] = b"{\"content\":\"rewritten\"}";
        Rewritten { ptr: REPLACED.as_ptr(), len: REPLACED.len() }
    }

    #[test]
    fn rewrite_replaces_event_data_for_the_original_and_restores_it() {
        let _guard = serial();
        unsafe {
            HOOKS.clear();
            REWRITERS.clear();
            HOOKS.push(HookEntry { name: b"MESSAGE_CREATE".to_vec(), original: capture_handler });
            REWRITERS.push((b"MESSAGE_CREATE".to_vec(), rewrite_to_static));
            let ev = event(b"MESSAGE_CREATE", b"{\"content\":\"original\"}");
            let result = detour(std::ptr::null_mut(), &ev, std::ptr::null_mut());
            assert_eq!(result.words, [9; 12]);
            // The original handler saw the rewritten JSON...
            assert_eq!(SEEN, b"{\"content\":\"rewritten\"}".to_vec());
            // ...and the event struct was restored afterwards.
            assert_eq!(slice_of(ev.data), b"{\"content\":\"original\"}");
            HOOKS.clear();
            REWRITERS.clear();
        }
    }

    unsafe extern "C" fn drop_all(_ptr: *const u8, _len: usize) -> u32 {
        1
    }

    static ORIG_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn count_handler(
        _ctx: *mut libc::c_void,
        _event: *const GatewayEvent,
        _arg: *mut libc::c_void,
    ) -> HandlerResult {
        ORIG_CALLS.fetch_add(1, Ordering::Relaxed);
        HandlerResult { words: [7; 12] }
    }

    #[test]
    fn filter_drops_only_with_a_known_ok_word() {
        let _guard = serial();
        unsafe {
            HOOKS.clear();
            FILTERS.clear();
            HOOKS.push(HookEntry { name: b"MESSAGE_CREATE".to_vec(), original: count_handler });
            FILTERS.push((b"MESSAGE_CREATE".to_vec(), drop_all));
            let ev = event(b"MESSAGE_CREATE", b"{}");

            // Unknown Ok word: the filter is ignored and the original runs.
            OK_WORD.store(0, Ordering::Relaxed);
            let before = ORIG_CALLS.load(Ordering::Relaxed);
            let kept = detour(std::ptr::null_mut(), &ev, std::ptr::null_mut());
            assert_eq!(kept.words, [7; 12]);
            assert_eq!(ORIG_CALLS.load(Ordering::Relaxed), before + 1);

            // Known Ok word: the event is dropped, original not called.
            OK_WORD.store(0xffff_ffff_ffff_fffe, Ordering::Relaxed);
            let before = ORIG_CALLS.load(Ordering::Relaxed);
            let dropped = detour(std::ptr::null_mut(), &ev, std::ptr::null_mut());
            assert_eq!(dropped.words[0], 0xffff_ffff_ffff_fffe);
            assert_eq!(dropped.words[1..], [0; 11]);
            assert_eq!(ORIG_CALLS.load(Ordering::Relaxed), before);

            OK_WORD.store(0, Ordering::Relaxed);
            HOOKS.clear();
            FILTERS.clear();
        }
    }

    #[test]
    fn keyword_matching_is_case_insensitive() {
        let words = vec!["release".to_string(), "urgent".to_string()];
        assert!(keyword_hit("New RELEASE is out", &words));
        assert!(keyword_hit("urgent: check this", &words));
        assert!(!keyword_hit("nothing to see", &words));
        assert!(!keyword_hit("anything", &[]));
    }

    #[test]
    fn keyword_and_user_matching() {
        let words = vec!["spoiler".to_string(), "badword".to_string()];
        let ids = vec!["42".to_string()];
        assert!(should_block("this has a SPOILER", "1", &words, &ids));
        assert!(should_block("whatever", "42", &words, &ids));
        assert!(!should_block("hello", "7", &words, &ids));
        assert!(!should_block("hello", "7", &[], &[]));
    }

    #[test]
    fn tracking_parameters_are_stripped() {
        assert_eq!(clean_url("https://x.test/a?utm_source=z&id=1"), "https://x.test/a?id=1");
        assert_eq!(clean_url("https://x.test/a?fbclid=1"), "https://x.test/a");
        assert_eq!(clean_url("https://x.test/a?utm_medium=1&utm_campaign=2#frag"), "https://x.test/a#frag");
        assert_eq!(clean_url("https://x.test/a?id=1"), "https://x.test/a?id=1");
        assert_eq!(clean_url("https://x.test/a"), "https://x.test/a");
        assert_eq!(
            clean_tracking("look https://x.test/a?utm_source=z&id=1 ok"),
            "look https://x.test/a?id=1 ok"
        );
    }

    #[test]
    fn mapping_lookup_finds_own_code() {
        let addr = mapping_of(fake_handler as usize).expect("own code is mapped");
        assert!(addr.0 <= fake_handler as usize);
        assert!(addr.1 > fake_handler as usize);
    }
}
