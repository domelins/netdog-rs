//! Windows 原生按应用（进程）流量与活跃连接监控。
//!
//! 1. ETW 内核跟踪：订阅 Microsoft-Windows-Kernel-Network (TCP/UDP IPv4/IPv6 Send/Recv)。
//! 2. 活跃连接表：GetExtendedTcpTable / GetExtendedUdpTable (IPv4 + IPv6)。
//! 3. 进程名与路径：CreateToolhelp32Snapshot + QueryFullProcessImageNameW。
//! 4. 一键管理员提权：ShellExecuteW("runas") + --wait-mutex 平滑接管。

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP_STATE_LISTEN, TCP_TABLE_OWNER_PID_ALL,
    UDP_TABLE_OWNER_PID,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows::Win32::System::Diagnostics::Etw::{
    CloseTrace, ControlTraceW, EnableTraceEx2, OpenTraceW, ProcessTrace, StartTraceW,
    CONTROLTRACE_HANDLE, EVENT_CONTROL_CODE_ENABLE_PROVIDER, EVENT_RECORD,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, PROCESSTRACE_HANDLE, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, WNODE_FLAG_TRACED_GUID,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const SESSION_NAME: &str = "NetDog-Rs-AppTraffic-ETW";
const KERNEL_NETWORK_GUID: GUID = GUID::from_u128(0x7dd42a49_5329_4832_8dfd_43d979153a88);
const KEYWORD_IPV4_IPV6: u64 = 0x30;
const TRACE_LEVEL_INFORMATION: u8 = 4;
const MAX_SAMPLE_GAP: f64 = 30.0;
const IPV6_LOOPBACK: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EtwStatus {
    Stopped,
    Running,
    NeedAdmin,
    Error,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AppTrafficRow {
    pub name: String,
    pub path: String,
    pub pids: usize,
    pub tcp_conns: u32,
    pub udp_conns: u32,
    pub conns: u32,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub peak_rx_bps: f64,
    pub peak_tx_bps: f64,
    pub session_rx: u64,
    pub session_tx: u64,
    pub last_active: f64,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AppTrafficSnapshot {
    pub etw_status: EtwStatus,
    pub etw_error: String,
    pub is_admin: bool,
    pub ignore_loopback: bool,
    pub apps: Vec<AppTrafficRow>,
}

impl Default for AppTrafficSnapshot {
    fn default() -> Self {
        Self {
            etw_status: EtwStatus::Stopped,
            etw_error: String::new(),
            is_admin: false,
            ignore_loopback: false,
            apps: Vec::new(),
        }
    }
}

pub fn is_admin() -> bool {
    unsafe { IsUserAnAdmin().as_bool() }
}

pub fn relaunch_as_admin(minimized: bool) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut args = vec!["--wait-mutex"];
    if minimized {
        args.push("--minimized");
    }
    let params = args.join(" ");
    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let exe_w: Vec<u16> = exe.to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let params_w: Vec<u16> = params.encode_utf16().chain(Some(0)).collect();
    let cwd_w: Vec<u16> = exe
        .parent()
        .map(|p| p.to_string_lossy().encode_utf16().chain(Some(0)).collect())
        .unwrap_or_else(|| vec![0]);

    let rc = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR(params_w.as_ptr()),
            PCWSTR(cwd_w.as_ptr()),
            SW_SHOWNORMAL,
        )
    };
    (rc.0 as isize) > 32
}

/// 解析 Microsoft-Windows-Kernel-Network 事件载荷：(is_rx, pid, size_bytes, is_loopback)。
pub fn parse_network_event(
    event_id: u16,
    payload: &[u8],
    header_pid: u32,
) -> Option<(bool, u32, u64, bool)> {
    let (is_rx, is_ipv4) = match event_id {
        10 | 42 => (false, true),
        11 | 43 => (true, true),
        26 | 58 => (false, false),
        27 | 59 => (true, false),
        _ => return None,
    };
    if payload.len() < 8 {
        return None;
    }
    let mut pid = u32::from_le_bytes(payload[0..4].try_into().ok()?);
    let size = u32::from_le_bytes(payload[4..8].try_into().ok()?) as u64;
    if pid == 0 && header_pid != 0 && header_pid != u32::MAX {
        pid = header_pid;
    }
    if size == 0 {
        return None;
    }
    let is_loopback = if is_ipv4 {
        payload.len() >= 16 && payload[8] == 127 && payload[12] == 127
    } else {
        payload.len() >= 40 && payload[8..24] == IPV6_LOOPBACK && payload[24..40] == IPV6_LOOPBACK
    };
    Some((is_rx, pid, size, is_loopback))
}

