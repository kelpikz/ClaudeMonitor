//! Direct2D/DirectWrite allowance history chart renderer producing Slint-ready `RgbaBitmap`s.
//!
//! One lane per provider: its name and used percentage at the left, and at the right a filled
//! line on a fixed 0%–100% scale. All lanes share the time axis at the bottom.

use chrono::{DateTime, Duration, Local, NaiveTime, TimeZone, Utc};
use claudemonitor_core::allowance::reduce_points;
use claudemonitor_core::models::{
    AllowancePoint, AllowanceReport, AllowanceSegment, ProviderAllowanceChart, ThemeMode,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_CAP_STYLE_FLAT, D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_CUSTOM, D2D1_DASH_STYLE_SOLID,
    D2D1_ELLIPSE, D2D1_LINE_JOIN_ROUND, D2D1_STROKE_STYLE_PROPERTIES, ID2D1PathGeometry,
    ID2D1RenderTarget, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_REGULAR, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
};

use crate::d2d::{D2dRenderer, RgbaBitmap};
use crate::d2d_point;
use crate::dpi::{DEFAULT_DPI, scale_f32_for_dpi};
use crate::error::WinError;

type Rgb = (u8, u8, u8);

/// Theme colors for the allowance history chart canvas.
struct ChartPalette {
    bg: Rgb,
    fg: Rgb,
    muted: Rgb,
    grid: Rgb,
    reset: Rgb,
}

/// Return the chart colors of `theme`.
fn palette_for(theme: ThemeMode) -> ChartPalette {
    match theme {
        ThemeMode::Dark => ChartPalette {
            bg: (36, 36, 36),
            fg: (245, 245, 245),
            muted: (160, 160, 160),
            grid: (54, 54, 54),
            reset: (104, 104, 104),
        },
        ThemeMode::Light => ChartPalette {
            bg: (255, 255, 255),
            fg: (32, 32, 32),
            muted: (98, 98, 98),
            grid: (232, 232, 232),
            reset: (165, 165, 165),
        },
    }
}

/// Design sizes at 96 DPI.
const BASE_PADDING: f32 = 14.0;
const BASE_PLOT_LEFT: f32 = 130.0;
/// Space between two graphs. It keeps the 0% label apart from the 100% label below it.
const BASE_LANE_GAP: f32 = 18.0;
/// The least graph height that has space for the name and the used percentage.
const BASE_MIN_GRAPH: f32 = 44.0;
const BASE_DATES_HEIGHT: f32 = 28.0;
const BASE_DATE_LABEL_WIDTH: f32 = 56.0;
const BASE_AXIS_TEXT: f32 = 10.5;

/// Opacity of the fill below a line, and of a line where readings are missing.
const AREA_OPACITY: f32 = 0.16;
const BRIDGE_OPACITY: f32 = 0.5;

/// Hours between two ticks of the 24-hour chart.
const TICK_HOURS_ONE_DAY: i64 = 4;

/// Vertical layout of the chart in physical pixels.
///
/// The lanes share exactly the space above the dates, so nothing can reach into it. When a
/// lane at the full scale would be too low for its labels, the whole chart uses a lower `dpi`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ChartLayout {
    dpi: u32,
    dates_top: f32,
    graph_h: f32,
}

impl ChartLayout {
    /// Work out the layout of `lane_count` lanes on a canvas of `height` pixels.
    fn new(height: u32, lane_count: usize, dpi: u32) -> Self {
        let lanes = lane_count.max(1) as f32;
        let around_graphs = BASE_PADDING + (lanes - 1.0) * BASE_LANE_GAP + BASE_DATES_HEIGHT;
        let min_height = lanes * BASE_MIN_GRAPH + around_graphs;
        let largest_dpi = (height as f32 * DEFAULT_DPI as f32 / min_height) as u32;
        let wanted_dpi = if dpi == 0 { DEFAULT_DPI } else { dpi };
        let dpi = wanted_dpi.min(largest_dpi).max(1);

        Self {
            dpi,
            dates_top: height as f32 - scale_f32_for_dpi(BASE_DATES_HEIGHT, dpi),
            graph_h: (height as f32 - scale_f32_for_dpi(around_graphs, dpi)) / lanes,
        }
    }

