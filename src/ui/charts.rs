//! GPU 加速图表组件（基于 GPUI Canvas + PathBuilder）：
//! 1. 实时延迟与丢包曲线（多目标折线 + 红色丢包竖标 + 鼠标悬停十字线与读数浮层）
//! 2. 实时上下行网速曲线（下载/上传双曲线 + 自适应单位刻度 + 鼠标悬停读数）
//! 3. 最近 24 小时每小时丢包率柱状图

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::format::{fmt_hms, fmt_md_hm, fmt_speed, nice_latency_max, nice_speed_max};

pub const TARGET_COLORS_HEX: [u32; 6] = [
    0x38bdf8, 0xa78bfa, 0x34d399, 0xfbbf24, 0xf472b6, 0x22d3ee,
];
pub const CHART_BG_HEX: u32 = 0x0f172a;
pub const GRID_HEX: u32 = 0x1e293b;
pub const LOSS_HEX: u32 = 0xef4444;
pub const RX_HEX: u32 = 0x38bdf8;
pub const TX_HEX: u32 = 0x34d399;

#[derive(Clone)]
pub struct LatencySeries {
    pub name: String,
    pub color_hex: u32,
    pub points: Vec<(f64, Option<f64>)>,
}

fn nearest_latency(points: &[(f64, Option<f64>)], target_ts: f64) -> Option<(f64, Option<f64>, f64)> {
    let mut best: Option<(f64, Option<f64>, f64)> = None;
    for &(ts, rtt) in points {
        let d = (ts - target_ts).abs();
        if best.is_none_or(|b| d < b.2) {
            best = Some((ts, rtt, d));
            if d < 0.02 {
                break;
            }
        }
    }
    best
}

fn nearest_speed(points: &[(f64, f64, f64)], target_ts: f64) -> Option<(f64, f64, f64, f64)> {
    let mut best: Option<(f64, f64, f64, f64)> = None;
    for &(ts, rx, tx) in points {
        let d = (ts - target_ts).abs();
        if best.is_none_or(|b| d < b.3) {
            best = Some((ts, rx, tx, d));
            if d < 0.02 {
                break;
            }
        }
    }
    best
}

