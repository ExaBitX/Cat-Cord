//! Cat-Cord Installer: a small native window that drives the
//! catcord-patch binary (kept next to this executable) to install,
//! reinstall, or remove the patched Discord (Phoenix) build.
//! Pick a channel, pick options, press Install. Discord's files are
//! downloaded from Discord's own CDN at install time and patched
//! locally; nothing is redistributed by Cat-Cord.

use eframe::egui;
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};

const CHANNELS: [(&str, &str, &str); 4] = [
    ("Canary", "canary", "nightly, newest"),
    ("Beta", "ptb", "beta"),
    ("Development", "development", "dev channel"),
    ("Stable", "stable", "most stable"),
];

// Cat-Cord palette: deep violet-black surfaces, violet accent (from
// the halo brand art), secondary text tinted from the same hue.
const BG: egui::Color32 = egui::Color32::from_rgb(17, 15, 24);
const PANEL: egui::Color32 = egui::Color32::from_rgb(27, 24, 38);
const LOG_BG: egui::Color32 = egui::Color32::from_rgb(12, 10, 18);
const TEXT: egui::Color32 = egui::Color32::from_rgb(237, 234, 247);
const TEXT_DIM: egui::Color32 = egui::Color32::from_rgb(166, 160, 193);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(139, 108, 255);
const ACCENT_SOFT: egui::Color32 = egui::Color32::from_rgb(45, 37, 74);
const STROKE: egui::Color32 = egui::Color32::from_rgb(52, 46, 72);
// Amber for "update available" hints, so they stand out from the
// violet primary actions.
const UPDATE: egui::Color32 = egui::Color32::from_rgb(255, 183, 77);
const DANGER: egui::Color32 = egui::Color32::from_rgb(255, 120, 120);

// Lucide icon font (assets/fonts/lucide.ttf, ISC): appended as a
// fallback to the proportional family, so these private-use
// codepoints can be embedded in any label/button text.
const LUCIDE: &[u8] = include_bytes!("../../assets/fonts/lucide.ttf");
const I_MSG: &str = "\u{e116}"; // message-circle
const I_DOWNLOAD: &str = "\u{e0b2}"; // download
const I_ROTATE: &str = "\u{e149}"; // rotate-cw
const I_PLAY: &str = "\u{e13c}"; // play
const I_TRASH: &str = "\u{e18e}"; // trash-2
const I_SLIDERS: &str = "\u{e29a}"; // sliders-horizontal
const I_FLASK: &str = "\u{e0d5}"; // flask-conical
const I_SHIELD: &str = "\u{e158}"; // shield
const I_GLOBE: &str = "\u{e0e8}"; // globe
const I_RADIO: &str = "\u{e142}"; // radio
const I_TERMINAL: &str = "\u{e181}"; // terminal
const I_SPARKLES: &str = "\u{e412}"; // sparkles
const I_CLOCK: &str = "\u{e087}"; // clock
const I_INFO: &str = "\u{e0f9}"; // info
const I_WARN: &str = "\u{e193}"; // triangle-alert
const I_ZAP: &str = "\u{e1b4}"; // zap

fn install_icon_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("lucide".to_owned(), egui::FontData::from_static(LUCIDE));
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push("lucide".to_owned());
    }
    ctx.set_fonts(fonts);
}

// Numeric dotted-version compare (Discord versions are dotted u64s
// like 2.0.101661). Unparseable input never compares as older, so a
// weird receipt just hides the update hint instead of nagging.
fn parse_version(v: &str) -> Option<Vec<u64>> {
    v.split('.').map(|p| p.parse::<u64>().ok()).collect()
}

fn version_lt(a: &str, b: &str) -> bool {
    let (Some(pa), Some(pb)) = (parse_version(a), parse_version(b)) else {
        return false;
    };
    for i in 0..pa.len().max(pb.len()) {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        if x != y {
            return x < y;
        }
    }
    false
}

fn apply_theme(ctx: &egui::Context) {
    install_icon_font(ctx);
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = BG;
    v.extreme_bg_color = LOG_BG;
    v.faint_bg_color = PANEL;
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    v.hyperlink_color = egui::Color32::from_rgb(167, 139, 255);
    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, STROKE);
    v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    v.widgets.inactive.bg_fill = PANEL;
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, STROKE);
    v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    v.widgets.hovered.bg_fill = egui::Color32::from_rgb(38, 33, 54);
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(109, 91, 208));
    v.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, TEXT);
    v.widgets.active.bg_fill = ACCENT;
    v.widgets.active.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    v.widgets.open.bg_fill = PANEL;
    v.widgets.open.bg_stroke = egui::Stroke::new(1.0, STROKE);
    v.widgets.open.fg_stroke = egui::Stroke::new(1.0, TEXT);
    v.window_rounding = 12.0.into();
    v.menu_rounding = 8.0.into();
    v.window_shadow = egui::epaint::Shadow { offset: egui::vec2(0.0, 6.0), blur: 24.0, spread: 0.0, color: egui::Color32::from_black_alpha(120) };
    v.popup_shadow = v.window_shadow;
    ctx.set_visuals(v);
    let mut style = (*ctx.style()).clone();
    style.spacing.scroll.bar_width = 8.0;
    style.spacing.scroll.floating = false;
    style.spacing.button_padding = egui::vec2(12.0, 7.0);
    ctx.set_style(style);
}

const HALO_PNG: &[u8] = include_bytes!("../../assets/brand/catcord-halo-256.png");

fn load_halo() -> Option<egui::ColorImage> {
    let img = image::load_from_memory(HALO_PNG).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [w as usize, h as usize],
        img.as_raw(),
    ))
}

fn window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(HALO_PNG).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData { width, height, rgba: img.into_raw() })
}

