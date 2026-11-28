//! GPU 加速图表组件（基于 GPUI Canvas + PathBuilder）：
//! 1. 实时延迟与丢包曲线（清透亮色画布 + 线性渐变面积填充 + 丢包竖带 + 悬停十字线与读数浮层）
//! 2. 实时上下行网速曲线（下载/上传双渐变面积曲线 + 与延迟图像素级对齐坐标轴 + 悬停读数）
//! 3. 最近 24 小时每小时丢包率柱状图（带轨道底色 + 悬停小时明细浮层）

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

use crate::format::{fmt_hms, fmt_md_hm, fmt_speed, nice_latency_max, nice_speed_max};

pub const TARGET_COLORS_HEX: [u32; 6] = [
    0x2563eb, // 钴蓝（默认网关/主目标）
    0x7c3aed, // 靛紫
    0x059669, // 翠绿
    0xd97706, // 琥珀
    0xdb2777, // 玫红
    0x0891b2, // 青蓝
];
pub const CHART_BG_HEX: u32 = 0xf8fafc;
pub const CHART_BORDER_HEX: u32 = 0xe2e8f0;
pub const GRID_HEX: u32 = 0xe2e8f0;
pub const GRID_SUBTLE_HEX: u32 = 0xf1f5f9;
pub const BASELINE_HEX: u32 = 0xcbd5e1;
pub const LOSS_HEX: u32 = 0xef4444;
pub const RX_HEX: u32 = 0x0284c7;
pub const TX_HEX: u32 = 0x10b981;

fn hex_alpha(hex: u32, alpha: f32) -> Hsla {
    let mut c: Hsla = rgb(hex).into();
    c.a = alpha;
    c
}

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

fn paint_grid(ox: f32, oy: f32, pw: f32, ph: f32, window: &mut Window) {
    let grid_h: Hsla = rgb(GRID_HEX).into();
    let grid_v: Hsla = rgb(GRID_SUBTLE_HEX).into();
    let base: Hsla = rgb(BASELINE_HEX).into();

    for i in 1..4 {
        let x = ox + pw * i as f32 / 4.0;
        let mut pbv = PathBuilder::stroke(px(1.0));
        pbv.move_to(point(px(x), px(oy)));
        pbv.line_to(point(px(x), px(oy + ph)));
        if let Ok(path) = pbv.build() {
            window.paint_path(path, grid_v);
        }
    }
    for i in 0..5 {
        let y = oy + ph * i as f32 / 4.0;
        let mut pb = PathBuilder::stroke(px(1.0));
        pb.move_to(point(px(ox), px(y)));
        pb.line_to(point(px(ox + pw), px(y)));
        if let Ok(path) = pb.build() {
            window.paint_path(path, if i == 4 { base } else { grid_h });
        }
    }
}

fn paint_area_and_line(
    pts: &[Point<Pixels>],
    bottom_y: f32,
    color_hex: u32,
    area_alpha: f32,
    stroke_w: f32,
    window: &mut Window,
) {
    if pts.len() >= 2 {
        let mut area = PathBuilder::fill();
        area.move_to(point(pts[0].x, px(bottom_y)));
        for &pt in pts {
            area.line_to(pt);
        }
        area.line_to(point(pts[pts.len() - 1].x, px(bottom_y)));
        area.close();
        if let Ok(path) = area.build() {
            window.paint_path(
                path,
                linear_gradient(
                    180.0,
                    linear_color_stop(hex_alpha(color_hex, area_alpha), 0.0),
                    linear_color_stop(hex_alpha(color_hex, 0.0), 1.0),
                ),
            );
        }

        let mut pb = PathBuilder::stroke(px(stroke_w));
        pb.move_to(pts[0]);
        for &pt in &pts[1..] {
            pb.line_to(pt);
        }
        if let Ok(path) = pb.build() {
            window.paint_path(path, Hsla::from(rgb(color_hex)));
        }
    } else if pts.len() == 1 {
        let p = pts[0];
        window.paint_quad(fill(
            Bounds::new(point(p.x - px(2.5), p.y - px(2.5)), size(px(5.), px(5.))),
            rgb(color_hex),
        ));
    }
}

