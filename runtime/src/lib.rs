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
                version: 4,
                log: api_log,
                on_message_create: api_on_message_create,
                on_event: api_on_event,
                on_event_rewrite: api_on_event_rewrite,
            };
            let rc = init(&api);
            log(&format!("native plugin {id}: loaded (init -> {rc})"));
            // The handle stays open on purpose: the plugin lives for
            // the rest of the process.
        }
    }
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
    let result = match original {
        Some(orig) => orig(ctx, event, arg),
        None => HandlerResult { words: [0; 12] },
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

// --- image parsing -------------------------------------------------

#[derive(Default)]
struct Segments {
    // (start, len, flags)
    segs: Vec<(usize, usize, i32)>,
}

unsafe extern "C" fn collect_segments(
    info: *mut libc::dl_phdr_info,
    _size: libc::size_t,
    data: *mut libc::c_void,
) -> libc::c_int {
    let out = &mut *(data as *mut Segments);
    let phdrs = std::slice::from_raw_parts((*info).dlpi_phdr, (*info).dlpi_phnum as usize);
    for ph in phdrs {
        if ph.p_type == libc::PT_LOAD {
            let start = (*info).dlpi_addr as usize + ph.p_vaddr as usize;
            out.segs.push((start, ph.p_memsz as usize, ph.p_flags as i32));
        }
    }
    1 // only the main executable
}

fn main_segments() -> Segments {
    let mut out = Segments::default();
    unsafe {
        libc::dl_iterate_phdr(
            Some(collect_segments),
            &mut out as *mut Segments as *mut libc::c_void,
        );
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
unsafe fn install_event(segs: &Segments, name: &[u8]) -> usize {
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

    // Gateway hooks are opt-in until verified against a real session.
    if std::env::var_os("CATCORD_RUNTIME_HOOK_GATEWAY").is_some() {
        if let Some(dir) = plugin_dir().and_then(|d| d.parent().map(|p| p.to_path_buf())) {
            if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("runtime.log")) {
                use std::os::unix::io::IntoRawFd;
                LOG_FD.store(f.into_raw_fd(), Ordering::Relaxed);
            }
        }
        let segs = main_segments();
        for name in [b"MESSAGE_CREATE".as_slice(), b"MESSAGE_UPDATE", b"MESSAGE_DELETE"] {
            let n = unsafe { install_event(&segs, name) };
            log(&format!(
                "hook: {} detour(s) installed for {}",
                n,
                String::from_utf8_lossy(name)
            ));
        }
    }

    archive_init();
    load_native_plugins();
}

// Runs the constructor when the library is preloaded.
#[used]
#[link_section = ".init_array"]
static INIT: extern "C" fn() = init;

/// Version of the runtime ABI, for plugins to check.
#[no_mangle]
pub extern "C" fn catcord_runtime_version() -> u32 {
    4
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

    #[test]
    fn mapping_lookup_finds_own_code() {
        let addr = mapping_of(fake_handler as usize).expect("own code is mapped");
        assert!(addr.0 <= fake_handler as usize);
        assert!(addr.1 > fake_handler as usize);
    }
}
