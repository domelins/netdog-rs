//! NetDog (Rust + GPUI) 入口：单实例互斥锁（支持 --minimized 与 --wait-mutex）、全局 panic 日志与 GPUI 应用启动。

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app_traffic;
mod config;
mod format;
mod monitor;
mod pinger;
mod speed;
mod storage;
mod taskbar;
mod tray;
mod ui;

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use gpui_kit::*;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};

static MUTEX_HANDLE: Mutex<Option<isize>> = Mutex::new(None);

fn acquire_single_instance(wait_secs: f64) -> bool {
    let name: Vec<u16> = "Local\\NetDog.SingleInstance\0".encode_utf16().collect();
    let deadline = Instant::now() + Duration::from_secs_f64(wait_secs.max(0.0));
    loop {
        let Ok(handle) = (unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }) else {
            return true;
        };
        let err = unsafe { GetLastError() };
        if err != ERROR_ALREADY_EXISTS {
            *MUTEX_HANDLE.lock().unwrap() = Some(handle.0 as isize);
            return true;
        }
        unsafe {
            let _ = CloseHandle(handle);
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn release_single_instance() {
    if let Some(raw) = MUTEX_HANDLE.lock().unwrap().take() {
        unsafe {
            let _ = CloseHandle(HANDLE(raw as *mut _));
        }
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(config::log_path())
        {
            let _ = writeln!(f, "[PANIC] {info}");
        }
    }));
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let start_minimized = args.iter().any(|a| a == "--minimized");
    let wait_mutex = args.iter().any(|a| a == "--wait-mutex");

    if !acquire_single_instance(if wait_mutex { 6.0 } else { 0.0 }) {
        let msg: Vec<u16> = "NetDog 已经在运行中。\0".encode_utf16().collect();
        let title: Vec<u16> = "NetDog\0".encode_utf16().collect();
        unsafe {
            MessageBoxW(
                None,
                PCWSTR(msg.as_ptr()),
                PCWSTR(title.as_ptr()),
                MB_OK | MB_ICONINFORMATION,
            );
        }
        return;
    }

    install_panic_hook();

    let cfg = config::Config::load();
    let effective_minimized = start_minimized || cfg.start_minimized;
    let storage = storage::Storage::open(&config::db_path()).expect("open sqlite storage");

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx: &mut App| {
            gpui_kit::init(cx);
            let bounds = Bounds::centered(None, size(px(1140.), px(740.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(920.), px(600.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("NetDog - 网络丢包与网速监控".into()),
                    ..Default::default()
                }),
                show: !effective_minimized,
                ..Default::default()
            };

            let _ = gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| ui::NetDogView::new(cfg, storage, effective_minimized, window, cx))
            });
        });

    release_single_instance();
}