fn paint_hover_dot(hx: f32, hy: f32, color_hex: u32, window: &mut Window) {
    window.paint_quad(fill(
        Bounds::new(point(px(hx - 4.0), px(hy - 4.0)), size(px(8.), px(8.))),
        rgb(0xffffff),
    ));
    window.paint_quad(fill(
        Bounds::new(point(px(hx - 2.5), px(hy - 2.5)), size(px(5.), px(5.))),
        rgb(color_hex),
    ));
}

/// 渲染实时延迟与丢包曲线（清透亮色画布 + 线性渐变填充 + 丢包竖带 + 悬停卡片）。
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
    let hover_dots: Vec<(u32, f32, bool)> = hover_info
        .as_ref()
        .map(|h| h.2.iter().map(|e| (e.1, e.3, e.2.is_some())).collect())
        .unwrap_or_default();

    let on_hover_rc = Rc::new(on_hover);
    let on_hover_move = Rc::clone(&on_hover_rc);
    let on_hover_leave = Rc::clone(&on_hover_rc);
    let bounds_cell = Rc::new(std::cell::Cell::new(Bounds::<Pixels>::default()));
    let bounds_paint = Rc::clone(&bounds_cell);
    let bounds_move = Rc::clone(&bounds_cell);

    let hint = if has_loss {
        "悬停查看时刻延迟 · 红带 = 丢包"
    } else {
        "悬停查看时刻延迟"
    };

    div()
        .relative()
        .flex()
        .flex_col()
        .size_full()
        .bg(rgb(CHART_BG_HEX))
        .border_1()
        .border_color(rgb(CHART_BORDER_HEX))
        .rounded_lg()
        .overflow_hidden()
        .p(px(10.))
        .child(
            div()
                .flex()
                .flex_1()
                .min_h(px(108.))
                .child(
                    // 统一 64px 宽 Y 轴刻度列，确保与网速图严格垂直对齐
                    div()
                        .w(px(64.))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .items_end()
                        .pr(px(8.))
                        .text_size(px(10.))
                        .font_family("Consolas")
                        .text_color(rgb(0x64748b))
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

                                    paint_grid(ox, oy, pw, ph, window);

                                    let bottom_y = oy + ph;
                                    let mut loss_xs = Vec::new();
                                    for s in series_rc.iter() {
                                        let mut seg: Vec<Point<Pixels>> = Vec::new();
                                        for &(ts, rtt) in &s.points {
                                            if ts < start {
                                                continue;
                                            }
                                            let x = ox + pw * ((ts - start) / window_sec) as f32;
                                            match rtt {
                                                None => {
                                                    paint_area_and_line(
                                                        &seg,
                                                        bottom_y,
                                                        s.color_hex,
                                                        0.12,
                                                        2.0,
                                                        window,
                                                    );
                                                    seg.clear();
                                                    loss_xs.push(x);
                                                }
                                                Some(v) => {
                                                    let y = oy + ph - ph * (v.min(y_max) / y_max) as f32;
                                                    seg.push(point(px(x), px(y)));
                                                }
                                            }
                                        }
                                        paint_area_and_line(&seg, bottom_y, s.color_hex, 0.12, 2.0, window);
                                    }

                                    let loss_band = hex_alpha(LOSS_HEX, 0.14);
                                    let loss_mark: Hsla = rgb(LOSS_HEX).into();
                                    for x in loss_xs {
                                        window.paint_quad(fill(
                                            Bounds::new(point(px(x - 1.5), px(oy)), size(px(3.0), px(ph))),
                                            loss_band,
                                        ));
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                point(px(x - 1.25), px(oy + ph - 10.0)),
                                                size(px(2.5), px(10.0)),
                                            ),
                                            loss_mark,
                                        ));
                                    }

                                    if let Some(xn) = hover_x_norm {
                                        let hx = ox + pw * xn;
                                        let mut pb = PathBuilder::stroke(px(1.0))
                                            .dash_array(&[px(3.), px(3.)]);
                                        pb.move_to(point(px(hx), px(oy)));
                                        pb.line_to(point(px(hx), px(oy + ph)));
                                        if let Ok(path) = pb.build() {
                                            window.paint_path(path, Hsla::from(rgb(0x94a3b8)));
                                        }
                                        for &(c_hex, yn, is_ok) in &hover_dots {
                                            if is_ok {
                                                let hy = oy + ph - ph * yn;
                                                paint_hover_dot(hx, hy, c_hex, window);
                                            }
                                        }
                                    }
                                },
                            )
                            .size_full(),
                        )
                        .child(
                            div()
                                .absolute()
                                .top(px(3.))
                                .left(px(8.))
                                .text_size(px(10.))
                                .text_color(rgb(0x94a3b8))
                                .child(hint),
                        )
                        .when_some(hover_info, |el, (ts, _xn, entries)| {
                            el.child(
                                div()
                                    .absolute()
                                    .top(px(6.))
                                    .right(px(8.))
                                    .min_w(px(150.))
                                    .bg(rgba(0xffffffef))
                                    .border_1()
                                    .border_color(rgb(0xcbd5e1))
                                    .rounded_lg()
                                    .shadow_md()
                                    .px(px(10.))
                                    .py(px(6.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .text_size(px(11.))
                                    .child(
                                        div()
                                            .pb(px(3.))
                                            .border_b_1()
                                            .border_color(rgb(0xf1f5f9))
                                            .font_family("Consolas")
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0x475569))
                                            .child(fmt_hms(ts)),
                                    )
                                    .children(entries.into_iter().map(|(name, c_hex, rtt, _)| {
                                        let (val, val_col) = match rtt {
                                            Some(v) => (format!("{v:.0} ms"), rgb(0x0f172a)),
                                            None => ("丢包".to_string(), rgb(LOSS_HEX)),
                                        };
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(10.))
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(6.))
                                                    .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(rgb(c_hex)))
                                                    .child(div().text_color(rgb(0x334155)).child(name)),
                                            )
                                            .child(
                                                div()
                                                    .font_family("Consolas")
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(val_col)
                                                    .child(val),
                                            )
                                    })),
                            )
                        }),
                ),
        )
        .child(
            div()
                .pl(px(64.))
                .pt(px(5.))
                .flex()
                .justify_between()
                .text_size(px(10.))
                .font_family("Consolas")
                .text_color(rgb(0x64748b))
                .children(x_labels.into_iter().map(|lbl| div().child(lbl))),
        )
}