    /// Scale a design size to physical pixels.
    fn px(&self, design: f32) -> f32 {
        scale_f32_for_dpi(design, self.dpi)
    }

    /// Return the `(top, bottom)` of the graph in lane `idx`.
    fn graph(&self, idx: usize) -> (f32, f32) {
        let step = self.graph_h + self.px(BASE_LANE_GAP);
        let top = self.px(BASE_PADDING) + idx as f32 * step;
        (top, top + self.graph_h)
    }
}

/// Return the full local days, or the full 4 hours of a 24-hour range, between `start` and `end`.
pub fn chart_ticks(start: DateTime<Utc>, end: DateTime<Utc>) -> Vec<DateTime<Utc>> {
    if end <= start {
        return Vec::new();
    }
    let step = if end - start <= Duration::hours(24) {
        Duration::hours(TICK_HOURS_ONE_DAY)
    } else {
        Duration::days(1)
    };
    let first = start
        .with_timezone(&Local)
        .date_naive()
        .and_time(NaiveTime::MIN);
    let last = end.with_timezone(&Local).naive_local();
    std::iter::successors(Some(first), |tick| tick.checked_add_signed(step))
        .take_while(|tick| *tick <= last)
        .filter_map(|tick| Local.from_local_datetime(&tick).earliest())
        .map(|tick| tick.with_timezone(&Utc))
        .filter(|tick| (start..=end).contains(tick))
        .collect()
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

    let layout = ChartLayout::new(height, report.providers.len(), dpi);
    let pal = palette_for(theme);
    let bgra = renderer.render_bgra(width, height, |rt, d2d| {
        let painter = ChartPainter {
            rt,
            d2d,
            pal: &pal,
            layout,
            width: width as f32,
            solid: line_style(d2d, None)?,
            dashed: line_style(d2d, Some(&[4.0, 3.0]))?,
        };
        painter.fill_background(height as f32)?;

        let ticks = chart_ticks(report.range_start, report.range_end);
        for (idx, provider) in report.providers.iter().enumerate() {
            let plot = painter.plot(report, idx);
            painter.draw_heading(provider, &plot)?;
            painter.draw_grid(&plot, &ticks)?;
            painter.draw_provider(provider, &plot)?;
        }
        painter.draw_dates(&painter.plot(report, 0), &ticks)?;
        if report.providers.iter().any(|p| !p.resets.is_empty()) {
            painter.draw_reset_key()?;
        }
        Ok(())
    })?;

    Ok(bgra.to_rgba_straight())
}

/// The graph area of one lane, which maps readings to pixels.
struct Plot {
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
}

impl Plot {
    /// Return the horizontal position of `at`.
    fn x(&self, at: DateTime<Utc>) -> f32 {
        let span = (self.end - self.start).num_milliseconds().max(1) as f64;
        let ratio = (at - self.start).num_milliseconds() as f64 / span;
        self.left + (self.right - self.left) * ratio.clamp(0.0, 1.0) as f32
    }

    /// Return the vertical position of a used percentage.
    fn y(&self, used_pct: f64) -> f32 {
        let ratio = (used_pct / 100.0).clamp(0.0, 1.0) as f32;
        self.bottom - (self.bottom - self.top) * ratio
    }

    /// Return the pixel position of a reading.
    fn position(&self, point: &AllowancePoint) -> (f32, f32) {
        (self.x(point.timestamp), self.y(point.used_pct))
    }

    /// Return the pixel positions of a segment, without points that are too close to see.
    fn line(&self, segment: &AllowanceSegment) -> Vec<(f32, f32)> {
        let columns = (self.right - self.left).ceil().max(1.0) as usize;
        reduce_points(&segment.points, self.start, self.end, columns)
            .iter()
            .map(|point| self.position(point))
            .collect()
    }
}

/// Group the segments that belong to the same limit window.
fn windows_of(segments: &[AllowanceSegment]) -> impl Iterator<Item = &[AllowanceSegment]> {
    segments.chunk_by(|_, next| next.continues_window)
}