fn utf16_cstr(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..len]).trim().to_string()
}

pub fn snapshot_processes() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    map.insert(0, "System Idle".to_string());
    map.insert(4, "System".to_string());
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return map;
    };
    if snap == INVALID_HANDLE_VALUE {
        return map;
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe {
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                let name = utf16_cstr(&entry.szExeFile);
                if !name.is_empty() {
                    map.insert(entry.th32ProcessID, name);
                }
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
    }
    map
}

fn query_process_path(pid: u32) -> String {
    if pid <= 4 {
        return String::new();
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return String::new();
    };
    let mut buf = vec![0u16; 512];
    let mut len = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok.is_ok() && len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

pub fn snapshot_connections() -> HashMap<u32, (u32, u32)> {
    let mut counts: HashMap<u32, (u32, u32)> = HashMap::new();

    // TCP IPv4 (24B rows: state @ +0, pid @ +20)
    if let Some(raw) = read_tcp_table(AF_INET.0 as u32) {
        if raw.len() >= 4 {
            let n = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
            let limit = n.min((raw.len() - 4) / 24);
            for i in 0..limit {
                let off = 4 + i * 24;
                let state = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
                if state == MIB_TCP_STATE_LISTEN.0 as u32 {
                    continue;
                }
                let pid = u32::from_le_bytes(raw[off + 20..off + 24].try_into().unwrap());
                counts.entry(pid).or_insert((0, 0)).0 += 1;
            }
        }
    }

    // TCP IPv6 (56B rows: state @ +48, pid @ +52)
    if let Some(raw) = read_tcp_table(AF_INET6.0 as u32) {
        if raw.len() >= 4 {
            let n = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
            let limit = n.min((raw.len() - 4) / 56);
            for i in 0..limit {
                let off = 4 + i * 56;
                let state = u32::from_le_bytes(raw[off + 48..off + 52].try_into().unwrap());
                if state == MIB_TCP_STATE_LISTEN.0 as u32 {
                    continue;
                }
                let pid = u32::from_le_bytes(raw[off + 52..off + 56].try_into().unwrap());
                counts.entry(pid).or_insert((0, 0)).0 += 1;
            }
        }
    }

    // UDP IPv4 (12B rows: pid @ +8)
    if let Some(raw) = read_udp_table(AF_INET.0 as u32) {
        if raw.len() >= 4 {
            let n = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
            let limit = n.min((raw.len() - 4) / 12);
            for i in 0..limit {
                let off = 4 + i * 12;
                let pid = u32::from_le_bytes(raw[off + 8..off + 12].try_into().unwrap());
                counts.entry(pid).or_insert((0, 0)).1 += 1;
            }
        }
    }

    // UDP IPv6 (28B rows: pid @ +24)
    if let Some(raw) = read_udp_table(AF_INET6.0 as u32) {
        if raw.len() >= 4 {
            let n = u32::from_le_bytes(raw[0..4].try_into().unwrap()) as usize;
            let limit = n.min((raw.len() - 4) / 28);
            for i in 0..limit {
                let off = 4 + i * 28;
                let pid = u32::from_le_bytes(raw[off + 24..off + 28].try_into().unwrap());
                counts.entry(pid).or_insert((0, 0)).1 += 1;
            }
        }
    }

    counts
}

fn read_tcp_table(af: u32) -> Option<Vec<u8>> {
    let mut size = 0u32;
    let res = unsafe { GetExtendedTcpTable(None, &mut size, false, af, TCP_TABLE_OWNER_PID_ALL, 0) };
    if res != 122 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size as usize + 64];
    let mut size2 = buf.len() as u32;
    let res2 = unsafe {
        GetExtendedTcpTable(
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut size2,
            false,
            af,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        )
    };
    if res2 != 0 {
        return None;
    }
    buf.truncate(size2 as usize);
    Some(buf)
}