#[derive(Debug, Clone, Deserialize)]
struct InstallInfo {
    version: String,
    channel: String,
    experiments: bool,
    telemetry_blocked: bool,
    cef_removed: bool,
    #[allow(dead_code)]
    #[serde(default)]
    update_check: bool,
    #[serde(default)]
    perf_profile: bool,
    #[serde(default)]
    pref_plugins: Vec<String>,
    #[serde(default)]
    proxy: bool,
    #[serde(default)]
    proxy_transforms: Vec<String>,
    #[serde(default)]
    runtime_plugins: std::collections::BTreeMap<String, String>,
    exe: String,
    installed_at: u64,
}

enum Msg {
    Log(String),
    Progress(String),
    Done(bool),
    Versions(Vec<(String, String)>),
    VersionError(String),
    Plugins(Vec<PluginEntry>),
    PluginError(String),
    UpdateInfo(Option<String>),
    ProxyTransforms(Vec<(String, String)>),
    RuntimePlugins(Vec<RuntimePluginEntry>),
}

// One row of `catcord-patch --list-runtime-plugins --json`.
#[derive(Debug, Clone, Deserialize)]
struct RuntimePluginEntry {
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    description: String,
    #[serde(default, rename = "takesValue")]
    takes_value: bool,
}

// One row of `catcord-patch --list-plugins --json`.
#[derive(Debug, Clone, Deserialize)]
struct PluginEntry {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default, rename = "defaultEnabled")]
    default_enabled: bool,
    #[serde(default)]
    source: Option<String>,
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn default_install_dir() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".local/share/catcord-phoenix"))
}

// Controls (channel, Experiments, telemetry, keep-CEF, perf profile)
// matching an install receipt; defaults when nothing is installed.
fn controls_from_install(installed: &Option<InstallInfo>) -> (usize, bool, bool, bool, bool) {
    let mut channel_idx = 0;
    let (mut experiments, mut telemetry_blocked, mut cef, mut perf_profile) = (true, true, true, false);
    if let Some(info) = installed {
        if let Some(i) = CHANNELS.iter().position(|(_, c, _)| *c == info.channel) {
            channel_idx = i;
        }
        experiments = info.experiments;
        telemetry_blocked = info.telemetry_blocked;
        cef = !info.cef_removed;
        perf_profile = info.perf_profile;
    }
    (channel_idx, experiments, telemetry_blocked, cef, perf_profile)
}

fn load_installed() -> (Option<InstallInfo>, bool) {
    let Some(dir) = default_install_dir() else { return (None, false) };
    let receipt = dir.join(".catcord-install.json");
    if let Ok(text) = std::fs::read_to_string(&receipt) {
        if let Ok(info) = serde_json::from_str::<InstallInfo>(&text) {
            return (Some(info), false);
        }
    }
    // Older install without a receipt.
    if dir.join("bin/discord-phoenix").exists() {
        (None, true)
    } else {
        (None, false)
    }
}

// On Windows the patcher is embedded in the installer at build time
// (see build.rs), so users only download one .exe. Empty when the build
// had no patcher available.
#[cfg(windows)]
const EMBEDDED_PATCHER: &[u8] = include_bytes!(env!("CATCORD_PATCHER_BIN"));

// Writes the embedded patcher next to the installer's data and returns
// its path.
#[cfg(windows)]
fn embedded_patcher() -> Option<PathBuf> {
    if EMBEDDED_PATCHER.is_empty() {
        return None;
    }
    let data = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join("AppData/Local")))?;
    let dir = data.join("Cat-Cord");
    let path = dir.join("catcord-patch.exe");
    let current = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if current != EMBEDDED_PATCHER.len() as u64 {
        std::fs::create_dir_all(&dir).ok()?;
        std::fs::write(&path, EMBEDDED_PATCHER).ok()?;
    }
    Some(path)
}

fn find_patcher() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CATCORD_PATCHER") {
        let p = PathBuf::from(p);
        if p.exists() {
            return Some(p);
        }
    }
    // Windows: the patcher embedded in this installer, so one .exe is
    // enough. An explicit CATCORD_PATCHER or an installed patcher wins.
    #[cfg(windows)]
    if let Some(p) = embedded_patcher() {
        return Some(p);
    }
    // Copy kept up to date silently by the Discord launcher wrapper;
    // fresher than whatever the package manager installed.
    if let Some(home) = home_dir() {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        let p = data.join("catcord/tooling/catcord-patch");
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in ["catcord-patch.exe", "catcord-patch"] {
                let c = dir.join(name);
                if c.exists() {
                    return Some(c);
                }
            }
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&paths) {
            for name in ["catcord-patch.exe", "catcord-patch"] {
                let c = d.join(name);
                if c.exists() {
                    return Some(c);
                }
            }
        }
    }
    None
}

// fakeNitro is a preset over existing switches: the proxy (emoji and
// sticker links, embed stripping), native-tag rendering and the
// client-side premium unlock.
pub fn fake_nitro_enabled(
    proxy: bool,
    transforms: &[String],
    prefs: &[String],
) -> bool {
    proxy
        && transforms.iter().any(|t| t == "render-fake-emoji")
        && prefs.iter().any(|p| p == "eq-no-nitro-upsell")
}

pub fn apply_fake_nitro(
    on: bool,
    proxy: &mut bool,
    transforms: &mut Vec<String>,
    prefs: &mut Vec<String>,
) {
    let set = |list: &mut Vec<String>, id: &str, on: bool| {
        list.retain(|x| x != id);
        if on {
            list.push(id.to_string());
        }
    };
    if on {
        *proxy = true;
    }
    set(transforms, "render-fake-emoji", on);
    set(prefs, "eq-no-nitro-upsell", on);
}

fn build_args(channel: &str, experiments: bool, telemetry_blocked: bool, cef: bool, perf_profile: bool, pref_plugins: &[String], proxy: bool, proxy_transforms: &[String], runtime_plugins: &std::collections::BTreeMap<String, String>) -> Vec<String> {
    let mut args = vec!["--channel".to_string(), channel.to_string()];
    if !experiments {
        args.push("--no-experiments".to_string());
    }
    if !telemetry_blocked {
        args.push("--allow-telemetry".to_string());
    }
    if !cef {
        args.push("--no-cef".to_string());
    }
    if perf_profile {
        args.push("--perf-profile".to_string());
    }
    for id in pref_plugins {
        args.push("--enable-plugin".to_string());
        args.push(id.clone());
    }
    if proxy {
        args.push("--proxy".to_string());
        for id in proxy_transforms {
            args.push("--proxy-transform".to_string());
            args.push(id.clone());
        }
    }
    for (id, value) in runtime_plugins {
        args.push("--runtime-plugin".to_string());
        args.push(format!("{id}={value}"));
    }
    args
}