/// 渲染实时延迟与丢包曲线（含 Y/X 轴刻度、图例状态与悬停交互）。
pub fn render_latency_chart(
    series: Vec<LatencySeries>,
    now_ts: f64,
    window_sec: f64,
    hover_ratio: Option<f32>,
    on_hover: impl Fn(Option<f32>, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let start = now_ts - window_sec;
    let mut peak = 0.0f64;
    let mut has_loss = false;
    for s in &series {
        for &(ts, rtt) in &s.points {
            if ts < start {
                continue;
            }
            match rtt {
                Some(v) if v > peak => peak = v,
                None => has_loss = true,
                _ => {}
            }
        }
    }
    let y_max = nice_latency_max(peak);

    // 计算悬停采样点
    let hover_info: Option<(f64, f32, Vec<(String, u32, Option<f64>, f32)>)> =
        hover_ratio.and_then(|ratio| {
            let target_ts = start + (ratio.clamp(0.0, 1.0) as f64) * window_sec;
            let mut snap_ts: Option<f64> = None;
            let mut best_d = f64::INFINITY;
            let mut entries = Vec::new();
            for s in &series {
                if let Some((ts, rtt, d)) = nearest_latency(&s.points, target_ts) {
                    if ts < start {
                        continue;
                    }
                    if d < best_d {
                        best_d = d;
                        snap_ts = Some(ts);
                    }
                    let y_norm = match rtt {
                        Some(v) => (v.min(y_max) / y_max) as f32,
                        None => 0.0,
                    };
                    entries.push((s.name.clone(), s.color_hex, rtt, y_norm));
                }
            }
            let ts = snap_ts?;
            let x_norm = ((ts - start) / window_sec).clamp(0.0, 1.0) as f32;
            Some((ts, x_norm, entries))
        });

    let y_labels: Vec<String> = (0..5)
        .map(|i| format!("{:.0}", y_max * (4 - i) as f64 / 4.0))
        .collect();
    let x_labels: Vec<String> = (0..5)
        .map(|i| fmt_hms(start + window_sec * i as f64 / 4.0))
        .collect();

    let series_rc = Rc::new(series);
    let hover_x_norm = hover_info.as_ref().map(|h| h.1);
    let hover_dots: Vec<(u32, f32)> = hover_info
        .as_ref()
        .map(|h| h.2.iter().map(|e| (e.1, e.3)).collect())
        .unwrap_or_default();

    let on_hover_rc = Rc::new(on_hover);
    let on_hover_move = Rc::clone(&on_hover_rc);
    let on_hover_leave = Rc::clone(&on_hover_rc);
    let bounds_cell = Rc::new(std::cell::Cell::new(Bounds::<Pixels>::default()));
    let bounds_paint = Rc::clone(&bounds_cell);
    let bounds_move = Rc::clone(&bounds_cell);

    let hint = if has_loss {
        "悬停查看该时刻延迟 · 红线 = 丢包"
    } else {
        "悬停查看该时刻延迟"
    };

    div()
        .relative()
        .flex()
        .flex_col()
        .size_full()
        .bg(rgb(CHART_BG_HEX))
        .rounded_md()
        .overflow_hidden()
        .p(px(8.))
        .child(
            div()
                .flex()
                .flex_1()
                .min_h(px(110.))
                .child(
                    // Y 轴刻度列
                    div()
                        .w(px(44.))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .items_end()
                        .pr(px(6.))
                        .text_size(px(10.))
                        .text_color(rgb(0x7c8aa0))
                        .children(y_labels.into_iter().enumerate().map(|(i, lbl)| {
                            let text = if i == 0 {
                                format!("{lbl} ms")
                            } else {
                                lbl
                            };
                            div().child(text)
                        })),
                )
                .child(
                    // 绘图画布区域
                    div()
                        .id("latency-plot")
                        .relative()
                        .flex_1()
                        .size_full()
                        .on_mouse_move(move |ev: &MouseMoveEvent, window, cx| {
                            let b = bounds_move.get();
                            let w = f32::from(b.size.width);
                            if w > 4.0 && b.contains(&ev.position) {
                                let r = (f32::from(ev.position.x - b.origin.x) / w).clamp(0.0, 1.0);
                                on_hover_move(Some(r), window, cx);
                            } else {
                                on_hover_move(None, window, cx);
                            }
                        })
                        .on_hover(move |hovered, window, cx| {
                            if !hovered {
                                on_hover_leave(None, window, cx);
                            }
                        })
                        .child(
                            canvas(
                                move |bounds, _window, _cx| {
                                    bounds_paint.set(bounds);
                                    bounds
                                },
                                move |bounds, _, window, _cx| {
                                    let ox = f32::from(bounds.origin.x);
                                    let oy = f32::from(bounds.origin.y);
                                    let pw = f32::from(bounds.size.width);
                                    let ph = f32::from(bounds.size.height);
                                    if pw <= 10.0 || ph <= 10.0 {
                                        return;
                                    }

                                    // 网格线
                                    let grid_color: Hsla = rgb(GRID_HEX).into();
                                    for i in 0..5 {
                                        let y = oy + ph * i as f32 / 4.0;
                                        let mut pb = PathBuilder::stroke(px(1.0));
                                        pb.move_to(point(px(ox), px(y)));
                                        pb.line_to(point(px(ox + pw), px(y)));
                                        if let Ok(path) = pb.build() {
                                            window.paint_path(path, grid_color);
                                        }
                                        let x = ox + pw * i as f32 / 4.0;
                                        let mut pbv = PathBuilder::stroke(px(1.0));
                                        pbv.move_to(point(px(x), px(oy)));
                                        pbv.line_to(point(px(x), px(oy + ph)));
                                        if let Ok(path) = pbv.build() {
                                            window.paint_path(path, grid_color);
                                        }
                                    }

                                    // 各目标曲线与丢包红线
                                    let mut loss_xs = Vec::new();
                                    for s in series_rc.iter() {
                                        let col: Hsla = rgb(s.color_hex).into();
                                        let mut seg: Vec<Point<Pixels>> = Vec::new();
                                        let flush = |seg: &mut Vec<Point<Pixels>>, w: &mut Window| {
                                            if seg.len() >= 2 {
                                                let mut pb = PathBuilder::stroke(px(1.8));
                                                pb.move_to(seg[0]);
                                                for &pt in &seg[1..] {
                                                    pb.line_to(pt);
                                                }
                                                if let Ok(path) = pb.build() {
                                                    w.paint_path(path, col);
                                                }
                                            } else if seg.len() == 1 {
                                                let p = seg[0];
                                                w.paint_quad(fill(
                                                    Bounds::new(
                                                        point(p.x - px(2.), p.y - px(2.)),
                                                        size(px(4.), px(4.)),
                                                    ),
                                                    col,
                                                ));
                                            }
                                            seg.clear();
                                        };

                                        for &(ts, rtt) in &s.points {
                                            if ts < start {
                                                continue;
                                            }
                                            let x = ox + pw * ((ts - start) / window_sec) as f32;
                                            match rtt {
                                                None => {
                                                    flush(&mut seg, window);
                                                    loss_xs.push(x);
                                                }
                                                Some(v) => {
                                                    let y = oy + ph - ph * (v.min(y_max) / y_max) as f32;
                                                    seg.push(point(px(x), px(y)));
                                                }
                                            }
                                        }
                                        flush(&mut seg, window);
                                    }

                                    let loss_col: Hsla = rgb(LOSS_HEX).into();
                                    for x in loss_xs {
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                point(px(x - 1.0), px(oy + ph - 10.0)),
                                                size(px(2.0), px(10.0)),
                                            ),
                                            loss_col,
                                        ));
                                    }

                                    // 悬停虚线与高亮点
                                    if let Some(xn) = hover_x_norm {
                                        let hx = ox + pw * xn;
                                        let mut pb = PathBuilder::stroke(px(1.0))
                                            .dash_array(&[px(3.), px(3.)]);
                                        pb.move_to(point(px(hx), px(oy)));
                                        pb.line_to(point(px(hx), px(oy + ph)));
                                        if let Ok(path) = pb.build() {
                                            window.paint_path(path, Hsla::from(rgb(0x94a3b8)));
                                        }
                                        for &(c_hex, yn) in &hover_dots {
                                            let hy = oy + ph - ph * yn;
                                            window.paint_quad(fill(
                                                Bounds::new(
                                                    point(px(hx - 3.), px(hy - 3.)),
                                                    size(px(6.), px(6.)),
                                                ),
                                                rgb(c_hex),
                                            ));
                                        }
                                    }
                                },
                            )
                            .size_full(),
                        )
                        // 左上角提示文字
                        .child(
                            div()
                                .absolute()
                                .top(px(2.))
                                .left(px(6.))
                                .text_size(px(10.))
                                .text_color(rgb(0x64748b))
                                .child(hint),
                        )
                        // 右上角悬停读数面板
                        .when_some(hover_info, |el, (ts, _xn, entries)| {
                            el.child(
                                div()
                                    .absolute()
                                    .top(px(4.))
                                    .right(px(6.))
                                    .bg(rgba(0x1e293be8))
                                    .border_1()
                                    .border_color(rgb(0x475569))
                                    .rounded_sm()
                                    .px(px(8.))
                                    .py(px(4.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .text_size(px(11.))
                                    .child(div().text_color(rgb(0xe2e8f0)).child(fmt_hms(ts)))
                                    .children(entries.into_iter().map(|(name, c_hex, rtt, _)| {
                                        let val = match rtt {
                                            Some(v) => format!("{v:.0} ms"),
                                            None => "丢包".to_string(),
                                        };
                                        div()
                                            .text_color(rgb(c_hex))
                                            .child(format!("{name}  {val}"))
                                    })),
                            )
                        }),
                ),
        )
        .child(
            // X 轴时间刻度行
            div()
                .pl(px(44.))
                .pt(px(4.))
                .flex()
                .justify_between()
                .text_size(px(10.))
                .text_color(rgb(0x7c8aa0))
                .children(x_labels.into_iter().map(|lbl| div().child(lbl))),
        )
}

