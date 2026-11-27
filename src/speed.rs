//! Windows 原生网卡流量采集与实时网速追踪（iphlpapi.dll GetIfTable2 64 位计数器）。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use windows::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, MIB_IF_ROW2, MIB_IF_TABLE2,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;

use crate::config::{MODE_ALL_PHYSICAL, MODE_AUTO};
use crate::pinger;

const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
const MAX_SAMPLE_GAP: f64 = 30.0;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct InterfaceSample {
    pub index: u32,
    pub luid: u64,
    pub alias: String,
    pub description: String,
    pub if_type: u32,
    pub is_up: bool,
    pub is_hardware: bool,
    pub in_octets: u64,
    pub out_octets: u64,
    pub rx_link_speed: u64,
    pub tx_link_speed: u64,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct InterfaceLive {
    pub index: u32,
    pub alias: String,
    pub description: String,
    pub is_up: bool,
    pub is_hardware: bool,
    pub selected: bool,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub session_rx: u64,
    pub session_tx: u64,
    pub link_speed: u64,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct SpeedSnapshot {
    pub mode: String,
    pub label: String,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub rx_delta: u64,
    pub tx_delta: u64,
    pub session_rx: u64,
    pub session_tx: u64,
    pub peak_rx_bps: f64,
    pub peak_tx_bps: f64,
    pub interfaces: Vec<InterfaceLive>,
}

fn utf16_to_string(slice: &[u16]) -> String {
    let len = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..len]).trim().to_string()
}

/// 枚举当前系统有效网卡（已排除 NDIS 过滤驱动与软件回环接口）。
pub fn list_interfaces() -> Vec<InterfaceSample> {
    let mut table_ptr: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    let res = unsafe { GetIfTable2(&mut table_ptr) };
    if res.0 != 0 || table_ptr.is_null() {
        return Vec::new();
    }

    let mut samples = Vec::new();
    unsafe {
        let count = (*table_ptr).NumEntries as usize;
        let base = std::ptr::addr_of!((*table_ptr).Table) as *const MIB_IF_ROW2;
        for i in 0..count {
            let row = &*base.add(i);
            let flags = row.InterfaceAndOperStatusFlags._bitfield;
            let is_hardware = (flags & 0x01) != 0;
            let is_filter = (flags & 0x02) != 0;
            if is_filter || row.Type == IF_TYPE_SOFTWARE_LOOPBACK {
                continue;
            }
            let alias = utf16_to_string(&row.Alias);
            if alias.is_empty() {
                continue;
            }
            let description = utf16_to_string(&row.Description);
            samples.push(InterfaceSample {
                index: row.InterfaceIndex,
                luid: row.InterfaceLuid.Value,
                alias,
                description,
                if_type: row.Type,
                is_up: row.OperStatus == IfOperStatusUp,
                is_hardware,
                in_octets: row.InOctets,
                out_octets: row.OutOctets,
                rx_link_speed: row.ReceiveLinkSpeed,
                tx_link_speed: row.TransmitLinkSpeed,
            });
        }
        FreeMibTable(table_ptr as *const _);
    }

    samples.sort_by(|a, b| {
        (!a.is_up)
            .cmp(&(!b.is_up))
            .then_with(|| (!a.is_hardware).cmp(&(!b.is_hardware)))
            .then_with(|| a.alias.to_lowercase().cmp(&b.alias.to_lowercase()))
    });
    samples
}

pub struct SpeedTracker {
    pub interface: String,
    prev: HashMap<u64, (f64, u64, u64)>,
    iface_totals: HashMap<u64, (u64, u64)>,
    pub session_rx: u64,
    pub session_tx: u64,
    pub peak_rx_bps: f64,
    pub peak_tx_bps: f64,
    default_idx: Option<u32>,
    default_checked: Option<Instant>,
}

