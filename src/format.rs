//! 人类可读格式化与图表坐标辅助函数。

use chrono::{Local, TimeZone};

pub fn fmt_duration(seconds: f64) -> String {
    let s = seconds.max(0.0);
    if s < 60.0 {
        return format!("{s:.1} 秒");
    }
    if s < 3600.0 {
        let m = (s / 60.0).floor() as u64;
        let r = (s % 60.0).floor() as u64;
        return format!("{m} 分 {r} 秒");
    }
    let h = (s / 3600.0).floor() as u64;
    let m = ((s % 3600.0) / 60.0).floor() as u64;
    format!("{h} 小时 {m} 分")
}

pub fn fmt_clock(ts: f64) -> String {
    Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "-".to_string())
}

pub fn fmt_hms(ts: f64) -> String {
    Local
        .timestamp_opt(ts as i64, 0)
        .single()
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "--:--:--".to_string())
}

pub fn fmt_md_hm(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "--".to_string())
}

pub fn fmt_speed(bps: f64, unit: &str) -> String {
    let mut val = bps.max(0.0);
    let (units, step) = if unit == "bits" {
        val *= 8.0;
        (["bps", "Kbps", "Mbps", "Gbps", "Tbps"], 1000.0)
    } else {
        (["B/s", "KB/s", "MB/s", "GB/s", "TB/s"], 1024.0)
    };
    let mut idx = 0usize;
    while val >= step && idx < units.len() - 1 {
        val /= step;
        idx += 1;
    }
    if idx == 0 {
        format!("{val:.0} {}", units[0])
    } else if val < 10.0 {
        format!("{val:.2} {}", units[idx])
    } else if val < 100.0 {
        format!("{val:.1} {}", units[idx])
    } else {
        format!("{val:.0} {}", units[idx])
    }
}

pub fn fmt_bytes(num_bytes: f64) -> String {
    let mut val = num_bytes.max(0.0);
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut idx = 0usize;
    while val >= 1024.0 && idx < units.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{val:.0} B")
    } else if val < 10.0 {
        format!("{val:.2} {}", units[idx])
    } else if val < 100.0 {
        format!("{val:.1} {}", units[idx])
    } else {
        format!("{val:.0} {}", units[idx])
    }
}

pub fn fmt_link_speed(bits_per_sec: u64) -> String {
    if bits_per_sec == 0 {
        return "-".to_string();
    }
    if bits_per_sec >= 1_000_000_000 {
        let g = bits_per_sec as f64 / 1_000_000_000.0;
        if (g - g.round()).abs() < 1e-6 {
            format!("{:.0} Gbps", g)
        } else {
            format!("{:.1} Gbps", g)
        }
    } else if bits_per_sec >= 1_000_000 {
        format!("{:.0} Mbps", bits_per_sec as f64 / 1_000_000.0)
    } else {
        format!("{:.0} Kbps", bits_per_sec as f64 / 1_000.0)
    }
}

pub fn nice_latency_max(value: f64) -> f64 {
    let v = (value * 1.15).max(20.0);
    for step in [
        10.0, 20.0, 25.0, 50.0, 100.0, 200.0, 250.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0,
    ] {
        if v <= step {
            return step;
        }
    }
    ((v / 1000.0).floor() + 1.0) * 1000.0
}

pub fn nice_speed_max(value: f64, unit: &str) -> f64 {
    if unit == "bits" {
        let bits = (value * 8.0 * 1.15).max(100_000.0);
        for step in [
            100e3, 200e3, 500e3, 1e6, 2e6, 5e6, 10e6, 20e6, 50e6, 100e6, 250e6, 500e6, 1e9, 2.5e9,
            5e9, 10e9, 25e9, 40e9, 100e9,
        ] {
            if bits <= step {
                return step / 8.0;
            }
        }
        return (bits / 1e9).ceil() * 1e9 / 8.0;
    }
    let val = (value * 1.15).max(10.0 * 1024.0);
    let kib = 1024.0;
    let mib = kib * 1024.0;
    let gib = mib * 1024.0;
    for step in [
        10.0 * kib,
        20.0 * kib,
        50.0 * kib,
        100.0 * kib,
        200.0 * kib,
        500.0 * kib,
        1.0 * mib,
        2.0 * mib,
        5.0 * mib,
        10.0 * mib,
        20.0 * mib,
        50.0 * mib,
        100.0 * mib,
        200.0 * mib,
        500.0 * mib,
        1.0 * gib,
        2.0 * gib,
        5.0 * gib,
        10.0 * gib,
    ] {
        if val <= step {
            return step;
        }
    }
    (val / gib).ceil() * gib
}

pub fn short_iface_label(label: &str, max_chars: usize) -> String {
    if label.is_empty() {
        return String::new();
    }
    if label.starts_with("全部物理网卡") {
        return "全部物理网卡".to_string();
    }
    let chars: Vec<char> = label.chars().collect();
    if chars.len() <= max_chars {
        label.to_string()
    } else {
        let mut s: String = chars[..max_chars.saturating_sub(1)].iter().collect();
        s.push('…');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_formatters() {
        assert_eq!(fmt_duration(12.34), "12.3 秒");
        assert_eq!(fmt_duration(125.0), "2 分 5 秒");
        assert_eq!(fmt_duration(3720.0), "1 小时 2 分");
        assert_eq!(fmt_speed(0.0, "bytes"), "0 B/s");
        assert_eq!(fmt_speed(1536.0, "bytes"), "1.50 KB/s");
        assert_eq!(fmt_speed(125_000.0, "bits"), "1.00 Mbps");
        assert_eq!(fmt_bytes(2048.0), "2.00 KB");
        assert_eq!(fmt_link_speed(2_500_000_000), "2.5 Gbps");
        assert_eq!(nice_latency_max(5.0), 20.0);
        assert_eq!(nice_speed_max(0.0, "bytes"), 10.0 * 1024.0);
    }
}