/// 渲染实时下载/上传网速曲线（含自适应速率单位与悬停读数）。
#[allow(clippy::too_many_arguments)]
pub fn render_speed_chart(
    points: Vec<(f64, f64, f64)>,
    now_ts: f64,
    window_sec: f64,
    unit: String,
    show_rx: bool,
    show_tx: bool,
    hover_ratio: Option<f32>,
    on_hover: impl Fn(Option<f32>, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let start = now_ts - window_sec;
    let mut peak = 0.0f64;
    for &(ts, rx, tx) in &points {
        if ts < start {
            continue;
        }
        if show_rx && rx > peak {
            peak = rx;
        }
        if show_tx && tx > peak {
            peak = tx;
        }
    }
    let y_max = nice_speed_max(peak, &unit);

    let hover_info: Option<(f64, f32, f64, f64)> = hover_ratio.and_then(|ratio| {
        let target_ts = start + (ratio.clamp(0.0, 1.0) as f64) * window_sec;
        let (ts, rx, tx, _) = nearest_speed(&points, target_ts)?;
        if ts < start {
            return None;
        }
        let xn = ((ts - start) / window_sec).clamp(0.0, 1.0) as f32;
        Some((ts, xn, rx, tx))
    });

    let y_labels: Vec<String> = (0..5)
        .map(|i| fmt_speed(y_max * (4 - i) as f64 / 4.0, &unit))
        .collect();
    let x_labels: Vec<String> = (0..5)
        .map(|i| fmt_hms(start + window_sec * i as f64 / 4.0))
        .collect();

    let pts_rc = Rc::new(points);
    let hover_plot = hover_info.map(|(_, xn, rx, tx)| {
        (
            xn,
            (rx.min(y_max) / y_max) as f32,
            (tx.min(y_max) / y_max) as f32,
        )
    });

    let on_hover_rc = Rc::new(on_hover);
    let on_hover_move = Rc::clone(&on_hover_rc);
    let on_hover_leave = Rc::clone(&on_hover_rc);
    let bounds_cell = Rc::new(std::cell::Cell::new(Bounds::<Pixels>::default()));
    let bounds_paint = Rc::clone(&bounds_cell);
    let bounds_move = Rc::clone(&bounds_cell);

    div()
        .relative()
        .flex()
        .flex_col()
        .size_full()
        .bg(rgb(CHART_BG_HEX))
        .rounded_md()
        .overflow_hidden()
        .p(px(8.))
        .child(
            div()
                .flex()
                .flex_1()
                .min_h(px(100.))
                .child(
                    div()
                        .w(px(64.))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .items_end()
                        .pr(px(6.))
                        .text_size(px(10.))
                        .text_color(rgb(0x7c8aa0))
                        .children(y_labels.into_iter().map(|lbl| div().child(lbl))),
                )
                .child(
                    div()
                        .id("speed-plot")
                        .relative()
                        .flex_1()
                        .size_full()
                        .on_mouse_move(move |ev: &MouseMoveEvent, window, cx| {
                            let b = bounds_move.get();
                            let w = f32::from(b.size.width);
                            if w > 4.0 && b.contains(&ev.position) {
                                let r = (f32::from(ev.position.x - b.origin.x) / w).clamp(0.0, 1.0);
                                on_hover_move(Some(r), window, cx);
                            } else {
                                on_hover_move(None, window, cx);
                            }
                        })
                        .on_hover(move |hovered, window, cx| {
                            if !hovered {
                                on_hover_leave(None, window, cx);
                            }
                        })
                        .child(
                            canvas(
                                move |bounds, _window, _cx| {
                                    bounds_paint.set(bounds);
                                    bounds
                                },
                                move |bounds, _, window, _cx| {
                                    let ox = f32::from(bounds.origin.x);
                                    let oy = f32::from(bounds.origin.y);
                                    let pw = f32::from(bounds.size.width);
                                    let ph = f32::from(bounds.size.height);
                                    if pw <= 10.0 || ph <= 10.0 {
                                        return;
                                    }

                                    let grid_col: Hsla = rgb(GRID_HEX).into();
                                    for i in 0..5 {
                                        let y = oy + ph * i as f32 / 4.0;
                                        let mut pb = PathBuilder::stroke(px(1.0));
                                        pb.move_to(point(px(ox), px(y)));
                                        pb.line_to(point(px(ox + pw), px(y)));
                                        if let Ok(path) = pb.build() {
                                            window.paint_path(path, grid_col);
                                        }
                                        let x = ox + pw * i as f32 / 4.0;
                                        let mut pbv = PathBuilder::stroke(px(1.0));
                                        pbv.move_to(point(px(x), px(oy)));
                                        pbv.line_to(point(px(x), px(oy + ph)));
                                        if let Ok(path) = pbv.build() {
                                            window.paint_path(path, grid_col);
                                        }
                                    }

                                    let paint_line = |is_rx: bool, color: Hsla, w_px: f32, w: &mut Window| {
                                        let mut pts: Vec<Point<Pixels>> = Vec::new();
                                        for &(ts, rx, tx) in pts_rc.iter() {
                                            if ts < start {
                                                continue;
                                            }
                                            let val = if is_rx { rx } else { tx };
                                            let x = ox + pw * ((ts - start) / window_sec) as f32;
                                            let y = oy + ph - ph * (val.min(y_max) / y_max) as f32;
                                            pts.push(point(px(x), px(y)));
                                        }
                                        if pts.len() >= 2 {
                                            let mut pb = PathBuilder::stroke(px(w_px));
                                            pb.move_to(pts[0]);
                                            for &p in &pts[1..] {
                                                pb.line_to(p);
                                            }
                                            if let Ok(path) = pb.build() {
                                                w.paint_path(path, color);
                                            }
                                        } else if pts.len() == 1 {
                                            w.paint_quad(fill(
                                                Bounds::new(
                                                    point(pts[0].x - px(2.), pts[0].y - px(2.)),
                                                    size(px(4.), px(4.)),
                                                ),
                                                color,
                                            ));
                                        }
                                    };

                                    if show_rx {
                                        paint_line(true, rgb(RX_HEX).into(), 1.9, window);
                                    }
                                    if show_tx {
                                        paint_line(false, rgb(TX_HEX).into(), 1.6, window);
                                    }

                                    if let Some((xn, rxn, txn)) = hover_plot {
                                        let hx = ox + pw * xn;
                                        let mut pb = PathBuilder::stroke(px(1.0))
                                            .dash_array(&[px(3.), px(3.)]);
                                        pb.move_to(point(px(hx), px(oy)));
                                        pb.line_to(point(px(hx), px(oy + ph)));
                                        if let Ok(path) = pb.build() {
                                            window.paint_path(path, Hsla::from(rgb(0x94a3b8)));
                                        }
                                        if show_rx {
                                            let hy = oy + ph - ph * rxn;
                                            window.paint_quad(fill(
                                                Bounds::new(point(px(hx - 3.), px(hy - 3.)), size(px(6.), px(6.))),
                                                rgb(RX_HEX),
                                            ));
                                        }
                                        if show_tx {
                                            let hy = oy + ph - ph * txn;
                                            window.paint_quad(fill(
                                                Bounds::new(point(px(hx - 3.), px(hy - 3.)), size(px(6.), px(6.))),
                                                rgb(TX_HEX),
                                            ));
                                        }
                                    }
                                },
                            )
                            .size_full(),
                        )
                        .child(
                            div()
                                .absolute()
                                .top(px(2.))
                                .left(px(6.))
                                .text_size(px(10.))
                                .text_color(rgb(0x64748b))
                                .child("悬停查看该时刻下载 / 上传网速"),
                        )
                        .when_some(hover_info, move |el, (ts, _xn, rx, tx)| {
                            el.child(
                                div()
                                    .absolute()
                                    .top(px(4.))
                                    .right(px(6.))
                                    .bg(rgba(0x1e293be8))
                                    .border_1()
                                    .border_color(rgb(0x475569))
                                    .rounded_sm()
                                    .px(px(8.))
                                    .py(px(4.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .text_size(px(11.))
                                    .child(div().text_color(rgb(0xe2e8f0)).child(fmt_hms(ts)))
                                    .when(show_rx, |d| {
                                        d.child(
                                            div()
                                                .text_color(rgb(RX_HEX))
                                                .child(format!("↓ 下载  {}", fmt_speed(rx, &unit))),
                                        )
                                    })
                                    .when(show_tx, |d| {
                                        d.child(
                                            div()
                                                .text_color(rgb(TX_HEX))
                                                .child(format!("↑ 上传  {}", fmt_speed(tx, &unit))),
                                        )
                                    }),
                            )
                        }),
                ),
        )
        .child(
            div()
                .pl(px(64.))
                .pt(px(4.))
                .flex()
                .justify_between()
                .text_size(px(10.))
                .text_color(rgb(0x7c8aa0))
                .children(x_labels.into_iter().map(|lbl| div().child(lbl))),
        )
}

/// 渲染最近 24 小时每小时丢包率柱状图。
pub fn render_loss_bars(buckets: Vec<(i64, i64, i64)>) -> impl IntoElement {
    let first_lbl = buckets.first().map(|b| fmt_md_hm(b.0)).unwrap_or_default();
    let last_lbl = buckets.last().map(|b| fmt_md_hm(b.0)).unwrap_or_default();
    let is_empty = buckets.is_empty();
    let buckets_rc = Rc::new(buckets);

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(rgb(0xffffff))
        .p(px(6.))
        .child(
            div()
                .flex()
                .flex_1()
                .min_h(px(120.))
                .child(
                    div()
                        .w(px(40.))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .items_end()
                        .pr(px(6.))
                        .text_size(px(10.))
                        .text_color(rgb(0x64748b))
                        .children(["100%", "75%", "50%", "25%", "0%"].into_iter().map(|t| div().child(t))),
                )
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .size_full()
                        .child(
                            canvas(
                                |bounds, _, _| bounds,
                                move |bounds, _, window, _| {
                                    let ox = f32::from(bounds.origin.x);
                                    let oy = f32::from(bounds.origin.y);
                                    let pw = f32::from(bounds.size.width);
                                    let ph = f32::from(bounds.size.height);
                                    if pw <= 10.0 || ph <= 10.0 {
                                        return;
                                    }
                                    let grid: Hsla = rgb(0xe2e8f0).into();
                                    for i in 0..5 {
                                        let y = oy + ph * i as f32 / 4.0;
                                        let mut pb = PathBuilder::stroke(px(1.0));
                                        pb.move_to(point(px(ox), px(y)));
                                        pb.line_to(point(px(ox + pw), px(y)));
                                        if let Ok(path) = pb.build() {
                                            window.paint_path(path, grid);
                                        }
                                    }
                                    let n = buckets_rc.len();
                                    if n == 0 {
                                        return;
                                    }
                                    let slot = pw / n as f32;
                                    let bar_w = (slot * 0.7).clamp(3.0, 18.0);
                                    for (idx, &(_ts, sent, lost)) in buckets_rc.iter().enumerate() {
                                        let rate = if sent > 0 {
                                            (lost as f64 / sent as f64 * 100.0).clamp(0.0, 100.0)
                                        } else {
                                            0.0
                                        };
                                        let x = ox + slot * (idx as f32 + 0.5);
                                        let h = ph * (rate as f32 / 100.0);
                                        let h_vis = if rate > 0.0 { h.max(2.0) } else { 2.0 };
                                        let col = if rate >= 5.0 {
                                            rgb(LOSS_HEX)
                                        } else if rate > 0.0 {
                                            rgb(0xf59e0b)
                                        } else {
                                            rgb(0x22c55e)
                                        };
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                point(px(x - bar_w / 2.0), px(oy + ph - h_vis)),
                                                size(px(bar_w), px(h_vis)),
                                            ),
                                            col,
                                        ));
                                    }
                                },
                            )
                            .size_full(),
                        )
                        .when(is_empty, |el| {
                            el.child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(12.))
                                    .text_color(rgb(0x94a3b8))
                                    .child("暂无历史数据"),
                            )
                        }),
                ),
        )
        .when(!is_empty, |el| {
            el.child(
                div()
                    .pl(px(40.))
                    .pt(px(4.))
                    .flex()
                    .justify_between()
                    .text_size(px(10.))
                    .text_color(rgb(0x64748b))
                    .child(first_lbl)
                    .child(last_lbl),
            )
        })
}