fn read_udp_table(af: u32) -> Option<Vec<u8>> {
    let mut size = 0u32;
    let res = unsafe { GetExtendedUdpTable(None, &mut size, false, af, UDP_TABLE_OWNER_PID, 0) };
    if res != 122 || size < 4 {
        return None;
    }
    let mut buf = vec![0u8; size as usize + 64];
    let mut size2 = buf.len() as u32;
    let res2 = unsafe {
        GetExtendedUdpTable(
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut size2,
            false,
            af,
            UDP_TABLE_OWNER_PID,
            0,
        )
    };
    if res2 != 0 {
        return None;
    }
    buf.truncate(size2 as usize);
    Some(buf)
}

// ---------------------------------------------------------------- ETW 采集器

// (rx, tx, rx_loopback, tx_loopback)
type PendingMap = HashMap<u32, [u64; 4]>;

fn build_trace_props(session_name: &str) -> Vec<u8> {
    let name_w: Vec<u16> = session_name.encode_utf16().chain(Some(0)).collect();
    let prop_size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>();
    let total = prop_size + name_w.len() * 2 + 64;
    let mut buf = vec![0u8; total];
    unsafe {
        let props = &mut *(buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES);
        props.Wnode.BufferSize = total as u32;
        props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        props.Wnode.ClientContext = 1;
        props.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        props.BufferSize = 64;
        props.MinimumBuffers = 4;
        props.MaximumBuffers = 32;
        props.FlushTimer = 1;
        props.LoggerNameOffset = prop_size as u32;
        std::ptr::copy_nonoverlapping(
            name_w.as_ptr() as *const u8,
            buf.as_mut_ptr().add(prop_size),
            name_w.len() * 2,
        );
    }
    buf
}

unsafe extern "system" fn etw_event_callback(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    let rec = unsafe { &*record };
    if rec.UserContext.is_null() || rec.UserData.is_null() || rec.UserDataLength < 8 {
        return;
    }
    let event_id = rec.EventHeader.EventDescriptor.Id;
    let len = (rec.UserDataLength as usize).min(40);
    let payload = unsafe { std::slice::from_raw_parts(rec.UserData as *const u8, len) };
    let Some((is_rx, pid, size, is_lb)) =
        parse_network_event(event_id, payload, rec.EventHeader.ProcessId)
    else {
        return;
    };
    let pending = unsafe { &*(rec.UserContext as *const Mutex<PendingMap>) };
    if let Ok(mut guard) = pending.lock() {
        let slot = guard.entry(pid).or_insert([0; 4]);
        if is_rx {
            slot[0] += size;
            if is_lb {
                slot[2] += size;
            }
        } else {
            slot[1] += size;
            if is_lb {
                slot[3] += size;
            }
        }
    }
}

