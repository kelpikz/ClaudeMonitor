//! Direct2D/DirectWrite allowance history chart renderer producing Slint-ready `RgbaBitmap`s.
//!
//! Renders one horizontal lane per provider with fixed 0%–100% Y-axis gridlines, local-time
//! X-axis ticks, per-provider colored line segments with explicit breaks on gaps, and
//! vertical dashed reset markers.

use chrono::{DateTime, Duration, Local, NaiveTime, TimeZone, Utc};
use claudemonitor_core::models::{AllowanceReport, ProviderAllowanceChart, ThemeMode};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::ID2D1RenderTarget;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
};

use crate::d2d::{D2dRenderer, RgbaBitmap};
use crate::d2d_point;
use crate::dpi::{DEFAULT_DPI, scale_f32_for_dpi};
use crate::error::WinError;

/// Theme colors for the allowance history chart canvas.
struct ChartPalette {
    bg: (u8, u8, u8),
    fg: (u8, u8, u8),
    muted: (u8, u8, u8),
    rule: (u8, u8, u8),
}

fn palette_for(theme: ThemeMode) -> ChartPalette {
    match theme {
        ThemeMode::Dark => ChartPalette {
            bg: (43, 43, 43),
            fg: (245, 245, 245),
            muted: (176, 176, 176),
            rule: (69, 69, 69),
        },
        ThemeMode::Light => ChartPalette {
            bg: (255, 255, 255),
            fg: (32, 32, 32),
            muted: (98, 98, 98),
            rule: (221, 221, 221),
        },
    }
}

/// Design heights of one lane's parts at 96 DPI.
const BASE_LANE_HEADER: f32 = 28.0;
const BASE_LANE_DATES: f32 = 26.0;
const BASE_LANE_TAIL: f32 = 10.0;
const BASE_LANE_GAP: f32 = 6.0;
/// The least graph height that keeps the 0%, 50%, and 100% labels apart.
const BASE_MIN_GRAPH: f32 = 28.0;
const BASE_FOOTER_HEIGHT: f32 = 30.0;

/// Vertical layout of the chart in physical pixels.
///
/// The lanes share exactly the space above the footer, so nothing can reach into it. When a
/// lane at the full scale would be too low for its labels, the whole chart uses a lower `dpi`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ChartLayout {
    dpi: u32,
    footer_top: f32,
    lane_h: f32,
}

impl ChartLayout {
    /// Work out the layout of `lane_count` lanes on a canvas of `height` pixels.
    fn new(height: u32, lane_count: usize, dpi: u32) -> Self {
        let lanes = lane_count.max(1) as f32;
        let min_lane = BASE_LANE_HEADER + BASE_MIN_GRAPH + BASE_LANE_DATES + BASE_LANE_GAP;
        let min_height = lanes * min_lane + BASE_FOOTER_HEIGHT;
        let largest_dpi = (height as f32 * DEFAULT_DPI as f32 / min_height) as u32;
        let wanted_dpi = if dpi == 0 { DEFAULT_DPI } else { dpi };
        let dpi = wanted_dpi.min(largest_dpi).max(1);

        let footer_top = height as f32 - scale_f32_for_dpi(BASE_FOOTER_HEIGHT, dpi);
        Self {
            dpi,
            footer_top,
            lane_h: footer_top / lanes,
        }
    }

    /// Return the `(top, bottom)` of lane `idx`, without the gap below it.
    fn lane(&self, idx: usize) -> (f32, f32) {
        let top = idx as f32 * self.lane_h;
        let gap = scale_f32_for_dpi(BASE_LANE_GAP, self.dpi);
        (top, top + self.lane_h - gap)
    }

    /// Return the `(top, bottom)` of the graph area inside lane `idx`.
    fn graph(&self, idx: usize, show_dates: bool) -> (f32, f32) {
        let (top, bottom) = self.lane(idx);
        let below = if show_dates {
            BASE_LANE_DATES
        } else {
            BASE_LANE_TAIL
        };
        (
            top + scale_f32_for_dpi(BASE_LANE_HEADER, self.dpi),
            bottom - scale_f32_for_dpi(below, self.dpi),
        )
    }
}