/// Create a stroke with round joins, which is dashed when `dashes` is given.
fn line_style(d2d: &D2dRenderer, dashes: Option<&[f32]>) -> Result<ID2D1StrokeStyle, WinError> {
    let (cap, dash_style) = match dashes {
        Some(_) => (D2D1_CAP_STYLE_FLAT, D2D1_DASH_STYLE_CUSTOM),
        None => (D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_SOLID),
    };
    let properties = D2D1_STROKE_STYLE_PROPERTIES {
        startCap: cap,
        endCap: cap,
        dashCap: cap,
        lineJoin: D2D1_LINE_JOIN_ROUND,
        miterLimit: 1.0,
        dashStyle: dash_style,
        dashOffset: 0.0,
    };
    unsafe { d2d.d2d_factory().CreateStrokeStyle(&properties, dashes) }
        .map_err(|err| WinError::api("ID2D1Factory::CreateStrokeStyle", err))
}

/// Build a path through `positions`, which must not be empty.
fn path(
    d2d: &D2dRenderer,
    positions: &[(f32, f32)],
    closed: bool,
) -> Result<ID2D1PathGeometry, WinError> {
    let geometry = unsafe { d2d.d2d_factory().CreatePathGeometry() }
        .map_err(|err| WinError::api("CreatePathGeometry(Chart)", err))?;
    let sink =
        unsafe { geometry.Open() }.map_err(|err| WinError::api("ID2D1PathGeometry::Open", err))?;
    let end = if closed {
        D2D1_FIGURE_END_CLOSED
    } else {
        D2D1_FIGURE_END_OPEN
    };
    unsafe {
        sink.BeginFigure(
            d2d_point!(positions[0].0, positions[0].1),
            D2D1_FIGURE_BEGIN_FILLED,
        );
        for &(x, y) in &positions[1..] {
            sink.AddLine(d2d_point!(x, y));
        }
        sink.EndFigure(end);
        sink.Close()
    }
    .map_err(|err| WinError::api("ID2D1GeometrySink::Close", err))?;
    Ok(geometry)
}

/// Move a line of `width` full pixels so that it covers full pixels and stays sharp.
fn crisp(position: f32, width: f32) -> f32 {
    (position - width * 0.5).round() + width * 0.5
}

/// Size, weight, and alignment of one text.
struct TextStyle {
    size: f32,
    weight: DWRITE_FONT_WEIGHT,
    align: DWRITE_TEXT_ALIGNMENT,
    color: Rgb,
}

/// Draws the parts of the chart on one canvas.
struct ChartPainter<'a> {
    rt: &'a ID2D1RenderTarget,
    d2d: &'a D2dRenderer,
    pal: &'a ChartPalette,
    layout: ChartLayout,
    width: f32,
    solid: ID2D1StrokeStyle,
    dashed: ID2D1StrokeStyle,
}

