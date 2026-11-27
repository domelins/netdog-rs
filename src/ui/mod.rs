//! GPUI 主窗口：统一仪表盘布局、双实时曲线、应用流量（ETW）、丢包记录、网卡与流量、24h 统计与设置弹窗。

pub mod charts;
pub mod settings;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::app_traffic::{relaunch_as_admin, EtwStatus};
use crate::config::{
    app_dir, Config, ANCHOR_TASKBAR, ANCHOR_TOP_CENTER, ANCHOR_TOP_RIGHT, TASKBAR_MODE_ALWAYS,
    TASKBAR_MODE_MINIMIZED, TASKBAR_MODE_OFF,
};
use crate::format::{
    fmt_bytes, fmt_clock, fmt_duration, fmt_link_speed, fmt_speed, short_iface_label,
};
use crate::monitor::{Monitor, MonitorSnapshot, NetStatus};
use crate::storage::{LossEventRow, Storage, TargetSummaryRow, TrafficSummary};
use crate::taskbar::{FloatingAction, FloatingBarHandle, FloatingState};
use crate::tray::{TrayAction, TrayHandle};
use crate::ui::charts::{
    render_latency_chart, render_loss_bars, render_speed_chart, LatencySeries, TARGET_COLORS_HEX,
};
use crate::ui::settings::SettingsDraft;

const BG: u32 = 0xf1f5f9;
const SURFACE: u32 = 0xffffff;
const BORDER: u32 = 0xe2e8f0;
const TEXT: u32 = 0x0f172a;
const MUTED: u32 = 0x64748b;
const SUBTLE: u32 = 0x94a3b8;
const ACCENT: u32 = 0x2563eb;
const RX_FG: u32 = 0x0284c7;
const TX_FG: u32 = 0x059669;
const LOSS_RED: u32 = 0xef4444;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppSortCol {
    TotalBps,
    Name,
    Conns,
    RxBps,
    TxBps,
    SessionRx,
    SessionTx,
    Usage24h,
}

pub struct NetDogView {
    config: Config,
    storage: Storage,
    monitor: Monitor,
    tray: TrayHandle,
    floating: FloatingBarHandle,
    tray_rx: Receiver<TrayAction>,
    float_rx: Receiver<FloatingAction>,

    snap: MonitorSnapshot,
    active_tab: usize,
    hidden_to_tray: bool,

    visible_targets: HashSet<String>,
    show_rx: bool,
    show_tx: bool,
    latency_hover: Option<f32>,
    speed_hover: Option<f32>,

    // 应用流量页状态
    app_filter_input: Entity<InputState>,
    app_only_active: bool,
    app_ignore_loopback: bool,
    app_sort_col: AppSortCol,
    app_sort_desc: bool,
    selected_app: Option<String>,
    app_24h_cache: HashMap<String, TrafficSummary>,
    last_app_24h: Option<Instant>,

    // 丢包记录与 24h 统计缓存
    loss_events: Vec<LossEventRow>,
    last_event_count: u64,
    traffic_24h: TrafficSummary,
    last_traffic_24h: Option<Instant>,
    hourly_buckets: Vec<(i64, i64, i64)>,
    target_24h: Vec<TargetSummaryRow>,
    last_stats_refresh: Option<Instant>,

    // 设置弹窗
    settings_draft: Option<SettingsDraft>,
}