pub struct EtwNetworkCollector {
    session_name: String,
    pub status: EtwStatus,
    pub error_detail: String,
    pending: Arc<Mutex<PendingMap>>,
    session_handle: u64,
    trace_handle: u64,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl EtwNetworkCollector {
    pub fn new() -> Self {
        Self {
            session_name: SESSION_NAME.to_string(),
            status: EtwStatus::Stopped,
            error_detail: String::new(),
            pending: Arc::new(Mutex::new(HashMap::new())),
            session_handle: 0,
            trace_handle: u64::MAX,
            running: Arc::new(AtomicBool::new(false)),
            thread: None,
        }
    }

    pub fn start(&mut self) -> EtwStatus {
        if self.running.load(Ordering::Relaxed) {
            return self.status;
        }
        let name_w: Vec<u16> = self.session_name.encode_utf16().chain(Some(0)).collect();
        let mut props = build_trace_props(&self.session_name);
        let mut handle = CONTROLTRACE_HANDLE::default();
        let mut res = unsafe {
            StartTraceW(
                &mut handle,
                PCWSTR(name_w.as_ptr()),
                props.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
            )
        };
        if res == ERROR_ALREADY_EXISTS {
            let mut stop_props = build_trace_props(&self.session_name);
            unsafe {
                let _ = ControlTraceW(
                    CONTROLTRACE_HANDLE::default(),
                    PCWSTR(name_w.as_ptr()),
                    stop_props.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
                    EVENT_TRACE_CONTROL_STOP,
                );
            }
            props = build_trace_props(&self.session_name);
            handle = CONTROLTRACE_HANDLE::default();
            res = unsafe {
                StartTraceW(
                    &mut handle,
                    PCWSTR(name_w.as_ptr()),
                    props.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
                )
            };
        }

        if res == ERROR_ACCESS_DENIED {
            self.status = EtwStatus::NeedAdmin;
            self.error_detail = "需要管理员权限".to_string();
            return self.status;
        }
        if res.0 != 0 {
            self.status = EtwStatus::Error;
            self.error_detail = format!("StartTraceW 失败 (错误码 {})", res.0);
            return self.status;
        }

        self.session_handle = handle.Value;
        let en = unsafe {
            EnableTraceEx2(
                handle,
                &KERNEL_NETWORK_GUID,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_INFORMATION,
                KEYWORD_IPV4_IPV6,
                0,
                0,
                None,
            )
        };
        if en.0 != 0 {
            self.stop_session_only();
            if en == ERROR_ACCESS_DENIED {
                self.status = EtwStatus::NeedAdmin;
                self.error_detail = "需要管理员权限".to_string();
            } else {
                self.status = EtwStatus::Error;
                self.error_detail = format!("EnableTraceEx2 失败 ({})", en.0);
            }
            return self.status;
        }

        let mut name_mut = name_w;
        let pending_clone = Arc::clone(&self.pending);
        let ctx_ptr = Arc::as_ptr(&pending_clone) as *mut c_void;

        let mut logfile = EVENT_TRACE_LOGFILEW::default();
        logfile.LoggerName = PWSTR(name_mut.as_mut_ptr());
        logfile.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        logfile.Anonymous2.EventRecordCallback = Some(etw_event_callback);
        logfile.Context = ctx_ptr;

        let trace_h = unsafe { OpenTraceW(&mut logfile) };
        if trace_h.Value == u64::MAX {
            self.stop_session_only();
            self.status = EtwStatus::Error;
            self.error_detail = "OpenTraceW 失败".to_string();
            return self.status;
        }

        self.trace_handle = trace_h.Value;
        self.running.store(true, Ordering::Relaxed);
        self.status = EtwStatus::Running;
        self.error_detail.clear();

        let run_flag = Arc::clone(&self.running);
        let th_val = trace_h.Value;
        self.thread = Some(
            thread::Builder::new()
                .name("netdog-etw".to_string())
                .spawn(move || {
                    let _keep_alive = pending_clone;
                    let handles = [PROCESSTRACE_HANDLE { Value: th_val }];
                    unsafe {
                        let _ = ProcessTrace(&handles, None, None);
                    }
                    run_flag.store(false, Ordering::Relaxed);
                })
                .expect("spawn etw thread"),
        );

        self.status
    }

    pub fn drain(&self) -> PendingMap {
        let Ok(mut guard) = self.pending.lock() else {
            return HashMap::new();
        };
        std::mem::take(&mut *guard)
    }

    fn stop_session_only(&mut self) {
        if self.session_handle == 0 {
            return;
        }
        let name_w: Vec<u16> = self.session_name.encode_utf16().chain(Some(0)).collect();
        let mut stop_props = build_trace_props(&self.session_name);
        unsafe {
            let _ = ControlTraceW(
                CONTROLTRACE_HANDLE {
                    Value: self.session_handle,
                },
                PCWSTR(name_w.as_ptr()),
                stop_props.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES,
                EVENT_TRACE_CONTROL_STOP,
            );
        }
        self.session_handle = 0;
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        self.stop_session_only();
        if self.trace_handle != u64::MAX {
            unsafe {
                let _ = CloseTrace(PROCESSTRACE_HANDLE {
                    Value: self.trace_handle,
                });
            }
            self.trace_handle = u64::MAX;
        }
        if let Some(th) = self.thread.take() {
            let _ = th.join();
        }
        if self.status == EtwStatus::Running {
            self.status = EtwStatus::Stopped;
        }
    }
}

impl Drop for EtwNetworkCollector {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------- 应用聚合追踪器

struct AppState {
    name: String,
    path: String,
    session_rx: u64,
    session_tx: u64,
    peak_rx_bps: f64,
    peak_tx_bps: f64,
    rx_bps: f64,
    tx_bps: f64,
    pids: usize,
    tcp_conns: u32,
    udp_conns: u32,
    last_active: f64,
}

pub struct AppTrafficTracker {
    collector: EtwNetworkCollector,
    pub ignore_loopback: bool,
    last_ts: Option<f64>,
    pid_name_cache: HashMap<u32, String>,
    path_cache: HashMap<String, String>,
    apps: HashMap<String, AppState>,
    admin: bool,
}

impl AppTrafficTracker {
    pub fn new(ignore_loopback: bool) -> Self {
        Self {
            collector: EtwNetworkCollector::new(),
            ignore_loopback,
            last_ts: None,
            pid_name_cache: HashMap::new(),
            path_cache: HashMap::new(),
            apps: HashMap::new(),
            admin: is_admin(),
        }
    }

