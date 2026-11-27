//! 设置弹窗状态与渲染：双标签页（探测与目标 / 网速与悬浮条）。

use gpui_kit::component::input::InputState;
use gpui_kit::*;

use crate::config::{Config, Target, MODE_ALL_PHYSICAL, MODE_AUTO};
use crate::speed;

pub struct SettingsDraft {
    pub tab: usize,
    pub interval_input: Entity<InputState>,
    pub timeout_input: Entity<InputState>,
    pub retention_input: Entity<InputState>,
    pub watch_gateway: bool,
    pub custom_targets: Vec<Target>,
    pub new_target_input: Entity<InputState>,

    pub speed_enabled: bool,
    pub speed_interface: String,
    pub iface_choices: Vec<(String, String)>,
    pub speed_unit: String,

    pub taskbar_speed: String,
    pub taskbar_anchor: String,
    pub taskbar_hide_fullscreen: bool,
    pub reset_pos_requested: bool,

    pub minimize_to_tray: bool,
    pub start_minimized: bool,
    pub error_msg: Option<String>,
}

impl SettingsDraft {
    pub fn from_config(cfg: &Config, window: &mut Window, cx: &mut App) -> Self {
        let interval_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(format!("{}", cfg.interval))
                .placeholder("1.0")
        });
        let timeout_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(format!("{}", cfg.timeout_ms))
                .placeholder("1000")
        });
        let retention_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(format!("{}", cfg.retention_days))
                .placeholder("30")
        });
        let new_target_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("名称=主机 或直接填 IP/域名，例如 百度=www.baidu.com")
        });

        let watch_gateway = cfg.targets.iter().any(|t| t.kind == "gateway");
        let custom_targets = cfg
            .targets
            .iter()
            .filter(|t| t.kind != "gateway")
            .cloned()
            .collect();

        let mut iface_choices = vec![
            ("全部物理网卡（推荐）".to_string(), MODE_ALL_PHYSICAL.to_string()),
            ("自动（默认路由网卡）".to_string(), MODE_AUTO.to_string()),
        ];
        for iface in speed::list_interfaces() {
            if iface_choices.iter().any(|(_, v)| v == &iface.alias) {
                continue;
            }
            let kind = if iface.is_hardware { "物理" } else { "虚拟" };
            let st = if iface.is_up { "" } else { "·未连接" };
            let label = format!("{} [{kind}{st}]", iface.alias);
            iface_choices.push((label, iface.alias));
        }
        if !iface_choices.iter().any(|(_, v)| v == &cfg.speed_interface) {
            iface_choices.push((
                format!("{}（离线）", cfg.speed_interface),
                cfg.speed_interface.clone(),
            ));
        }

        Self {
            tab: 0,
            interval_input,
            timeout_input,
            retention_input,
            watch_gateway,
            custom_targets,
            new_target_input,
            speed_enabled: cfg.speed_enabled,
            speed_interface: cfg.speed_interface.clone(),
            iface_choices,
            speed_unit: cfg.speed_unit.clone(),
            taskbar_speed: cfg.taskbar_speed.clone(),
            taskbar_anchor: cfg.taskbar_anchor.clone(),
            taskbar_hide_fullscreen: cfg.taskbar_hide_fullscreen,
            reset_pos_requested: false,
            minimize_to_tray: cfg.minimize_to_tray,
            start_minimized: cfg.start_minimized,
            error_msg: None,
        }
    }

    pub fn add_target_from_input(&mut self, window: &mut Window, cx: &mut App) {
        let raw = self.new_target_input.read(cx).value().trim().to_string();
        if raw.is_empty() {
            return;
        }
        let (name, host) = if let Some((n, h)) = raw.split_once('=') {
            (n.trim().to_string(), h.trim().to_string())
        } else if let Some((n, h)) = raw.split_once('|') {
            (n.trim().to_string(), h.trim().to_string())
        } else {
            (raw.clone(), raw)
        };
        if host.is_empty() {
            return;
        }
        let disp = if name.is_empty() { host.clone() } else { name };
        self.custom_targets.push(Target::new(disp, host, "custom"));
        self.new_target_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.error_msg = None;
    }

    pub fn build_config(&mut self, base: &Config, cx: &App) -> Result<Config, String> {
        let mut targets = Vec::new();
        if self.watch_gateway {
            targets.push(Target::new("默认网关", "auto", "gateway"));
        }
        targets.extend(self.custom_targets.iter().cloned());
        if targets.is_empty() {
            return Err("至少需要保留一个监控目标。".to_string());
        }

        let interval = self
            .interval_input
            .read(cx)
            .value()
            .trim()
            .parse::<f64>()
            .unwrap_or(base.interval);
        let timeout_ms = self
            .timeout_input
            .read(cx)
            .value()
            .trim()
            .parse::<u32>()
            .unwrap_or(base.timeout_ms);
        let retention_days = self
            .retention_input
            .read(cx)
            .value()
            .trim()
            .parse::<u32>()
            .unwrap_or(base.retention_days);

        let mut cfg = base.clone();
        cfg.targets = targets;
        cfg.interval = interval;
        cfg.timeout_ms = timeout_ms;
        cfg.retention_days = retention_days;
        cfg.speed_enabled = self.speed_enabled;
        cfg.speed_interface = self.speed_interface.clone();
        cfg.speed_unit = self.speed_unit.clone();
        cfg.taskbar_speed = self.taskbar_speed.clone();
        if self.taskbar_anchor != base.taskbar_anchor || self.reset_pos_requested {
            cfg.taskbar_anchor = self.taskbar_anchor.clone();
            cfg.taskbar_pos = None;
        }
        cfg.taskbar_hide_fullscreen = self.taskbar_hide_fullscreen;
        cfg.minimize_to_tray = self.minimize_to_tray;
        cfg.start_minimized = self.start_minimized;
        cfg.sanitize();
        Ok(cfg)
    }
}