impl SpeedTracker {
    pub fn new(interface: String) -> Self {
        Self {
            interface: if interface.is_empty() {
                MODE_ALL_PHYSICAL.to_string()
            } else {
                interface
            },
            prev: HashMap::new(),
            iface_totals: HashMap::new(),
            session_rx: 0,
            session_tx: 0,
            peak_rx_bps: 0.0,
            peak_tx_bps: 0.0,
            default_idx: None,
            default_checked: None,
        }
    }

    pub fn reset_baseline(&mut self) {
        self.prev.clear();
    }

    fn get_default_index(&mut self) -> Option<u32> {
        let should_refresh = match self.default_checked {
            None => true,
            Some(t) => self.default_idx.is_none() || t.elapsed() >= Duration::from_secs(15),
        };
        if should_refresh {
            self.default_idx = pinger::default_interface_index();
            self.default_checked = Some(Instant::now());
        }
        self.default_idx
    }

    pub fn sample(&mut self, mono_sec: f64) -> SpeedSnapshot {
        let samples = list_interfaces();
        let def_idx = if self.interface == MODE_AUTO {
            self.get_default_index()
        } else {
            None
        };
        self.sample_with(&samples, mono_sec, def_idx)
    }

    pub fn sample_with(
        &mut self,
        samples: &[InterfaceSample],
        mono_sec: f64,
        default_idx: Option<u32>,
    ) -> SpeedSnapshot {
        let mut deltas: HashMap<u64, (u64, u64, f64, f64)> = HashMap::new();
        let mut new_prev: HashMap<u64, (f64, u64, u64)> = HashMap::new();

        for s in samples {
            new_prev.insert(s.luid, (mono_sec, s.in_octets, s.out_octets));
            let Some(&(prev_ts, prev_in, prev_out)) = self.prev.get(&s.luid) else {
                deltas.insert(s.luid, (0, 0, 0.0, 0.0));
                continue;
            };
            let dt = mono_sec - prev_ts;
            if dt <= 0.0 || dt > MAX_SAMPLE_GAP {
                deltas.insert(s.luid, (0, 0, 0.0, 0.0));
                continue;
            }
            let rx_d = s.in_octets.saturating_sub(prev_in);
            let tx_d = s.out_octets.saturating_sub(prev_out);
            deltas.insert(s.luid, (rx_d, tx_d, rx_d as f64 / dt, tx_d as f64 / dt));
            let tot = self.iface_totals.entry(s.luid).or_insert((0, 0));
            tot.0 += rx_d;
            tot.1 += tx_d;
        }
        self.prev = new_prev;

        let (selected, label) = self.select(samples, default_idx);
        let selected_luids: HashSet<u64> = selected.iter().map(|s| s.luid).collect();

        let mut rx_delta = 0u64;
        let mut tx_delta = 0u64;
        let mut rx_bps = 0.0f64;
        let mut tx_bps = 0.0f64;

        for s in &selected {
            if let Some(&(dr, dt_b, rb, tb)) = deltas.get(&s.luid) {
                rx_delta += dr;
                tx_delta += dt_b;
                rx_bps += rb;
                tx_bps += tb;
            }
        }

        self.session_rx += rx_delta;
        self.session_tx += tx_delta;
        if rx_bps > self.peak_rx_bps {
            self.peak_rx_bps = rx_bps;
        }
        if tx_bps > self.peak_tx_bps {
            self.peak_tx_bps = tx_bps;
        }

        let mut interfaces = Vec::new();
        for s in samples {
            let is_sel = selected_luids.contains(&s.luid);
            if !s.is_up && !is_sel {
                continue;
            }
            let &(_, _, rb, tb) = deltas.get(&s.luid).unwrap_or(&(0, 0, 0.0, 0.0));
            let &(srx, stx) = self.iface_totals.get(&s.luid).unwrap_or(&(0, 0));
            interfaces.push(InterfaceLive {
                index: s.index,
                alias: s.alias.clone(),
                description: s.description.clone(),
                is_up: s.is_up,
                is_hardware: s.is_hardware,
                selected: is_sel,
                rx_bps: rb,
                tx_bps: tb,
                session_rx: srx,
                session_tx: stx,
                link_speed: s.rx_link_speed.max(s.tx_link_speed),
            });
        }

        SpeedSnapshot {
            mode: self.interface.clone(),
            label,
            rx_bps,
            tx_bps,
            rx_delta,
            tx_delta,
            session_rx: self.session_rx,
            session_tx: self.session_tx,
            peak_rx_bps: self.peak_rx_bps,
            peak_tx_bps: self.peak_tx_bps,
            interfaces,
        }
    }