/// 渲染实时下载/上传网速曲线（渐变面积填充 + 与延迟图像素级对齐坐标轴 + 悬停卡片）。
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
        .border_1()
        .border_color(rgb(CHART_BORDER_HEX))
        .rounded_lg()
        .overflow_hidden()
        .p(px(10.))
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
                        .pr(px(8.))
                        .text_size(px(10.))
                        .font_family("Consolas")
                        .text_color(rgb(0x64748b))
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

                                    paint_grid(ox, oy, pw, ph, window);
                                    let bottom_y = oy + ph;

                                    let collect_pts = |is_rx: bool| -> Vec<Point<Pixels>> {
                                        let mut pts = Vec::new();
                                        for &(ts, rx, tx) in pts_rc.iter() {
                                            if ts < start {
                                                continue;
                                            }
                                            let val = if is_rx { rx } else { tx };
                                            let x = ox + pw * ((ts - start) / window_sec) as f32;
                                            let y = oy + ph - ph * (val.min(y_max) / y_max) as f32;
                                            pts.push(point(px(x), px(y)));
                                        }
                                        pts
                                    };

                                    if show_rx {
                                        let pts = collect_pts(true);
                                        paint_area_and_line(&pts, bottom_y, RX_HEX, 0.22, 2.0, window);
                                    }
                                    if show_tx {
                                        let pts = collect_pts(false);
                                        paint_area_and_line(&pts, bottom_y, TX_HEX, 0.15, 1.8, window);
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
                                            paint_hover_dot(hx, oy + ph - ph * rxn, RX_HEX, window);
                                        }
                                        if show_tx {
                                            paint_hover_dot(hx, oy + ph - ph * txn, TX_HEX, window);
                                        }
                                    }
                                },
                            )
                            .size_full(),
                        )
                        .child(
                            div()
                                .absolute()
                                .top(px(3.))
                                .left(px(8.))
                                .text_size(px(10.))
                                .text_color(rgb(0x94a3b8))
                                .child("悬停查看时刻下载 / 上传网速"),
                        )
                        .when_some(hover_info, move |el, (ts, _xn, rx, tx)| {
                            el.child(
                                div()
                                    .absolute()
                                    .top(px(6.))
                                    .right(px(8.))
                                    .min_w(px(164.))
                                    .bg(rgba(0xffffffef))
                                    .border_1()
                                    .border_color(rgb(0xcbd5e1))
                                    .rounded_lg()
                                    .shadow_md()
                                    .px(px(10.))
                                    .py(px(6.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .text_size(px(11.))
                                    .child(
                                        div()
                                            .pb(px(3.))
                                            .border_b_1()
                                            .border_color(rgb(0xf1f5f9))
                                            .font_family("Consolas")
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0x475569))
                                            .child(fmt_hms(ts)),
                                    )
                                    .when(show_rx, |d| {
                                        d.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(10.))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(6.))
                                                        .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(rgb(RX_HEX)))
                                                        .child(div().text_color(rgb(0x334155)).child("↓ 下载")),
                                                )
                                                .child(
                                                    div()
                                                        .font_family("Consolas")
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(rgb(RX_HEX))
                                                        .child(fmt_speed(rx, &unit)),
                                                ),
                                        )
                                    })
                                    .when(show_tx, |d| {
                                        d.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(10.))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap(px(6.))
                                                        .child(div().w(px(7.)).h(px(7.)).rounded_full().bg(rgb(TX_HEX)))
                                                        .child(div().text_color(rgb(0x334155)).child("↑ 上传")),
                                                )
                                                .child(
                                                    div()
                                                        .font_family("Consolas")
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(rgb(TX_HEX))
                                                        .child(fmt_speed(tx, &unit)),
                                                ),
                                        )
                                    }),
                            )
                        }),
                ),
        )
        .child(
            div()
                .pl(px(64.))
                .pt(px(5.))
                .flex()
                .justify_between()
                .text_size(px(10.))
                .font_family("Consolas")
                .text_color(rgb(0x64748b))
                .children(x_labels.into_iter().map(|lbl| div().child(lbl))),
        )
}

