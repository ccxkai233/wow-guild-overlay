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
    pub passthrough_opacity: f32,
    pub window_x: Option<i32>,
    pub window_y: Option<i32>,
    pub window_width: u32,
    pub window_height: u32,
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
            passthrough_opacity: 0.72,
            window_x: None,
            window_y: None,
            window_width: 440,
            window_height: 640,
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
        if self.hotkey_toggle.trim().is_empty() {
            self.hotkey_toggle = "Alt+1".to_string();
        }
        if self.hotkey_screenshot.trim().is_empty() {
            self.hotkey_screenshot = "Alt+2".to_string();
        }
        if self.hotkey_click_through.trim().is_empty() {
            self.hotkey_click_through = "Alt+3".to_string();
        }
        self.passthrough_opacity = self.passthrough_opacity.clamp(0.35, 0.95);
        self.window_width = self.window_width.clamp(340, 1200);
        self.window_height = self.window_height.clamp(420, 1200);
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
