//! 系统托盘图标与右键菜单：4 色网络状态圆点、实时网速悬停提示与点击动作。

use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::thread;

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PostThreadMessageW, TranslateMessage, MSG, WM_QUIT,
};

use crate::monitor::NetStatus;

#[derive(Debug, Clone)]
pub enum TrayAction {
    ShowMain,
    TogglePause,
    OpenDataDir,
    Quit,
}

fn make_status_icon(status: NetStatus) -> Icon {
    let size = 32u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let fill = match status {
        NetStatus::Ok => [34u8, 197, 94, 255],
        NetStatus::Loss => [245, 158, 11, 255],
        NetStatus::Down => [220, 38, 38, 255],
        NetStatus::Paused => [107, 114, 128, 255],
    };
    let border = [15u8, 23, 42, 255];
    let c = size as f32 / 2.0;
    let r_outer = size as f32 * 0.44;
    let r_inner = r_outer - 2.0;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - c;
            let dy = y as f32 + 0.5 - c;
            let d = (dx * dx + dy * dy).sqrt();
            let px = if d <= r_inner {
                fill
            } else if d <= r_outer {
                border
            } else {
                [0, 0, 0, 0]
            };
            let idx = ((y * size + x) * 4) as usize;
            rgba[idx..idx + 4].copy_from_slice(&px);
        }
    }
    Icon::from_rgba(rgba, size, size).expect("create tray icon")
}

struct TrayUpdate {
    status: NetStatus,
    tooltip: String,
}

pub struct TrayHandle {
    thread_id: u32,
    pending: std::sync::Arc<Mutex<Option<TrayUpdate>>>,
    last_status: NetStatus,
    last_tooltip: String,
}

impl TrayHandle {
    pub fn spawn(tx: Sender<TrayAction>) -> Self {
        let pending = std::sync::Arc::new(Mutex::new(None::<TrayUpdate>));
        let pending_bg = std::sync::Arc::clone(&pending);
        let (tid_tx, tid_rx) = std::sync::mpsc::channel::<u32>();

        thread::Builder::new()
            .name("netdog-tray".to_string())
            .spawn(move || {
                let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                let _ = tid_tx.send(tid);

                let menu = Menu::new();
                let item_show = MenuItem::new("显示主窗口", true, None);
                let item_toggle = MenuItem::new("暂停 / 继续监控", true, None);
                let item_data = MenuItem::new("打开数据目录", true, None);
                let item_quit = MenuItem::new("退出", true, None);
                let _ = menu.append(&item_show);
                let _ = menu.append(&item_toggle);
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&item_data);
                let _ = menu.append(&item_quit);

                let id_show = item_show.id().clone();
                let id_toggle = item_toggle.id().clone();
                let id_data = item_data.id().clone();
                let id_quit = item_quit.id().clone();

                let tray: Option<TrayIcon> = TrayIconBuilder::new()
                    .with_menu(Box::new(menu))
                    .with_tooltip("NetDog · 初始化")
                    .with_icon(make_status_icon(NetStatus::Paused))
                    .build()
                    .ok();

                let tx_menu = tx.clone();
                MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
                    if ev.id == id_show {
                        let _ = tx_menu.send(TrayAction::ShowMain);
                    } else if ev.id == id_toggle {
                        let _ = tx_menu.send(TrayAction::TogglePause);
                    } else if ev.id == id_data {
                        let _ = tx_menu.send(TrayAction::OpenDataDir);
                    } else if ev.id == id_quit {
                        let _ = tx_menu.send(TrayAction::Quit);
                    }
                }));

                let tx_click = tx;
                TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = ev
                    {
                        let _ = tx_click.send(TrayAction::ShowMain);
                    } else if let TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } = ev
                    {
                        let _ = tx_click.send(TrayAction::ShowMain);
                    }
                }));

                // 使用自定义定时器消息或定期唤醒刷新托盘状态
                let mut msg = MSG::default();
                unsafe {
                    let timer_id = windows::Win32::UI::WindowsAndMessaging::SetTimer(
                        None,
                        0,
                        400,
                        None,
                    );
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                        if let Some(upd) = pending_bg.lock().ok().and_then(|mut g| g.take()) {
                            if let Some(ref t) = tray {
                                let _ = t.set_icon(Some(make_status_icon(upd.status)));
                                let _ = t.set_tooltip(Some(upd.tooltip));
                            }
                        }
                    }
                    if timer_id != 0 {
                        let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(None, timer_id);
                    }
                }
                drop(tray);
            })
            .expect("spawn tray thread");

        let thread_id = tid_rx.recv().unwrap_or(0);
        Self {
            thread_id,
            pending,
            last_status: NetStatus::Paused,
            last_tooltip: String::new(),
        }
    }

    pub fn set_status(&mut self, status: NetStatus, detail: &str) {
        let base = format!("NetDog · {}", status.label());
        let tooltip = if !detail.is_empty() && status != NetStatus::Paused {
            format!("{base}\n{detail}")
        } else {
            base
        };
        if status == self.last_status && tooltip == self.last_tooltip {
            return;
        }
        self.last_status = status;
        self.last_tooltip = tooltip.clone();
        if let Ok(mut g) = self.pending.lock() {
            *g = Some(TrayUpdate { status, tooltip });
        }
    }

    pub fn stop(&self) {
        if self.thread_id != 0 {
            unsafe {
                let _ = PostThreadMessageW(
                    self.thread_id,
                    WM_QUIT,
                    windows::Win32::Foundation::WPARAM(0),
                    windows::Win32::Foundation::LPARAM(0),
                );
            }
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.stop();
    }
}
