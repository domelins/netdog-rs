//! 程序配置：数据目录、默认监控目标、JSON 配置读写（完全兼容 Python 版 %APPDATA%\NetDog\config.json）。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

pub const APP_NAME: &str = "NetDog";

pub const MODE_ALL_PHYSICAL: &str = "all_physical";
pub const MODE_AUTO: &str = "auto";

pub const TASKBAR_MODE_ALWAYS: &str = "always";
pub const TASKBAR_MODE_MINIMIZED: &str = "minimized";
pub const TASKBAR_MODE_OFF: &str = "off";

pub const ANCHOR_TASKBAR: &str = "taskbar";
pub const ANCHOR_TOP_RIGHT: &str = "top_right";
pub const ANCHOR_TOP_CENTER: &str = "top_center";

pub fn app_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    let path = base.join(APP_NAME);
    let _ = fs::create_dir_all(&path);
    path
}

pub fn db_path() -> PathBuf {
    app_dir().join("netdog.db")
}

pub fn config_path() -> PathBuf {
    app_dir().join("config.json")
}

pub fn log_path() -> PathBuf {
    app_dir().join("error.log")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub host: String,
    #[serde(default = "default_target_kind")]
    pub kind: String,
}

fn default_target_kind() -> String {
    "custom".to_string()
}

impl Target {
    pub fn new(name: impl Into<String>, host: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            host: host.into(),
            kind: kind.into(),
        }
    }
}

pub fn default_targets() -> Vec<Target> {
    vec![
        Target::new("默认网关", "auto", "gateway"),
        Target::new("阿里DNS", "223.5.5.5", "public"),
        Target::new("腾讯DNS", "119.29.29.29", "public"),
    ]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub targets: Vec<Target>,
    pub interval: f64,
    pub timeout_ms: u32,
    pub retention_days: u32,
    pub history_points: usize,
    pub minimize_to_tray: bool,
    pub start_minimized: bool,
    pub speed_enabled: bool,
    pub speed_interface: String,
    pub speed_unit: String,
    pub taskbar_speed: String,
    pub taskbar_anchor: String,
    pub taskbar_hide_fullscreen: bool,
    pub taskbar_pos: Option<[i32; 2]>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            targets: default_targets(),
            interval: 1.0,
            timeout_ms: 1000,
            retention_days: 30,
            history_points: 900,
            minimize_to_tray: true,
            start_minimized: false,
            speed_enabled: true,
            speed_interface: MODE_ALL_PHYSICAL.to_string(),
            speed_unit: "bytes".to_string(),
            taskbar_speed: TASKBAR_MODE_ALWAYS.to_string(),
            taskbar_anchor: ANCHOR_TASKBAR.to_string(),
            taskbar_hide_fullscreen: false,
            taskbar_pos: None,
        }
    }
}

impl Config {
    pub fn sanitize(&mut self) {
        self.targets.retain(|t| !t.host.trim().is_empty());
        for t in &mut self.targets {
            if t.name.trim().is_empty() {
                t.name = t.host.clone();
            }
            if t.kind.trim().is_empty() {
                t.kind = "custom".to_string();
            }
        }
        if self.targets.is_empty() {
            self.targets = default_targets();
        }
        self.interval = self.interval.clamp(0.2, 60.0);
        self.timeout_ms = self.timeout_ms.clamp(100, 10_000);
        self.retention_days = self.retention_days.clamp(1, 3650);
        self.history_points = self.history_points.clamp(60, 20_000);

        if self.speed_interface.trim().is_empty() {
            self.speed_interface = MODE_ALL_PHYSICAL.to_string();
        }
        let unit = self.speed_unit.trim().to_ascii_lowercase();
        self.speed_unit = if unit == "bits" {
            "bits".to_string()
        } else {
            "bytes".to_string()
        };
        let tb = self.taskbar_speed.trim().to_ascii_lowercase();
        self.taskbar_speed = match tb.as_str() {
            TASKBAR_MODE_ALWAYS | TASKBAR_MODE_MINIMIZED | TASKBAR_MODE_OFF => tb,
            _ => TASKBAR_MODE_ALWAYS.to_string(),
        };
        let anchor = self.taskbar_anchor.trim().to_ascii_lowercase();
        self.taskbar_anchor = match anchor.as_str() {
            ANCHOR_TASKBAR | ANCHOR_TOP_RIGHT | ANCHOR_TOP_CENTER => anchor,
            _ => ANCHOR_TASKBAR.to_string(),
        };
    }

    pub fn load() -> Self {
        Self::load_from(&config_path())
    }

    pub fn load_from(path: &PathBuf) -> Self {
        if !path.exists() {
            let cfg = Self::default();
            let _ = cfg.save_to(path);
            return cfg;
        }
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut cfg: Self = serde_json::from_str(&text).unwrap_or_default();
        cfg.sanitize();
        cfg
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&config_path())
    }

    pub fn save_to(&self, path: &PathBuf) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut copy = self.clone();
        copy.sanitize();
        let json = serde_json::to_string_pretty(&copy)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
        fs::write(path, json)
    }

    pub fn window_sec(&self) -> f64 {
        (self.interval * self.history_points as f64).max(60.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrip_and_clamp() {
        let dir = std::env::temp_dir().join(format!("netdog_cfg_test_{}", std::process::id()));
        let path = dir.join("config.json");
        let cfg = Config {
            targets: vec![Target::new("自定义", "1.1.1.1", "custom")],
            interval: 0.01,
            timeout_ms: 999_999,
            retention_days: 0,
            speed_unit: "bits".to_string(),
            taskbar_speed: TASKBAR_MODE_MINIMIZED.to_string(),
            taskbar_anchor: ANCHOR_TOP_RIGHT.to_string(),
            taskbar_hide_fullscreen: true,
            taskbar_pos: Some([1200, 1040]),
            ..Config::default()
        };
        cfg.save_to(&path).unwrap();
        let loaded = Config::load_from(&path);
        assert!((loaded.interval - 0.2).abs() < 1e-6);
        assert_eq!(loaded.timeout_ms, 10_000);
        assert_eq!(loaded.retention_days, 1);
        assert_eq!(loaded.targets[0].host, "1.1.1.1");
        assert_eq!(loaded.speed_unit, "bits");
        assert_eq!(loaded.taskbar_speed, TASKBAR_MODE_MINIMIZED);
        assert_eq!(loaded.taskbar_anchor, ANCHOR_TOP_RIGHT);
        assert!(loaded.taskbar_hide_fullscreen);
        assert_eq!(loaded.taskbar_pos, Some([1200, 1040]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_json_loads_with_defaults() {
        let dir = std::env::temp_dir().join(format!("netdog_legacy_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("config.json");
        fs::write(
            &path,
            r#"{"targets":[{"name":"阿里DNS","host":"223.5.5.5","kind":"public"}],"interval":1.0,"speed_unit":"bad","taskbar_speed":"bad"}"#,
        )
        .unwrap();
        let loaded = Config::load_from(&path);
        assert!(loaded.speed_enabled);
        assert_eq!(loaded.speed_interface, MODE_ALL_PHYSICAL);
        assert_eq!(loaded.speed_unit, "bytes");
        assert_eq!(loaded.taskbar_speed, TASKBAR_MODE_ALWAYS);
        assert_eq!(loaded.taskbar_anchor, ANCHOR_TASKBAR);
        assert!(!loaded.taskbar_hide_fullscreen);
        let _ = fs::remove_dir_all(&dir);
    }
}
