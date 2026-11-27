//! SQLite 持久化层：完全兼容 Python 版 netdog.db 表结构（WAL 模式）。
//!
//! 四张表：
//! - loss_events：连续丢包事件
//! - minute_stats：按分钟加权聚合的延迟与丢包统计
//! - traffic_minute_stats：按分钟聚合的整机流量与峰值速率
//! - app_traffic_stats：按小时聚合的各应用流量与峰值速率

use rusqlite::{params, Connection, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS loss_events (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    target   TEXT    NOT NULL,
    start_ts REAL    NOT NULL,
    end_ts   REAL    NOT NULL,
    lost     INTEGER NOT NULL,
    sent     INTEGER NOT NULL,
    avg_rtt  REAL,
    max_rtt  REAL
);
CREATE INDEX IF NOT EXISTS idx_loss_events_start ON loss_events(start_ts);

CREATE TABLE IF NOT EXISTS minute_stats (
    bucket  INTEGER NOT NULL,
    target  TEXT    NOT NULL,
    sent    INTEGER NOT NULL,
    lost    INTEGER NOT NULL,
    avg_rtt REAL,
    max_rtt REAL,
    PRIMARY KEY (bucket, target)
);

CREATE TABLE IF NOT EXISTS traffic_minute_stats (
    bucket      INTEGER PRIMARY KEY,
    rx_bytes    INTEGER NOT NULL,
    tx_bytes    INTEGER NOT NULL,
    peak_rx_bps REAL    NOT NULL,
    peak_tx_bps REAL    NOT NULL
);

CREATE TABLE IF NOT EXISTS app_traffic_stats (
    bucket      INTEGER NOT NULL,
    app_name    TEXT    NOT NULL,
    rx_bytes    INTEGER NOT NULL,
    tx_bytes    INTEGER NOT NULL,
    peak_rx_bps REAL    NOT NULL,
    peak_tx_bps REAL    NOT NULL,
    PRIMARY KEY (bucket, app_name)
);
CREATE INDEX IF NOT EXISTS idx_app_traffic_bucket ON app_traffic_stats(bucket);
"#;

const UPSERT_MINUTE: &str = r#"
INSERT INTO minute_stats(bucket, target, sent, lost, avg_rtt, max_rtt)
VALUES(?1, ?2, ?3, ?4, ?5, ?6)
ON CONFLICT(bucket, target) DO UPDATE SET
    avg_rtt = CASE
        WHEN (minute_stats.sent - minute_stats.lost) + (excluded.sent - excluded.lost) > 0
        THEN (COALESCE(minute_stats.avg_rtt, 0) * (minute_stats.sent - minute_stats.lost)
              + COALESCE(excluded.avg_rtt, 0) * (excluded.sent - excluded.lost))
             / ((minute_stats.sent - minute_stats.lost) + (excluded.sent - excluded.lost))
        ELSE NULL
    END,
    max_rtt = CASE
        WHEN minute_stats.max_rtt IS NULL THEN excluded.max_rtt
        WHEN excluded.max_rtt IS NULL THEN minute_stats.max_rtt
        ELSE MAX(minute_stats.max_rtt, excluded.max_rtt)
    END,
    sent    = minute_stats.sent + excluded.sent,
    lost    = minute_stats.lost + excluded.lost
"#;

const UPSERT_TRAFFIC_MINUTE: &str = r#"
INSERT INTO traffic_minute_stats(bucket, rx_bytes, tx_bytes, peak_rx_bps, peak_tx_bps)
VALUES(?1, ?2, ?3, ?4, ?5)
ON CONFLICT(bucket) DO UPDATE SET
    rx_bytes    = traffic_minute_stats.rx_bytes + excluded.rx_bytes,
    tx_bytes    = traffic_minute_stats.tx_bytes + excluded.tx_bytes,
    peak_rx_bps = MAX(traffic_minute_stats.peak_rx_bps, excluded.peak_rx_bps),
    peak_tx_bps = MAX(traffic_minute_stats.peak_tx_bps, excluded.peak_tx_bps)
"#;

const UPSERT_APP_TRAFFIC: &str = r#"
INSERT INTO app_traffic_stats(bucket, app_name, rx_bytes, tx_bytes, peak_rx_bps, peak_tx_bps)
VALUES(?1, ?2, ?3, ?4, ?5, ?6)
ON CONFLICT(bucket, app_name) DO UPDATE SET
    rx_bytes    = app_traffic_stats.rx_bytes + excluded.rx_bytes,
    tx_bytes    = app_traffic_stats.tx_bytes + excluded.tx_bytes,
    peak_rx_bps = MAX(app_traffic_stats.peak_rx_bps, excluded.peak_rx_bps),
    peak_tx_bps = MAX(app_traffic_stats.peak_tx_bps, excluded.peak_tx_bps)
"#;

#[derive(Debug, Clone)]
pub struct LossEventRow {
    pub target: String,
    pub start_ts: f64,
    pub end_ts: f64,
    pub lost: i64,
    pub sent: i64,
    pub avg_rtt: Option<f64>,
    pub max_rtt: Option<f64>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct MinuteSeriesRow {
    pub bucket: i64,
    pub sent: i64,
    pub lost: i64,
    pub avg_rtt: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct TargetSummaryRow {
    pub target: String,
    pub sent: i64,
    pub lost: i64,
    pub avg_rtt: Option<f64>,
    pub max_rtt: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TrafficSummary {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub peak_rx_bps: f64,
    pub peak_tx_bps: f64,
}

#[derive(Clone)]
pub struct Storage {
    conn: Arc<Mutex<Connection>>,
}

impl Storage {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn add_loss_event(
        &self,
        target: &str,
        start_ts: f64,
        end_ts: f64,
        lost: i64,
        sent: i64,
        avg_rtt: Option<f64>,
        max_rtt: Option<f64>,
    ) -> i64 {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "INSERT INTO loss_events(target, start_ts, end_ts, lost, sent, avg_rtt, max_rtt)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![target, start_ts, end_ts, lost, sent, avg_rtt, max_rtt],
        );
        conn.last_insert_rowid()
    }

    pub fn update_loss_event(
        &self,
        event_id: i64,
        end_ts: f64,
        lost: i64,
        sent: i64,
        avg_rtt: Option<f64>,
        max_rtt: Option<f64>,
    ) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            "UPDATE loss_events SET end_ts=?1, lost=?2, sent=?3, avg_rtt=?4, max_rtt=?5 WHERE id=?6",
            params![end_ts, lost, sent, avg_rtt, max_rtt, event_id],
        );
    }

    pub fn query_loss_events(&self, limit: usize) -> Vec<LossEventRow> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT target, start_ts, end_ts, lost, sent, avg_rtt, max_rtt
             FROM loss_events ORDER BY start_ts DESC LIMIT ?1",
        ) else {
            return Vec::new();
        };
        let rows = stmt
            .query_map(params![limit as i64], |r| {
                Ok(LossEventRow {
                    target: r.get(0)?,
                    start_ts: r.get(1)?,
                    end_ts: r.get(2)?,
                    lost: r.get(3)?,
                    sent: r.get(4)?,
                    avg_rtt: r.get(5)?,
                    max_rtt: r.get(6)?,
                })
            })
            .ok();
        match rows {
            Some(iter) => iter.filter_map(|r| r.ok()).collect(),
            None => Vec::new(),
        }
    }

    pub fn event_count(&self) -> u64 {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT COUNT(*) FROM loss_events", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as u64
    }

    pub fn clear_events(&self) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM loss_events", []);
    }

    pub fn add_minute(
        &self,
        bucket: i64,
        target: &str,
        sent: i64,
        lost: i64,
        avg_rtt: Option<f64>,
        max_rtt: Option<f64>,
    ) {
        if sent <= 0 {
            return;
        }
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            UPSERT_MINUTE,
            params![bucket, target, sent, lost, avg_rtt, max_rtt],
        );
    }

    pub fn minute_series(&self, since: i64) -> Vec<MinuteSeriesRow> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT bucket, SUM(sent), SUM(lost),
             CASE
               WHEN SUM(CASE WHEN avg_rtt IS NOT NULL THEN sent - lost ELSE 0 END) > 0
               THEN SUM(CASE WHEN avg_rtt IS NOT NULL THEN avg_rtt * (sent - lost) ELSE 0 END)
                    / SUM(CASE WHEN avg_rtt IS NOT NULL THEN sent - lost ELSE 0 END)
               ELSE NULL
             END
             FROM minute_stats WHERE bucket >= ?1 GROUP BY bucket ORDER BY bucket",
        ) else {
            return Vec::new();
        };
        let rows = stmt
            .query_map(params![since], |r| {
                Ok(MinuteSeriesRow {
                    bucket: r.get(0)?,
                    sent: r.get(1)?,
                    lost: r.get(2)?,
                    avg_rtt: r.get(3)?,
                })
            })
            .ok();
        match rows {
            Some(iter) => iter.filter_map(|r| r.ok()).collect(),
            None => Vec::new(),
        }
    }

    pub fn target_series(&self, since: i64) -> Vec<TargetSummaryRow> {
        let conn = self.conn.lock().unwrap();
        let Ok(mut stmt) = conn.prepare(
            "SELECT target, SUM(sent), SUM(lost),
             CASE
               WHEN SUM(CASE WHEN avg_rtt IS NOT NULL THEN sent - lost ELSE 0 END) > 0
               THEN SUM(CASE WHEN avg_rtt IS NOT NULL THEN avg_rtt * (sent - lost) ELSE 0 END)
                    / SUM(CASE WHEN avg_rtt IS NOT NULL THEN sent - lost ELSE 0 END)
               ELSE NULL
             END,
             MAX(max_rtt)
             FROM minute_stats WHERE bucket >= ?1 GROUP BY target ORDER BY target",
        ) else {
            return Vec::new();
        };
        let rows = stmt
            .query_map(params![since], |r| {
                Ok(TargetSummaryRow {
                    target: r.get(0)?,
                    sent: r.get(1)?,
                    lost: r.get(2)?,
                    avg_rtt: r.get(3)?,
                    max_rtt: r.get(4)?,
                })
            })
            .ok();
        match rows {
            Some(iter) => iter.filter_map(|r| r.ok()).collect(),
            None => Vec::new(),
        }
    }

    pub fn add_traffic_minute(
        &self,
        bucket: i64,
        rx_bytes: u64,
        tx_bytes: u64,
        peak_rx_bps: f64,
        peak_tx_bps: f64,
    ) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute(
            UPSERT_TRAFFIC_MINUTE,
            params![bucket, rx_bytes as i64, tx_bytes as i64, peak_rx_bps, peak_tx_bps],
        );
    }

    pub fn traffic_summary(&self, since: i64) -> TrafficSummary {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COALESCE(SUM(rx_bytes), 0), COALESCE(SUM(tx_bytes), 0),
                    COALESCE(MAX(peak_rx_bps), 0.0), COALESCE(MAX(peak_tx_bps), 0.0)
             FROM traffic_minute_stats WHERE bucket >= ?1",
            params![since],
            |r| {
                Ok(TrafficSummary {
                    rx_bytes: r.get::<_, i64>(0)?.max(0) as u64,
                    tx_bytes: r.get::<_, i64>(1)?.max(0) as u64,
                    peak_rx_bps: r.get(2)?,
                    peak_tx_bps: r.get(3)?,
                })
            },
        )
        .unwrap_or_default()
    }

    pub fn add_app_traffic_batch(&self, rows: &[(i64, String, u64, u64, f64, f64)]) {
        if rows.is_empty() {
            return;
        }
        let mut conn = self.conn.lock().unwrap();
        let Ok(tx) = conn.transaction() else {
            return;
        };
        {
            let Ok(mut stmt) = tx.prepare(UPSERT_APP_TRAFFIC) else {
                return;
            };
            for (bucket, app, rx, tx_b, prx, ptx) in rows {
                if app.is_empty() || (*rx == 0 && *tx_b == 0) {
                    continue;
                }
                let _ = stmt.execute(params![bucket, app, *rx as i64, *tx_b as i64, prx, ptx]);
            }
        }
        let _ = tx.commit();
    }

    pub fn app_traffic_summary(&self, since: i64) -> HashMap<String, TrafficSummary> {
        let conn = self.conn.lock().unwrap();
        let mut out = HashMap::new();
        let Ok(mut stmt) = conn.prepare(
            "SELECT app_name, SUM(rx_bytes), SUM(tx_bytes), MAX(peak_rx_bps), MAX(peak_tx_bps)
             FROM app_traffic_stats WHERE bucket >= ?1 GROUP BY app_name",
        ) else {
            return out;
        };
        if let Ok(iter) = stmt.query_map(params![since], |r| {
            Ok((
                r.get::<_, String>(0)?,
                TrafficSummary {
                    rx_bytes: r.get::<_, i64>(1)?.max(0) as u64,
                    tx_bytes: r.get::<_, i64>(2)?.max(0) as u64,
                    peak_rx_bps: r.get::<_, f64>(3)?,
                    peak_tx_bps: r.get::<_, f64>(4)?,
                },
            ))
        }) {
            for item in iter.flatten() {
                out.insert(item.0, item.1);
            }
        }
        out
    }

    pub fn purge(&self, before_ts: f64) {
        let conn = self.conn.lock().unwrap();
        let _ = conn.execute("DELETE FROM loss_events WHERE end_ts < ?1", params![before_ts]);
        let _ = conn.execute("DELETE FROM minute_stats WHERE bucket < ?1", params![before_ts as i64]);
        let _ = conn.execute(
            "DELETE FROM traffic_minute_stats WHERE bucket < ?1",
            params![before_ts as i64],
        );
        let _ = conn.execute(
            "DELETE FROM app_traffic_stats WHERE bucket < ?1",
            params![before_ts as i64],
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_weighted_avg_traffic_and_apps() {
        let dir = std::env::temp_dir().join(format!("netdog_db_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = Storage::open(&dir.join("test.db")).unwrap();

        db.add_minute(1200, "阿里DNS", 10, 0, Some(10.0), Some(20.0));
        db.add_minute(1200, "阿里DNS", 30, 0, Some(50.0), Some(80.0));
        let rows = db.target_series(0);
        assert_eq!(rows.len(), 1);
        assert!((rows[0].avg_rtt.unwrap() - 40.0).abs() < 1e-4);
        assert!((rows[0].max_rtt.unwrap() - 80.0).abs() < 1e-4);

        db.add_traffic_minute(1200, 1000, 500, 200.0, 100.0);
        db.add_traffic_minute(1200, 2500, 300, 500.0, 80.0);
        let ts = db.traffic_summary(1200);
        assert_eq!((ts.rx_bytes, ts.tx_bytes), (3500, 800));
        assert!((ts.peak_rx_bps - 500.0).abs() < 1e-4);

        db.add_app_traffic_batch(&[(3600, "chrome.exe".to_string(), 10_000, 2_000, 5_000.0, 1_000.0)]);
        db.add_app_traffic_batch(&[(3600, "chrome.exe".to_string(), 5_000, 3_000, 8_000.0, 800.0)]);
        let apps = db.app_traffic_summary(3600);
        let c = apps.get("chrome.exe").unwrap();
        assert_eq!((c.rx_bytes, c.tx_bytes), (15_000, 5_000));
        assert!((c.peak_rx_bps - 8_000.0).abs() < 1e-4);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
