//! Windows 置顶网速悬浮条原生窗口（Win32 GDI 双缓冲 + Always-on-Top Z-order 守护）。
//!
//! 为什么悬浮条直接用轻量原生 Win32 窗口（配合 GPUI 主窗口）：
//! - 零 DirectX/GPU 表面额外开销，内存占用 < 200KB；
//! - 直接控制 WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST，
//!   不占任务栏图标、不抢焦点、不闪烁，完美适配 Windows 10/11 任务栏与顶部停靠；
//! - 支持左键自由拖拽（3px 阈值）、双击恢复 GPUI 主窗口、右键原生菜单切换停靠与模式。

use std::ffi::c_void;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse,
    EndPaint, FillRect, Rectangle, SelectObject, SetBkMode, SetTextColor, InvalidateRect,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    FF_DONTCARE, FW_BOLD, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, CLEARTYPE_QUALITY,
    TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY_CURRENT_USER, KEY_READ};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABE_BOTTOM, ABE_TOP, ABM_GETTASKBARPOS, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FindWindowExW, FindWindowW, GetClassNameW, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetSystemMetrics, GetWindow, GetWindowLongPtrW,
    GetWindowRect, IsWindowVisible, KillTimer, LoadCursorW, PostMessageW, RegisterClassW,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, SystemParametersInfoW, TrackPopupMenu, TranslateMessage, CREATESTRUCTW,
    CS_DBLCLKS, GWLP_USERDATA, GWL_EXSTYLE, GW_HWNDPREV, HWND_NOTOPMOST, HWND_TOPMOST, IDC_HAND,
    MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, SM_CXSCREEN, SM_CYSCREEN, SPI_GETWORKAREA, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOREDRAW, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, WM_CLOSE, WM_CREATE, WM_DESTROY,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP, WM_TIMER,
    WM_USER, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::config::{
    ANCHOR_TASKBAR, ANCHOR_TOP_CENTER, ANCHOR_TOP_RIGHT, TASKBAR_MODE_ALWAYS,
    TASKBAR_MODE_MINIMIZED, TASKBAR_MODE_OFF,
};
use crate::monitor::NetStatus;

const WM_SYNC_STATE: u32 = WM_USER + 11;
const TIMER_GUARD: usize = 1;
const BAR_W: i32 = 122;
const BAR_H: i32 = 38;

const CMD_SHOW_MAIN: usize = 1001;
const CMD_TOGGLE_PAUSE: usize = 1002;
const CMD_SNAP_TOP_CENTER: usize = 1003;
const CMD_SNAP_TOP_RIGHT: usize = 1004;
const CMD_SNAP_TASKBAR: usize = 1005;
const CMD_MODE_ALWAYS: usize = 1006;
const CMD_MODE_MINIMIZED: usize = 1007;
const CMD_MODE_OFF: usize = 1008;
const CMD_QUIT: usize = 1009;

#[derive(Debug, Clone)]
pub enum FloatingAction {
    ShowMain,
    TogglePause,
    SavePos(Option<[i32; 2]>),
    SetAnchor(String),
    SetMode(String),
    Quit,
}

#[derive(Debug, Clone)]
pub struct FloatingState {
    pub visible: bool,
    pub status: NetStatus,
    pub rx_text: String,
    pub tx_text: String,
    pub anchor: String,
    pub saved_pos: Option<[i32; 2]>,
    pub hide_on_fullscreen: bool,
    pub reposition: bool,
}

impl Default for FloatingState {
    fn default() -> Self {
        Self {
            visible: true,
            status: NetStatus::Paused,
            rx_text: "0 B/s".to_string(),
            tx_text: "0 B/s".to_string(),
            anchor: ANCHOR_TASKBAR.to_string(),
            saved_pos: None,
            hide_on_fullscreen: false,
            reposition: true,
        }
    }
}

pub fn is_light_taskbar() -> bool {
    let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
        .encode_utf16()
        .collect();
    let val_name: Vec<u16> = "SystemUsesLightTheme\0".encode_utf16().collect();
    let mut hkey = Default::default();
    let ok = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if ok.is_err() {
        return false;
    }
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let q = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            None,
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut size),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    q.is_ok() && data != 0
}