/// Compute evenly spaced local-time X-axis tick timestamps for a 24h or 7d range.
pub fn chart_ticks(start: DateTime<Utc>, end: DateTime<Utc>) -> Vec<DateTime<Utc>> {
    if end <= start {
        return Vec::new();
    }
    let span = end - start;
    if span <= Duration::hours(24) {
        let secs = span.num_seconds();
        return (0..=4)
            .map(|i| start + Duration::seconds(secs * i / 4))
            .collect();
    }

    let start_local_date = start.with_timezone(&Local).date_naive();
    let end_local_date = end.with_timezone(&Local).date_naive();
    let mut ticks = Vec::new();
    let mut current = start_local_date;
    while current <= end_local_date {
        if let Some(naive) = current.and_time(NaiveTime::MIN).into()
            && let Some(local_dt) = Local.from_local_datetime(&naive).earliest()
        {
            let utc_dt = local_dt.with_timezone(&Utc);
            if utc_dt >= start && utc_dt <= end {
                ticks.push(utc_dt);
            }
        }
        let Some(next) = current.succ_opt() else {
            break;
        };
        current = next;
    }
    if ticks.is_empty() {
        ticks.push(start);
        ticks.push(end);
    }
    ticks
}

/// Render `report` into a straight-alpha [`RgbaBitmap`] ready for `slint::Image::from_rgba8`.
pub fn render_allowance_chart(
    renderer: &D2dRenderer,
    report: &AllowanceReport,
    width: u32,
    height: u32,
    dpi: u32,
    theme: ThemeMode,
) -> Result<RgbaBitmap, WinError> {
    if width == 0 || height == 0 {
        return Err(WinError::InvalidArgument(
            "chart dimensions must be positive".to_string(),
        ));
    }

    let pal = palette_for(theme);
    let layout = ChartLayout::new(height, report.providers.len(), dpi);
    let s = |v: f32| scale_f32_for_dpi(v, layout.dpi);
    let ticks = chart_ticks(report.range_start, report.range_end);

    let bgra = renderer.render_bgra(width, height, |rt, d2d| {
        let bg_brush = d2d.solid_brush(rt, pal.bg, 1.0)?;
        unsafe {
            rt.FillRectangle(
                &D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: width as f32,
                    bottom: height as f32,
                },
                &bg_brush,
            );
        }

        if report.providers.is_empty() {
            let empty_fmt = d2d.ui_text_format(
                s(13.0),
                DWRITE_FONT_WEIGHT_REGULAR,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            )?;
            let muted = d2d.solid_brush(rt, pal.muted, 1.0)?;
            d2d.draw_text(
                rt,
                "Waiting for allowance observations.",
                &empty_fmt,
                D2D_RECT_F {
                    left: 0.0,
                    top: 0.0,
                    right: width as f32,
                    bottom: height as f32,
                },
                &muted,
            );
            return Ok(());
        }

        let lane_count = report.providers.len();
        let rule_brush = d2d.solid_brush(rt, pal.rule, 1.0)?;

        for (idx, provider) in report.providers.iter().enumerate() {
            let show_dates = idx + 1 == lane_count;
            draw_provider_lane(
                rt,
                d2d,
                report,
                provider,
                &ticks,
                width as f32,
                &layout,
                idx,
                show_dates,
                &pal,
            )?;

            if idx + 1 < lane_count {
                let sep_y = layout.lane(idx).1 + s(BASE_LANE_GAP * 0.5);
                unsafe {
                    rt.DrawLine(
                        d2d_point!(s(12.0), sep_y),
                        d2d_point!(width as f32 - s(12.0), sep_y),
                        &rule_brush,
                        s(1.0).max(1.0),
                        None,
                    );
                }
            }
        }

        // Footer weekly reset labels
        let footer_fmt = d2d.ui_text_format(
            s(11.0),
            DWRITE_FONT_WEIGHT_REGULAR,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        )?;
        let muted = d2d.solid_brush(rt, pal.muted, 1.0)?;
        let step = (width as f32 - s(24.0)) / lane_count as f32;
        for (idx, provider) in report.providers.iter().enumerate() {
            let x0 = s(12.0) + idx as f32 * step;
            let text = format!(
                "{} weekly: {}",
                provider.provider.label(),
                provider.weekly_reset_label
            );
            d2d.draw_text(
                rt,
                &text,
                &footer_fmt,
                D2D_RECT_F {
                    left: x0,
                    top: layout.footer_top,
                    right: x0 + step - s(8.0),
                    bottom: height as f32 - s(4.0),
                },
                &muted,
            );
        }

        Ok(())
    })?;

    Ok(bgra.to_rgba_straight())
}