impl NetDogView {
    pub fn new(
        config: Config,
        storage: Storage,
        start_minimized: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut monitor = Monitor::new(config.clone(), storage.clone());
        monitor.start();

        let (tray_tx, tray_rx) = mpsc::channel();
        let tray = TrayHandle::spawn(tray_tx);

        let (float_tx, float_rx) = mpsc::channel();
        let float_visible = should_show_floating(&config, start_minimized);
        let floating = FloatingBarHandle::spawn(
            FloatingState {
                visible: float_visible,
                status: NetStatus::Paused,
                rx_text: "0 B/s".to_string(),
                tx_text: "0 B/s".to_string(),
                anchor: config.taskbar_anchor.clone(),
                saved_pos: config.taskbar_pos,
                hide_on_fullscreen: config.taskbar_hide_fullscreen,
                reposition: true,
            },
            float_tx,
        );

        let visible_targets: HashSet<String> =
            config.targets.iter().map(|t| t.name.clone()).collect();
        let app_filter_input = cx.new(|cx| InputState::new(window, cx).placeholder("筛选应用名或路径…"));
        let loss_events = storage.query_loss_events(500);
        let init_events = storage.event_count();

        // 拦截关闭按钮：开启最小化到托盘时仅隐藏主窗口
        let weak_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let mut allow_close = true;
            if let Some(ent) = weak_close.upgrade() {
                ent.update(cx, |this, cx| {
                    if this.config.minimize_to_tray {
                        this.hide_to_tray(window);
                        allow_close = false;
                        cx.notify();
                    } else {
                        this.shutdown(cx);
                    }
                });
            }
            allow_close
        });

        // 250ms 定时泵：拉取后台监控快照、处理托盘与悬浮条事件
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep_going = this.update_in(cx, |view, window, cx| {
                    view.pump(window, cx);
                });
                if keep_going.is_err() {
                    break;
                }
            }
        })
        .detach();

        Self {
            config,
            storage,
            monitor,
            tray,
            floating,
            tray_rx,
            float_rx,
            snap: MonitorSnapshot::default(),
            active_tab: 0,
            hidden_to_tray: start_minimized,
            visible_targets,
            show_rx: true,
            show_tx: true,
            latency_hover: None,
            speed_hover: None,
            app_filter_input,
            app_only_active: true,
            app_ignore_loopback: false,
            app_sort_col: AppSortCol::TotalBps,
            app_sort_desc: true,
            selected_app: None,
            app_24h_cache: HashMap::new(),
            last_app_24h: None,
            loss_events,
            last_event_count: init_events,
            traffic_24h: TrafficSummary::default(),
            last_traffic_24h: None,
            hourly_buckets: Vec::new(),
            target_24h: Vec::new(),
            last_stats_refresh: None,
            settings_draft: None,
        }
    }

    fn pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 1) 处理托盘事件
        while let Ok(act) = self.tray_rx.try_recv() {
            match act {
                TrayAction::ShowMain => self.show_main(window),
                TrayAction::TogglePause => {
                    self.monitor.toggle_pause();
                }
                TrayAction::OpenDataDir => open_data_dir(),
                TrayAction::Quit => {
                    self.shutdown(cx);
                    return;
                }
            }
        }

        // 2) 处理置顶悬浮条事件
        while let Ok(act) = self.float_rx.try_recv() {
            match act {
                FloatingAction::ShowMain => self.show_main(window),
                FloatingAction::TogglePause => {
                    self.monitor.toggle_pause();
                }
                FloatingAction::SavePos(pos) => {
                    self.config.taskbar_pos = pos;
                    let _ = self.config.save();
                }
                FloatingAction::SetAnchor(anchor) => {
                    self.config.taskbar_anchor = anchor;
                    self.config.taskbar_pos = None;
                    let _ = self.config.save();
                    self.sync_floating(true);
                }
                FloatingAction::SetMode(mode) => {
                    self.config.taskbar_speed = mode;
                    let _ = self.config.save();
                    self.sync_floating(false);
                }
                FloatingAction::Quit => {
                    self.shutdown(cx);
                    return;
                }
            }
        }

        // 3) 拉取最新监控快照
        let latest = self.monitor.snapshot();
        let changed = latest.seq != self.snap.seq;
        if changed {
            self.snap = latest;

            // 同步托盘与悬浮条
            let unit = self.config.speed_unit.as_str();
            if let Some(ref sp) = self.snap.speed {
                if self.config.speed_enabled && self.snap.status != NetStatus::Paused {
                    let rx_s = fmt_speed(sp.rx_bps, unit);
                    let tx_s = fmt_speed(sp.tx_bps, unit);
                    let detail = format!("↓ {rx_s}  ↑ {tx_s}");
                    self.tray.set_status(self.snap.status, &detail);
                    self.floating.update_speed(self.snap.status, rx_s, tx_s);
                } else {
                    self.tray.set_status(self.snap.status, "");
                    self.floating.update_speed(
                        self.snap.status,
                        if self.snap.status == NetStatus::Paused {
                            "已暂停".to_string()
                        } else {
                            "0 B/s".to_string()
                        },
                        "-".to_string(),
                    );
                }
            } else {
                self.tray.set_status(self.snap.status, "");
            }

            // 丢包事件数量变化时刷新记录
            if self.snap.event_count != self.last_event_count {
                self.last_event_count = self.snap.event_count;
                self.loss_events = self.storage.query_loss_events(500);
            }
        }

        // 4) 周期性刷新 24 小时缓存
        let now_sec = wall_now_i64();
        if self.active_tab == 1
            && self
                .last_app_24h
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(15))
        {
            self.last_app_24h = Some(Instant::now());
            self.app_24h_cache = self.storage.app_traffic_summary(now_sec - 86400);
        }
        if (self.active_tab == 3 || self.active_tab == 4)
            && self
                .last_traffic_24h
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(15))
        {
            self.last_traffic_24h = Some(Instant::now());
            self.traffic_24h = self.storage.traffic_summary(now_sec - 86400);
        }
        if self.active_tab == 4
            && self
                .last_stats_refresh
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(30))
        {
            self.refresh_stats();
        }

        if changed {
            cx.notify();
        }
    }

    fn sync_floating(&self, reposition: bool) {
        let vis = should_show_floating(&self.config, self.hidden_to_tray);
        self.floating.configure(
            vis,
            self.config.taskbar_anchor.clone(),
            self.config.taskbar_pos,
            self.config.taskbar_hide_fullscreen,
            reposition,
        );
    }

    fn show_main(&mut self, window: &mut Window) {
        self.hidden_to_tray = false;
        window.activate_window();
        self.sync_floating(false);
    }

    fn hide_to_tray(&mut self, window: &mut Window) {
        self.hidden_to_tray = true;
        window.minimize_window();
        self.sync_floating(false);
    }

    fn shutdown(&mut self, cx: &mut Context<Self>) {
        self.monitor.stop();
        self.tray.stop();
        self.floating.close();
        crate::release_single_instance();
        cx.quit();
    }

    fn elevate_and_restart(&mut self, cx: &mut Context<Self>) {
        if relaunch_as_admin(self.hidden_to_tray) {
            self.shutdown(cx);
        }
    }

    fn refresh_stats(&mut self) {
        self.last_stats_refresh = Some(Instant::now());
        let since = wall_now_i64() - 86400;
        let rows = self.storage.minute_series(since);
        let mut hourly: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
        for r in rows {
            let key = r.bucket - (r.bucket % 3600);
            let slot = hourly.entry(key).or_insert((0, 0));
            slot.0 += r.sent;
            slot.1 += r.lost;
        }
        self.hourly_buckets = hourly
            .into_iter()
            .map(|(k, (s, l))| (k, s, l))
            .collect();
        self.target_24h = self.storage.target_series(since);
        self.traffic_24h = self.storage.traffic_summary(since);
    }

    fn apply_new_config(&mut self, new_cfg: Config) {
        let _ = new_cfg.save();
        self.config = new_cfg.clone();
        self.visible_targets = new_cfg.targets.iter().map(|t| t.name.clone()).collect();
        self.monitor.restart(new_cfg);
        self.sync_floating(true);
        self.last_traffic_24h = None;
        self.last_app_24h = None;
        self.last_stats_refresh = None;
    }

    // ---------------------------------------------------------------- UI 渲染

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let st = self.snap.status;
        let badge_bg = match st {
            NetStatus::Ok => rgb(0x16a34a),
            NetStatus::Loss => rgb(0xf59e0b),
            NetStatus::Down => rgb(0xdc2626),
            NetStatus::Paused => rgb(0x6b7280),
        };
        let paused = self.monitor.is_paused();

        div()
            .bg(rgb(SURFACE))
            .border_b_1()
            .border_color(rgb(BORDER))
            .px(px(16.))
            .py(px(10.))
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .text_size(px(17.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT))
                            .child("NetDog"),
                    )
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(2.))
                            .rounded_sm()
                            .bg(rgb(0xeff6ff))
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(ACCENT))
                            .child("Rust · GPUI"),
                    )
                    .child(
                        div()
                            .px(px(10.))
                            .py(px(3.))
                            .rounded_sm()
                            .bg(badge_bg)
                            .text_size(px(12.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0xffffff))
                            .child(st.label()),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(MUTED))
                            .child(format!(
                                "运行 {} · 丢包事件 {} 条",
                                fmt_duration(self.snap.uptime),
                                self.snap.event_count
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        Button::new("btn-pause")
                            .ghost()
                            .label(if paused { "继续监控" } else { "暂停监控" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.monitor.toggle_pause();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("btn-settings")
                            .ghost()
                            .label("设置")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.settings_draft =
                                    Some(SettingsDraft::from_config(&this.config, window, cx));
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("btn-quit")
                            .ghost()
                            .label("退出")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.shutdown(cx);
                            })),
                    ),
            )
    }

    fn render_overview_cards(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let unit = self.config.speed_unit.as_str();
        let (rx_s, tx_s, iface_short) = match &self.snap.speed {
            Some(sp) => (
                fmt_speed(sp.rx_bps, unit),
                fmt_speed(sp.tx_bps, unit),
                short_iface_label(&sp.label, 16),
            ),
            None => (
                "等待中".to_string(),
                "等待中".to_string(),
                "识别中…".to_string(),
            ),
        };

        div()
            .px(px(14.))
            .py(px(10.))
            .flex()
            .gap(px(8.))
            .children(self.snap.targets.iter().enumerate().map(|(idx, t)| {
                let color_hex = TARGET_COLORS_HEX[idx % TARGET_COLORS_HEX.len()];
                let dot_col = if t.in_loss { rgb(LOSS_RED) } else { rgb(0x16a34a) };
                let (rtt_txt, rtt_col) = if t.in_loss && t.rtt.is_none() {
                    ("丢失".to_string(), rgb(LOSS_RED))
                } else if let Some(v) = t.rtt {
                    (format!("{v:.0} ms"), rgb(TEXT))
                } else {
                    ("等待中".to_string(), rgb(SUBTLE))
                };
                let ip_txt = t.ip.clone().unwrap_or_else(|| "识别中…".to_string());

                div()
                    .flex_1()
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_md()
                    .px(px(12.))
                    .py(px(8.))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .child(div().w(px(8.)).h(px(8.)).rounded_full().bg(dot_col))
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(color_hex))
                                            .child(t.name.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(rgb(SUBTLE))
                                    .child(ip_txt),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(17.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rtt_col)
                                    .child(rtt_txt),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(4.))
                                    .child(div().text_size(px(10.)).text_color(rgb(SUBTLE)).child("丢包"))
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(TEXT))
                                            .child(format!("{:.2}%", t.loss_rate)),
                                    ),
                            ),
                    )
            }))
            .when(self.config.speed_enabled, |el| {
                el.child(
                    div()
                        .id("speed-kpi-card")
                        .w(px(236.))
                        .bg(rgb(SURFACE))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .rounded_md()
                        .px(px(12.))
                        .py(px(8.))
                        .cursor_pointer()
                        .flex()
                        .flex_col()
                        .gap(px(5.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.active_tab = 1;
                            this.last_app_24h = None;
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(TEXT))
                                        .child("实时网速"),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(rgb(SUBTLE))
                                        .child(iface_short),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(RX_FG))
                                        .child(format!("↓ {rx_s}")),
                                )
                                .child(
                                    div()
                                        .text_size(px(13.))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(TX_FG))
                                        .child(format!("↑ {tx_s}")),
                                ),
                        ),
                )
            })
    }

    fn render_live_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let win_sec = self.config.window_sec();
        let win_text = if win_sec < 120.0 {
            format!("最近 {} 秒", win_sec.round() as u64)
        } else {
            format!("最近 {} 分钟", (win_sec / 60.0).round() as u64)
        };
        let now_ts = wall_now_f64();
        let unit = self.config.speed_unit.clone();

        let series: Vec<LatencySeries> = self
            .config
            .targets
            .iter()
            .enumerate()
            .filter(|(_, t)| self.visible_targets.contains(&t.name))
            .filter_map(|(idx, t)| {
                let pts = self.snap.history.get(&t.name)?;
                Some(LatencySeries {
                    name: t.name.clone(),
                    color_hex: TARGET_COLORS_HEX[idx % TARGET_COLORS_HEX.len()],
                    points: pts.clone(),
                })
            })
            .collect();

        let speed_meta = match &self.snap.speed {
            Some(sp) => format!(
                "峰值 ↓ {}  ↑ {}  ·  会话 ↓ {}  ↑ {}",
                fmt_speed(sp.peak_rx_bps, &unit),
                fmt_speed(sp.peak_tx_bps, &unit),
                fmt_bytes(sp.session_rx as f64),
                fmt_bytes(sp.session_tx as f64),
            ),
            None => "峰值 ↓ -  ↑ -  ·  会话 ↓ 0 B  ↑ 0 B".to_string(),
        };

        let weak_lat = cx.entity().downgrade();
        let weak_spd = cx.entity().downgrade();

        div()
            .flex()
            .flex_col()
            .flex_1()
            .gap(px(8.))
            .size_full()
            // 1) 实时延迟与丢包曲线面板
            .child(
                div()
                    .flex_1()
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_md()
                    .p(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(TEXT))
                                    .child(format!("实时延迟与丢包（{win_text}）")),
                            )
                            .child(div().flex().items_center().gap(px(10.)).children(
                                self.config.targets.iter().enumerate().map(|(idx, t)| {
                                    let name = t.name.clone();
                                    let checked = self.visible_targets.contains(&name);
                                    let id = SharedString::from(format!("tg-{idx}"));
                                    Checkbox::new(id)
                                        .label(name.clone())
                                        .checked(checked)
                                        .on_click(cx.listener(move |this, val: &bool, _, cx| {
                                            if *val {
                                                this.visible_targets.insert(name.clone());
                                            } else {
                                                this.visible_targets.remove(&name);
                                            }
                                            cx.notify();
                                        }))
                                }),
                            )),
                    )
                    .child(
                        div().flex_1().size_full().child(render_latency_chart(
                            series,
                            now_ts,
                            win_sec,
                            self.latency_hover,
                            move |ratio, _w, cx| {
                                if let Some(ent) = weak_lat.upgrade() {
                                    ent.update(cx, |this, cx| {
                                        if this.latency_hover != ratio {
                                            this.latency_hover = ratio;
                                            cx.notify();
                                        }
                                    });
                                }
                            },
                        )),
                    ),
            )
            // 2) 实时上下行网速曲线面板（时间轴与延迟曲线严格对齐）
            .when(self.config.speed_enabled, |el| {
                let show_rx = self.show_rx;
                let show_tx = self.show_tx;
                el.child(
                    div()
                        .flex_1()
                        .bg(rgb(SURFACE))
                        .border_1()
                        .border_color(rgb(BORDER))
                        .rounded_md()
                        .p(px(10.))
                        .flex()
                        .flex_col()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.))
                                        .child(
                                            div()
                                                .text_size(px(12.))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(TEXT))
                                                .child(format!("实时网速（{win_text}）")),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.))
                                                .text_color(rgb(MUTED))
                                                .child(speed_meta),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.))
                                        .child(
                                            Checkbox::new("chk-rx")
                                                .label("↓ 下载")
                                                .checked(show_rx)
                                                .on_click(cx.listener(|this, v: &bool, _, cx| {
                                                    this.show_rx = *v;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Checkbox::new("chk-tx")
                                                .label("↑ 上传")
                                                .checked(show_tx)
                                                .on_click(cx.listener(|this, v: &bool, _, cx| {
                                                    this.show_tx = *v;
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div().flex_1().size_full().child(render_speed_chart(
                                self.snap.speed_history.clone(),
                                now_ts,
                                win_sec,
                                unit,
                                show_rx,
                                show_tx,
                                self.speed_hover,
                                move |ratio, _w, cx| {
                                    if let Some(ent) = weak_spd.upgrade() {
                                        ent.update(cx, |this, cx| {
                                            if this.speed_hover != ratio {
                                                this.speed_hover = ratio;
                                                cx.notify();
                                            }
                                        });
                                    }
                                },
                            )),
                        ),
                )
            })
    }

    fn render_apps_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let unit = self.config.speed_unit.as_str();
        let query = self.app_filter_input.read(cx).value().trim().to_lowercase();
        let app_snap = self.snap.app_traffic.as_ref();
        let etw_status = app_snap.map(|s| s.etw_status).unwrap_or(EtwStatus::Stopped);
        let etw_error = app_snap.map(|s| s.etw_error.as_str()).unwrap_or("");

        // 合并实时与 24h 数据库统计
        struct DisplayApp {
            name: String,
            path: String,
            pids: usize,
            conns: u32,
            rx_bps: f64,
            tx_bps: f64,
            session_rx: u64,
            session_tx: u64,
            rx_24h: u64,
            tx_24h: u64,
        }

        let mut rows: Vec<DisplayApp> = Vec::new();
        let mut seen = HashSet::new();
        let mut total_conns = 0u32;

        if let Some(snap) = app_snap {
            for a in &snap.apps {
                seen.insert(a.name.clone());
                total_conns += a.conns;
                let db = self.app_24h_cache.get(&a.name).copied().unwrap_or_default();
                let rx24 = db.rx_bytes.max(a.session_rx);
                let tx24 = db.tx_bytes.max(a.session_tx);
                rows.push(DisplayApp {
                    name: a.name.clone(),
                    path: a.path.clone(),
                    pids: a.pids,
                    conns: a.conns,
                    rx_bps: a.rx_bps,
                    tx_bps: a.tx_bps,
                    session_rx: a.session_rx,
                    session_tx: a.session_tx,
                    rx_24h: rx24,
                    tx_24h: tx24,
                });
            }
        }
        if !self.app_only_active {
            for (name, db) in &self.app_24h_cache {
                if seen.contains(name) {
                    continue;
                }
                rows.push(DisplayApp {
                    name: name.clone(),
                    path: String::new(),
                    pids: 0,
                    conns: 0,
                    rx_bps: 0.0,
                    tx_bps: 0.0,
                    session_rx: 0,
                    session_tx: 0,
                    rx_24h: db.rx_bytes,
                    tx_24h: db.tx_bytes,
                });
            }
        }

        rows.retain(|r| {
            if self.app_only_active
                && r.rx_bps <= 0.0
                && r.tx_bps <= 0.0
                && r.session_rx == 0
                && r.session_tx == 0
                && r.conns == 0
            {
                return false;
            }
            if !query.is_empty()
                && !r.name.to_lowercase().contains(&query)
                && !r.path.to_lowercase().contains(&query)
            {
                return false;
            }
            true
        });

        let col = self.app_sort_col;
        let desc = self.app_sort_desc;
        rows.sort_by(|a, b| {
            let ord = match col {
                AppSortCol::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                AppSortCol::Conns => a.conns.cmp(&b.conns),
                AppSortCol::RxBps => a.rx_bps.total_cmp(&b.rx_bps),
                AppSortCol::TxBps => a.tx_bps.total_cmp(&b.tx_bps),
                AppSortCol::SessionRx => a.session_rx.cmp(&b.session_rx),
                AppSortCol::SessionTx => a.session_tx.cmp(&b.session_tx),
                AppSortCol::Usage24h => (a.rx_24h + a.tx_24h).cmp(&(b.rx_24h + b.tx_24h)),
                AppSortCol::TotalBps => (a.rx_bps + a.tx_bps)
                    .total_cmp(&(b.rx_bps + b.tx_bps))
                    .then_with(|| (a.session_rx + a.session_tx).cmp(&(b.session_rx + b.session_tx)))
                    .then_with(|| a.conns.cmp(&b.conns)),
            };
            if desc { ord.reverse() } else { ord }
        });

        let selected_path = self
            .selected_app
            .as_ref()
            .and_then(|sel| rows.iter().find(|r| &r.name == sel))
            .map(|r| {
                if r.path.is_empty() {
                    format!("{}（系统受保护进程或路径未知）", r.name)
                } else {
                    r.path.clone()
                }
            })
            .unwrap_or_else(|| "点击行查看应用可执行文件路径 · 点击表头可切换排序".to_string());

        let col_hdr = |id: &'static str, title: &'static str, target: AppSortCol, w: Pixels, right: bool| {
            let arrow = if col == target {
                if desc { " ▼" } else { " ▲" }
            } else {
                ""
            };
            let mut d = div()
                .id(id)
                .w(w)
                .cursor_pointer()
                .text_size(px(12.))
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(0x334155))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.app_sort_col == target {
                        this.app_sort_desc = !this.app_sort_desc;
                    } else {
                        this.app_sort_col = target;
                        this.app_sort_desc = target != AppSortCol::Name;
                    }
                    cx.notify();
                }))
                .child(format!("{title}{arrow}"));
            if right {
                d = d.flex().justify_end();
            }
            d
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .gap(px(8.))
            .size_full()
            // 权限提示横幅
            .when(etw_status == EtwStatus::NeedAdmin || etw_status == EtwStatus::Error, |el| {
                let is_need = etw_status == EtwStatus::NeedAdmin;
                let msg = if is_need {
                    "当前为普通权限：已显示各应用活跃连接数；查看每个应用的实时网速与流量用量需要管理员权限（Windows ETW 内核跟踪）。".to_string()
                } else {
                    format!("Windows ETW 采集未就绪：{etw_error}（当前仅显示活跃连接数）")
                };
                el.child(
                    div()
                        .bg(if is_need { rgb(0xfffbeb) } else { rgb(0xfef2f2) })
                        .border_1()
                        .border_color(if is_need { rgb(0xfde68a) } else { rgb(0xfecaca) })
                        .rounded_md()
                        .px(px(12.))
                        .py(px(8.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(if is_need { rgb(0x92400e) } else { rgb(0x991b1b) })
                                .child(msg),
                        )
                        .child(
                            Button::new("btn-elevate")
                                .primary()
                                .label("以管理员身份重启")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.elevate_and_restart(cx);
                                })),
                        ),
                )
            })
            // 主列表面板
            .child(
                div()
                    .flex_1()
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_md()
                    .p(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .overflow_hidden()
                    // 工具栏
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(10.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(div().w(px(210.)).child(Input::new(&self.app_filter_input)))
                                    .child(
                                        Checkbox::new("chk-app-active")
                                            .label("仅显示活跃/有流量")
                                            .checked(self.app_only_active)
                                            .on_click(cx.listener(|this, v: &bool, _, cx| {
                                                this.app_only_active = *v;
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Checkbox::new("chk-app-lb")
                                            .label("忽略本机回环")
                                            .checked(self.app_ignore_loopback)
                                            .on_click(cx.listener(|this, v: &bool, _, cx| {
                                                this.app_ignore_loopback = *v;
                                                this.monitor.set_ignore_loopback(*v);
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(
                                Button::new("btn-reset-apps")
                                    .ghost()
                                    .label("清零本次统计")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.monitor.reset_app_traffic();
                                        this.last_app_24h = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    // 表头
                    .child(
                        div()
                            .bg(rgb(0xf8fafc))
                            .border_y_1()
                            .border_color(rgb(BORDER))
                            .px(px(8.))
                            .py(px(6.))
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .child(div().flex_1().child(col_hdr("hdr-name", "应用", AppSortCol::Name, px(180.), false)))
                            .child(col_hdr("hdr-conns", "连接数", AppSortCol::Conns, px(64.), true))
                            .child(col_hdr("hdr-rx", "实时下载", AppSortCol::RxBps, px(100.), true))
                            .child(col_hdr("hdr-tx", "实时上传", AppSortCol::TxBps, px(100.), true))
                            .child(col_hdr("hdr-srx", "本次下载", AppSortCol::SessionRx, px(90.), true))
                            .child(col_hdr("hdr-stx", "本次上传", AppSortCol::SessionTx, px(90.), true))
                            .child(col_hdr("hdr-24h", "近 24 小时用量", AppSortCol::Usage24h, px(155.), true)),
                    )
                    // 可滚动数据行
                    .child(
                        div()
                            .id("apps-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .children(rows.iter().enumerate().map(|(i, r)| {
                                let name = r.name.clone();
                                let disp = if r.pids > 1 {
                                    format!("{} ({})", r.name, r.pids)
                                } else {
                                    r.name.clone()
                                };
                                let is_sel = self.selected_app.as_deref() == Some(r.name.as_str());
                                let is_fast = r.rx_bps + r.tx_bps >= 1024.0;
                                let bg = if is_sel {
                                    rgb(0xdbeafe)
                                } else if is_fast {
                                    rgb(0xeff6ff)
                                } else if i % 2 == 1 {
                                    rgb(0xfafbfc)
                                } else {
                                    rgb(SURFACE)
                                };
                                let (rx_s, tx_s, srx_s, stx_s) = if etw_status == EtwStatus::Running {
                                    (
                                        fmt_speed(r.rx_bps, unit),
                                        fmt_speed(r.tx_bps, unit),
                                        fmt_bytes(r.session_rx as f64),
                                        fmt_bytes(r.session_tx as f64),
                                    )
                                } else {
                                    (
                                        "需管理员".to_string(),
                                        "需管理员".to_string(),
                                        "-".to_string(),
                                        "-".to_string(),
                                    )
                                };
                                let u24 = if r.rx_24h + r.tx_24h > 0 {
                                    format!(
                                        "↓ {} / ↑ {}",
                                        fmt_bytes(r.rx_24h as f64),
                                        fmt_bytes(r.tx_24h as f64)
                                    )
                                } else {
                                    "-".to_string()
                                };

                                div()
                                    .id(SharedString::from(format!("app-row-{i}")))
                                    .bg(bg)
                                    .border_b_1()
                                    .border_color(rgb(0xf1f5f9))
                                    .px(px(8.))
                                    .py(px(5.))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .text_size(px(12.))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.selected_app = Some(name.clone());
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .flex_1()
                                            .font_weight(if is_fast { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                                            .text_color(rgb(TEXT))
                                            .child(disp),
                                    )
                                    .child(div().w(px(64.)).flex().justify_end().text_color(rgb(MUTED)).child(r.conns.to_string()))
                                    .child(div().w(px(100.)).flex().justify_end().text_color(if r.rx_bps >= 1024.0 { rgb(RX_FG) } else { rgb(TEXT) }).child(rx_s))
                                    .child(div().w(px(100.)).flex().justify_end().text_color(if r.tx_bps >= 1024.0 { rgb(TX_FG) } else { rgb(TEXT) }).child(tx_s))
                                    .child(div().w(px(90.)).flex().justify_end().text_color(rgb(TEXT)).child(srx_s))
                                    .child(div().w(px(90.)).flex().justify_end().text_color(rgb(TEXT)).child(stx_s))
                                    .child(div().w(px(155.)).flex().justify_end().text_color(rgb(MUTED)).child(u24))
                            })),
                    )
                    // 底部状态与路径行
                    .child(
                        div()
                            .pt(px(4.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(11.))
                            .child(
                                div()
                                    .text_color(if etw_status == EtwStatus::Running {
                                        rgb(0x16a34a)
                                    } else {
                                        rgb(0xd97706)
                                    })
                                    .child(if etw_status == EtwStatus::Running {
                                        format!(
                                            "● ETW 实时网速统计运行中 · 显示 {} 个应用 · 活跃连接 {} 个",
                                            rows.len(),
                                            total_conns
                                        )
                                    } else {
                                        format!(
                                            "● 仅连接数模式 · 显示 {} 个应用 · 活跃连接 {} 个",
                                            rows.len(),
                                            total_conns
                                        )
                                    }),
                            )
                            .child(div().text_color(rgb(SUBTLE)).child(selected_path)),
                    ),
            )
    }

    fn render_events_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex_1()
            .size_full()
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_md()
            .p(px(10.))
            .flex()
            .flex_col()
            .gap(px(8.))
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(MUTED))
                            .child("每段连续丢包归并为一条记录，按最新时间倒序排列"),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .child(Button::new("btn-ev-ref").ghost().label("刷新").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.loss_events = this.storage.query_loss_events(500);
                                    cx.notify();
                                }),
                            ))
                            .child(Button::new("btn-ev-clr").ghost().label("清空记录").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.storage.clear_events();
                                    this.loss_events.clear();
                                    this.last_event_count = 0;
                                    this.refresh_stats();
                                    cx.notify();
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .bg(rgb(0xf8fafc))
                    .border_y_1()
                    .border_color(rgb(BORDER))
                    .px(px(8.))
                    .py(px(6.))
                    .flex()
                    .gap(px(8.))
                    .text_size(px(12.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(0x334155))
                    .child(div().w(px(160.)).child("开始时间"))
                    .child(div().w(px(120.)).child("目标"))
                    .child(div().w(px(100.)).child("持续时长"))
                    .child(div().w(px(100.)).child("丢包 / 发包"))
                    .child(div().w(px(80.)).child("丢失率"))
                    .child(div().flex_1().child("丢包前后延迟")),
            )
            .child(
                div()
                    .id("events-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(self.loss_events.iter().map(|ev| {
                        let dur = (ev.end_ts - ev.start_ts).max(0.0);
                        let rate = if ev.sent > 0 {
                            ev.lost as f64 / ev.sent as f64 * 100.0
                        } else {
                            0.0
                        };
                        let rtt_txt = match (ev.avg_rtt, ev.max_rtt) {
                            (Some(a), Some(m)) => format!("{a:.0} / {m:.0} ms"),
                            _ => "-".to_string(),
                        };
                        let severe = ev.lost >= 3 || dur >= 3.0;
                        div()
                            .bg(if severe { rgb(0xfee2e2) } else { rgb(0xfef9c3) })
                            .border_b_1()
                            .border_color(rgb(0xffffff))
                            .px(px(8.))
                            .py(px(5.))
                            .flex()
                            .gap(px(8.))
                            .text_size(px(12.))
                            .text_color(rgb(TEXT))
                            .child(div().w(px(160.)).child(fmt_clock(ev.start_ts)))
                            .child(div().w(px(120.)).child(ev.target.clone()))
                            .child(div().w(px(100.)).child(fmt_duration(dur)))
                            .child(div().w(px(100.)).child(format!("{} / {}", ev.lost, ev.sent)))
                            .child(div().w(px(80.)).child(format!("{rate:.1}%")))
                            .child(div().flex_1().child(rtt_txt))
                    })),
            )
    }

    fn render_network_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let unit = self.config.speed_unit.as_str();
        let sp = self.snap.speed.as_ref();
        let rx_s = sp.map(|s| format!("↓ {}", fmt_speed(s.rx_bps, unit))).unwrap_or_else(|| "↓ 0 B/s".into());
        let tx_s = sp.map(|s| format!("↑ {}", fmt_speed(s.tx_bps, unit))).unwrap_or_else(|| "↑ 0 B/s".into());
        let prx_s = sp.map(|s| format!("会话峰值 {}", fmt_speed(s.peak_rx_bps, unit))).unwrap_or_else(|| "会话峰值 -".into());
        let ptx_s = sp.map(|s| format!("会话峰值 {}", fmt_speed(s.peak_tx_bps, unit))).unwrap_or_else(|| "会话峰值 -".into());
        let sess_s = sp
            .map(|s| format!("↓ {}  ↑ {}", fmt_bytes(s.session_rx as f64), fmt_bytes(s.session_tx as f64)))
            .unwrap_or_else(|| "↓ 0 B  ↑ 0 B".into());
        let t24 = self.traffic_24h;
        let lbl = sp.map(|s| format!("当前统计范围：{}", s.label)).unwrap_or_default();

        let kpi = |title: &'static str, val: String, sub: String, col: u32| {
            div()
                .flex_1()
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(BORDER))
                .rounded_md()
                .px(px(12.))
                .py(px(9.))
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child(title))
                .child(div().text_size(px(15.)).font_weight(FontWeight::BOLD).text_color(rgb(col)).child(val))
                .child(div().text_size(px(10.)).text_color(rgb(SUBTLE)).child(sub))
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .gap(px(8.))
            .size_full()
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(kpi("实时下载", rx_s, prx_s, RX_FG))
                    .child(kpi("实时上传", tx_s, ptx_s, TX_FG))
                    .child(kpi("本次会话流量", sess_s, "自本次启动累计".into(), TEXT))
                    .child(kpi(
                        "近 24 小时流量",
                        format!("↓ {}  ↑ {}", fmt_bytes(t24.rx_bytes as f64), fmt_bytes(t24.tx_bytes as f64)),
                        format!("24h 峰值 ↓ {} ↑ {}", fmt_speed(t24.peak_rx_bps, unit), fmt_speed(t24.peak_tx_bps, unit)),
                        TEXT,
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_md()
                    .p(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.))
                                    .child(div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("本机活跃网卡实时流量"))
                                    .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child(lbl)),
                            )
                            .child(
                                Button::new("btn-iface-cfg")
                                    .ghost()
                                    .label("切换监控网卡 / 单位")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let mut draft = SettingsDraft::from_config(&this.config, window, cx);
                                        draft.tab = 1;
                                        this.settings_draft = Some(draft);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .bg(rgb(0xf8fafc))
                            .border_y_1()
                            .border_color(rgb(BORDER))
                            .px(px(8.))
                            .py(px(6.))
                            .flex()
                            .gap(px(8.))
                            .text_size(px(12.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0x334155))
                            .child(div().flex_1().child("网卡名称"))
                            .child(div().w(px(82.)).child("状态"))
                            .child(div().w(px(100.)).flex().justify_end().child("实时下载"))
                            .child(div().w(px(100.)).flex().justify_end().child("实时上传"))
                            .child(div().w(px(95.)).flex().justify_end().child("会话下载"))
                            .child(div().w(px(95.)).flex().justify_end().child("会话上传"))
                            .child(div().w(px(85.)).flex().justify_end().child("链路速率")),
                    )
                    .child(
                        div()
                            .id("iface-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .children(sp.map(|s| s.interfaces.as_slice()).unwrap_or(&[]).iter().map(|iface| {
                                let name = if iface.is_hardware {
                                    iface.alias.clone()
                                } else {
                                    format!("{} [虚拟]", iface.alias)
                                };
                                let st_txt = format!(
                                    "{}{}",
                                    if iface.is_up { "已连接" } else { "未连接" },
                                    if iface.selected { " ★" } else { "" }
                                );
                                div()
                                    .bg(if iface.selected { rgb(0xeff6ff) } else { rgb(SURFACE) })
                                    .border_b_1()
                                    .border_color(rgb(0xf1f5f9))
                                    .px(px(8.))
                                    .py(px(5.))
                                    .flex()
                                    .gap(px(8.))
                                    .text_size(px(12.))
                                    .text_color(rgb(TEXT))
                                    .child(div().flex_1().child(name))
                                    .child(div().w(px(82.)).text_color(rgb(MUTED)).child(st_txt))
                                    .child(div().w(px(100.)).flex().justify_end().text_color(rgb(RX_FG)).child(fmt_speed(iface.rx_bps, unit)))
                                    .child(div().w(px(100.)).flex().justify_end().text_color(rgb(TX_FG)).child(fmt_speed(iface.tx_bps, unit)))
                                    .child(div().w(px(95.)).flex().justify_end().child(fmt_bytes(iface.session_rx as f64)))
                                    .child(div().w(px(95.)).flex().justify_end().child(fmt_bytes(iface.session_tx as f64)))
                                    .child(div().w(px(85.)).flex().justify_end().text_color(rgb(MUTED)).child(fmt_link_speed(iface.link_speed)))
                            })),
                    ),
            )
    }

    fn render_stats_tab(&self) -> impl IntoElement {
        let total_sent: i64 = self.hourly_buckets.iter().map(|b| b.1).sum();
        let total_lost: i64 = self.hourly_buckets.iter().map(|b| b.2).sum();
        let total_bytes = (self.traffic_24h.rx_bytes + self.traffic_24h.tx_bytes) as f64;

        let card = |title: &'static str, val: String| {
            div()
                .flex_1()
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(rgb(BORDER))
                .rounded_md()
                .px(px(12.))
                .py(px(8.))
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child(title))
                .child(div().text_size(px(14.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child(val))
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .gap(px(8.))
            .size_full()
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(card("事件总数", self.storage.event_count().to_string()))
                    .child(card("24h 丢包/发包", format!("{total_lost} / {total_sent}")))
                    .child(card("24h 总流量", fmt_bytes(total_bytes)))
                    .child(card("运行时长", fmt_duration(self.snap.uptime)))
                    .child(card("覆盖目标", format!("{} 个", self.config.targets.len()))),
            )
            .child(
                div()
                    .flex_1()
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_md()
                    .p(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(TEXT))
                            .child("最近 24 小时每小时丢包率（所有目标合计）"),
                    )
                    .child(div().flex_1().size_full().child(render_loss_bars(self.hourly_buckets.clone()))),
            )
            .child(
                div()
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_md()
                    .p(px(10.))
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("最近 24 小时各目标汇总"))
                    .child(
                        div()
                            .bg(rgb(0xf8fafc))
                            .border_y_1()
                            .border_color(rgb(BORDER))
                            .px(px(8.))
                            .py(px(5.))
                            .flex()
                            .gap(px(8.))
                            .text_size(px(12.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0x334155))
                            .child(div().flex_1().child("目标"))
                            .child(div().w(px(90.)).flex().justify_end().child("发送"))
                            .child(div().w(px(90.)).flex().justify_end().child("丢包"))
                            .child(div().w(px(90.)).flex().justify_end().child("丢失率"))
                            .child(div().w(px(100.)).flex().justify_end().child("平均延迟"))
                            .child(div().w(px(100.)).flex().justify_end().child("最大延迟")),
                    )
                    .children(self.target_24h.iter().map(|r| {
                        let rate = if r.sent > 0 { r.lost as f64 / r.sent as f64 * 100.0 } else { 0.0 };
                        div()
                            .border_b_1()
                            .border_color(rgb(0xf1f5f9))
                            .px(px(8.))
                            .py(px(4.))
                            .flex()
                            .gap(px(8.))
                            .text_size(px(12.))
                            .text_color(rgb(TEXT))
                            .child(div().flex_1().child(r.target.clone()))
                            .child(div().w(px(90.)).flex().justify_end().child(r.sent.to_string()))
                            .child(div().w(px(90.)).flex().justify_end().child(r.lost.to_string()))
                            .child(div().w(px(90.)).flex().justify_end().child(format!("{rate:.2}%")))
                            .child(div().w(px(100.)).flex().justify_end().child(r.avg_rtt.map(|v| format!("{v:.0} ms")).unwrap_or_else(|| "-".into())))
                            .child(div().w(px(100.)).flex().justify_end().child(r.max_rtt.map(|v| format!("{v:.0} ms")).unwrap_or_else(|| "-".into())))
                    })),
            )
    }

    fn render_settings_overlay(&self, draft: &SettingsDraft, cx: &mut Context<Self>) -> impl IntoElement {
        let chip = |id: SharedString, label: String, active: bool| {
            let mut el = div()
                .id(id)
                .px(px(10.))
                .py(px(5.))
                .rounded_md()
                .border_1()
                .text_size(px(12.))
                .cursor_pointer()
                .child(label);
            if active {
                el = el
                    .bg(rgb(0xeff6ff))
                    .border_color(rgb(ACCENT))
                    .text_color(rgb(0x1d4ed8))
                    .font_weight(FontWeight::SEMIBOLD);
            } else {
                el = el
                    .bg(rgb(SURFACE))
                    .border_color(rgb(0xcbd5e1))
                    .text_color(rgb(0x334155));
            }
            el
        };

        div()
            .absolute()
            .inset_0()
            .bg(rgba(0x0f172a88))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(620.))
                    .max_h(px(620.))
                    .bg(rgb(0xf8fafc))
                    .border_1()
                    .border_color(rgb(0xcbd5e1))
                    .rounded_lg()
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    // 头部
                    .child(
                        div()
                            .bg(rgb(SURFACE))
                            .border_b_1()
                            .border_color(rgb(BORDER))
                            .px(px(16.))
                            .py(px(10.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_size(px(15.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("NetDog 设置"))
                            .child(
                                TabBar::new("cfg-tabs")
                                    .segmented()
                                    .selected_index(draft.tab)
                                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                        if let Some(ref mut d) = this.settings_draft {
                                            d.tab = *ix;
                                        }
                                        cx.notify();
                                    }))
                                    .child(Tab::new().label("探测与目标"))
                                    .child(Tab::new().label("网速与悬浮条")),
                            ),
                    )
                    // 主体
                    .child(
                        div()
                            .id("settings-body")
                            .flex_1()
                            .overflow_y_scroll()
                            .p(px(14.))
                            .flex()
                            .flex_col()
                            .gap(px(12.))
                            .when(draft.tab == 0, |el| {
                                el.child(
                                    div()
                                        .bg(rgb(SURFACE))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .rounded_md()
                                        .p(px(12.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(8.))
                                        .child(div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("探测参数"))
                                        .child(
                                            div()
                                                .flex()
                                                .gap(px(12.))
                                                .child(
                                                    div().flex_1().flex().flex_col().gap(px(4.))
                                                        .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child("探测间隔（秒）"))
                                                        .child(Input::new(&draft.interval_input)),
                                                )
                                                .child(
                                                    div().flex_1().flex().flex_col().gap(px(4.))
                                                        .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child("单次超时（毫秒）"))
                                                        .child(Input::new(&draft.timeout_input)),
                                                )
                                                .child(
                                                    div().flex_1().flex().flex_col().gap(px(4.))
                                                        .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child("历史保留（天）"))
                                                        .child(Input::new(&draft.retention_input)),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .bg(rgb(SURFACE))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .rounded_md()
                                        .p(px(12.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(8.))
                                        .child(div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("监控目标"))
                                        .child(
                                            Checkbox::new("cfg-gw")
                                                .label("自动监控默认网关（快速区分内网 / 外网故障）")
                                                .checked(draft.watch_gateway)
                                                .on_click(cx.listener(|this, v: &bool, _, cx| {
                                                    if let Some(ref mut d) = this.settings_draft {
                                                        d.watch_gateway = *v;
                                                    }
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .gap(px(6.))
                                                .child(div().flex_1().child(Input::new(&draft.new_target_input)))
                                                .child(
                                                    Button::new("btn-add-t")
                                                        .primary()
                                                        .label("添加")
                                                        .on_click(cx.listener(|this, _, window, cx| {
                                                            if let Some(ref mut d) = this.settings_draft {
                                                                d.add_target_from_input(window, cx);
                                                            }
                                                            cx.notify();
                                                        })),
                                                ),
                                        )
                                        .children(draft.custom_targets.iter().enumerate().map(|(idx, t)| {
                                            div()
                                                .bg(rgb(0xf8fafc))
                                                .border_1()
                                                .border_color(rgb(BORDER))
                                                .rounded_sm()
                                                .px(px(8.))
                                                .py(px(4.))
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .text_size(px(12.))
                                                .child(format!("{}  ({})", t.name, t.host))
                                                .child(
                                                    Button::new(SharedString::from(format!("rm-t-{idx}")))
                                                        .ghost()
                                                        .label("移除")
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if let Some(ref mut d) = this.settings_draft {
                                                                if idx < d.custom_targets.len() {
                                                                    d.custom_targets.remove(idx);
                                                                }
                                                            }
                                                            cx.notify();
                                                        })),
                                                )
                                        })),
                                )
                            })
                            .when(draft.tab == 1, |el| {
                                el.child(
                                    div()
                                        .bg(rgb(SURFACE))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .rounded_md()
                                        .p(px(12.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(8.))
                                        .child(div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("网速监控"))
                                        .child(
                                            Checkbox::new("cfg-spd-en")
                                                .label("启用实时网速与按应用流量监控")
                                                .checked(draft.speed_enabled)
                                                .on_click(cx.listener(|this, v: &bool, _, cx| {
                                                    if let Some(ref mut d) = this.settings_draft {
                                                        d.speed_enabled = *v;
                                                    }
                                                    cx.notify();
                                                })),
                                        )
                                        .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child("监控网卡"))
                                        .child(
                                            div().flex().flex_wrap().gap(px(6.)).children(
                                                draft.iface_choices.iter().enumerate().map(|(i, (lbl, val))| {
                                                    let v = val.clone();
                                                    chip(
                                                        SharedString::from(format!("ifc-{i}")),
                                                        lbl.clone(),
                                                        draft.speed_interface == *val,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        if let Some(ref mut d) = this.settings_draft {
                                                            d.speed_interface = v.clone();
                                                        }
                                                        cx.notify();
                                                    }))
                                                }),
                                            ),
                                        )
                                        .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child("速率单位"))
                                        .child(
                                            div()
                                                .flex()
                                                .gap(px(8.))
                                                .child(
                                                    chip("u-bytes".into(), "字节 (KB/s, MB/s)".into(), draft.speed_unit == "bytes")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            if let Some(ref mut d) = this.settings_draft {
                                                                d.speed_unit = "bytes".into();
                                                            }
                                                            cx.notify();
                                                        })),
                                                )
                                                .child(
                                                    chip("u-bits".into(), "比特 (Kbps, Mbps)".into(), draft.speed_unit == "bits")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            if let Some(ref mut d) = this.settings_draft {
                                                                d.speed_unit = "bits".into();
                                                            }
                                                            cx.notify();
                                                        })),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .bg(rgb(SURFACE))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .rounded_md()
                                        .p(px(12.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(8.))
                                        .child(div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("置顶网速悬浮条"))
                                        .child(
                                            div()
                                                .flex()
                                                .gap(px(8.))
                                                .children([
                                                    ("tb-always", "始终置顶显示（推荐）", TASKBAR_MODE_ALWAYS),
                                                    ("tb-min", "仅最小化时显示", TASKBAR_MODE_MINIMIZED),
                                                    ("tb-off", "关闭", TASKBAR_MODE_OFF),
                                                ].into_iter().map(|(id, lbl, val)| {
                                                    chip(id.into(), lbl.into(), draft.taskbar_speed == val)
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if let Some(ref mut d) = this.settings_draft {
                                                                d.taskbar_speed = val.to_string();
                                                            }
                                                            cx.notify();
                                                        }))
                                                })),
                                        )
                                        .child(div().text_size(px(11.)).text_color(rgb(MUTED)).child("默认停靠位置"))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(8.))
                                                .children([
                                                    ("anc-tb", "任务栏托盘左侧", ANCHOR_TASKBAR),
                                                    ("anc-tr", "屏幕右上角", ANCHOR_TOP_RIGHT),
                                                    ("anc-tc", "屏幕顶部居中", ANCHOR_TOP_CENTER),
                                                ].into_iter().map(|(id, lbl, val)| {
                                                    chip(id.into(), lbl.into(), draft.taskbar_anchor == val)
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            if let Some(ref mut d) = this.settings_draft {
                                                                d.taskbar_anchor = val.to_string();
                                                                d.reset_pos_requested = true;
                                                            }
                                                            cx.notify();
                                                        }))
                                                })),
                                        )
                                        .child(
                                            Checkbox::new("cfg-fs")
                                                .label("全屏应用 / 游戏时自动隐藏（不勾选则随时可见）")
                                                .checked(draft.taskbar_hide_fullscreen)
                                                .on_click(cx.listener(|this, v: &bool, _, cx| {
                                                    if let Some(ref mut d) = this.settings_draft {
                                                        d.taskbar_hide_fullscreen = *v;
                                                    }
                                                    cx.notify();
                                                })),
                                        ),
                                )
                                .child(
                                    div()
                                        .bg(rgb(SURFACE))
                                        .border_1()
                                        .border_color(rgb(BORDER))
                                        .rounded_md()
                                        .p(px(12.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(6.))
                                        .child(div().text_size(px(12.)).font_weight(FontWeight::BOLD).text_color(rgb(TEXT)).child("后台运行"))
                                        .child(
                                            Checkbox::new("cfg-min-tray")
                                                .label("关闭窗口时最小化到托盘（继续监控）")
                                                .checked(draft.minimize_to_tray)
                                                .on_click(cx.listener(|this, v: &bool, _, cx| {
                                                    if let Some(ref mut d) = this.settings_draft {
                                                        d.minimize_to_tray = *v;
                                                    }
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Checkbox::new("cfg-start-min")
                                                .label("启动时直接驻留托盘（不显示主窗口）")
                                                .checked(draft.start_minimized)
                                                .on_click(cx.listener(|this, v: &bool, _, cx| {
                                                    if let Some(ref mut d) = this.settings_draft {
                                                        d.start_minimized = *v;
                                                    }
                                                    cx.notify();
                                                })),
                                        ),
                                )
                            })
                            .when_some(draft.error_msg.clone(), |el, err| {
                                el.child(div().text_size(px(12.)).text_color(rgb(LOSS_RED)).child(err))
                            }),
                    )
                    // 底部按钮栏
                    .child(
                        div()
                            .bg(rgb(SURFACE))
                            .border_t_1()
                            .border_color(rgb(BORDER))
                            .px(px(14.))
                            .py(px(10.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Button::new("cfg-dir")
                                    .ghost()
                                    .label("打开数据目录")
                                    .on_click(|_, _, _| open_data_dir()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.))
                                    .child(Button::new("cfg-cancel").ghost().label("取消").on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.settings_draft = None;
                                            cx.notify();
                                        }),
                                    ))
                                    .child(Button::new("cfg-save").primary().label("保存").on_click(
                                        cx.listener(|this, _, _, cx| {
                                            let res = this
                                                .settings_draft
                                                .as_mut()
                                                .map(|d| d.build_config(&this.config, cx));
                                            match res {
                                                Some(Ok(new_cfg)) => {
                                                    this.settings_draft = None;
                                                    this.apply_new_config(new_cfg);
                                                }
                                                Some(Err(msg)) => {
                                                    if let Some(ref mut d) = this.settings_draft {
                                                        d.error_msg = Some(msg);
                                                    }
                                                }
                                                None => {}
                                            }
                                            cx.notify();
                                        }),
                                    )),
                            ),
                    ),
            )
    }
}