fn discord_running() -> bool {
    let Some(dir) = default_install_dir() else { return false };
    let dir_str = dir.to_string_lossy().into_owned();
    let Ok(entries) = std::fs::read_dir("/proc") else { return false };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<u32>() else { continue };
        if pid == std::process::id() {
            continue;
        }
        let base = format!("/proc/{pid}");
        if let Ok(cmd) = std::fs::read_to_string(format!("{base}/cmdline")) {
            let cmd = cmd.replace('\0', " ");
            if cmd.contains(&dir_str) {
                return true;
            }
        }
        if let Ok(cwd) = std::fs::read_link(format!("{base}/cwd")) {
            if cwd.to_string_lossy() == dir_str {
                return true;
            }
        }
    }
    false
}

fn fetch_versions(tx: Sender<Msg>) {
    let mut out = Vec::new();
    for (_, channel, _) in CHANNELS {
        let url = format!(
            "https://discord.com/api/updates/distributions/phoenix/manifests/latest?channel={channel}&platform=linux&arch=x64"
        );
        let version = Command::new("curl")
            .args(["-fsSL", "--max-time", "20", &url])
            .output()
            .ok()
            .and_then(|o| {
                if !o.status.success() {
                    return None;
                }
                let v: serde_json::Value = serde_json::from_slice(&o.stdout).ok()?;
                let arr = v["full"]["host_version"].as_array()?;
                let s = arr.iter().filter_map(|n| n.as_u64()).map(|n| n.to_string())
                    .collect::<Vec<_>>().join(".");
                if s.is_empty() { None } else { Some(s) }
            });
        match version {
            Some(v) => out.push((channel.to_string(), v)),
            None => {
                let _ = tx.send(Msg::VersionError("could not fetch latest versions (check connection)".to_string()));
                return;
            }
        }
    }
    let _ = tx.send(Msg::Versions(out));
}

// Asks the patcher whether a newer Cat-Cord release exists. A
// patcher too old to support --json just reports "no update".
fn fetch_update(tx: Sender<Msg>) {
    std::thread::spawn(move || {
        let Some(patcher) = find_patcher() else { let _ = tx.send(Msg::UpdateInfo(None)); return };
        let out = Command::new(&patcher)
            .args(["--check-update", "--json"])
            .output();
        let latest = out.ok()
            .filter(|o| o.status.success())
            .and_then(|o| serde_json::from_slice::<serde_json::Value>(&o.stdout).ok())
            .filter(|v| v["update"].as_bool() == Some(true))
            .and_then(|v| v["latest"].as_str().map(str::to_string));
        let _ = tx.send(Msg::UpdateInfo(latest));
    });
}

fn find_proxy() -> Option<PathBuf> {
    if let Some(home) = home_dir() {
        let data = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        let p = data.join("catcord/tooling/catcord-proxy");
        if p.exists() {
            return Some(p);
        }
    }
    for p in [PathBuf::from("/usr/lib/catcord/catcord-proxy"), PathBuf::from("/usr/bin/catcord-proxy")] {
        if p.exists() {
            return Some(p);
        }
    }
    None
}

// Asks the proxy which transforms it supports.
fn fetch_proxy_transforms(tx: Sender<Msg>) {
    std::thread::spawn(move || {
        let Some(proxy) = find_proxy() else { return };
        let out = Command::new(&proxy).arg("--list-transforms").output();
        let Ok(out) = out else { return };
        if !out.status.success() {
            return;
        }
        let Ok(list) = serde_json::from_slice::<Vec<serde_json::Value>>(&out.stdout) else { return };
        let list: Vec<(String, String)> = list
            .iter()
            .filter_map(|v| {
                Some((
                    v["id"].as_str()?.to_string(),
                    v["description"].as_str()?.to_string(),
                ))
            })
            .collect();
        let _ = tx.send(Msg::ProxyTransforms(list));
    });
}

// Asks the patcher for the runtime plugin list.
fn fetch_runtime_plugins(tx: Sender<Msg>) {
    std::thread::spawn(move || {
        let Some(patcher) = find_patcher() else { return };
        let out = Command::new(&patcher)
            .args(["--list-runtime-plugins", "--json"])
            .output();
        let Ok(out) = out else { return };
        if !out.status.success() {
            return;
        }
        let Ok(list) = serde_json::from_slice::<Vec<RuntimePluginEntry>>(&out.stdout) else { return };
        let _ = tx.send(Msg::RuntimePlugins(list));
    });
}

// Asks the patcher for the plugin list (built-in + installed hook
// plugins) so the installer can show a checkbox for each one.
fn fetch_plugins(tx: Sender<Msg>) {
    std::thread::spawn(move || {
        let Some(patcher) = find_patcher() else {
            let _ = tx.send(Msg::PluginError("catcord-patch binary not found".to_string()));
            return;
        };
        let out = Command::new(&patcher)
            .args(["--list-plugins", "--json"])
            .output();
        match out {
            Ok(o) if o.status.success() => match serde_json::from_slice::<Vec<PluginEntry>>(&o.stdout) {
                Ok(list) => { let _ = tx.send(Msg::Plugins(list)); }
                Err(e) => { let _ = tx.send(Msg::PluginError(format!("plugin list did not parse: {e}"))); }
            },
            Ok(o) => { let _ = tx.send(Msg::PluginError(format!("catcord-patch exited with {}", o.status))); }
            Err(e) => { let _ = tx.send(Msg::PluginError(format!("could not run catcord-patch: {e}"))); }
        }
    });
}