    pub fn start(&mut self) -> EtwStatus {
        self.last_ts = None;
        self.collector.start()
    }

    pub fn stop(&mut self) {
        self.collector.stop();
    }

    pub fn reset_baseline(&mut self) {
        let _ = self.collector.drain();
        self.last_ts = None;
    }

    pub fn reset_session(&mut self) {
        self.apps.clear();
        let _ = self.collector.drain();
    }

    pub fn set_ignore_loopback(&mut self, flag: bool) {
        self.ignore_loopback = flag;
    }

    fn resolve_name(&mut self, pid: u32, live_procs: &HashMap<u32, String>) -> String {
        if let Some(n) = live_procs.get(&pid) {
            self.pid_name_cache.insert(pid, n.clone());
            return n.clone();
        }
        if let Some(n) = self.pid_name_cache.get(&pid) {
            return n.clone();
        }
        match pid {
            0 => "System Idle".to_string(),
            4 => "System".to_string(),
            _ => format!("PID {pid}"),
        }
    }

    fn ensure_path(&mut self, key: &str, pid: u32) -> String {
        if let Some(p) = self.path_cache.get(key) {
            return p.clone();
        }
        let path = query_process_path(pid);
        if !path.is_empty() {
            self.path_cache.insert(key.to_string(), path.clone());
        }
        path
    }

    pub fn sample(
        &mut self,
        mono_sec: f64,
    ) -> (AppTrafficSnapshot, HashMap<String, (u64, u64, f64, f64)>) {
        let raw_bytes = self.collector.drain();
        let live_procs = snapshot_processes();
        let live_conns = snapshot_connections();
        self.sample_with(mono_sec, raw_bytes, &live_procs, &live_conns)
    }