fn screen_and_workarea() -> ((i32, i32), RECT) {
    let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800);
    let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(600);
    let mut wa = RECT {
        left: 0,
        top: 0,
        right: sw,
        bottom: sh - 48,
    };
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut wa as *mut RECT as *mut c_void),
            Default::default(),
        );
    }
    ((sw, sh), wa)
}

fn win_rect(hwnd: HWND) -> Option<RECT> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut r = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
        return None;
    }
    if r.right - r.left <= 0 || r.bottom - r.top <= 0 {
        return None;
    }
    Some(r)
}

pub fn compute_anchor_position(bar_w: i32, bar_h: i32, anchor: &str) -> (i32, i32) {
    let ((sw, sh), wa) = screen_and_workarea();
    if anchor == ANCHOR_TOP_RIGHT {
        return ((sw - bar_w - 16).max(8), 8);
    }
    if anchor == ANCHOR_TOP_CENTER {
        return (((sw - bar_w) / 2).max(8), 6);
    }

    // 任务栏托盘左侧：Shell_TrayWnd + TrayNotifyWnd -> SHAppBarMessage -> 工作区兜底
    let cls_tray: Vec<u16> = "Shell_TrayWnd\0".encode_utf16().collect();
    let cls_notify: Vec<u16> = "TrayNotifyWnd\0".encode_utf16().collect();
    if let Ok(tray) = unsafe { FindWindowW(PCWSTR(cls_tray.as_ptr()), PCWSTR::null()) } {
        if let Some(tr) = win_rect(tray) {
            let tw = tr.right - tr.left;
            let th = tr.bottom - tr.top;
            let notify = unsafe {
                FindWindowExW(
                    tray,
                    HWND::default(),
                    PCWSTR(cls_notify.as_ptr()),
                    PCWSTR::null(),
                )
            }
            .ok()
            .and_then(win_rect);

            if tw >= th {
                let y = tr.top + ((th - bar_h) / 2).max(0);
                let x = if let Some(nr) = notify {
                    if nr.left > tr.left + bar_w + 8 {
                        nr.left - bar_w - 8
                    } else {
                        (tr.right - bar_w - 220).max(tr.left + 8)
                    }
                } else {
                    (tr.right - bar_w - 220).max(tr.left + 8)
                };
                return (x, y);
            } else {
                let x = tr.left + ((tw - bar_w) / 2).max(0);
                let y = if let Some(nr) = notify {
                    if nr.top > tr.top + bar_h + 8 {
                        nr.top - bar_h - 8
                    } else {
                        (tr.bottom - bar_h - 140).max(tr.top + 8)
                    }
                } else {
                    (tr.bottom - bar_h - 140).max(tr.top + 8)
                };
                return (x, y);
            }
        }
    }

    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    if unsafe { SHAppBarMessage(ABM_GETTASKBARPOS, &mut abd) } != 0 {
        let r = abd.rc;
        if r.right - r.left > 0 && r.bottom - r.top > 0 {
            if abd.uEdge == ABE_BOTTOM || abd.uEdge == ABE_TOP {
                let x = (r.right - bar_w - 220).max(r.left + 8);
                let y = r.top + (((r.bottom - r.top) - bar_h) / 2).max(0);
                return (x, y);
            }
            let x = r.left + (((r.right - r.left) - bar_w) / 2).max(0);
            let y = (r.bottom - bar_h - 140).max(r.top + 8);
            return (x, y);
        }
    }

    let tray_h = if sh - wa.bottom >= 24 { sh - wa.bottom } else { 48 };
    let x = (sw - bar_w - 220).max(8);
    let y = (sh - tray_h + ((tray_h - bar_h) / 2).max(0)).max(0);
    (x, y)
}

pub fn clamp_pos(x: i32, y: i32, bar_w: i32, bar_h: i32) -> (i32, i32) {
    let ((sw, sh), _) = screen_and_workarea();
    (x.clamp(0, (sw - bar_w).max(0)), y.clamp(0, (sh - bar_h).max(0)))
}

fn is_shell_class(cls: &str) -> bool {
    matches!(
        cls,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Progman"
            | "WorkerW"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "XamlExplorerHostIslandWindow"
            | "Windows.UI.Core.CoreWindow"
            | "Shell_InputSwitchTopLevelWindow"
            | "TaskListThumbnailWnd"
    )
}

