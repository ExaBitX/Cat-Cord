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
const BG: egui::Color32 = egui::Color32::from_rgb(20, 17, 29);
const PANEL: egui::Color32 = egui::Color32::from_rgb(30, 25, 48);
const LOG_BG: egui::Color32 = egui::Color32::from_rgb(13, 11, 20);
const TEXT: egui::Color32 = egui::Color32::from_rgb(236, 233, 247);
const TEXT_DIM: egui::Color32 = egui::Color32::from_rgb(179, 174, 212);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(124, 92, 255);
const STROKE: egui::Color32 = egui::Color32::from_rgb(58, 51, 82);

fn apply_theme(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = BG;
    v.extreme_bg_color = LOG_BG;
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    v.hyperlink_color = egui::Color32::from_rgb(167, 139, 255);
    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    v.widgets.inactive.bg_fill = PANEL;
    v.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, STROKE);
    v.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, TEXT);
    v.widgets.hovered.bg_fill = egui::Color32::from_rgb(42, 35, 66);
    v.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgb(109, 91, 208));
    v.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, TEXT);
    v.widgets.active.bg_fill = ACCENT;
    v.widgets.active.fg_stroke = egui::Stroke::new(1.0, egui::Color32::WHITE);
    v.widgets.open.bg_fill = PANEL;
    v.widgets.open.bg_stroke = egui::Stroke::new(1.0, STROKE);
    v.widgets.open.fg_stroke = egui::Stroke::new(1.0, TEXT);
    ctx.set_visuals(v);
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
    #[allow(dead_code)]
    experiments: bool,
    telemetry_blocked: bool,
    cef_removed: bool,
    #[allow(dead_code)]
    #[serde(default)]
    update_check: bool,
    exe: String,
    installed_at: u64,
}

