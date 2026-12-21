//! Cat-Cord runtime: preloaded into Discord Phoenix with LD_PRELOAD.
//!
//! The constructor runs before Discord's main(), so Cat-Cord can
//! inspect the process and load user plugins without patching the
//! binary. Current milestone: locate the gateway handler record for
//! MESSAGE_CREATE in the stripped Phoenix image (find and validate
//! only - nothing is swapped yet).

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

#[derive(Default)]
struct Segments {
    // (start, len, flags)
    segs: Vec<(usize, usize, i32)>,
}

// Collects the PT_LOAD segments of the main executable.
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

// --- gateway handler ABI (from Phoenix's Rust layout, x86-64) ---
// Matches the record we validate: {name_ptr, name_len, handler}. The
// event is {name, data, rest} and the desktop handler returns a
// 96-byte result struct that we only ever relay unchanged.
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

static mut ORIGINAL: Option<GatewayHandler> = None;
static CALLS: AtomicUsize = AtomicUsize::new(0);
static LOG_FD: AtomicI32 = AtomicI32::new(-1);

// Pass-through detour: logs the first calls, then returns exactly
// what Phoenix's own handler returned. It never invents a result.
unsafe extern "C" fn detour(
    ctx: *mut libc::c_void,
    event: *const GatewayEvent,
    arg: *mut libc::c_void,
) -> HandlerResult {
    let n = CALLS.fetch_add(1, Ordering::Relaxed);
    if n < 8 {
        let fd = LOG_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let line = b"detour: MESSAGE_CREATE handler called\n";
            libc::write(fd, line.as_ptr() as *const libc::c_void, line.len());
        }
    }
    if !event.is_null() {
        let data = (*event).data;
        if !data.ptr.is_null() {
            for cb in &*std::ptr::addr_of!(CALLBACKS) {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cb(data.ptr, data.len)));
            }
        }
    }
    match ORIGINAL {
        Some(orig) => orig(ctx, event, arg),
        None => HandlerResult { words: [0; 12] },
    }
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

// Swaps the handler pointer, keeping Phoenix's original for the
// detour to call. Restores page protection if it had to relax it.
unsafe fn install_detour(slot: usize) -> bool {
    let Some((start, end, writable)) = mapping_of(slot) else {
        return false;
    };
    if !writable {
        let page = 4096;
        let page_start = start & !(page - 1);
        let len = end - page_start;
        if libc::mprotect(page_start as *mut libc::c_void, len, libc::PROT_READ | libc::PROT_WRITE) != 0 {
            return false;
        }
    }
    let original = std::ptr::read_volatile(slot as *const GatewayHandler);
    std::ptr::write_volatile(slot as *mut GatewayHandler, detour as GatewayHandler);
    if !writable {
        let page = 4096;
        let page_start = start & !(page - 1);
        let len = end - page_start;
        libc::mprotect(page_start as *mut libc::c_void, len, libc::PROT_READ);
    }
    ORIGINAL = Some(original);
    true
}

// --- native plugin ABI ---------------------------------------------
// A plugin is a cdylib at <plugin dir>/<id>/plugin.so exporting
// `catcord_plugin_init(*const CatcordApi) -> i32`. The API struct is
// append-only: new capabilities bump `version` and add fields at the
// end, so old plugins keep working.
pub type EventCallback = unsafe extern "C" fn(*const u8, usize);

#[repr(C)]
pub struct CatcordApi {
    pub version: u32,
    pub log: unsafe extern "C" fn(*const u8, usize),
    // Registers a callback receiving MESSAGE_CREATE's raw JSON. The
    // callback runs on the gateway thread and must be quick; a panic
    // is caught and ignored.
    pub on_message_create: unsafe extern "C" fn(EventCallback),
}

type PluginInit = unsafe extern "C" fn(*const CatcordApi) -> i32;

static mut CALLBACKS: Vec<EventCallback> = Vec::new();