fn class_name_of(hwnd: HWND) -> String {
    let mut buf = [0u16; 64];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..n as usize])
    }
}

fn has_visible_window_above(hwnd: HWND) -> bool {
    let mut cur = hwnd;
    for _ in 0..32 {
        let Ok(prev) = (unsafe { GetWindow(cur, GW_HWNDPREV) }) else {
            return false;
        };
        if prev.0.is_null() {
            return false;
        }
        if unsafe { IsWindowVisible(prev).as_bool() } && class_name_of(prev) != "#32768" {
            return true;
        }
        cur = prev;
    }
    false
}

fn is_fullscreen_foreground(own: HWND) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() || fg == own {
        return false;
    }
    if is_shell_class(&class_name_of(fg)) {
        return false;
    }
    let ex = unsafe { GetWindowLongPtrW(fg, GWL_EXSTYLE) } as u32;
    if (ex & WS_EX_TOOLWINDOW.0) != 0 {
        return false;
    }
    let Some(r) = win_rect(fg) else {
        return false;
    };
    let ((sw, sh), _) = screen_and_workarea();
    r.left <= 0 && r.top <= 0 && r.right >= sw && r.bottom >= sh
}

fn raise_topmost(hwnd: HWND, force_reinsert: bool) {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW;
    unsafe {
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
        if force_reinsert || has_visible_window_above(hwnd) {
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOREDRAW,
            );
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
        }
    }
}

struct WndCtx {
    shared: Arc<Mutex<FloatingState>>,
    tx: Sender<FloatingAction>,
    light: bool,
    menu_open: bool,
    hidden_by_fs: bool,
    dragging: bool,
    drag_moved: bool,
    drag_cursor: POINT,
    drag_origin: (i32, i32),
    ticks: u32,
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

fn paint_bar(hwnd: HWND, ctx: &WndCtx) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        let mut rc = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rc);
        let w = rc.right - rc.left;
        let h = rc.bottom - rc.top;
        let client = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };

        let (bg, border, rx_col, tx_col) = if ctx.light {
            (rgb(238, 242, 246), rgb(203, 213, 225), rgb(2, 132, 199), rgb(5, 150, 105))
        } else {
            (rgb(30, 41, 59), rgb(51, 65, 85), rgb(56, 189, 248), rgb(74, 222, 128))
        };

        let bg_brush = CreateSolidBrush(bg);
        FillRect(hdc, &client, bg_brush);

        let pen = CreatePen(PS_SOLID, 1, border);
        let old_pen = SelectObject(hdc, pen);
        let old_brush = SelectObject(hdc, bg_brush);
        let _ = Rectangle(hdc, 0, 0, w, h);
        SelectObject(hdc, old_pen);
        SelectObject(hdc, old_brush);
        let _ = DeleteObject(pen);
        let _ = DeleteObject(bg_brush);

        let st = ctx.shared.lock().unwrap().clone();
        let dot_col = match st.status {
            NetStatus::Ok => rgb(34, 197, 94),
            NetStatus::Loss => rgb(245, 158, 11),
            NetStatus::Down => rgb(239, 68, 68),
            NetStatus::Paused => rgb(148, 163, 184),
        };
        let dot_brush = CreateSolidBrush(dot_col);
        let dot_pen = CreatePen(PS_SOLID, 1, dot_col);
        let op = SelectObject(hdc, dot_pen);
        let ob = SelectObject(hdc, dot_brush);
        let cy = h / 2;
        let _ = Ellipse(hdc, 8, cy - 3, 15, cy + 4);
        SelectObject(hdc, op);
        SelectObject(hdc, ob);
        let _ = DeleteObject(dot_pen);
        let _ = DeleteObject(dot_brush);

        let face: Vec<u16> = "Consolas\0".encode_utf16().collect();
        let font = CreateFontW(
            -13,
            0,
            0,
            0,
            FW_BOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(face.as_ptr()),
        );
        let old_font = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT);

        let mut rx_rc = RECT {
            left: 18,
            top: 2,
            right: w - 8,
            bottom: h / 2,
        };
        let mut rx_w: Vec<u16> = format!("↓ {}", st.rx_text).encode_utf16().collect();
        SetTextColor(hdc, rx_col);
        DrawTextW(hdc, &mut rx_w, &mut rx_rc, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);

        let mut tx_rc = RECT {
            left: 18,
            top: h / 2,
            right: w - 8,
            bottom: h - 2,
        };
        let mut tx_w: Vec<u16> = format!("↑ {}", st.tx_text).encode_utf16().collect();
        SetTextColor(hdc, tx_col);
        DrawTextW(hdc, &mut tx_w, &mut tx_rc, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);

        SelectObject(hdc, old_font);
        let _ = DeleteObject(font);
        let _ = EndPaint(hwnd, &ps);
    }
}