    pub fn sample_with(
        &mut self,
        mono_sec: f64,
        raw_bytes: PendingMap,
        live_procs: &HashMap<u32, String>,
        live_conns: &HashMap<u32, (u32, u32)>,
    ) -> (AppTrafficSnapshot, HashMap<String, (u64, u64, f64, f64)>) {
        let dt = self.last_ts.map(|p| mono_sec - p).unwrap_or(0.0);
        self.last_ts = Some(mono_sec);
        let valid_dt = dt > 0.0 && dt <= MAX_SAMPLE_GAP;

        if self.pid_name_cache.len() > 2048 {
            self.pid_name_cache = live_procs.clone();
        }

        let mut app_rx: HashMap<String, u64> = HashMap::new();
        let mut app_tx: HashMap<String, u64> = HashMap::new();
        let mut app_display: HashMap<String, String> = HashMap::new();
        let mut app_sample_pid: HashMap<String, u32> = HashMap::new();
        let mut app_pids: HashMap<String, HashSet<u32>> = HashMap::new();
        let mut app_tcp: HashMap<String, u32> = HashMap::new();
        let mut app_udp: HashMap<String, u32> = HashMap::new();

        for (&pid, &(tcp_c, udp_c)) in live_conns {
            let name = self.resolve_name(pid, live_procs);
            let key = name.to_lowercase();
            app_display.entry(key.clone()).or_insert(name);
            app_sample_pid.entry(key.clone()).or_insert(pid);
            app_pids.entry(key.clone()).or_default().insert(pid);
            *app_tcp.entry(key.clone()).or_insert(0) += tcp_c;
            *app_udp.entry(key).or_insert(0) += udp_c;
        }

        if valid_dt {
            for (pid, [rx_b, tx_b, rx_lb, tx_lb]) in raw_bytes {
                let rx_eff = if self.ignore_loopback {
                    rx_b.saturating_sub(rx_lb)
                } else {
                    rx_b
                };
                let tx_eff = if self.ignore_loopback {
                    tx_b.saturating_sub(tx_lb)
                } else {
                    tx_b
                };
                if rx_eff == 0 && tx_eff == 0 {
                    continue;
                }
                let name = self.resolve_name(pid, live_procs);
                let key = name.to_lowercase();
                app_display.entry(key.clone()).or_insert(name);
                app_sample_pid.entry(key.clone()).or_insert(pid);
                app_pids.entry(key.clone()).or_default().insert(pid);
                *app_rx.entry(key.clone()).or_insert(0) += rx_eff;
                *app_tx.entry(key).or_insert(0) += tx_eff;
            }
        }

        for (&pid, name) in live_procs {
            let key = name.to_lowercase();
            if app_display.contains_key(&key) || self.apps.contains_key(&key) {
                app_pids.entry(key.clone()).or_default().insert(pid);
                app_sample_pid.entry(key).or_insert(pid);
            }
        }

        let wall_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);

        let all_keys: HashSet<String> = self
            .apps
            .keys()
            .cloned()
            .chain(app_display.keys().cloned())
            .collect();

        let mut deltas_for_db: HashMap<String, (u64, u64, f64, f64)> = HashMap::new();

        for key in all_keys {
            let pid0 = app_sample_pid.get(&key).copied().unwrap_or(0);
            if !self.apps.contains_key(&key) {
                let disp = app_display.get(&key).cloned().unwrap_or_else(|| key.clone());
                let path = self.ensure_path(&key, pid0);
                self.apps.insert(
                    key.clone(),
                    AppState {
                        name: disp,
                        path,
                        session_rx: 0,
                        session_tx: 0,
                        peak_rx_bps: 0.0,
                        peak_tx_bps: 0.0,
                        rx_bps: 0.0,
                        tx_bps: 0.0,
                        pids: 0,
                        tcp_conns: 0,
                        udp_conns: 0,
                        last_active: wall_now,
                    },
                );
            } else if self.apps.get(&key).is_some_and(|s| s.path.is_empty()) && pid0 > 4 {
                let path = self.ensure_path(&key, pid0);
                if let Some(st) = self.apps.get_mut(&key) {
                    st.path = path;
                }
            }

            let d_rx = app_rx.get(&key).copied().unwrap_or(0);
            let d_tx = app_tx.get(&key).copied().unwrap_or(0);
            let rx_bps = if valid_dt && d_rx > 0 { d_rx as f64 / dt } else { 0.0 };
            let tx_bps = if valid_dt && d_tx > 0 { d_tx as f64 / dt } else { 0.0 };
            let tcp_c = app_tcp.get(&key).copied().unwrap_or(0);
            let udp_c = app_udp.get(&key).copied().unwrap_or(0);
            let pid_cnt = app_pids.get(&key).map(|s| s.len()).unwrap_or(0);

            if let Some(st) = self.apps.get_mut(&key) {
                st.rx_bps = rx_bps;
                st.tx_bps = tx_bps;
                st.session_rx += d_rx;
                st.session_tx += d_tx;
                if rx_bps > st.peak_rx_bps {
                    st.peak_rx_bps = rx_bps;
                }
                if tx_bps > st.peak_tx_bps {
                    st.peak_tx_bps = tx_bps;
                }
                st.pids = pid_cnt;
                st.tcp_conns = tcp_c;
                st.udp_conns = udp_c;
                if d_rx > 0 || d_tx > 0 || tcp_c > 0 || udp_c > 0 {
                    st.last_active = wall_now;
                }
                if d_rx > 0 || d_tx > 0 {
                    deltas_for_db.insert(st.name.clone(), (d_rx, d_tx, rx_bps, tx_bps));
                }
            }
        }