fn spawn_child(patcher: PathBuf, args: Vec<String>, tx: Sender<Msg>) {
    std::thread::spawn(move || {
        let child: Child = match Command::new(&patcher)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(Msg::Log(format!("could not start {}: {e}", patcher.display())));
                let _ = tx.send(Msg::Done(false));
                return;
            }
        };
        let mut child = child;
        let mut readers = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            let tx2 = tx.clone();
            readers.push(std::thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().flatten() {
                    let _ = tx2.send(Msg::Log(line));
                }
            }));
        }
        if let Some(mut stderr) = child.stderr.take() {
            let tx3 = tx.clone();
            readers.push(std::thread::spawn(move || {
                let mut buf = [0u8; 1024];
                let mut pending = String::new();
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            pending.push_str(&String::from_utf8_lossy(&buf[..n]));
                            while let Some(idx) = pending.find(['\n', '\r']) {
                                let line: String = pending.drain(..=idx).collect();
                                let line = line.trim().to_string();
                                if !line.is_empty() {
                                    let _ = tx3.send(Msg::Progress(line));
                                }
                            }
                        }
                    }
                }
                let line = pending.trim().to_string();
                if !line.is_empty() {
                    let _ = tx3.send(Msg::Progress(line));
                }
            }));
        }
        let success = child.wait().map(|s| s.success()).unwrap_or(false);
        for r in readers {
            let _ = r.join();
        }
        let _ = tx.send(Msg::Done(success));
    });
}

struct InstallerApp {
    channel_idx: usize,
    experiments: bool,
    telemetry_blocked: bool,
    cef: bool,
    perf_profile: bool,
    pref_plugins: Vec<String>,
    proxy: bool,
    plugins: Vec<PluginEntry>,
    plugin_error: Option<String>,
    update_available: Option<String>,
    self_update_running: bool,
    proxy_transforms: Vec<(String, String)>,
    selected_transforms: Vec<String>,
    runtime_plugins_available: Vec<RuntimePluginEntry>,
    fake_nitro: bool,
    runtime_selected: std::collections::BTreeMap<String, String>,
    log: Vec<String>,
    last_was_progress: bool,
    running: bool,
    versions: Vec<(String, String)>,
    version_error: Option<String>,
    installed: Option<InstallInfo>,
    installed_legacy: bool,
    icon_tex: Option<egui::TextureHandle>,
    rx: Receiver<Msg>,
    tx: Sender<Msg>,
}

