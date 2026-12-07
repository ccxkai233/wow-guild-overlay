use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub server_url: String,
    pub passcode: String,
    pub identity: String,
    pub scope: String,
    pub hotkey_toggle: String,
    pub hotkey_screenshot: String,
    pub hotkey_click_through: String,
    pub hotkey_tab_notes: String,
    pub hotkey_tab_auction: String,
    pub hotkey_tab_coords: String,
    pub hotkey_tab_raids: String,
    pub hotkey_tab_roster: String,
    pub hotkey_toggle_wide: String,
    pub passthrough_opacity: f32,
    pub window_x: Option<i32>,
    pub window_y: Option<i32>,
    pub window_width: u32,
    pub window_height: u32,
    pub wide_mode: bool,
    pub wide_width: u32,
    pub wide_height: u32,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            server_url: "https://wow.gitdo.net:8443".to_string(),
            passcode: String::new(),
            identity: String::new(),
            scope: "personal".to_string(),
            hotkey_toggle: "Alt+1".to_string(),
            hotkey_screenshot: "Alt+2".to_string(),
            hotkey_click_through: "Alt+3".to_string(),
            hotkey_tab_notes: "Alt+4".to_string(),
            hotkey_tab_auction: "Alt+5".to_string(),
            hotkey_tab_coords: "Alt+6".to_string(),
            hotkey_tab_raids: "Alt+7".to_string(),
            hotkey_tab_roster: "Alt+8".to_string(),
            hotkey_toggle_wide: "Alt+0".to_string(),
            passthrough_opacity: 0.72,
            window_x: None,
            window_y: None,
            window_width: 440,
            window_height: 640,
            wide_mode: false,
            wide_width: 880,
            wide_height: 680,
        }
    }
}

impl OverlayConfig {
    pub fn sanitized(mut self) -> Self {
        let trimmed = self.server_url.trim().trim_end_matches('/').to_string();
        self.server_url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed
        } else if trimmed.is_empty() {
            "https://wow.gitdo.net:8443".to_string()
        } else {
            format!("https://{trimmed}")
        };
        self.passcode = self.passcode.trim().to_string();
        self.identity = self.identity.trim().to_string();
        self.scope = if self.scope == "guild" {
            "guild".to_string()
        } else {
            "personal".to_string()
        };
        self.hotkey_toggle = self.hotkey_toggle.trim().to_string();
        if self.hotkey_toggle.is_empty() {
            self.hotkey_toggle = "Alt+1".to_string();
        }
        self.hotkey_screenshot = self.hotkey_screenshot.trim().to_string();
        self.hotkey_click_through = self.hotkey_click_through.trim().to_string();
        self.hotkey_tab_notes = self.hotkey_tab_notes.trim().to_string();
        self.hotkey_tab_auction = self.hotkey_tab_auction.trim().to_string();
        self.hotkey_tab_coords = self.hotkey_tab_coords.trim().to_string();
        self.hotkey_tab_raids = self.hotkey_tab_raids.trim().to_string();
        self.hotkey_tab_roster = self.hotkey_tab_roster.trim().to_string();
        self.hotkey_toggle_wide = self.hotkey_toggle_wide.trim().to_string();
        self.passthrough_opacity = self.passthrough_opacity.clamp(0.35, 0.95);
        self.window_width = self.window_width.clamp(340, 1200);
        self.window_height = self.window_height.clamp(420, 1200);
        self.wide_width = self.wide_width.clamp(680, 1600);
        self.wide_height = self.wide_height.clamp(480, 1200);
        self
    }

    pub fn build_overlay_url(&self) -> Result<Url, String> {
        let mut parsed =
            Url::parse(&self.server_url).map_err(|e| format!("服务器地址格式无效: {e}"))?;
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.clear();
            pairs.append_pair("mode", "overlay");
            if !self.passcode.is_empty() {
                pairs.append_pair("passcode", &self.passcode);
            }
            if !self.identity.is_empty() {
                pairs.append_pair("identity", &self.identity);
            }
            pairs.append_pair("scope", &self.scope);
            if self.wide_mode {
                pairs.append_pair("wide", "1");
            }
        }
        Ok(parsed)
    }
}

/// 绿色便携优先：优先在 exe 同目录保存 `wow-guild-overlay.json`，不可写时回落到用户配置目录
pub fn resolve_config_path(fallback_dir: Option<PathBuf>) -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let portable = dir.join("wow-guild-overlay.json");
            if portable.exists() {
                if fs::OpenOptions::new().write(true).open(&portable).is_ok() {
                    return portable;
                }
            } else {
                let probe = dir.join(".wow_overlay_write_test");
                if fs::write(&probe, b"").is_ok() {
                    let _ = fs::remove_file(&probe);
                    return portable;
                }
            }
        }
    }
    let dir = fallback_dir.unwrap_or_else(|| PathBuf::from("."));
    let _ = fs::create_dir_all(&dir);
    dir.join("wow-guild-overlay.json")
}

pub fn load_config(path: &Path) -> OverlayConfig {
    let mut cfg = fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<OverlayConfig>(&s).ok())
        .map(OverlayConfig::sanitized)
        .unwrap_or_default();

    let mut migrated = false;
    if cfg.server_url == "https://wow.gitdo.net" {
        cfg.server_url = "https://wow.gitdo.net:8443".to_string();
        migrated = true;
    }
    if cfg.hotkey_toggle == "Alt+Q"
        && cfg.hotkey_screenshot == "Alt+A"
        && cfg.hotkey_click_through == "Alt+T"
    {
        cfg.hotkey_toggle = "Alt+1".to_string();
        cfg.hotkey_screenshot = "Alt+2".to_string();
        cfg.hotkey_click_through = "Alt+3".to_string();
        migrated = true;
    }
    if migrated && path.exists() {
        let _ = save_config(path, &cfg);
    }
    cfg
}

pub fn save_config(path: &Path, cfg: &OverlayConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let text = serde_json::to_string_pretty(cfg).map_err(|e| format!("序列化配置失败: {e}"))?;
    fs::write(path, text).map_err(|e| format!("写入配置失败: {e}"))
}