/// Plot one provider's lane: title, 0/50/100% gridlines, time ticks, line segments, reset markers.
#[allow(clippy::too_many_arguments)]
fn draw_provider_lane(
    rt: &ID2D1RenderTarget,
    d2d: &D2dRenderer,
    report: &AllowanceReport,
    provider: &ProviderAllowanceChart,
    ticks: &[DateTime<Utc>],
    canvas_w: f32,
    layout: &ChartLayout,
    lane_idx: usize,
    show_dates: bool,
    pal: &ChartPalette,
) -> Result<(), WinError> {
    let s = |v: f32| scale_f32_for_dpi(v, layout.dpi);
    let left = s(50.0);
    let right = (canvas_w - s(14.0)).max(left + 10.0);
    let (top, _) = layout.lane(lane_idx);
    let (graph_top, graph_bottom) = layout.graph(lane_idx, show_dates);

    let fg_brush = d2d.solid_brush(rt, pal.fg, 1.0)?;
    let muted_brush = d2d.solid_brush(rt, pal.muted, 1.0)?;
    let rule_brush = d2d.solid_brush(rt, pal.rule, 1.0)?;

    let title_fmt = d2d.ui_text_format(
        s(12.5),
        DWRITE_FONT_WEIGHT_SEMI_BOLD,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    )?;
    let y_label_fmt = d2d.ui_text_format(
        s(10.5),
        DWRITE_FONT_WEIGHT_REGULAR,
        DWRITE_TEXT_ALIGNMENT_TRAILING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    )?;
    let x_label_fmt = d2d.ui_text_format(
        s(10.5),
        DWRITE_FONT_WEIGHT_REGULAR,
        DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    )?;

    // Provider heading
    d2d.draw_text(
        rt,
        provider.provider.label(),
        &title_fmt,
        D2D_RECT_F {
            left: s(12.0),
            top: top + s(2.0),
            right: s(160.0),
            bottom: top + s(22.0),
        },
        &fg_brush,
    );

    // Fixed 0%, 50%, 100% Y-axis gridlines
    for pct in [0u8, 50, 100] {
        let y = graph_bottom - (graph_bottom - graph_top) * (pct as f32 / 100.0);
        unsafe {
            rt.DrawLine(
                d2d_point!(left, y),
                d2d_point!(right, y),
                &rule_brush,
                s(1.0).max(1.0),
                None,
            );
        }
        d2d.draw_text(
            rt,
            &format!("{pct}%"),
            &y_label_fmt,
            D2D_RECT_F {
                left: s(4.0),
                top: y - s(8.0),
                right: left - s(7.0),
                bottom: y + s(8.0),
            },
            &muted_brush,
        );
    }

    let duration_secs = (report.range_end - report.range_start).num_seconds().max(1) as f64;
    let project_x = |ts: DateTime<Utc>| -> f32 {
        let elapsed = (ts - report.range_start).num_seconds() as f64;
        let ratio = (elapsed / duration_secs).clamp(0.0, 1.0) as f32;
        left + (right - left) * ratio
    };
    let project_y = |used_pct: f64| -> f32 {
        let clamped = used_pct.clamp(0.0, 100.0) as f32;
        graph_bottom - (graph_bottom - graph_top) * (clamped / 100.0)
    };

    // Vertical time-axis gridlines + X-axis tick labels
    let multi_day = duration_secs > 86_400.0;
    for &ts in ticks {
        let col_x = project_x(ts);
        unsafe {
            rt.DrawLine(
                d2d_point!(col_x, graph_top),
                d2d_point!(col_x, graph_bottom),
                &rule_brush,
                s(1.0).max(1.0),
                None,
            );
        }
        if show_dates {
            let local_ts = ts.with_timezone(&Local);
            let label = if multi_day {
                local_ts.format("%d %b").to_string()
            } else {
                local_ts.format("%H:%M").to_string()
            };
            let lx = (col_x - s(18.0)).clamp(left, (canvas_w - s(54.0)).max(left));
            d2d.draw_text(
                rt,
                &label,
                &x_label_fmt,
                D2D_RECT_F {
                    left: lx,
                    top: graph_bottom + s(4.0),
                    right: lx + s(52.0),
                    bottom: graph_bottom + s(20.0),
                },
                &muted_brush,
            );
        }
    }

    // Per-provider colored line segments with explicit breaks between segments
    let series_brush = d2d.solid_brush(rt, provider.provider.chart_color_rgb(), 1.0)?;
    let stroke_w = s(1.8).max(1.2);
    for segment in &provider.segments {
        if segment.points.len() == 1 {
            let pt = &segment.points[0];
            let px = project_x(pt.timestamp);
            let py = project_y(pt.used_pct);
            let r = s(2.5).max(2.0);
            unsafe {
                rt.FillRectangle(
                    &D2D_RECT_F {
                        left: px - r,
                        top: py - r,
                        right: px + r,
                        bottom: py + r,
                    },
                    &series_brush,
                );
            }
        } else {
            for pair in segment.points.windows(2) {
                let p0 = d2d_point!(project_x(pair[0].timestamp), project_y(pair[0].used_pct));
                let p1 = d2d_point!(project_x(pair[1].timestamp), project_y(pair[1].used_pct));
                unsafe {
                    rt.DrawLine(p0, p1, &series_brush, stroke_w, None);
                }
            }
        }
    }

    // Vertical dashed reset markers
    let dash_step = s(8.0).max(4.0);
    let dash_len = s(4.0).max(2.0);
    let mut last_label_x = -1000.0f32;
    for reset in &provider.resets {
        let col_x = project_x(reset.timestamp);
        let mut y = graph_top;
        while y < graph_bottom {
            let y2 = (y + dash_len).min(graph_bottom);
            unsafe {
                rt.DrawLine(
                    d2d_point!(col_x, y),
                    d2d_point!(col_x, y2),
                    &muted_brush,
                    s(1.0).max(1.0),
                    None,
                );
            }
            y += dash_step;
        }
        if col_x - last_label_x >= s(52.0) {
            let lx = (col_x - s(16.0)).clamp(left, (right - s(44.0)).max(left));
            d2d.draw_text(
                rt,
                "Reset",
                &x_label_fmt,
                D2D_RECT_F {
                    left: lx,
                    top: top + s(8.0),
                    right: lx + s(46.0),
                    bottom: top + s(24.0),
                },
                &muted_brush,
            );
            last_label_x = col_x;
        }
    }

    if provider.segments.is_empty() {
        d2d.draw_text(
            rt,
            "Waiting for allowance observations.",
            &x_label_fmt,
            D2D_RECT_F {
                left: left + s(10.0),
                top: (graph_top + graph_bottom) * 0.5 - s(10.0),
                right: right - s(10.0),
                bottom: (graph_top + graph_bottom) * 0.5 + s(10.0),
            },
            &muted_brush,
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lanes_never_reach_the_footer_at_any_scale() {
        for dpi in [0u32, 96, 120, 144, 192, 288] {
            for height in [60u32, 200, 260, 340, 900] {
                for lanes in 1..=3usize {
                    let layout = ChartLayout::new(height, lanes, dpi);
                    let context = format!("dpi {dpi}, height {height}, lanes {lanes}");
                    let (graph_top, graph_bottom) = layout.graph(lanes - 1, true);
                    let (_, lane_bottom) = layout.lane(lanes - 1);
                    assert!(graph_bottom > graph_top, "no graph: {context}");
                    assert!(lane_bottom < layout.footer_top, "in the footer: {context}");
                    assert!(layout.footer_top < height as f32, "no footer: {context}");
                    if lanes > 1 {
                        assert!(layout.lane(0).1 < layout.lane(1).0, "overlap: {context}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_canvas_with_enough_height_keeps_the_full_scale() {
        assert_eq!(ChartLayout::new(260, 2, 96).dpi, 96);
        assert_eq!(ChartLayout::new(520, 2, 192).dpi, 192);
        assert!(ChartLayout::new(260, 2, 192).dpi < 192);
    }
}