        let mut apps_list: Vec<AppTrafficRow> = self
            .apps
            .values()
            .map(|st| AppTrafficRow {
                name: st.name.clone(),
                path: st.path.clone(),
                pids: st.pids,
                tcp_conns: st.tcp_conns,
                udp_conns: st.udp_conns,
                conns: st.tcp_conns + st.udp_conns,
                rx_bps: st.rx_bps,
                tx_bps: st.tx_bps,
                peak_rx_bps: st.peak_rx_bps,
                peak_tx_bps: st.peak_tx_bps,
                session_rx: st.session_rx,
                session_tx: st.session_tx,
                last_active: st.last_active,
            })
            .collect();

        apps_list.sort_by(|a, b| {
            (b.rx_bps + b.tx_bps)
                .total_cmp(&(a.rx_bps + a.tx_bps))
                .then_with(|| (b.session_rx + b.session_tx).cmp(&(a.session_rx + a.session_tx)))
                .then_with(|| b.conns.cmp(&a.conns))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        let snap = AppTrafficSnapshot {
            etw_status: self.collector.status,
            etw_error: self.collector.error_detail.clone(),
            is_admin: self.admin,
            ignore_loopback: self.ignore_loopback,
            apps: apps_list,
        };
        (snap, deltas_for_db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ipv4_ipv6_loopback() {
        let mut p = Vec::new();
        p.extend_from_slice(&1234u32.to_le_bytes());
        p.extend_from_slice(&1500u32.to_le_bytes());
        p.extend_from_slice(&[8, 8, 8, 8, 192, 168, 1, 2]);
        assert_eq!(parse_network_event(11, &p, 0), Some((true, 1234, 1500, false)));

        let mut plb = Vec::new();
        plb.extend_from_slice(&5678u32.to_le_bytes());
        plb.extend_from_slice(&512u32.to_le_bytes());
        plb.extend_from_slice(&[127, 0, 0, 1, 127, 0, 0, 1]);
        assert_eq!(parse_network_event(42, &plb, 0), Some((false, 5678, 512, true)));

        let mut pv6 = Vec::new();
        pv6.extend_from_slice(&0u32.to_le_bytes());
        pv6.extend_from_slice(&2048u32.to_le_bytes());
        pv6.extend_from_slice(&IPV6_LOOPBACK);
        pv6.extend_from_slice(&IPV6_LOOPBACK);
        assert_eq!(parse_network_event(26, &pv6, 999), Some((false, 999, 2048, true)));

        assert_eq!(parse_network_event(12, &p, 0), None);
    }

    #[test]
    fn tracker_aggregates_multi_pid_apps() {
        let mut tracker = AppTrafficTracker::new(false);
        let procs: HashMap<u32, String> = [
            (100, "chrome.exe".to_string()),
            (101, "chrome.exe".to_string()),
            (200, "Code.exe".to_string()),
        ]
        .into_iter()
        .collect();
        let conns: HashMap<u32, (u32, u32)> = [(100, (3, 1)), (101, (2, 0)), (200, (4, 2))]
            .into_iter()
            .collect();

        let _ = tracker.sample_with(10.0, HashMap::new(), &procs, &conns);
        let mut raw = HashMap::new();
        raw.insert(100, [4000, 1000, 1000, 200]);
        raw.insert(101, [2000, 500, 0, 0]);
        let (snap, deltas) = tracker.sample_with(12.0, raw, &procs, &conns);
        let chrome = snap.apps.iter().find(|a| a.name == "chrome.exe").unwrap();
        assert_eq!(chrome.pids, 2);
        assert_eq!(chrome.conns, 6);
        assert!((chrome.rx_bps - 3000.0).abs() < 1e-6);
        assert!((chrome.tx_bps - 750.0).abs() < 1e-6);
        assert_eq!(deltas.get("chrome.exe").unwrap().0, 6000);
    }
}
