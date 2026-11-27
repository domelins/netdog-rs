//! 后台并发监控引擎：并发 ICMP 探测、连续丢包事件聚合、网卡网速与 ETW 应用流量采集。

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::app_traffic::{AppTrafficSnapshot, AppTrafficTracker};
use crate::config::{Config, Target};
use crate::pinger;
use crate::speed::{SpeedSnapshot, SpeedTracker};
use crate::storage::Storage;

const LOSS_GRACE: f64 = 10.0;
const GATEWAY_REFRESH: Duration = Duration::from_secs(60);
const MINUTE_FLUSH: Duration = Duration::from_secs(10);
const EPISODE_FLUSH: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetStatus {
    Ok,
    Loss,
    Down,
    Paused,
}

impl NetStatus {
    #[allow(dead_code)]
    pub fn as_str(&self) -> &'static str {
        match self {
            NetStatus::Ok => "ok",
            NetStatus::Loss => "loss",
            NetStatus::Down => "down",
            NetStatus::Paused => "paused",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            NetStatus::Ok => "网络正常",
            NetStatus::Loss => "检测到丢包",
            NetStatus::Down => "网络中断",
            NetStatus::Paused => "已暂停",
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TargetSnapshot {
    pub name: String,
    pub kind: String,
    pub host: String,
    pub ip: Option<String>,
    pub rtt: Option<f64>,
    pub sent: u64,
    pub lost: u64,
    pub loss_rate: f64,
    pub in_loss: bool,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MonitorSnapshot {
    pub ts: f64,
    pub status: NetStatus,
    pub targets: Vec<TargetSnapshot>,
    pub history: HashMap<String, Vec<(f64, Option<f64>)>>,
    pub speed: Option<SpeedSnapshot>,
    pub speed_history: Vec<(f64, f64, f64)>,
    pub app_traffic: Option<AppTrafficSnapshot>,
    pub event_count: u64,
    pub uptime: f64,
    pub seq: u64,
}

impl Default for MonitorSnapshot {
    fn default() -> Self {
        Self {
            ts: wall_now(),
            status: NetStatus::Paused,
            targets: Vec::new(),
            history: HashMap::new(),
            speed: None,
            speed_history: Vec::new(),
            app_traffic: None,
            event_count: 0,
            uptime: 0.0,
            seq: 0,
        }
    }
}

struct Episode {
    id: Option<i64>,
    start: f64,
    last: f64,
    flushed: f64,
    lost: i64,
    sent: i64,
    rtt_sum: f64,
    rtt_n: u64,
    rtt_max: f64,
}

impl Episode {
    fn add_rtt(&mut self, rtt: f64) {
        self.rtt_sum += rtt;
        self.rtt_n += 1;
        if rtt > self.rtt_max {
            self.rtt_max = rtt;
        }
    }
}

struct TargetRuntime {
    name: String,
    host: String,
    kind: String,
    ip: Option<String>,
    sent: u64,
    lost: u64,
    last_rtt: Option<f64>,
    last_ok_rtt: Option<f64>,
    episode: Option<Episode>,
}

impl TargetRuntime {
    fn new(t: &Target) -> Self {
        Self {
            name: t.name.clone(),
            host: t.host.clone(),
            kind: t.kind.clone(),
            ip: None,
            sent: 0,
            lost: 0,
            last_rtt: None,
            last_ok_rtt: None,
            episode: None,
        }
    }
}

struct MinuteAcc {
    bucket: i64,
    sent: i64,
    lost: i64,
    sum: f64,
    ok: u64,
    max: f64,
}

struct TrafficMinuteAcc {
    bucket: i64,
    rx_bytes: u64,
    tx_bytes: u64,
    peak_rx_bps: f64,
    peak_tx_bps: f64,
    samples: u64,
}

#[derive(Debug)]
enum ControlCmd {
    SetIgnoreLoopback(bool),
    ResetAppTraffic,
    ResetBaseline,
}

pub struct Monitor {
    storage: Storage,
    latest: Arc<RwLock<MonitorSnapshot>>,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    cmds: Arc<Mutex<Vec<ControlCmd>>>,
    thread: Option<JoinHandle<()>>,
    config: Config,
}

impl Monitor {
    pub fn new(config: Config, storage: Storage) -> Self {
        let init_events = storage.event_count();
        let mut snap = MonitorSnapshot::default();
        snap.event_count = init_events;
        Self {
            storage,
            latest: Arc::new(RwLock::new(snap)),
            stop_flag: Arc::new(AtomicBool::new(false)),
            paused_flag: Arc::new(AtomicBool::new(false)),
            cmds: Arc::new(Mutex::new(Vec::new())),
            thread: None,
            config,
        }
    }

    #[allow(dead_code)]
    pub fn snapshot_arc(&self) -> Arc<RwLock<MonitorSnapshot>> {
        Arc::clone(&self.latest)
    }

    pub fn snapshot(&self) -> MonitorSnapshot {
        self.latest.read().unwrap().clone()
    }

    pub fn is_paused(&self) -> bool {
        self.paused_flag.load(Ordering::Relaxed)
    }

    pub fn toggle_pause(&self) -> bool {
        let was_paused = self.paused_flag.fetch_xor(true, Ordering::Relaxed);
        if was_paused {
            self.cmds.lock().unwrap().push(ControlCmd::ResetBaseline);
        }
        was_paused
    }

    pub fn set_ignore_loopback(&self, flag: bool) {
        self.cmds
            .lock()
            .unwrap()
            .push(ControlCmd::SetIgnoreLoopback(flag));
    }

    pub fn reset_app_traffic(&self) {
        self.cmds.lock().unwrap().push(ControlCmd::ResetAppTraffic);
    }

    pub fn start(&mut self) {
        if self.thread.is_some() {
            return;
        }
        self.stop_flag.store(false, Ordering::Relaxed);

        let cfg = self.config.clone();
        let storage = self.storage.clone();
        let latest = Arc::clone(&self.latest);
        let stop_flag = Arc::clone(&self.stop_flag);
        let paused_flag = Arc::clone(&self.paused_flag);
        let cmds = Arc::clone(&self.cmds);

        self.thread = Some(
            thread::Builder::new()
                .name("netdog-monitor".to_string())
                .spawn(move || {
                    run_loop(cfg, storage, latest, stop_flag, paused_flag, cmds);
                })
                .expect("spawn monitor thread"),
        );
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(th) = self.thread.take() {
            let _ = th.join();
        }
    }

    pub fn restart(&mut self, config: Config) {
        let was_paused = self.is_paused();
        self.stop();
        self.config = config;
        self.paused_flag.store(was_paused, Ordering::Relaxed);
        self.start();
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wall_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn run_loop(
    cfg: Config,
    storage: Storage,
    latest: Arc<RwLock<MonitorSnapshot>>,
    stop_flag: Arc<AtomicBool>,
    paused_flag: Arc<AtomicBool>,
    cmds: Arc<Mutex<Vec<ControlCmd>>>,
) {
    let mono_origin = Instant::now();
    let started_wall = wall_now();
    let mut event_count = storage.event_count();
    let mut seq = 0u64;

    let mut targets: Vec<TargetRuntime> = cfg.targets.iter().map(TargetRuntime::new).collect();
    let mut history: HashMap<String, VecDeque<(f64, Option<f64>)>> = cfg
        .targets
        .iter()
        .map(|t| (t.name.clone(), VecDeque::with_capacity(cfg.history_points)))
        .collect();
    let mut minute_acc: HashMap<String, MinuteAcc> = HashMap::new();

    let mut speed_tracker = SpeedTracker::new(cfg.speed_interface.clone());
    let mut speed_history: VecDeque<(f64, f64, f64)> = VecDeque::with_capacity(cfg.history_points);
    let mut traffic_minute: Option<TrafficMinuteAcc> = None;
    let mut last_speed: Option<SpeedSnapshot> = None;

    let mut app_tracker = if cfg.speed_enabled {
        let mut t = AppTrafficTracker::new(false);
        t.start();
        Some(t)
    } else {
        None
    };
    let mut last_app_traffic: Option<AppTrafficSnapshot> = None;
    let mut app_hourly: HashMap<(i64, String), [f64; 4]> = HashMap::new();

    let mut last_flush = Instant::now();
    let mut last_purge = Instant::now() - Duration::from_secs(3601);
    let mut last_gw_check: Option<Instant> = None;
    let mut last_loss_ts = 0.0f64;

    while !stop_flag.load(Ordering::Relaxed) {
        // 处理来自 UI 的控制指令
        let pending_cmds: Vec<ControlCmd> = {
            let mut q = cmds.lock().unwrap();
            std::mem::take(&mut *q)
        };
        for cmd in pending_cmds {
            match cmd {
                ControlCmd::ResetBaseline => {
                    speed_tracker.reset_baseline();
                    if let Some(ref mut at) = app_tracker {
                        at.reset_baseline();
                    }
                }
                ControlCmd::SetIgnoreLoopback(flag) => {
                    if let Some(ref mut at) = app_tracker {
                        at.set_ignore_loopback(flag);
                    }
                }
                ControlCmd::ResetAppTraffic => {
                    if let Some(ref mut at) = app_tracker {
                        at.reset_session();
                    }
                }
            }
        }

        if paused_flag.load(Ordering::Relaxed) {
            seq += 1;
            emit_snapshot(
                &latest,
                NetStatus::Paused,
                &targets,
                &history,
                &last_speed,
                &speed_history,
                &last_app_traffic,
                event_count,
                started_wall,
                seq,
            );
            sleep_interruptible(&stop_flag, Duration::from_millis(250));
            continue;
        }

        let tick_begin = Instant::now();
        let ts = wall_now();
        let mono_sec = mono_origin.elapsed().as_secs_f64();

        // 1) 刷新默认网关
        let gw_unresolved = targets.iter().any(|t| t.kind == "gateway" && t.ip.is_none());
        let gw_interval = if gw_unresolved {
            Duration::from_secs(15)
        } else {
            GATEWAY_REFRESH
        };
        if last_gw_check.is_none_or(|t| t.elapsed() >= gw_interval) {
            last_gw_check = Some(Instant::now());
            let gw = pinger::default_gateway();
            for t in &mut targets {
                if t.kind == "gateway" {
                    t.host = gw.clone().unwrap_or_else(|| "auto".to_string());
                    t.ip = gw.clone();
                }
            }
        }

        // 2) 采集整机网速与按应用流量
        if cfg.speed_enabled {
            let sp = speed_tracker.sample(mono_sec);
            if speed_history.len() >= cfg.history_points {
                speed_history.pop_front();
            }
            speed_history.push_back((ts, sp.rx_bps, sp.tx_bps));

            let bucket = (ts as i64 / 60) * 60;
            if let Some(ref mut acc) = traffic_minute {
                if acc.bucket != bucket {
                    if acc.samples > 0 {
                        storage.add_traffic_minute(
                            acc.bucket,
                            acc.rx_bytes,
                            acc.tx_bytes,
                            acc.peak_rx_bps,
                            acc.peak_tx_bps,
                        );
                    }
                    *acc = TrafficMinuteAcc {
                        bucket,
                        rx_bytes: 0,
                        tx_bytes: 0,
                        peak_rx_bps: 0.0,
                        peak_tx_bps: 0.0,
                        samples: 0,
                    };
                }
            } else {
                traffic_minute = Some(TrafficMinuteAcc {
                    bucket,
                    rx_bytes: 0,
                    tx_bytes: 0,
                    peak_rx_bps: 0.0,
                    peak_tx_bps: 0.0,
                    samples: 0,
                });
            }
            if let Some(ref mut acc) = traffic_minute {
                acc.rx_bytes += sp.rx_delta;
                acc.tx_bytes += sp.tx_delta;
                if sp.rx_bps > acc.peak_rx_bps {
                    acc.peak_rx_bps = sp.rx_bps;
                }
                if sp.tx_bps > acc.peak_tx_bps {
                    acc.peak_tx_bps = sp.tx_bps;
                }
                acc.samples += 1;
            }
            last_speed = Some(sp);

            if let Some(ref mut at) = app_tracker {
                let (app_snap, deltas) = at.sample(mono_sec);
                last_app_traffic = Some(app_snap);
                let h_bucket = (ts as i64 / 3600) * 3600;
                for (name, (drx, dtx, rbps, tbps)) in deltas {
                    let entry = app_hourly.entry((h_bucket, name)).or_insert([0.0; 4]);
                    entry[0] += drx as f64;
                    entry[1] += dtx as f64;
                    if rbps > entry[2] {
                        entry[2] = rbps;
                    }
                    if tbps > entry[3] {
                        entry[3] = tbps;
                    }
                }
            }
        } else {
            last_speed = None;
            last_app_traffic = None;
        }

        // 3) 并发 Ping 所有活跃目标
        let active_indices: Vec<usize> = targets
            .iter()
            .enumerate()
            .filter(|(_, t)| t.host != "auto")
            .map(|(i, _)| i)
            .collect();

        let status = if active_indices.is_empty() {
            NetStatus::Down
        } else {
            let timeout = cfg.timeout_ms;
            let results: Vec<(usize, Option<f64>)> = thread::scope(|s| {
                let handles: Vec<_> = active_indices
                    .iter()
                    .map(|&idx| {
                        let host = targets[idx].host.as_str();
                        s.spawn(move || (idx, pinger::ping(host, timeout)))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or((0, None)))
                    .collect()
            });

            let mut failed = 0usize;
            for (idx, rtt) in results {
                let t = &mut targets[idx];
                if t.kind == "gateway" {
                    t.ip = Some(t.host.clone());
                } else if t.ip.is_none() {
                    t.ip = pinger::resolve(&t.host);
                }
                record_sample(
                    t,
                    ts,
                    rtt,
                    cfg.history_points,
                    &mut history,
                    &mut minute_acc,
                    &storage,
                    &mut event_count,
                );
                if rtt.is_none() {
                    failed += 1;
                }
            }

            if failed == 0 {
                if ts - last_loss_ts < LOSS_GRACE {
                    NetStatus::Loss
                } else {
                    NetStatus::Ok
                }
            } else {
                last_loss_ts = ts;
                if failed == active_indices.len() {
                    NetStatus::Down
                } else {
                    NetStatus::Loss
                }
            }
        };

        // 4) 周期性落盘与清理
        flush_open_episodes(&mut targets, &storage, &mut event_count, false);
        if last_flush.elapsed() >= MINUTE_FLUSH {
            last_flush = Instant::now();
            flush_minutes(&mut minute_acc, &mut traffic_minute, &mut app_hourly, &storage);
        }
        if last_purge.elapsed() >= Duration::from_secs(3600) {
            last_purge = Instant::now();
            storage.purge(ts - (cfg.retention_days as f64) * 86400.0);
        }

        seq += 1;
        emit_snapshot(
            &latest,
            status,
            &targets,
            &history,
            &last_speed,
            &speed_history,
            &last_app_traffic,
            event_count,
            started_wall,
            seq,
        );

        let elapsed = tick_begin.elapsed();
        let target_dur = Duration::from_secs_f64(cfg.interval);
        let delay = target_dur
            .checked_sub(elapsed)
            .unwrap_or(Duration::from_millis(50))
            .max(Duration::from_millis(50));
        sleep_interruptible(&stop_flag, delay);
    }

    // 退出前清理 ETW 并刷盘
    if let Some(ref mut at) = app_tracker {
        at.stop();
    }
    flush_open_episodes(&mut targets, &storage, &mut event_count, true);
    flush_minutes(&mut minute_acc, &mut traffic_minute, &mut app_hourly, &storage);
}

#[allow(clippy::too_many_arguments)]
fn record_sample(
    t: &mut TargetRuntime,
    ts: f64,
    rtt: Option<f64>,
    history_points: usize,
    history: &mut HashMap<String, VecDeque<(f64, Option<f64>)>>,
    minute_acc: &mut HashMap<String, MinuteAcc>,
    storage: &Storage,
    event_count: &mut u64,
) {
    t.sent += 1;
    t.last_rtt = rtt;

    match rtt {
        None => {
            t.lost += 1;
            if t.episode.is_none() {
                let mut ep = Episode {
                    id: None,
                    start: ts,
                    last: ts,
                    flushed: ts,
                    lost: 0,
                    sent: 0,
                    rtt_sum: 0.0,
                    rtt_n: 0,
                    rtt_max: 0.0,
                };
                if let Some(prev_ok) = t.last_ok_rtt {
                    ep.add_rtt(prev_ok);
                }
                t.episode = Some(ep);
            }
            if let Some(ref mut ep) = t.episode {
                ep.last = ts;
                ep.lost += 1;
                ep.sent += 1;
            }
        }
        Some(val) => {
            if let Some(mut ep) = t.episode.take() {
                ep.sent += 1;
                ep.add_rtt(val);
                flush_episode(&t.name, &mut ep, storage, event_count);
            }
            t.last_ok_rtt = Some(val);
        }
    }

    let q = history
        .entry(t.name.clone())
        .or_insert_with(|| VecDeque::with_capacity(history_points));
    if q.len() >= history_points {
        q.pop_front();
    }
    q.push_back((ts, rtt));

    let bucket = (ts as i64 / 60) * 60;
    let need_rotate = minute_acc.get(&t.name).is_some_and(|a| a.bucket != bucket);
    if need_rotate {
        if let Some(old) = minute_acc.remove(&t.name) {
            let avg = (old.ok > 0).then(|| old.sum / old.ok as f64);
            let max = (old.ok > 0).then_some(old.max);
            storage.add_minute(old.bucket, &t.name, old.sent, old.lost, avg, max);
        }
    }
    let acc = minute_acc.entry(t.name.clone()).or_insert(MinuteAcc {
        bucket,
        sent: 0,
        lost: 0,
        sum: 0.0,
        ok: 0,
        max: 0.0,
    });
    acc.sent += 1;
    match rtt {
        None => acc.lost += 1,
        Some(v) => {
            acc.sum += v;
            acc.ok += 1;
            if v > acc.max {
                acc.max = v;
            }
        }
    }
}

fn flush_episode(name: &str, ep: &mut Episode, storage: &Storage, event_count: &mut u64) {
    if ep.lost <= 0 {
        return;
    }
    let avg = (ep.rtt_n > 0).then(|| ep.rtt_sum / ep.rtt_n as f64);
    let peak = (ep.rtt_n > 0).then_some(ep.rtt_max);
    let end_ts = ep.last.max(ep.start);
    match ep.id {
        None => {
            ep.id = Some(storage.add_loss_event(name, ep.start, end_ts, ep.lost, ep.sent, avg, peak));
            *event_count += 1;
        }
        Some(id) => {
            storage.update_loss_event(id, end_ts, ep.lost, ep.sent, avg, peak);
        }
    }
    ep.flushed = ep.last;
}

fn flush_open_episodes(
    targets: &mut [TargetRuntime],
    storage: &Storage,
    event_count: &mut u64,
    force: bool,
) {
    for t in targets {
        if let Some(ref mut ep) = t.episode {
            if ep.lost > 0 && (force || ep.last - ep.flushed >= EPISODE_FLUSH) {
                flush_episode(&t.name, ep, storage, event_count);
            }
        }
    }
}

fn flush_minutes(
    minute_acc: &mut HashMap<String, MinuteAcc>,
    traffic_minute: &mut Option<TrafficMinuteAcc>,
    app_hourly: &mut HashMap<(i64, String), [f64; 4]>,
    storage: &Storage,
) {
    for (name, acc) in minute_acc.iter_mut() {
        if acc.sent <= 0 {
            continue;
        }
        let avg = (acc.ok > 0).then(|| acc.sum / acc.ok as f64);
        let max = (acc.ok > 0).then_some(acc.max);
        storage.add_minute(acc.bucket, name, acc.sent, acc.lost, avg, max);
        acc.sent = 0;
        acc.lost = 0;
        acc.sum = 0.0;
        acc.ok = 0;
        acc.max = 0.0;
    }
    if let Some(tacc) = traffic_minute {
        if tacc.samples > 0 {
            storage.add_traffic_minute(
                tacc.bucket,
                tacc.rx_bytes,
                tacc.tx_bytes,
                tacc.peak_rx_bps,
                tacc.peak_tx_bps,
            );
            tacc.rx_bytes = 0;
            tacc.tx_bytes = 0;
            tacc.peak_rx_bps = 0.0;
            tacc.peak_tx_bps = 0.0;
            tacc.samples = 0;
        }
    }
    if !app_hourly.is_empty() {
        let batch: Vec<_> = app_hourly
            .drain()
            .map(|((bucket, app), v)| (bucket, app, v[0] as u64, v[1] as u64, v[2], v[3]))
            .collect();
        storage.add_app_traffic_batch(&batch);
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_snapshot(
    latest: &Arc<RwLock<MonitorSnapshot>>,
    status: NetStatus,
    targets: &[TargetRuntime],
    history: &HashMap<String, VecDeque<(f64, Option<f64>)>>,
    last_speed: &Option<SpeedSnapshot>,
    speed_history: &VecDeque<(f64, f64, f64)>,
    last_app_traffic: &Option<AppTrafficSnapshot>,
    event_count: u64,
    started_wall: f64,
    seq: u64,
) {
    let now = wall_now();
    let target_snaps: Vec<TargetSnapshot> = targets
        .iter()
        .map(|t| TargetSnapshot {
            name: t.name.clone(),
            kind: t.kind.clone(),
            host: t.host.clone(),
            ip: t.ip.clone(),
            rtt: t.last_rtt,
            sent: t.sent,
            lost: t.lost,
            loss_rate: if t.sent > 0 {
                (t.lost as f64 / t.sent as f64) * 100.0
            } else {
                0.0
            },
            in_loss: t.episode.is_some(),
        })
        .collect();

    let hist_copy: HashMap<String, Vec<(f64, Option<f64>)>> = history
        .iter()
        .map(|(k, v)| (k.clone(), v.iter().copied().collect()))
        .collect();

    let snap = MonitorSnapshot {
        ts: now,
        status,
        targets: target_snaps,
        history: hist_copy,
        speed: last_speed.clone(),
        speed_history: speed_history.iter().copied().collect(),
        app_traffic: last_app_traffic.clone(),
        event_count,
        uptime: (now - started_wall).max(0.0),
        seq,
    };

    if let Ok(mut guard) = latest.write() {
        *guard = snap;
    }
}

fn sleep_interruptible(stop: &AtomicBool, dur: Duration) {
    let end = Instant::now() + dur;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= end {
            break;
        }
        let step = (end - now).min(Duration::from_millis(50));
        thread::sleep(step);
    }
}
