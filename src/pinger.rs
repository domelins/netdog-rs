//! Windows 原生 ICMP 探测与默认网关识别（iphlpapi.dll IcmpSendEcho + GetBestRoute）。
//!
//! 线程局部复用 ICMP 句柄，零子进程、无需管理员权限。

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::net::{Ipv4Addr, ToSocketAddrs};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::NetworkManagement::IpHelper::{
    GetBestRoute, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho, ICMP_ECHO_REPLY, MIB_IPFORWARDROW,
};

const PAYLOAD: &[u8] = b"netdog-rs";
const IP_SUCCESS: u32 = 0;

struct DnsEntry {
    ts: Instant,
    addr: Option<u32>,
}

static DNS_CACHE: LazyLock<Mutex<HashMap<String, DnsEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct ThreadIcmpHandle {
    handle: Cell<Option<HANDLE>>,
}

impl ThreadIcmpHandle {
    fn new() -> Self {
        Self {
            handle: Cell::new(None),
        }
    }

    fn get(&self) -> Option<HANDLE> {
        if let Some(h) = self.handle.get() {
            return Some(h);
        }
        let h = unsafe { IcmpCreateFile() }.ok()?;
        if h.is_invalid() || h == INVALID_HANDLE_VALUE {
            return None;
        }
        self.handle.set(Some(h));
        Some(h)
    }

    fn invalidate(&self) {
        if let Some(h) = self.handle.take() {
            unsafe {
                let _ = IcmpCloseHandle(h);
            }
        }
    }
}

impl Drop for ThreadIcmpHandle {
    fn drop(&mut self) {
        self.invalidate();
    }
}

thread_local! {
    static TLS_ICMP: ThreadIcmpHandle = ThreadIcmpHandle::new();
}

fn ipv4_to_u32_le(ip: Ipv4Addr) -> u32 {
    u32::from_le_bytes(ip.octets())
}

fn u32_le_to_ipv4(val: u32) -> Ipv4Addr {
    Ipv4Addr::from(val.to_le_bytes())
}

fn resolve_addr(host: &str) -> Option<u32> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Some(ipv4_to_u32_le(ip));
    }
    let now = Instant::now();
    {
        let cache = DNS_CACHE.lock().unwrap();
        if let Some(entry) = cache.get(host) {
            let ttl = if entry.addr.is_some() {
                Duration::from_secs(300)
            } else {
                Duration::from_secs(20)
            };
            if now.duration_since(entry.ts) < ttl {
                return entry.addr;
            }
        }
    }

    let resolved = (host, 0)
        .to_socket_addrs()
        .ok()
        .and_then(|mut iter| {
            iter.find_map(|sa| match sa {
                std::net::SocketAddr::V4(v4) => Some(ipv4_to_u32_le(*v4.ip())),
                std::net::SocketAddr::V6(_) => None,
            })
        });

    let mut cache = DNS_CACHE.lock().unwrap();
    cache.insert(
        host.to_string(),
        DnsEntry {
            ts: now,
            addr: resolved,
        },
    );
    resolved
}

pub fn resolve(host: &str) -> Option<String> {
    resolve_addr(host).map(|a| u32_le_to_ipv4(a).to_string())
}

/// 发送一次 ICMP Echo，返回往返延迟（ms）；失败或超时返回 None。
pub fn ping(host: &str, timeout_ms: u32) -> Option<f64> {
    let addr = resolve_addr(host)?;
    TLS_ICMP.with(|cell| {
        let handle = cell.get()?;
        let reply_size = std::mem::size_of::<ICMP_ECHO_REPLY>() + PAYLOAD.len() + 32;
        let mut reply_buf = vec![0u8; reply_size];
        let count = unsafe {
            IcmpSendEcho(
                handle,
                addr,
                PAYLOAD.as_ptr() as *const c_void,
                PAYLOAD.len() as u16,
                None,
                reply_buf.as_mut_ptr() as *mut c_void,
                reply_buf.len() as u32,
                timeout_ms,
            )
        };
        if count == 0 {
            if unsafe { GetLastError().0 } == 6 {
                cell.invalidate();
            }
            return None;
        }
        let reply = unsafe { &*(reply_buf.as_ptr() as *const ICMP_ECHO_REPLY) };
        if reply.Status != IP_SUCCESS {
            return None;
        }
        Some(reply.RoundTripTime as f64)
    })
}

/// 获取默认网关 IPv4 地址（优先 GetBestRoute）。
pub fn default_gateway() -> Option<String> {
    for probe in [Ipv4Addr::new(223, 5, 5, 5), Ipv4Addr::new(114, 114, 114, 114)] {
        let mut row = MIB_IPFORWARDROW::default();
        let res = unsafe { GetBestRoute(ipv4_to_u32_le(probe), 0, &mut row) };
        if res == 0 && row.dwForwardNextHop != 0 {
            return Some(u32_le_to_ipv4(row.dwForwardNextHop).to_string());
        }
    }
    None
}

/// 获取默认出网路由对应的接口索引（供网速追踪使用）。
pub fn default_interface_index() -> Option<u32> {
    for probe in [Ipv4Addr::new(223, 5, 5, 5), Ipv4Addr::new(114, 114, 114, 114)] {
        let mut row = MIB_IPFORWARDROW::default();
        let res = unsafe { GetBestRoute(ipv4_to_u32_le(probe), 0, &mut row) };
        if res == 0 && row.dwForwardIfIndex != 0 {
            return Some(row.dwForwardIfIndex);
        }
    }
    None
}
