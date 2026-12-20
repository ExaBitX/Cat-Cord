//! Cat-Cord runtime: preloaded into Discord Phoenix with LD_PRELOAD.
//!
//! This is the foundation for a Sunbird-style plugin system: the
//! constructor runs before Discord's main(), so Cat-Cord can inspect
//! the process and load user plugins without patching the binary.
//! Nothing is hooked yet; the first milestone is proving the load.

use std::io::Write;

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

extern "C" fn init() {
    let pid = std::process::id();
    let plugins = plugin_dir()
        .filter(|d| d.is_dir())
        .and_then(|d| std::fs::read_dir(d).ok())
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().join("hook.sh").is_file())
                .count()
        })
        .unwrap_or(0);
    log(&format!(
        "runtime loaded into pid {pid} ({} plugins found)",
        plugins
    ));
}

// Runs the constructor when the library is preloaded.
#[used]
#[link_section = ".init_array"]
static INIT: extern "C" fn() = init;

/// Version of the runtime ABI, for plugins to check.
#[no_mangle]
pub extern "C" fn catcord_runtime_version() -> u32 {
    1
}