fn show_context_menu(hwnd: HWND, ctx: &mut WndCtx) {
    ctx.menu_open = true;
    let cmd = unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            ctx.menu_open = false;
            return;
        };
        let Ok(pos_sub) = CreatePopupMenu() else {
            let _ = DestroyMenu(menu);
            ctx.menu_open = false;
            return;
        };
        let Ok(mode_sub) = CreatePopupMenu() else {
            let _ = DestroyMenu(pos_sub);
            let _ = DestroyMenu(menu);
            ctx.menu_open = false;
            return;
        };

        let add = |m, id: usize, text: &str| {
            let w: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
            let _ = AppendMenuW(m, MF_STRING, id, PCWSTR(w.as_ptr()));
        };

        add(menu, CMD_SHOW_MAIN, "显示主窗口");
        add(menu, CMD_TOGGLE_PAUSE, "暂停 / 继续监控");
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        add(pos_sub, CMD_SNAP_TOP_CENTER, "屏幕顶部居中");
        add(pos_sub, CMD_SNAP_TOP_RIGHT, "屏幕右上角");
        add(pos_sub, CMD_SNAP_TASKBAR, "任务栏托盘左侧");
        let pos_lbl: Vec<u16> = "停靠位置\0".encode_utf16().collect();
        let _ = AppendMenuW(menu, MF_POPUP, pos_sub.0 as usize, PCWSTR(pos_lbl.as_ptr()));

        add(mode_sub, CMD_MODE_ALWAYS, "始终置顶显示");
        add(mode_sub, CMD_MODE_MINIMIZED, "仅最小化时显示");
        add(mode_sub, CMD_MODE_OFF, "关闭悬浮网速");
        let mode_lbl: Vec<u16> = "显示模式\0".encode_utf16().collect();
        let _ = AppendMenuW(menu, MF_POPUP, mode_sub.0 as usize, PCWSTR(mode_lbl.as_ptr()));

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        add(menu, CMD_QUIT, "退出 NetDog");

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        )
        .0 as usize;

        let _ = DestroyMenu(menu);
        cmd
    };
    ctx.menu_open = false;

    match cmd {
        CMD_SHOW_MAIN => {
            let _ = ctx.tx.send(FloatingAction::ShowMain);
        }
        CMD_TOGGLE_PAUSE => {
            let _ = ctx.tx.send(FloatingAction::TogglePause);
        }
        CMD_SNAP_TOP_CENTER => {
            let _ = ctx.tx.send(FloatingAction::SetAnchor(ANCHOR_TOP_CENTER.to_string()));
        }
        CMD_SNAP_TOP_RIGHT => {
            let _ = ctx.tx.send(FloatingAction::SetAnchor(ANCHOR_TOP_RIGHT.to_string()));
        }
        CMD_SNAP_TASKBAR => {
            let _ = ctx.tx.send(FloatingAction::SetAnchor(ANCHOR_TASKBAR.to_string()));
        }
        CMD_MODE_ALWAYS => {
            let _ = ctx.tx.send(FloatingAction::SetMode(TASKBAR_MODE_ALWAYS.to_string()));
        }
        CMD_MODE_MINIMIZED => {
            let _ = ctx.tx.send(FloatingAction::SetMode(TASKBAR_MODE_MINIMIZED.to_string()));
        }
        CMD_MODE_OFF => {
            let _ = ctx.tx.send(FloatingAction::SetMode(TASKBAR_MODE_OFF.to_string()));
        }
        CMD_QUIT => {
            let _ = ctx.tx.send(FloatingAction::Quit);
        }
        _ => {}
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if msg == WM_CREATE {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            let _ = SetTimer(hwnd, TIMER_GUARD, 250, None);
            return LRESULT(0);
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WndCtx;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let ctx = &mut *ptr;

        match msg {
            WM_SYNC_STATE => {
                let (vis, repos, anchor, saved) = {
                    let mut g = ctx.shared.lock().unwrap();
                    let r = g.reposition;
                    g.reposition = false;
                    (g.visible, r, g.anchor.clone(), g.saved_pos)
                };
                if repos {
                    let (x, y) = match saved {
                        Some([sx, sy]) => clamp_pos(sx, sy, BAR_W, BAR_H),
                        None => compute_anchor_position(BAR_W, BAR_H, &anchor),
                    };
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        x,
                        y,
                        BAR_W,
                        BAR_H,
                        SWP_NOACTIVATE,
                    );
                }
                if vis {
                    ctx.hidden_by_fs = false;
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    raise_topmost(hwnd, repos);
                    let _ = InvalidateRect(hwnd, None, false);
                } else {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TIMER_GUARD => {
                ctx.ticks = ctx.ticks.wrapping_add(1);
                let (vis, hide_fs) = {
                    let g = ctx.shared.lock().unwrap();
                    (g.visible, g.hide_on_fullscreen)
                };
                if !vis || ctx.menu_open {
                    return LRESULT(0);
                }
                if hide_fs && is_fullscreen_foreground(hwnd) {
                    if !ctx.hidden_by_fs {
                        ctx.hidden_by_fs = true;
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    return LRESULT(0);
                }
                if ctx.hidden_by_fs {
                    ctx.hidden_by_fs = false;
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    raise_topmost(hwnd, true);
                } else if has_visible_window_above(hwnd) {
                    raise_topmost(hwnd, false);
                }
                if ctx.ticks % 8 == 0 {
                    let light = is_light_taskbar();
                    if light != ctx.light {
                        ctx.light = light;
                        let _ = InvalidateRect(hwnd, None, false);
                    }
                }
                LRESULT(0)
            }
            WM_PAINT => {
                paint_bar(hwnd, ctx);
                LRESULT(0)
            }
            WM_LBUTTONDBLCLK => {
                let _ = ctx.tx.send(FloatingAction::ShowMain);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                let r = win_rect(hwnd).unwrap_or_default();
                ctx.dragging = true;
                ctx.drag_moved = false;
                ctx.drag_cursor = pt;
                ctx.drag_origin = (r.left, r.top);
                let _ = SetCapture(hwnd);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                if ctx.dragging {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let dx = pt.x - ctx.drag_cursor.x;
                    let dy = pt.y - ctx.drag_cursor.y;
                    if ctx.drag_moved || dx.abs() >= 3 || dy.abs() >= 3 {
                        ctx.drag_moved = true;
                        let (nx, ny) = clamp_pos(ctx.drag_origin.0 + dx, ctx.drag_origin.1 + dy, BAR_W, BAR_H);
                        let _ = SetWindowPos(hwnd, HWND_TOPMOST, nx, ny, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
                    }
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                if ctx.dragging {
                    ctx.dragging = false;
                    let _ = ReleaseCapture();
                    if ctx.drag_moved {
                        if let Some(r) = win_rect(hwnd) {
                            let _ = ctx.tx.send(FloatingAction::SavePos(Some([r.left, r.top])));
                        }
                    }
                }
                LRESULT(0)
            }
            WM_RBUTTONUP => {
                show_context_menu(hwnd, ctx);
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = KillTimer(hwnd, TIMER_GUARD);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
                windows::Win32::UI::WindowsAndMessaging::PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

pub struct FloatingBarHandle {
    hwnd: isize,
    shared: Arc<Mutex<FloatingState>>,
}

impl FloatingBarHandle {
    pub fn spawn(initial: FloatingState, tx: Sender<FloatingAction>) -> Self {
        let shared = Arc::new(Mutex::new(initial));
        let shared_bg = Arc::clone(&shared);
        let (hwnd_tx, hwnd_rx) = std::sync::mpsc::channel::<isize>();

        thread::Builder::new()
            .name("netdog-floating-bar".to_string())
            .spawn(move || unsafe {
                let hinst = HINSTANCE(GetModuleHandleW(None).unwrap_or_default().0);
                let cls_name: Vec<u16> = "NetDogFloatingSpeedBar\0".encode_utf16().collect();
                let wc = WNDCLASSW {
                    style: CS_DBLCLKS,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinst,
                    hCursor: LoadCursorW(None, IDC_HAND).unwrap_or_default(),
                    lpszClassName: PCWSTR(cls_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);

                let (x, y, vis) = {
                    let g = shared_bg.lock().unwrap();
                    let (px, py) = match g.saved_pos {
                        Some([sx, sy]) => clamp_pos(sx, sy, BAR_W, BAR_H),
                        None => compute_anchor_position(BAR_W, BAR_H, &g.anchor),
                    };
                    (px, py, g.visible)
                };

                let ctx = Box::new(WndCtx {
                    shared: shared_bg,
                    tx,
                    light: is_light_taskbar(),
                    menu_open: false,
                    hidden_by_fs: false,
                    dragging: false,
                    drag_moved: false,
                    drag_cursor: POINT::default(),
                    drag_origin: (x, y),
                    ticks: 0,
                });
                let ctx_ptr = Box::into_raw(ctx) as *const c_void;

                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    PCWSTR(cls_name.as_ptr()),
                    PCWSTR::null(),
                    WS_POPUP,
                    x,
                    y,
                    BAR_W,
                    BAR_H,
                    None,
                    None,
                    hinst,
                    Some(ctx_ptr),
                )
                .unwrap_or_default();

                let _ = hwnd_tx.send(hwnd.0 as isize);
                if hwnd.0.is_null() {
                    drop(Box::from_raw(ctx_ptr as *mut WndCtx));
                    return;
                }
                if vis {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    raise_topmost(hwnd, true);
                }
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .expect("spawn floating bar thread");

        let hwnd = hwnd_rx.recv().unwrap_or(0);
        Self { hwnd, shared }
    }

    pub fn update_speed(&self, status: NetStatus, rx_text: String, tx_text: String) {
        {
            let mut g = self.shared.lock().unwrap();
            if g.status == status && g.rx_text == rx_text && g.tx_text == tx_text {
                return;
            }
            g.status = status;
            g.rx_text = rx_text;
            g.tx_text = tx_text;
        }
        self.notify();
    }

    pub fn configure(
        &self,
        visible: bool,
        anchor: String,
        saved_pos: Option<[i32; 2]>,
        hide_on_fullscreen: bool,
        reposition: bool,
    ) {
        {
            let mut g = self.shared.lock().unwrap();
            g.visible = visible;
            g.anchor = anchor;
            g.saved_pos = saved_pos;
            g.hide_on_fullscreen = hide_on_fullscreen;
            if reposition {
                g.reposition = true;
            }
        }
        self.notify();
    }

    fn notify(&self) {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(self.hwnd as *mut c_void),
                    WM_SYNC_STATE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    pub fn close(&self) {
        if self.hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(self.hwnd as *mut c_void),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

impl Drop for FloatingBarHandle {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_and_clamp_stay_within_screen() {
        let ((sw, sh), _) = screen_and_workarea();
        for anchor in [ANCHOR_TASKBAR, ANCHOR_TOP_CENTER, ANCHOR_TOP_RIGHT] {
            let (x, y) = compute_anchor_position(BAR_W, BAR_H, anchor);
            let (cx, cy) = clamp_pos(x, y, BAR_W, BAR_H);
            assert!(cx >= 0 && cx <= sw - BAR_W, "anchor={anchor} cx={cx}");
            assert!(cy >= 0 && cy <= sh - BAR_H, "anchor={anchor} cy={cy}");
        }
        assert_eq!(clamp_pos(-50, -20, BAR_W, BAR_H), (0, 0));
        let (mx, my) = clamp_pos(999_999, 999_999, BAR_W, BAR_H);
        assert_eq!((mx, my), ((sw - BAR_W).max(0), (sh - BAR_H).max(0)));
    }
}