enum Msg {
    Log(String),
    Progress(String),
    Done(bool),
    Versions(Vec<(String, String)>),
    VersionError(String),
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn default_install_dir() -> Option<PathBuf> {
    home_dir().map(|h| h.join(".local/share/catcord-phoenix"))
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

fn find_patcher() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CATCORD_PATCHER") {
        let p = PathBuf::from(p);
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

fn build_args(channel: &str, experiments: bool, telemetry_blocked: bool, cef: bool) -> Vec<String> {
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
        let app = Self {
            channel_idx: 0,
            experiments: true,
            telemetry_blocked: true,
            cef: true,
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
        let tx_versions = app.tx.clone();
        std::thread::spawn(move || fetch_versions(tx_versions));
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
        let Some(patcher) = find_patcher() else {
            self.push_log("ERROR: catcord-patch binary not found.".to_string());
            self.push_log("Put catcord-patch in the same folder as this installer, or set CATCORD_PATCHER to its path.".to_string());
            return;
        };
        if discord_running() {
            self.push_log("ERROR: Cat-Cord (Discord) is currently running.".to_string());
            self.push_log("Close it first, then install/reinstall.".to_string());
            return;
        }
        let channel = CHANNELS[self.channel_idx].1.to_string();
        let args = build_args(&channel, self.experiments, self.telemetry_blocked, self.cef);
        self.log.clear();
        self.last_was_progress = false;
        self.running = true;
        self.push_log(format!("Installing Phoenix ({channel}) with catcord-patch {}...", patcher.display()));
        spawn_child(patcher, args, self.tx.clone());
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
                Msg::Done(success) => {
                    self.running = false;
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

fn section_heading(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(16.0).strong().color(TEXT));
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
                        )).fit_to_exact_size(egui::vec2(44.0, 44.0)));
                    }
                    ui.vertical(|ui| {
                        ui.label(egui::RichText::new("Cat-Cord").size(25.0).strong().color(TEXT));
                        ui.label(
                            egui::RichText::new("Install or reinstall the patched Discord (Phoenix).")
                                .size(13.0)
                                .color(TEXT_DIM),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.running {
                            ui.spinner();
                            ui.label(egui::RichText::new("Working…").size(13.0).color(TEXT_DIM));
                        }
                    });
                });
            });
        let central_frame = egui::Frame::central_panel(&ctx.style())
            .inner_margin(egui::Margin::same(20.0));
        egui::CentralPanel::default().frame(central_frame).show(ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
            // Current install status card.
            egui::Frame::group(ui.style())
                .fill(PANEL)
                .rounding(10.0)
                .inner_margin(14.0)
                .stroke(egui::Stroke::new(1.0, STROKE))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    match &self.installed {
                        Some(info) => {
                            let when = chrono::DateTime::from_timestamp(info.installed_at as i64, 0)
                                .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
                                .unwrap_or_default();
                            ui.label(egui::RichText::new("Currently installed").size(15.0).strong().color(TEXT));
                            ui.label(egui::RichText::new(format!(
                                "{} {} · installed {} · Experiments {} · Telemetry {} · Browser engine {}",
                                info.channel, info.version, when,
                                if info.experiments { "on" } else { "off" },
                                if info.telemetry_blocked { "blocked" } else { "allowed" },
                                if info.cef_removed { "removed" } else { "kept" },
                            )).size(13.5).color(TEXT_DIM));
                        }
                        None if self.installed_legacy => {
                            ui.label(egui::RichText::new("Currently installed (older install, no details)").size(15.0).strong().color(TEXT));
                            ui.label(egui::RichText::new("Reinstall to record version and options here.")
                                .size(13.5).color(TEXT_DIM));
                        }
                        None => {
                            ui.label(egui::RichText::new("Not installed yet").size(15.0).strong().color(TEXT));
                            ui.label(egui::RichText::new("Choose a build below, then press Install.")
                                .size(13.5).color(TEXT_DIM));
                        }
                    }
                });
            ui.add_space(14.0);
            section_heading(ui, "1 · Choose a Discord build");
            if let Some(err) = &self.version_error {
                ui.colored_label(egui::Color32::from_rgb(255, 120, 120), err.clone());
            }
            for (i, (label, _channel, note)) in CHANNELS.iter().enumerate() {
                let version = self.versions.iter()
                    .find(|(c, _)| c == &CHANNELS[i].1)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_else(|| "…".to_string());
                let text = if note.is_empty() {
                    format!("{label} — {version}")
                } else {
                    format!("{label} — {version} ({note})")
                };
                if ui.selectable_label(self.channel_idx == i, egui::RichText::new(text).size(15.0)).clicked() {
                    self.channel_idx = i;
                }
            }
            ui.add_space(10.0);
            section_heading(ui, "2 · Options");
            ui.add(egui::Checkbox::new(&mut self.experiments,
                egui::RichText::new("Unlock Experiments settings page").size(14.0)));
            ui.add(egui::Checkbox::new(&mut self.telemetry_blocked,
                egui::RichText::new("Block telemetry strictly (overrides Discord settings)").size(14.0)));
            ui.add(egui::Checkbox::new(&mut self.cef,
                egui::RichText::new("Keep embedded browser engine (Chromium)").size(14.0)));
            ui.label(egui::RichText::new("Uncheck the browser engine to save ~366 MB — breaks payments/apps/captcha webviews.")
                .size(12.0).color(TEXT_DIM));
            ui.add_space(10.0);
            section_heading(ui, "3 · Install");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(10.0, 8.0);
                let install_text = if self.running {
                    "Installing…"
                } else if self.installed.is_some() || self.installed_legacy {
                    "Reinstall"
                } else {
                    "Install"
                };
                let btn = egui::Button::new(
                    egui::RichText::new(install_text).strong().size(16.0).color(egui::Color32::WHITE),
                )
                .fill(ACCENT)
                .rounding(10.0)
                .min_size(egui::vec2(200.0, 46.0));
                if ui.add_enabled(!self.running, btn).clicked() {
                    self.start_install();
                }
                let has_install = self.installed.is_some() || self.installed_legacy;
                if ui.add_enabled(!self.running && has_install,
                    egui::Button::new(egui::RichText::new("Launch Cat-Cord").size(14.0)).min_size(egui::vec2(140.0, 46.0))).clicked() {
                    self.launch();
                }
                if ui.add_enabled(!self.running && has_install,
                    egui::Button::new(egui::RichText::new("Uninstall").size(14.0)).min_size(egui::vec2(110.0, 46.0))).clicked() {
                    self.start_uninstall();
                }
            });
            ui.label(egui::RichText::new("Tip: close Discord before reinstalling. You can switch channels anytime — reinstalling replaces the current install.")
                .size(12.0).color(TEXT_DIM));
            if self.running {
                ui.add_space(4.0);
                ui.add(egui::ProgressBar::new(0.0).animate(true));
            }
            ui.add_space(10.0);
            section_heading(ui, "Log");
            egui::Frame::group(ui.style())
                .fill(LOG_BG)
                .rounding(10.0)
                .inner_margin(12.0)
                .stroke(egui::Stroke::new(1.0, STROKE))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    egui::ScrollArea::vertical()
                        .id_source("log")
                        .max_height(210.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            if self.log.is_empty() {
                                ui.label(egui::RichText::new("Install output will appear here.")
                                    .size(12.5).color(TEXT_DIM));
                            }
                            for line in &self.log {
                                ui.label(egui::RichText::new(line).monospace().size(12.5).color(TEXT));
                            }
                        });
                });
            ui.add_space(6.0);
            ui.label(egui::RichText::new("Discord is downloaded from discord.com and patched locally. Cat-Cord never redistributes Discord's files.")
                .size(12.0).color(TEXT_DIM));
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
        assert_eq!(build_args("canary", true, true, true),
            vec!["--channel".to_string(), "canary".to_string()]);
        assert_eq!(build_args("stable", false, false, false),
            vec!["--channel".to_string(), "stable".to_string(),
                 "--no-experiments".to_string(), "--allow-telemetry".to_string(), "--no-cef".to_string()]);
    }

    #[test]
    fn discord_running_check_does_not_panic_on_missing_dir() {
        // Just ensure the /proc scan itself is safe on this machine.
        let _ = discord_running();
    }
}
