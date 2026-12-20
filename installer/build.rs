// Makes the Windows installer self-contained: the patcher executable is
// embedded at build time when CATCORD_PATCHER_BIN is set by CI. Without
// it (local builds, other platforms) an empty placeholder is embedded
// and the installer falls back to a separate catcord-patch binary.
fn main() {
    println!("cargo:rerun-if-env-changed=CATCORD_PATCHER_BIN");
    let path = std::env::var("CATCORD_PATCHER_BIN").unwrap_or_default();
    // include_bytes! in src/ resolves relative paths against src/, so
    // always hand it an absolute path.
    let absolute = if path.is_empty() {
        None
    } else {
        match std::fs::canonicalize(&path) {
            Ok(p) => Some(p),
            Err(e) => {
                println!("cargo:warning=CATCORD_PATCHER_BIN={path} is unusable ({e}); embedding placeholder");
                None
            }
        }
    };
    match absolute {
        Some(p) => println!("cargo:rustc-env=CATCORD_PATCHER_BIN={}", p.display()),
        None => {
            let out = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"))
                .join("empty-patch");
            std::fs::write(&out, b"").expect("write placeholder");
            println!("cargo:rustc-env=CATCORD_PATCHER_BIN={}", out.display());
        }
    }
}