impl InstallerApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        apply_theme(&cc.egui_ctx);
        let icon_tex = load_halo().map(|ci| {
            cc.egui_ctx.load_texture("catcord-halo", ci, egui::TextureOptions::default())
        });
        let (tx, rx) = channel();
        let (installed, installed_legacy) = load_installed();
        // Mirror the current install into the controls, so the
        // checkboxes show what is actually applied and an update
        // keeps the user's options unless they change them.
        let (channel_idx, experiments, telemetry_blocked, cef, perf_profile) = controls_from_install(&installed);
        let pref_plugins = installed.as_ref().map(|i| i.pref_plugins.clone()).unwrap_or_default();
        let proxy = installed.as_ref().map(|i| i.proxy).unwrap_or(false);
        let app = Self {
            channel_idx,
            experiments,
            telemetry_blocked,
            cef,
            perf_profile,
            pref_plugins,
            proxy,
            plugins: Vec::new(),
            plugin_error: None,
            update_available: None,
            self_update_running: false,
            proxy_transforms: Vec::new(),
            selected_transforms: installed.as_ref().map(|i| i.proxy_transforms.clone()).unwrap_or_default(),
            runtime_plugins_available: Vec::new(),
            fake_nitro: false,
            runtime_selected: installed.as_ref().map(|i| i.runtime_plugins.clone()).unwrap_or_default(),
            log: Vec::new(),
            last_was_progress: false,
            running: false,
            versions: Vec::new(),
            version_error: None,
            installed,
            installed_legacy,
            icon_tex,
            rx,
            tx,
        };
        let app = {
            let mut app = app;
            app.fake_nitro = fake_nitro_enabled(app.proxy, &app.selected_transforms, &app.pref_plugins);
            app
        };
        let tx_versions = app.tx.clone();
        std::thread::spawn(move || fetch_versions(tx_versions));
        fetch_plugins(app.tx.clone());
        fetch_update(app.tx.clone());
        fetch_proxy_transforms(app.tx.clone());
        fetch_runtime_plugins(app.tx.clone());
        app
    }

    fn push_log(&mut self, line: String) {
        self.log.push(line);
        if self.log.len() > 500 {
            self.log.remove(0);
        }
        self.last_was_progress = false;
    }

    fn push_progress(&mut self, line: String) {
        if self.last_was_progress {
            if let Some(last) = self.log.last_mut() {
                *last = line;
                return;
            }
        }
        self.log.push(line);
        self.last_was_progress = true;
    }

    fn start_install(&mut self) {
        let channel = CHANNELS[self.channel_idx].1.to_string();
        let args = build_args(&channel, self.experiments, self.telemetry_blocked, self.cef, self.perf_profile, &self.pref_plugins, self.proxy, &self.selected_transforms, &self.runtime_selected);
        self.start_patch(args, format!("Installing Phoenix ({channel})"));
    }

    // Update = reinstall the installed channel with the options from
    // the install receipt, so updating never silently changes them.
    fn start_update(&mut self) {
        let Some(info) = self.installed.clone() else { return };
        let args = build_args(&info.channel, info.experiments, info.telemetry_blocked, !info.cef_removed, info.perf_profile, &info.pref_plugins, info.proxy, &info.proxy_transforms, &info.runtime_plugins);
        self.start_patch(args, format!("Updating Phoenix ({})", info.channel));
    }

    fn start_patch(&mut self, args: Vec<String>, what: String) {
        let Some(patcher) = find_patcher() else {
            self.push_log("ERROR: catcord-patch binary not found.".to_string());
            self.push_log("Put catcord-patch in the same folder as this installer, or set CATCORD_PATCHER to its path.".to_string());
            return;
        };
        if discord_running() {
            self.push_log("ERROR: Cat-Cord (Discord) is currently running.".to_string());
            self.push_log("Close it first, then install/update.".to_string());
            return;
        }
        self.log.clear();
        self.last_was_progress = false;
        self.running = true;
        self.push_log(format!("{what} with catcord-patch {}...", patcher.display()));
        spawn_child(patcher, args, self.tx.clone());
    }

    // Newest version of the installed channel, when it is newer than
    // what is installed. Drives the "update available" hint/button.
    fn update_target(&self) -> Option<String> {
        let info = self.installed.as_ref()?;
        let latest = self.versions.iter().find(|(c, _)| c == &info.channel)?.1.clone();
        if version_lt(&info.version, &latest) {
            Some(latest)
        } else {
            None
        }
    }

    // Checks GitHub releases and offers an update button when newer.
    fn check_updates(&mut self) {
        self.push_log("Checking GitHub releases for a newer Cat-Cord...".to_string());
        fetch_update(self.tx.clone());
    }

    // Actually updates the Cat-Cord tooling (not just checks).
    fn start_self_update(&mut self) {
        let Some(patcher) = find_patcher() else {
            self.push_log("ERROR: catcord-patch binary not found.".to_string());
            return;
        };
        self.log.clear();
        self.last_was_progress = false;
        self.running = true;
        self.self_update_running = true;
        self.push_log("Updating Cat-Cord tooling from GitHub releases...".to_string());
        spawn_child(patcher, vec!["--self-update".to_string()], self.tx.clone());
    }

    fn start_uninstall(&mut self) {
        let Some(patcher) = find_patcher() else {
            self.push_log("ERROR: catcord-patch binary not found.".to_string());
            return;
        };
        self.log.clear();
        self.last_was_progress = false;
        self.running = true;
        self.push_log("Uninstalling Cat-Cord...".to_string());
        spawn_child(patcher, vec!["--uninstall".to_string()], self.tx.clone());
    }

    fn launch(&mut self) {
        let Some(dir) = default_install_dir() else { return };
        let exe_name = self.installed.as_ref().map(|i| i.exe.clone());
        let candidates: Vec<String> = match exe_name {
            Some(e) => vec![e],
            None => ["DiscordCanary", "DiscordDevelopment", "DiscordPTB", "Discord"]
                .iter().map(|s| s.to_string()).collect(),
        };
        for name in candidates {
            let exe = dir.join(&name);
            if exe.exists() {
                match Command::new(&exe).current_dir(&dir).spawn() {
                    Ok(_) => {
                        self.push_log(format!("Launched {}", exe.display()));
                        return;
                    }
                    Err(e) => {
                        self.push_log(format!("Could not launch {}: {e}", exe.display()));
                        return;
                    }
                }
            }
        }
        self.push_log("Discord executable not found in install folder.".to_string());
    }

    fn poll_msgs(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Log(line) => self.push_log(line),
                Msg::Progress(line) => self.push_progress(line),
                Msg::Versions(v) => {
                    self.versions = v;
                    self.version_error = None;
                }
                Msg::VersionError(e) => self.version_error = Some(e),
                Msg::Plugins(list) => {
                    self.plugin_error = None;
                    self.plugins = list;
                }
                Msg::PluginError(e) => self.plugin_error = Some(e),
                Msg::UpdateInfo(v) => self.update_available = v,
                Msg::ProxyTransforms(list) => self.proxy_transforms = list,
                Msg::RuntimePlugins(list) => self.runtime_plugins_available = list,
                Msg::Done(success) => {
                    self.running = false;
                    if self.self_update_running {
                        self.self_update_running = false;
                        if success {
                            self.update_available = None;
                            self.push_log("Cat-Cord updated. Restart the installer to use the new version.".to_string());
                        }
                    }
                    self.last_was_progress = false;
                    let (info, legacy) = load_installed();
                    self.installed = info;
                    self.installed_legacy = legacy;
                    self.push_log(if success { "Done ✅".to_string() } else { "Failed ❌ — see log above".to_string() });
                }
            }
        }
    }
}

fn section_heading(ui: &mut egui::Ui, icon: &str, text: &str) {
    ui.add_space(2.0);
    ui.label(egui::RichText::new(format!("{icon}  {text}")).size(15.5).strong().color(TEXT));
}

fn pill(ui: &mut egui::Ui, text: impl Into<String>, color: egui::Color32) {
    egui::Frame::none()
        .fill(color.gamma_multiply(0.16))
        .rounding(egui::Rounding::same(20.0))
        .inner_margin(egui::Margin { left: 9.0, right: 9.0, top: 3.0, bottom: 3.0 })
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text.into()).size(12.0).strong().color(color));
        });
}

fn meta(ui: &mut egui::Ui, icon: &str, text: &str) {
    ui.label(egui::RichText::new(format!("{icon} {text}")).size(12.5).color(TEXT_DIM));
}