unsafe extern "C" fn api_on_message_create(cb: EventCallback) {
    CALLBACKS.push(cb);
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
            let api = CatcordApi { version: 2, log: api_log, on_message_create: api_on_message_create };
            let rc = init(&api);
            log(&format!("native plugin {id}: loaded (init -> {rc})"));
            // The handle stays open on purpose: the plugin lives for
            // the rest of the process.
        }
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

    let segs = main_segments();
    log(&format!("main image: {} PT_LOAD segments", segs.segs.len()));
    let needle = b"MESSAGE_CREATE";
    let hits = find_bytes(&segs.segs, needle);
    log(&format!("MESSAGE_CREATE string hits: {}", hits.len()));
    let mut validated = Vec::new();
    for hit in hits {
        let slots = gateway_records(&segs.segs, hit, needle.len());
        log(&format!(
            "  at {:#x}: {} validated gateway record slot(s){}",
            hit,
            slots.len(),
            slots
                .iter()
                .map(|s| format!(" {s:#x}"))
                .collect::<String>()
        ));
        for slot in slots {
            if !validated.contains(&slot) {
                validated.push(slot);
            }
        }
    }

    // Installing the detour is opt-in until it has been verified against a
    // real gateway session: CATCORD_RUNTIME_HOOK_MESSAGE_CREATE=1.
    if std::env::var_os("CATCORD_RUNTIME_HOOK_MESSAGE_CREATE").is_none() {
        load_native_plugins();
        return;
    }
    if validated.is_empty() {
        log("hook: no MESSAGE_CREATE record found; not installed");
        return;
    }
    if let Some(dir) = plugin_dir().and_then(|d| d.parent().map(|p| p.to_path_buf())) {
        if let Ok(f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("runtime.log")) {
            use std::os::unix::io::IntoRawFd;
            LOG_FD.store(f.into_raw_fd(), Ordering::Relaxed);
        }
    }
    for slot in validated {
        let installed = unsafe { install_detour(slot) };
        log(&format!("hook: MESSAGE_CREATE detour at {slot:#x}: {}", if installed { "installed" } else { "failed" }));
    }
    load_native_plugins();
}

// Runs the constructor when the library is preloaded.
#[used]
#[link_section = ".init_array"]
static INIT: extern "C" fn() = init;

/// Version of the runtime ABI, for plugins to check.
#[no_mangle]
pub extern "C" fn catcord_runtime_version() -> u32 {
    2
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

    #[test]
    fn detour_relays_the_original_result_unchanged() {
        unsafe {
            ORIGINAL = Some(fake_handler);
            let result = detour(std::ptr::null_mut(), std::ptr::null(), std::ptr::null_mut());
            assert_eq!(result.words, [7; 12]);
            ORIGINAL = None;
        }
        assert_eq!(std::mem::size_of::<HandlerResult>(), 96);
        assert_eq!(std::mem::size_of::<GatewayEvent>(), 64);
    }

    static mut SEEN: Vec<u8> = Vec::new();

    unsafe extern "C" fn record(ptr: *const u8, len: usize) {
        SEEN = std::slice::from_raw_parts(ptr, len).to_vec();
    }

    #[test]
    fn detour_forwards_event_data_to_callbacks() {
        unsafe {
            CALLBACKS.clear();
            CALLBACKS.push(record);
            ORIGINAL = Some(fake_handler);
            let data = b"{\"content\":\"hi\"}";
            let event = GatewayEvent {
                name: RawStr { ptr: b"MESSAGE_CREATE".as_ptr(), len: 14 },
                data: RawStr { ptr: data.as_ptr(), len: data.len() },
                rest: [0; 4],
            };
            let result = detour(std::ptr::null_mut(), &event, std::ptr::null_mut());
            assert_eq!(result.words, [7; 12]);
            assert_eq!(SEEN, data.to_vec());
            CALLBACKS.clear();
            ORIGINAL = None;
        }
    }

    #[test]
    fn mapping_lookup_finds_own_code() {
        let addr = mapping_of(fake_handler as usize).expect("own code is mapped");
        assert!(addr.0 <= fake_handler as usize);
        assert!(addr.1 > fake_handler as usize);
    }
}