impl Render for NetDogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ev_label = if self.snap.event_count > 0 {
            format!("丢包记录 ({})", self.snap.event_count)
        } else {
            "丢包记录".to_string()
        };

        div()
            .relative()
            .size_full()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .child(self.render_header(cx))
            .child(self.render_overview_cards(cx))
            // 标签栏
            .child(
                div().px(px(14.)).child(
                    TabBar::new("main-tabs")
                        .underline()
                        .selected_index(self.active_tab)
                        .on_click(cx.listener(|this, ix: &usize, _, cx| {
                            this.active_tab = *ix;
                            match *ix {
                                1 => this.last_app_24h = None,
                                2 => this.loss_events = this.storage.query_loss_events(500),
                                3 => this.last_traffic_24h = None,
                                4 => this.refresh_stats(),
                                _ => {}
                            }
                            cx.notify();
                        }))
                        .child(Tab::new().label("实时监控"))
                        .child(Tab::new().label("应用流量"))
                        .child(Tab::new().label(ev_label))
                        .child(Tab::new().label("网卡与流量"))
                        .child(Tab::new().label("统计分析")),
                ),
            )
            // 标签页内容区（全高度）
            .child(
                div()
                    .flex_1()
                    .size_full()
                    .px(px(14.))
                    .pt(px(8.))
                    .pb(px(12.))
                    .overflow_hidden()
                    .child(match self.active_tab {
                        0 => self.render_live_tab(cx).into_any_element(),
                        1 => self.render_apps_tab(cx).into_any_element(),
                        2 => self.render_events_tab(cx).into_any_element(),
                        3 => self.render_network_tab(cx).into_any_element(),
                        _ => self.render_stats_tab().into_any_element(),
                    }),
            )
            // 设置模态框覆盖层
            .when_some(self.settings_draft.as_ref(), |el, draft| {
                el.child(self.render_settings_overlay(draft, cx))
            })
    }
}

fn should_show_floating(cfg: &Config, minimized_or_hidden: bool) -> bool {
    if !cfg.speed_enabled {
        return false;
    }
    match cfg.taskbar_speed.as_str() {
        TASKBAR_MODE_OFF => false,
        TASKBAR_MODE_ALWAYS => true,
        _ => minimized_or_hidden,
    }
}

fn open_data_dir() {
    let dir = app_dir();
    let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
}

fn wall_now_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn wall_now_i64() -> i64 {
    wall_now_f64() as i64
}