impl eframe::App for InstallerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_msgs();
        if self.running {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        egui::TopBottomPanel::top("header")
            .frame(egui::Frame::none().inner_margin(egui::Margin {
                left: 20.0, right: 20.0, top: 16.0, bottom: 10.0,
            }))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if let Some(tex) = &self.icon_tex {
                        ui.add(egui::Image::new(egui::ImageSource::Texture(
                            egui::load::SizedTexture::from_handle(tex),
                        )).fit_to_exact_size(egui::vec2(46.0, 46.0)));
                        ui.add_space(4.0);
                    }
                    ui.vertical(|ui| {
                        ui.add_space(2.0);
                        ui.label(egui::RichText::new("Cat-Cord").size(26.0).strong().color(TEXT));
                        ui.label(
                            egui::RichText::new(format!("{I_MSG}  Patched Discord (Phoenix) installer"))
                                .size(12.5)
                                .color(TEXT_DIM),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        pill(ui, format!("v{}", env!("CARGO_PKG_VERSION")), ACCENT);
                        if self.running {
                            ui.spinner();
                            ui.label(egui::RichText::new("Working…").size(13.0).color(TEXT_DIM));
                        }
                    });
                });
            });
        let central_frame = egui::Frame::central_panel(&ctx.style())
            .inner_margin(egui::Margin::same(20.0));
        // Log lives in its own bottom panel: it is always visible and
        // resizable, instead of being clipped off the end of the page.
        egui::TopBottomPanel::bottom("log_panel")
            .resizable(true)
            .default_height(200.0)
            .min_height(110.0)
            .frame(egui::Frame::none().inner_margin(egui::Margin {
                left: 20.0, right: 20.0, top: 6.0, bottom: 12.0,
            }))
            .show(ctx, |ui| {
                section_heading(ui, I_TERMINAL, "Log");
                ui.add_space(4.0);
                egui::Frame::group(ui.style())
                    .fill(LOG_BG)
                    .rounding(10.0)
                    .inner_margin(12.0)
                    .stroke(egui::Stroke::new(1.0, STROKE))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::vertical()
                            .id_source("log")
                            .auto_shrink([false, false])
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                if self.log.is_empty() {
                                    ui.label(egui::RichText::new(format!("{I_TERMINAL} Install output will appear here."))
                                        .size(12.5).color(TEXT_DIM));
                                }
                                for line in &self.log {
                                    ui.label(egui::RichText::new(line).monospace().size(12.5).color(TEXT));
                                }
                            });
                    });
            });
        let update = self.update_target();
        egui::CentralPanel::default().frame(central_frame).show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .id_source("main")
                .auto_shrink([false, false])
                .show(ui, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
            // Current install status card.
            egui::Frame::group(ui.style())
                .fill(PANEL)
                .rounding(12.0)
                .inner_margin(16.0)
                .stroke(egui::Stroke::new(1.0, STROKE))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    match &self.installed {
                        Some(info) => {
                            let when = chrono::DateTime::from_timestamp(info.installed_at as i64, 0)
                                .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
                                .unwrap_or_default();
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(I_MSG).size(17.0).color(ACCENT));
                                ui.label(egui::RichText::new("Currently installed").size(15.0).strong().color(TEXT));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    pill(ui, format!("{} {}", info.channel, info.version), ACCENT);
                                });
                            });
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 14.0;
                                meta(ui, I_CLOCK, &when);
                                meta(ui, I_FLASK, if info.experiments { "Experiments on" } else { "Experiments off" });
                                meta(ui, I_SHIELD, if info.telemetry_blocked { "Telemetry blocked" } else { "Telemetry allowed" });
                                meta(ui, I_GLOBE, if info.cef_removed { "Browser engine removed" } else { "Browser engine kept" });
                            });
                            if let Some(latest) = &update {
                                ui.add_space(10.0);
                                egui::Frame::none()
                                    .fill(UPDATE.gamma_multiply(0.12))
                                    .rounding(8.0)
                                    .inner_margin(egui::Margin { left: 10.0, right: 10.0, top: 6.0, bottom: 6.0 })
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(egui::RichText::new(format!("{I_SPARKLES}  Update available: {latest}"))
                                            .size(13.0).strong().color(UPDATE));
                                    });
                            }
                        }
                        None if self.installed_legacy => {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(I_WARN).size(17.0).color(UPDATE));
                                ui.label(egui::RichText::new("Currently installed (older install, no details)").size(15.0).strong().color(TEXT));
                            });
                            ui.add_space(4.0);
                            ui.label(egui::RichText::new("Reinstall to record version and options here.")
                                .size(13.0).color(TEXT_DIM));
                        }
                        None => {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(I_DOWNLOAD).size(17.0).color(TEXT_DIM));
                                ui.label(egui::RichText::new("Not installed yet").size(15.0).strong().color(TEXT));
                            });
                            ui.add_space(4.0);
                            ui.label(egui::RichText::new("Choose a build below, then press Install.")
                                .size(13.0).color(TEXT_DIM));
                        }
                    }
                });
            ui.add_space(14.0);
            section_heading(ui, I_MSG, "1 · Choose a Discord build");
            if let Some(err) = &self.version_error {
                ui.colored_label(DANGER, format!("{I_WARN} {err}"));
            }
            for (i, (label, _channel, note)) in CHANNELS.iter().enumerate() {
                let selected = self.channel_idx == i;
                let version = self.versions.iter()
                    .find(|(c, _)| c == &CHANNELS[i].1)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_else(|| "…".to_string());
                let frame = egui::Frame::none()
                    .fill(if selected { ACCENT_SOFT } else { PANEL })
                    .rounding(10.0)
                    .inner_margin(egui::Margin { left: 12.0, right: 12.0, top: 8.0, bottom: 8.0 })
                    .stroke(egui::Stroke::new(1.0, if selected { ACCENT } else { STROKE }));
                let resp = frame
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(I_RADIO).size(15.0)
                                .color(if selected { ACCENT } else { TEXT_DIM }));
                            ui.label(egui::RichText::new(*label).size(14.5).strong().color(TEXT));
                            if !note.is_empty() {
                                ui.label(egui::RichText::new(format!("({note})")).size(12.0).color(TEXT_DIM));
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.label(egui::RichText::new(&version).size(13.0)
                                    .color(if selected { ACCENT } else { TEXT_DIM }));
                            });
                        });
                    })
                    .response
                    .interact(egui::Sense::click())
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                if resp.clicked() {
                    self.channel_idx = i;
                }
            }
            ui.add_space(12.0);
            section_heading(ui, I_SLIDERS, "2 · Options");
            ui.add(egui::Checkbox::new(&mut self.experiments,
                egui::RichText::new(format!("{I_FLASK} Unlock Experiments settings page")).size(14.0)));
            ui.add(egui::Checkbox::new(&mut self.telemetry_blocked,
                egui::RichText::new(format!("{I_SHIELD} Block telemetry strictly (overrides Discord settings)")).size(14.0)));
            ui.add(egui::Checkbox::new(&mut self.cef,
                egui::RichText::new(format!("{I_GLOBE} Keep embedded browser engine (Chromium)")).size(14.0)));
            ui.label(egui::RichText::new("Uncheck the browser engine to save ~366 MB — breaks payments/apps/captcha webviews.")
                .size(12.0).color(TEXT_DIM));
            ui.add(egui::Checkbox::new(&mut self.perf_profile,
                egui::RichText::new(format!("{I_ZAP} Reduce animations (performance profile)")).size(14.0)));
            ui.label(egui::RichText::new("Turns on reduced motion and disables GIF/emoji/sticker autoplay in Discord. Reversible in Discord's appearance settings.")
                .size(12.0).color(TEXT_DIM));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(format!("{I_SLIDERS} Plugins")).size(14.0).strong());
                if self.plugins.is_empty() && self.plugin_error.is_none() {
                    ui.spinner();
                    ui.label(egui::RichText::new("loading...").size(12.0).color(TEXT_DIM));
                } else if ui.add_enabled(!self.running,
                    egui::Button::new(egui::RichText::new("Refresh").size(12.0)).frame(false)).clicked() {
                    fetch_plugins(self.tx.clone());
                }
            });
            if let Some(e) = &self.plugin_error {
                ui.label(egui::RichText::new(format!("{I_INFO} {e}")).size(12.0).color(DANGER));
            }
            let mut changes: Vec<(String, bool)> = Vec::new();
            for p in &self.plugins {
                if p.kind.as_deref() != Some("prefs") { continue; }
                let mut on = self.pref_plugins.iter().any(|x| x == &p.id);
                let label = format!("{} {}", I_ZAP, p.name.clone().unwrap_or_else(|| p.id.clone()));
                let resp = ui.add(egui::Checkbox::new(&mut on, egui::RichText::new(label).size(13.5)));
                if let Some(desc) = &p.description {
                    resp.clone().on_hover_text(desc);
                }
                if resp.changed() {
                    changes.push((p.id.clone(), on));
                }
            }
            for (id, on) in changes {
                self.pref_plugins.retain(|x| x != &id);
                if on { self.pref_plugins.push(id); }
            }
            ui.label(egui::RichText::new("Pref plugins seed Discord's own settings, so they are reversible there. Hook plugins are listed under --list-plugins.")
                .size(12.0).color(TEXT_DIM));
            let mut fake = self.fake_nitro || fake_nitro_enabled(self.proxy, &self.selected_transforms, &self.pref_plugins);
            if ui.add(egui::Checkbox::new(&mut fake,
                egui::RichText::new(format!("{I_ZAP} fakeNitro (emoji/sticker links, fake rendering, premium unlock)")).size(14.0).strong())).changed() {
                apply_fake_nitro(fake, &mut self.proxy, &mut self.selected_transforms, &mut self.pref_plugins);
                self.fake_nitro = fake;
            }
            ui.label(egui::RichText::new("Preset: turns on the proxy, native-tag rendering and the client premium override.")
                .size(12.0).color(TEXT_DIM));
            ui.add(egui::Checkbox::new(&mut self.proxy,
                egui::RichText::new(format!("{I_SHIELD} Route Discord through Cat-Cord proxy (fakeNitro emoji links)")).size(14.0)));
            ui.label(egui::RichText::new("Local MITM proxy on 127.0.0.1: turns un-sendable emoji into links and unlocks client-side Nitro UI. Needs the catcord-proxy binary.")
                .size(12.0).color(TEXT_DIM));
            if self.proxy {
                if self.proxy_transforms.is_empty() {
                    ui.label(egui::RichText::new("No proxy transforms found (is catcord-proxy installed?).")
                        .size(12.0).color(TEXT_DIM));
                } else {
                    let mut changes: Vec<(String, bool)> = Vec::new();
                    for (id, description) in &self.proxy_transforms {
                        let mut on = self.selected_transforms.iter().any(|x| x == id);
                        let resp = ui.add(egui::Checkbox::new(&mut on, egui::RichText::new(id.as_str()).size(13.0)));
                        if resp.clone().on_hover_text(description).changed() {
                            changes.push((id.clone(), on));
                        }
                    }
                    for (id, on) in changes {
                        self.selected_transforms.retain(|x| x != &id);
                        if on { self.selected_transforms.push(id); }
                    }
                }
            }
            ui.add_space(8.0);
            ui.label(egui::RichText::new(format!("{I_SLIDERS} Runtime plugins")).size(14.0).strong());
            if self.runtime_plugins_available.is_empty() {
                ui.label(egui::RichText::new("No runtime plugins found (is catcord-patch up to date?).").size(12.0).color(TEXT_DIM));
            } else {
                for plugin in &self.runtime_plugins_available {
                    let mut on = self.runtime_selected.contains_key(&plugin.id);
                    let resp = ui.add(egui::Checkbox::new(&mut on, egui::RichText::new(plugin.label.as_str()).size(13.0)));
                    resp.clone().on_hover_text(&plugin.description);
                    if resp.changed() {
                        if on {
                            let value = if plugin.takes_value { String::new() } else { "1".to_string() };
                            self.runtime_selected.insert(plugin.id.clone(), value);
                        } else {
                            self.runtime_selected.remove(&plugin.id);
                        }
                    }
                    if on && plugin.takes_value {
                        if let Some(value) = self.runtime_selected.get_mut(&plugin.id) {
                            ui.add(egui::TextEdit::singleline(value).hint_text("value").desired_width(320.0));
                        }
                    }
                }
                ui.label(egui::RichText::new("Runtime plugins run inside Discord through the Cat-Cord runtime; values are written to runtime.env and read on launch.")
                    .size(12.0).color(TEXT_DIM));
            }
            ui.add_space(12.0);
            section_heading(ui, I_DOWNLOAD, "3 · Install");
            if let Some(v) = self.update_available.clone() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new(format!("{I_INFO} Cat-Cord v{v} is available")).size(13.0).color(UPDATE));
                    if ui.add_enabled(!self.running, egui::Button::new(
                        egui::RichText::new(format!("{I_ROTATE} Update Cat-Cord")).strong().size(13.0)
                            .color(egui::Color32::from_rgb(28, 22, 10)),
                    ).fill(UPDATE).rounding(8.0)).clicked() {
                        self.start_self_update();
                    }
                });
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                let ghost = |text: String, color: egui::Color32| {
                    egui::Button::new(egui::RichText::new(text).size(14.0).color(color))
                        .fill(PANEL)
                        .stroke(egui::Stroke::new(1.0, STROKE))
                        .rounding(10.0)
                        .min_size(egui::vec2(0.0, 42.0))
                };
                if let Some(latest) = &update {
                    let btn = egui::Button::new(
                        egui::RichText::new(format!("{I_DOWNLOAD} Update to {latest}")).strong().size(15.0)
                            .color(egui::Color32::from_rgb(28, 22, 10)),
                    )
                    .fill(UPDATE)
                    .rounding(10.0)
                    .min_size(egui::vec2(190.0, 42.0));
                    if ui.add_enabled(!self.running, btn).clicked() {
                        self.start_update();
                    }
                }
                let install_text = if self.running {
                    format!("{I_ROTATE} Installing…")
                } else if self.installed.is_some() || self.installed_legacy {
                    format!("{I_ROTATE} Reinstall")
                } else {
                    format!("{I_DOWNLOAD} Install")
                };
                let btn = egui::Button::new(
                    egui::RichText::new(install_text).strong().size(15.0).color(egui::Color32::WHITE),
                )
                .fill(ACCENT)
                .rounding(10.0)
                .min_size(egui::vec2(150.0, 42.0));
                if ui.add_enabled(!self.running, btn).clicked() {
                    self.start_install();
                }
                let has_install = self.installed.is_some() || self.installed_legacy;
                if ui.add_enabled(!self.running && has_install,
                    ghost(format!("{I_PLAY} Launch"), TEXT)).clicked() {
                    self.launch();
                }
                if ui.add_enabled(!self.running && has_install,
                    ghost(format!("{I_TRASH} Uninstall"), DANGER)).clicked() {
                    self.start_uninstall();
                }
                if ui.add_enabled(!self.running,
                    ghost(format!("{I_ROTATE} Check updates"), TEXT_DIM)).clicked() {
                    self.check_updates();
                }
            });
            ui.label(egui::RichText::new("Tip: close Discord before installing or updating. You can switch channels anytime — installing replaces the current install.")
                .size(12.0).color(TEXT_DIM));
            if self.running {
                ui.add_space(4.0);
                ui.add(egui::ProgressBar::new(0.0).animate(true));
            }
            ui.add_space(6.0);
            ui.label(egui::RichText::new(format!("{I_INFO} Discord is downloaded from discord.com and patched locally. Cat-Cord never redistributes Discord's files."))
                .size(12.0).color(TEXT_DIM));
                });
        });
    }
}