impl ChartPainter<'_> {
    /// Return the graph area of lane `idx`.
    fn plot(&self, report: &AllowanceReport, idx: usize) -> Plot {
        let (top, bottom) = self.layout.graph(idx);
        let left = self.layout.px(BASE_PLOT_LEFT);
        Plot {
            left,
            right: (self.width - self.layout.px(BASE_PADDING)).max(left + 1.0),
            top,
            bottom,
            start: report.range_start,
            end: report.range_end,
        }
    }

    /// Fill the whole canvas.
    fn fill_background(&self, height: f32) -> Result<(), WinError> {
        let brush = self.d2d.solid_brush(self.rt, self.pal.bg, 1.0)?;
        let canvas = D2D_RECT_F {
            left: 0.0,
            top: 0.0,
            right: self.width,
            bottom: height,
        };
        unsafe { self.rt.FillRectangle(&canvas, &brush) };
        Ok(())
    }

    /// Draw `text` in `rect`, centered from top to bottom.
    fn text(&self, text: &str, style: &TextStyle, rect: D2D_RECT_F) -> Result<(), WinError> {
        let format = self.d2d.ui_text_format(
            self.layout.px(style.size),
            style.weight,
            style.align,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        )?;
        let brush = self.d2d.solid_brush(self.rt, style.color, 1.0)?;
        self.d2d.draw_text(self.rt, text, &format, rect, &brush);
        Ok(())
    }

    /// Return the style of the small axis texts.
    fn axis_text(&self, align: DWRITE_TEXT_ALIGNMENT) -> TextStyle {
        TextStyle {
            size: BASE_AXIS_TEXT,
            weight: DWRITE_FONT_WEIGHT_REGULAR,
            align,
            color: self.pal.muted,
        }
    }

    /// Return the width of a thin line in full pixels.
    fn thin_width(&self) -> f32 {
        self.layout.px(1.0).floor().max(1.0)
    }

    /// Draw a thin straight line.
    fn thin_line(
        &self,
        from: (f32, f32),
        to: (f32, f32),
        color: Rgb,
        style: &ID2D1StrokeStyle,
    ) -> Result<(), WinError> {
        let brush = self.d2d.solid_brush(self.rt, color, 1.0)?;
        unsafe {
            self.rt.DrawLine(
                d2d_point!(from.0, from.1),
                d2d_point!(to.0, to.1),
                &brush,
                self.thin_width(),
                style,
            );
        }
        Ok(())
    }

    /// Draw the provider's name and its used percentage left of the graph.
    fn draw_heading(&self, provider: &ProviderAllowanceChart, plot: &Plot) -> Result<(), WinError> {
        let px = |design| self.layout.px(design);
        let used = provider
            .latest_used_pct
            .map_or_else(|| "—".to_string(), |used| format!("{used:.0}%"));
        let middle = (plot.top + plot.bottom) * 0.5;
        let row = |top: f32, bottom: f32| D2D_RECT_F {
            left: px(BASE_PADDING),
            top: middle + px(top),
            right: px(BASE_PLOT_LEFT - 38.0),
            bottom: middle + px(bottom),
        };
        let name_style = TextStyle {
            size: 12.0,
            weight: DWRITE_FONT_WEIGHT_REGULAR,
            align: DWRITE_TEXT_ALIGNMENT_LEADING,
            color: self.pal.muted,
        };
        let used_style = TextStyle {
            size: 20.0,
            weight: DWRITE_FONT_WEIGHT_SEMI_BOLD,
            color: self.pal.fg,
            ..name_style
        };
        self.text(provider.provider.label(), &name_style, row(-22.0, -5.0))?;
        self.text(&used, &used_style, row(-5.0, 22.0))
    }

    /// Draw the 0%, 50%, and 100% lines with their labels, and one line for each tick.
    fn draw_grid(&self, plot: &Plot, ticks: &[DateTime<Utc>]) -> Result<(), WinError> {
        let px = |design| self.layout.px(design);
        for &tick in ticks {
            let x = crisp(plot.x(tick), self.thin_width());
            self.thin_line((x, plot.top), (x, plot.bottom), self.pal.grid, &self.solid)?;
        }
        for pct in [0u8, 50, 100] {
            let y = crisp(plot.y(f64::from(pct)), self.thin_width());
            self.thin_line((plot.left, y), (plot.right, y), self.pal.grid, &self.solid)?;
            self.text(
                &format!("{pct}%"),
                &self.axis_text(DWRITE_TEXT_ALIGNMENT_TRAILING),
                D2D_RECT_F {
                    left: plot.left - px(40.0),
                    top: y - px(8.0),
                    right: plot.left - px(8.0),
                    bottom: y + px(8.0),
                },
            )?;
        }
        Ok(())
    }

    /// Draw the readings and resets of one provider.
    fn draw_provider(
        &self,
        provider: &ProviderAllowanceChart,
        plot: &Plot,
    ) -> Result<(), WinError> {
        for reset in &provider.resets {
            self.draw_reset_line(plot.x(reset.timestamp), plot.top, plot.bottom)?;
        }
        let color = provider.provider.chart_color_rgb();
        for window in windows_of(&provider.segments) {
            self.draw_window(window, plot, color)?;
        }
        match provider.segments.last().and_then(|s| s.points.last()) {
            Some(latest) => self.draw_latest_dot(plot.position(latest), color),
            None => self.draw_empty_note(plot),
        }
    }

    /// Draw one limit window: its fill, its lines, and faint lines where readings are missing.
    fn draw_window(
        &self,
        window: &[AllowanceSegment],
        plot: &Plot,
        color: Rgb,
    ) -> Result<(), WinError> {
        let lines: Vec<Vec<(f32, f32)>> = window
            .iter()
            .map(|segment| plot.line(segment))
            .filter(|line: &Vec<_>| !line.is_empty())
            .collect();
        let (Some(first), Some(last)) = (
            lines.first().and_then(|line| line.first()),
            lines.last().and_then(|line| line.last()),
        ) else {
            return Ok(());
        };

        let mut outline = lines.concat();
        outline.extend([(last.0, plot.bottom), (first.0, plot.bottom)]);
        let fill = self.d2d.solid_brush(self.rt, color, AREA_OPACITY)?;
        let area = path(self.d2d, &outline, true)?;
        unsafe { self.rt.FillGeometry(&area, &fill, None) };

        let faint = self.d2d.solid_brush(self.rt, color, BRIDGE_OPACITY)?;
        let stroke = self.d2d.solid_brush(self.rt, color, 1.0)?;
        for pair in lines.windows(2) {
            let bridge = [pair[0][pair[0].len() - 1], pair[1][0]];
            let geometry = path(self.d2d, &bridge, false)?;
            let width = self.layout.px(1.25);
            unsafe { self.rt.DrawGeometry(&geometry, &faint, width, &self.solid) };
        }
        for line in &lines {
            // A path of one point has no length, so a round cap needs a short line to draw.
            let mut line = line.clone();
            if let [(x, y)] = line[..] {
                line.push((x + 0.1, y));
            }
            let geometry = path(self.d2d, &line, false)?;
            let width = self.layout.px(1.75);
            unsafe { self.rt.DrawGeometry(&geometry, &stroke, width, &self.solid) };
        }
        Ok(())
    }

    /// Mark the latest reading with a dot that has a ring in the background color.
    fn draw_latest_dot(&self, (x, y): (f32, f32), color: Rgb) -> Result<(), WinError> {
        for (radius, color) in [(5.5, self.pal.bg), (3.5, color)] {
            let radius = self.layout.px(radius);
            let brush = self.d2d.solid_brush(self.rt, color, 1.0)?;
            let dot = D2D1_ELLIPSE {
                point: d2d_point!(x, y),
                radiusX: radius,
                radiusY: radius,
            };
            unsafe { self.rt.FillEllipse(&dot, &brush) };
        }
        Ok(())
    }

    /// Say that the lane has no readings.
    fn draw_empty_note(&self, plot: &Plot) -> Result<(), WinError> {
        let middle = (plot.top + plot.bottom) * 0.5;
        let half = self.layout.px(9.0);
        self.text(
            "No readings in this period",
            &self.axis_text(DWRITE_TEXT_ALIGNMENT_CENTER),
            D2D_RECT_F {
                left: plot.left,
                top: middle - half * 2.0,
                right: plot.right,
                bottom: middle,
            },
        )
    }

    /// Draw the dashed vertical line of a reset.
    fn draw_reset_line(&self, x: f32, top: f32, bottom: f32) -> Result<(), WinError> {
        let x = crisp(x, self.thin_width());
        self.thin_line((x, top), (x, bottom), self.pal.reset, &self.dashed)
    }

    /// Explain the dashed lines, left of the dates.
    fn draw_reset_key(&self) -> Result<(), WinError> {
        let px = |design| self.layout.px(design);
        let left = px(BASE_PADDING);
        let top = self.layout.dates_top + px(7.0);
        self.draw_reset_line(left + px(1.0), top, top + px(14.0))?;
        self.text(
            "Reset",
            &self.axis_text(DWRITE_TEXT_ALIGNMENT_LEADING),
            D2D_RECT_F {
                left: left + px(8.0),
                top,
                right: left + px(70.0),
                bottom: top + px(14.0),
            },
        )
    }

    /// Write the date, or the time in a 24-hour chart, below each tick.
    fn draw_dates(&self, plot: &Plot, ticks: &[DateTime<Utc>]) -> Result<(), WinError> {
        let px = |design| self.layout.px(design);
        let one_day = plot.end - plot.start <= Duration::hours(24);
        let format = if one_day { "%H:%M" } else { "%d %b" };
        let half = px(BASE_DATE_LABEL_WIDTH) * 0.5;
        let top = self.layout.dates_top + px(6.0);
        for tick in ticks {
            let center = plot.x(*tick).min(self.width - half).max(plot.left);
            self.text(
                &tick.with_timezone(&Local).format(format).to_string(),
                &self.axis_text(DWRITE_TEXT_ALIGNMENT_CENTER),
                D2D_RECT_F {
                    left: center - half,
                    top,
                    right: center + half,
                    bottom: top + px(16.0),
                },
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    #[test]
    fn graphs_never_reach_each_other_or_the_dates_at_any_scale() {
        for dpi in [0u32, 96, 120, 144, 192, 288] {
            for height in [60u32, 200, 260, 340, 900] {
                for lanes in 1..=3usize {
                    let layout = ChartLayout::new(height, lanes, dpi);
                    let context = format!("dpi {dpi}, height {height}, lanes {lanes}");
                    let (top, bottom) = layout.graph(lanes - 1);
                    assert!(bottom > top, "no graph: {context}");
                    assert!(bottom <= layout.dates_top + 0.01, "in the dates: {context}");
                    assert!(layout.dates_top < height as f32, "no dates: {context}");
                    if lanes > 1 {
                        assert!(layout.graph(0).1 < layout.graph(1).0, "overlap: {context}");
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

    #[test]
    fn thin_lines_cover_full_pixels_at_every_width() {
        for width in [1.0f32, 2.0, 3.0] {
            for position in [10.0f32, 10.3, 10.5, 10.9] {
                let edge = crisp(position, width) - width * 0.5;
                assert_eq!(edge, edge.round(), "width {width} at {position}");
                assert!((crisp(position, width) - position).abs() <= 0.5);
            }
        }
    }

    #[test]
    fn a_dense_segment_is_thinned_and_keeps_its_ends() {
        let start = Utc.with_ymd_and_hms(2026, 12, 30, 0, 0, 0).unwrap();
        let plot = Plot {
            left: 0.0,
            right: 100.0,
            top: 0.0,
            bottom: 50.0,
            start,
            end: start + Duration::seconds(9_999),
        };
        let segment = AllowanceSegment {
            points: (0..10_000)
                .map(|second| AllowancePoint {
                    timestamp: start + Duration::seconds(second),
                    used_pct: second as f64 / 9_999.0 * 100.0,
                })
                .collect(),
            continues_window: false,
        };
        let line = plot.line(&segment);
        assert!(line.len() <= 400, "{} points", line.len());
        assert_eq!(line.first(), Some(&(0.0, 50.0)));
        assert_eq!(line.last(), Some(&(100.0, 0.0)));
    }

    #[test]
    fn ticks_are_full_local_hours_or_days() {
        let end = Utc.with_ymd_and_hms(2026, 12, 30, 18, 12, 27).unwrap();
        let hours = chart_ticks(end - Duration::hours(24), end);
        assert_eq!(hours.len(), 6);
        for tick in hours {
            let local = tick.with_timezone(&Local);
            assert_eq!(
                (local.hour() % 4, local.minute(), local.second()),
                (0, 0, 0)
            );
        }
        let days = chart_ticks(end - Duration::days(7), end);
        assert_eq!(days.len(), 7);
        assert!(days.iter().all(|t| t.with_timezone(&Local).hour() == 0));
        assert!(chart_ticks(end, end).is_empty());
    }

    #[test]
    fn segments_of_one_window_are_drawn_together() {
        let segment = |continues_window| AllowanceSegment {
            points: Vec::new(),
            continues_window,
        };
        let segments = [false, true, true, false].map(segment);
        let sizes: Vec<usize> = windows_of(&segments).map(<[_]>::len).collect();
        assert_eq!(sizes, [3, 1]);
    }
}
