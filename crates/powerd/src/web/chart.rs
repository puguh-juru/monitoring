use crate::influx::FluxPoint;
use crate::web::common::wib;
use chrono::{DateTime, Utc};

#[derive(Debug, Clone)]
pub struct ChartLegend {
    pub label: String,
    pub color: String,
    pub latest: String,
}

#[derive(Debug, Clone, Default)]
pub struct ChartView {
    pub svg: String,
    pub legends: Vec<ChartLegend>,
    pub has_data: bool,
    pub min_label: String,
    pub max_label: String,
}

pub fn fmt_axis(v: f64) -> String {
    if v.abs() >= 1000.0 {
        format!("{:.1}k", v / 1000.0)
    } else if v.abs() >= 100.0 {
        format!("{v:.0}")
    } else {
        format!("{v:.1}")
    }
}

/// Build a small responsive SVG line chart grouped by field.
/// `series` = (field, legend label, hex color, unit suffix).
pub fn build_chart(
    points: &[FluxPoint],
    series: &[(&str, &str, &str, &str)],
    width: f64,
    height: f64,
) -> ChartView {
    let pad_l = 48.0;
    let pad_r = 14.0;
    let pad_t = 14.0;
    let pad_b = 26.0;
    let plot_w = width - pad_l - pad_r;
    let plot_h = height - pad_t - pad_b;

    let mut all: Vec<(DateTime<Utc>, f64)> = Vec::new();
    for (f, _, _, _) in series {
        for p in points.iter().filter(|p| p.field == *f) {
            all.push((p.time, p.value));
        }
    }
    if all.is_empty() {
        return ChartView::default();
    }
    let t_min = all.iter().map(|(t, _)| *t).min().unwrap();
    let t_max = all.iter().map(|(t, _)| *t).max().unwrap();
    let mut v_min = all.iter().map(|(_, v)| *v).fold(f64::INFINITY, f64::min);
    let mut v_max = all
        .iter()
        .map(|(_, v)| *v)
        .fold(f64::NEG_INFINITY, f64::max);
    if (v_max - v_min).abs() < 1e-9 {
        v_min -= 1.0;
        v_max += 1.0;
    }
    let margin = (v_max - v_min) * 0.12;
    v_min -= margin;
    v_max += margin;
    let span_t = (t_max - t_min).num_milliseconds().max(1) as f64;

    let x = |t: DateTime<Utc>| -> f64 {
        pad_l + ((t - t_min).num_milliseconds() as f64 / span_t) * plot_w
    };
    let y = |v: f64| -> f64 { pad_t + (1.0 - (v - v_min) / (v_max - v_min)) * plot_h };

    let mut svg = String::new();
    svg.push_str(&format!(
        r##"<svg class="chart-svg" viewBox="0 0 {width:.0} {height:.0}" role="img" aria-label="Grafik tren telemetri" preserveAspectRatio="xMidYMid meet">"##
    ));
    // Grid + y-axis labels
    for i in 0..=4 {
        let frac = i as f64 / 4.0;
        let gy = pad_t + frac * plot_h;
        let val = v_max - frac * (v_max - v_min);
        svg.push_str(&format!(
            r##"<line x1="{pad_l:.1}" y1="{gy:.1}" x2="{:.1}" y2="{gy:.1}" stroke="#e6eef5" stroke-width="1"/><text x="{:.1}" y="{:.1}" font-size="10.5" fill="#6b8095" text-anchor="end" font-family="Plus Jakarta Sans, sans-serif">{}</text>"##,
            width - pad_r,
            pad_l - 8.0,
            gy + 3.5,
            fmt_axis(val)
        ));
    }
    // X labels (start, mid, end in WIB)
    let mid = t_min + (t_max - t_min) / 2;
    for (i, t) in [t_min, mid, t_max].iter().enumerate() {
        let anchor = match i {
            0 => "start",
            2 => "end",
            _ => "middle",
        };
        let tx = match i {
            0 => pad_l,
            2 => width - pad_r,
            _ => x(*t),
        };
        svg.push_str(&format!(
            r##"<text x="{tx:.1}" y="{:.1}" font-size="10.5" fill="#6b8095" text-anchor="{anchor}" font-family="Plus Jakarta Sans, sans-serif">{}</text>"##,
            height - 7.0,
            t.with_timezone(&wib()).format("%d %b %H:%M")
        ));
    }

    let mut legends = Vec::new();
    for (field, label, color, unit) in series {
        let mut pts: Vec<&FluxPoint> = points.iter().filter(|p| p.field == *field).collect();
        pts.sort_by_key(|p| p.time);
        if pts.is_empty() {
            legends.push(ChartLegend {
                label: (*label).into(),
                color: (*color).into(),
                latest: "—".into(),
            });
            continue;
        }
        let path: Vec<String> = pts
            .iter()
            .map(|p| format!("{:.1},{:.1}", x(p.time), y(p.value)))
            .collect();
        // Area fill for the first series only keeps the chart readable.
        if legends.is_empty() && path.len() > 1 {
            let area = format!(
                "M{:.1},{:.1} L{} L{:.1},{:.1} Z",
                x(pts[0].time),
                pad_t + plot_h,
                path.join(" L"),
                x(pts[pts.len() - 1].time),
                pad_t + plot_h
            );
            svg.push_str(&format!(
                r##"<path d="{area}" fill="{color}" opacity="0.07"/>"##
            ));
        }
        svg.push_str(&format!(
            r##"<polyline points="{}" fill="none" stroke="{color}" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"/>"##,
            path.join(" ")
        ));
        let last = pts.last().unwrap();
        svg.push_str(&format!(
            r##"<circle cx="{:.1}" cy="{:.1}" r="3" fill="{color}" stroke="#fff" stroke-width="1.5"/>"##,
            x(last.time),
            y(last.value)
        ));
        legends.push(ChartLegend {
            label: (*label).into(),
            color: (*color).into(),
            latest: format!("{:.1} {unit}", last.value),
        });
    }
    svg.push_str("</svg>");
    ChartView {
        svg,
        legends,
        has_data: true,
        min_label: fmt_axis(v_min),
        max_label: fmt_axis(v_max),
    }
}
/// Responsive SVG bar chart for categorical series such as the 24-hour load
/// profile and daily energy. Empty values are skipped.
pub fn build_bar_chart(
    labels: &[String],
    values: &[Option<f64>],
    series_label: &str,
    color: &str,
    unit: &str,
    width: f64,
    height: f64,
) -> ChartView {
    let nums: Vec<f64> = values.iter().filter_map(|v| *v).collect();
    if nums.is_empty() {
        return ChartView::default();
    }
    let pad_l = 48.0;
    let pad_r = 14.0;
    let pad_t = 14.0;
    let pad_b = 26.0;
    let plot_w = width - pad_l - pad_r;
    let plot_h = height - pad_t - pad_b;
    let mut v_max = nums.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    if v_max.abs() < 1e-9 {
        v_max = 1.0;
    }
    v_max *= 1.12;
    let v_min = 0.0_f64.min(nums.iter().cloned().fold(f64::INFINITY, f64::min));
    let span = (v_max - v_min).max(1e-9);
    let y = |v: f64| -> f64 { pad_t + (1.0 - (v - v_min) / span) * plot_h };

    let mut svg = String::new();
    svg.push_str(&format!(
        r##"<svg class="chart-svg" viewBox="0 0 {width:.0} {height:.0}" role="img" aria-label="Grafik batang" preserveAspectRatio="xMidYMid meet">"##
    ));
    for i in 0..=4 {
        let frac = i as f64 / 4.0;
        let gy = pad_t + frac * plot_h;
        let val = v_max - frac * span;
        svg.push_str(&format!(
            r##"<line x1="{pad_l:.1}" y1="{gy:.1}" x2="{:.1}" y2="{gy:.1}" stroke="#e6eef5" stroke-width="1"/><text x="{:.1}" y="{:.1}" font-size="10.5" fill="#6b8095" text-anchor="end" font-family="Plus Jakarta Sans, sans-serif">{}</text>"##,
            width - pad_r,
            pad_l - 8.0,
            gy + 3.5,
            fmt_axis(val)
        ));
    }
    let n = values.len().max(1);
    let slot = plot_w / n as f64;
    let bar_w = (slot * 0.62).max(2.0);
    let label_step = (n / 8).max(1);
    for (i, value) in values.iter().enumerate() {
        let cx = pad_l + slot * (i as f64 + 0.5);
        if let Some(v) = value {
            let top = y(*v);
            let bh = (pad_t + plot_h - top).max(1.0);
            svg.push_str(&format!(
                r##"<rect x="{:.1}" y="{top:.1}" width="{bar_w:.1}" height="{bh:.1}" rx="2.5" fill="{color}" opacity="0.82"/>"##,
                cx - bar_w / 2.0
            ));
        }
        if i % label_step == 0 || i + 1 == n {
            if let Some(label) = labels.get(i) {
                svg.push_str(&format!(
                    r##"<text x="{cx:.1}" y="{:.1}" font-size="10.5" fill="#6b8095" text-anchor="middle" font-family="Plus Jakarta Sans, sans-serif">{label}</text>"##,
                    height - 7.0
                ));
            }
        }
    }
    svg.push_str("</svg>");
    let max = nums.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    ChartView {
        svg,
        legends: vec![ChartLegend {
            label: series_label.to_string(),
            color: color.to_string(),
            latest: format!("maks {max:.2} {unit}"),
        }],
        has_data: true,
        min_label: fmt_axis(v_min),
        max_label: fmt_axis(v_max),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_chart_handles_empty_and_values() {
        let empty = build_bar_chart(
            &["00".into()],
            &[None],
            "Beban",
            "#006DC4",
            "kW",
            400.0,
            180.0,
        );
        assert!(!empty.has_data);
        let chart = build_bar_chart(
            &["00".into(), "01".into()],
            &[Some(1.5), Some(3.0)],
            "Beban",
            "#006DC4",
            "kW",
            400.0,
            180.0,
        );
        assert!(chart.has_data);
        assert!(chart.svg.contains("<rect"));
        assert_eq!(chart.legends[0].latest, "maks 3.00 kW");
    }
}