fn main() -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([620.0, 780.0])
        .with_title("Cat-Cord Installer");
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "Cat-Cord",
        options,
        Box::new(|cc| Ok(Box::new(InstallerApp::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_reflect_options() {
        let mut runtime = std::collections::BTreeMap::new();
        runtime.insert("voice-log".to_string(), "1".to_string());
        assert_eq!(build_args("canary", true, true, true, false, &[], false, &[], &runtime),
            vec!["--channel".to_string(), "canary".to_string(), "--runtime-plugin".to_string(), "voice-log=1".to_string()]);
        assert_eq!(build_args("canary", true, true, true, false, &[], false, &[], &Default::default()),
            vec!["--channel".to_string(), "canary".to_string()]);
        assert_eq!(build_args("canary", true, true, true, false, &[], true, &["silent-typing".to_string()], &Default::default()),
            vec!["--channel".to_string(), "canary".to_string(), "--proxy".to_string(),
                 "--proxy-transform".to_string(), "silent-typing".to_string()]);
        assert_eq!(build_args("stable", false, false, false, true, &["eq-advanced-permissions".to_string()], false, &[], &Default::default()),
            vec!["--channel".to_string(), "stable".to_string(),
                 "--no-experiments".to_string(), "--allow-telemetry".to_string(), "--no-cef".to_string(),
                 "--perf-profile".to_string(),
                 "--enable-plugin".to_string(), "eq-advanced-permissions".to_string()]);
    }

    #[test]
    fn fake_nitro_preset_sets_and_clears_switches() {
        let (mut proxy, mut transforms, mut prefs): (bool, Vec<String>, Vec<String>) =
            (false, vec![], vec![]);
        apply_fake_nitro(true, &mut proxy, &mut transforms, &mut prefs);
        assert!(proxy);
        assert!(fake_nitro_enabled(proxy, &transforms, &prefs));
        assert_eq!(transforms, vec!["render-fake-emoji".to_string()]);
        assert_eq!(prefs, vec!["eq-no-nitro-upsell".to_string()]);
        apply_fake_nitro(false, &mut proxy, &mut transforms, &mut prefs);
        assert!(!fake_nitro_enabled(proxy, &transforms, &prefs));
        assert!(transforms.is_empty() && prefs.is_empty());
    }

    #[test]
    fn version_comparison_is_numeric() {
        assert!(version_lt("2.0.101661", "2.0.101917"));
        assert!(!version_lt("2.0.101917", "2.0.101661"));
        assert!(!version_lt("2.0.101917", "2.0.101917"));
        // Numeric, not lexicographic: 9 < 101917.
        assert!(version_lt("2.0.9", "2.0.101917"));
        // Missing components count as 0.
        assert!(version_lt("2.0", "2.0.1"));
        assert!(!version_lt("2.0.1019170", "2.0.101917"));
        // Unparseable input never claims an update.
        assert!(!version_lt("local file", "2.0.101917"));
        assert!(!version_lt("2.0.101661", ""));
    }

    #[test]
    fn discord_running_check_does_not_panic_on_missing_dir() {
        // Just ensure the /proc scan itself is safe on this machine.
        let _ = discord_running();
    }
}