    fn select<'a>(
        &self,
        samples: &'a [InterfaceSample],
        default_idx: Option<u32>,
    ) -> (Vec<&'a InterfaceSample>, String) {
        if self.interface == MODE_ALL_PHYSICAL {
            let mut selected: Vec<_> = samples.iter().filter(|s| s.is_hardware && s.is_up).collect();
            if selected.is_empty() {
                selected = samples.iter().filter(|s| s.is_up).collect();
            }
            if selected.is_empty() {
                return (Vec::new(), "全部物理网卡（无活跃连接）".to_string());
            }
            let mut names = selected
                .iter()
                .take(3)
                .map(|s| s.alias.as_str())
                .collect::<Vec<_>>()
                .join("、");
            if selected.len() > 3 {
                names.push_str(&format!(" 等 {} 块", selected.len()));
            }
            return (selected, format!("全部物理网卡（{names}）"));
        }

        if self.interface == MODE_AUTO {
            if let Some(idx) = default_idx {
                let matched: Vec<_> = samples.iter().filter(|s| s.index == idx).collect();
                if !matched.is_empty() {
                    let lbl = format!("{}（默认路由）", matched[0].alias);
                    return (matched, lbl);
                }
            }
            let fallback: Vec<_> = samples.iter().filter(|s| s.is_hardware && s.is_up).collect();
            if !fallback.is_empty() {
                let lbl = format!("物理网卡（{}）", fallback[0].alias);
                return (fallback, lbl);
            }
            return (Vec::new(), "默认路由（未识别）".to_string());
        }

        let matched: Vec<_> = samples
            .iter()
            .filter(|s| s.alias == self.interface)
            .collect();
        if !matched.is_empty() {
            let lbl = matched[0].alias.clone();
            return (matched, lbl);
        }
        (Vec::new(), format!("{}（未找到）", self.interface))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(index: u32, luid: u64, alias: &str, in_b: u64, out_b: u64, up: bool, hw: bool) -> InterfaceSample {
        InterfaceSample {
            index,
            luid,
            alias: alias.to_string(),
            description: format!("{alias} NIC"),
            if_type: 6,
            is_up: up,
            is_hardware: hw,
            in_octets: in_b,
            out_octets: out_b,
            rx_link_speed: 1_000_000_000,
            tx_link_speed: 1_000_000_000,
        }
    }

    #[test]
    fn tracker_delta_and_modes() {
        let mut t = SpeedTracker::new(MODE_ALL_PHYSICAL.to_string());
        let f1 = vec![
            mk(1, 101, "以太网", 10_000, 5_000, true, true),
            mk(2, 102, "Tailscale", 3_000, 3_000, true, false),
        ];
        let f2 = vec![
            mk(1, 101, "以太网", 14_000, 6_000, true, true),
            mk(2, 102, "Tailscale", 9_000, 9_000, true, false),
        ];
        let s0 = t.sample_with(&f1, 100.0, Some(1));
        assert_eq!(s0.rx_bps, 0.0);
        let s1 = t.sample_with(&f2, 102.0, Some(1));
        assert!((s1.rx_bps - 2000.0).abs() < 1e-6);
        assert!((s1.tx_bps - 500.0).abs() < 1e-6);
        assert_eq!((s1.session_rx, s1.session_tx), (4000, 1000));
    }
}