/// 渲染最近 24 小时每小时丢包率柱状图（轨道底色 + 悬停小时明细浮层）。
pub fn render_loss_bars(
    buckets: Vec<(i64, i64, i64)>,
    hover_idx: Option<usize>,
    on_hover: impl Fn(Option<usize>, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let first_lbl = buckets.first().map(|b| fmt_md_hm(b.0)).unwrap_or_default();
    let mid_lbl = if buckets.len() >= 3 {
        fmt_md_hm(buckets[buckets.len() / 2].0)
    } else {
        String::new()
    };
    let last_lbl = buckets.last().map(|b| fmt_md_hm(b.0)).unwrap_or_default();
    let is_empty = buckets.is_empty();
    let hover_detail = hover_idx.and_then(|i| buckets.get(i).copied());
    let n_buckets = buckets.len();
    let buckets_rc = Rc::new(buckets);

    let on_hover_rc = Rc::new(on_hover);
    let on_hover_move = Rc::clone(&on_hover_rc);
    let on_hover_leave = Rc::clone(&on_hover_rc);
    let bounds_cell = Rc::new(std::cell::Cell::new(Bounds::<Pixels>::default()));
    let bounds_paint = Rc::clone(&bounds_cell);
    let bounds_move = Rc::clone(&bounds_cell);

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(rgb(CHART_BG_HEX))
        .border_1()
        .border_color(rgb(CHART_BORDER_HEX))
        .rounded_lg()
        .p(px(10.))
        .child(
            div()
                .flex()
                .flex_1()
                .min_h(px(120.))
                .child(
                    div()
                        .w(px(46.))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .items_end()
                        .pr(px(8.))
                        .text_size(px(10.))
                        .font_family("Consolas")
                        .text_color(rgb(0x64748b))
                        .children(["100%", "75%", "50%", "25%", "0%"].into_iter().map(|t| div().child(t))),
                )
                .child(
                    div()
                        .id("loss-bars-plot")
                        .relative()
                        .flex_1()
                        .size_full()
                        .on_mouse_move(move |ev: &MouseMoveEvent, window, cx| {
                            let b = bounds_move.get();
                            let w = f32::from(b.size.width);
                            if n_buckets > 0 && w > 4.0 && b.contains(&ev.position) {
                                let r = (f32::from(ev.position.x - b.origin.x) / w).clamp(0.0, 0.9999);
                                let idx = ((r * n_buckets as f32).floor() as usize).min(n_buckets - 1);
                                on_hover_move(Some(idx), window, cx);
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
                                move |bounds, _, _| {
                                    bounds_paint.set(bounds);
                                    bounds
                                },
                                move |bounds, _, window, _| {
                                    let ox = f32::from(bounds.origin.x);
                                    let oy = f32::from(bounds.origin.y);
                                    let pw = f32::from(bounds.size.width);
                                    let ph = f32::from(bounds.size.height);
                                    if pw <= 10.0 || ph <= 10.0 {
                                        return;
                                    }
                                    let grid: Hsla = rgb(GRID_HEX).into();
                                    let base: Hsla = rgb(BASELINE_HEX).into();
                                    for i in 0..5 {
                                        let y = oy + ph * i as f32 / 4.0;
                                        let mut pb = PathBuilder::stroke(px(1.0));
                                        pb.move_to(point(px(ox), px(y)));
                                        pb.line_to(point(px(ox + pw), px(y)));
                                        if let Ok(path) = pb.build() {
                                            window.paint_path(path, if i == 4 { base } else { grid });
                                        }
                                    }
                                    let n = buckets_rc.len();
                                    if n == 0 {
                                        return;
                                    }
                                    let slot = pw / n as f32;
                                    let bar_w = (slot * 0.62).clamp(4.0, 20.0);
                                    for (idx, &(_ts, sent, lost)) in buckets_rc.iter().enumerate() {
                                        let rate = if sent > 0 {
                                            (lost as f64 / sent as f64 * 100.0).clamp(0.0, 100.0)
                                        } else {
                                            0.0
                                        };
                                        let x = ox + slot * (idx as f32 + 0.5);
                                        let track_col = if hover_idx == Some(idx) {
                                            rgb(0xe2e8f0)
                                        } else {
                                            rgb(0xf1f5f9)
                                        };
                                        window.paint_quad(fill(
                                            Bounds::new(
                                                point(px(x - bar_w / 2.0), px(oy)),
                                                size(px(bar_w), px(ph)),
                                            ),
                                            track_col,
                                        ));

                                        let h = ph * (rate as f32 / 100.0);
                                        let h_vis = if rate > 0.0 { h.max(3.0) } else { 3.0 };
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
                        .when_some(hover_detail, |el, (ts, sent, lost)| {
                            let rate = if sent > 0 {
                                lost as f64 / sent as f64 * 100.0
                            } else {
                                0.0
                            };
                            let col = if rate >= 5.0 {
                                rgb(LOSS_HEX)
                            } else if rate > 0.0 {
                                rgb(0xd97706)
                            } else {
                                rgb(0x16a34a)
                            };
                            el.child(
                                div()
                                    .absolute()
                                    .top(px(6.))
                                    .right(px(8.))
                                    .bg(rgba(0xffffffef))
                                    .border_1()
                                    .border_color(rgb(0xcbd5e1))
                                    .rounded_lg()
                                    .shadow_md()
                                    .px(px(10.))
                                    .py(px(6.))
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.))
                                    .text_size(px(11.))
                                    .child(
                                        div()
                                            .font_family("Consolas")
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0x475569))
                                            .child(fmt_md_hm(ts)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.))
                                            .child(
                                                div()
                                                    .font_family("Consolas")
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(col)
                                                    .child(format!("丢包率 {rate:.2}%")),
                                            )
                                            .child(
                                                div()
                                                    .font_family("Consolas")
                                                    .text_color(rgb(0x64748b))
                                                    .child(format!("({lost}/{sent})")),
                                            ),
                                    ),
                            )
                        })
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
                                    .child("暂无近 24 小时分钟统计数据"),
                            )
                        }),
                ),
        )
        .when(!is_empty, |el| {
            el.child(
                div()
                    .pl(px(46.))
                    .pt(px(5.))
                    .flex()
                    .justify_between()
                    .text_size(px(10.))
                    .font_family("Consolas")
                    .text_color(rgb(0x64748b))
                    .child(first_lbl)
                    .when(!mid_lbl.is_empty(), |d| d.child(mid_lbl))
                    .child(last_lbl),
            )
        })
}
