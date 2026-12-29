//! Server-side data shaping for the Grafana-like Monitoring page. Pure helpers
//! turn Influx series into summary cards, charts and daily table rows; all
//! power values use the corrected dashboard scale (`raw / 100` for kW/kVA/kVAr).

use crate::influx::FluxPoint;
use crate::web::chart::{build_bar_chart, build_chart, ChartView};
use crate::web::common::wib;
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Timelike, Utc};
use std::collections::{BTreeMap, BTreeSet, HashMap};

const BLUE: &str = "#006DC4";
const TEAL: &str = "#00A876";
const AMBER: &str = "#D98A12";
const RED: &str = "#D64545";
const INDIGO: &str = "#000A94";
const PURPLE: &str = "#7A5AF8";

#[derive(Debug, Clone)]
pub struct MonitoringStat {
    pub label: String,
    pub value: String,
    pub unit: String,
    pub sub: String,
    pub tone: &'static str,
    pub bar_width: Option<i32>,
    pub bar_class: &'static str,
    pub big_text: bool,
}

#[derive(Debug, Clone)]
pub struct MonitoringChart {
    pub title: &'static str,
    pub subtitle: String,
    pub badge: &'static str,
    pub chart: ChartView,
    pub empty_text: &'static str,
}

#[derive(Debug, Clone)]
pub struct DailySummaryRow {
    pub date: String,
    pub energy: String,
    pub cost: String,
    pub avg_kw: String,
    pub peak_kw: String,
    pub load_factor: String,
    pub load_pct: String,
    pub pf_avg: String,
    pub pf_min: String,
    pub v_avg: String,
    pub v_min: String,
    pub v_max: String,
    pub max_i: String,
}

#[derive(Debug, Clone, Default)]
pub struct MonitoringDashboard {
    pub summary_stats: Vec<MonitoringStat>,
    pub quality_charts: Vec<MonitoringChart>,
    pub load_charts: Vec<MonitoringChart>,
    pub energy_stats: Vec<MonitoringStat>,
    pub energy_charts: Vec<MonitoringChart>,
    pub daily_rows: Vec<DailySummaryRow>,
    pub has_daily_rows: bool,
    pub has_series: bool,
}

pub struct MonitoringInputs<'a> {
    pub raw_series: &'a [FluxPoint],
    pub energy_raw: &'a [FluxPoint],
    pub power_status: &'a [FluxPoint],
    pub capacity_kva: f64,
    pub tariff: f64,
    pub range_minutes: i64,
    pub pln_label: String,
    pub pln_tone: &'static str,
    pub pln_sub: String,
}

fn convert_series(raw: &[FluxPoint]) -> Vec<FluxPoint> {
    raw.iter()
        .map(|p| {
            let (field, factor) = match p.field.as_str() {
                "power_active_total_w" => ("power_active_total_kw", 0.01),
                "power_active_l1_w" => ("power_active_l1_kw", 0.01),
                "power_active_l2_w" => ("power_active_l2_kw", 0.01),
                "power_active_l3_w" => ("power_active_l3_kw", 0.01),
                "power_apparent_total_va" => ("power_apparent_total_kva", 0.01),
                "power_reactive_total_var" => ("power_reactive_total_kvar", 0.01),
                other => (other, 1.0),
            };
            FluxPoint {
                time: p.time,
                field: field.to_string(),
                measurement: p.measurement.clone(),
                value: p.value * factor,
            }
        })
        .collect()
}

fn latest_map(points: &[FluxPoint]) -> HashMap<String, f64> {
    let mut map: HashMap<String, (DateTime<Utc>, f64)> = HashMap::new();
    for p in points {
        let slot = map.entry(p.field.clone()).or_insert((p.time, p.value));
        if p.time >= slot.0 {
            *slot = (p.time, p.value);
        }
    }
    map.into_iter().map(|(k, (_, v))| (k, v)).collect()
}

fn fmt_opt(v: Option<f64>, decimals: usize) -> String {
    v.map(|x| format!("{x:.decimals$}"))
        .unwrap_or_else(|| "—".into())
}

fn mean(vals: &[f64]) -> Option<f64> {
    (!vals.is_empty()).then(|| vals.iter().sum::<f64>() / vals.len() as f64)
}

fn latest_unbalance(map: &HashMap<String, f64>, keys: [&str; 3]) -> Option<f64> {
    let a = *map.get(keys[0])?;
    let b = *map.get(keys[1])?;
    let c = *map.get(keys[2])?;
    let avg = (a + b + c) / 3.0;
    if avg.abs() < 1e-9 {
        return None;
    }
    let dev = (a - avg).abs().max((b - avg).abs()).max((c - avg).abs());
    Some(dev / avg * 100.0)
}

fn compute_unbalance(points: &[FluxPoint], fields: [&str; 3], out_field: &str) -> Vec<FluxPoint> {
    let mut by_time: BTreeMap<DateTime<Utc>, [Option<f64>; 3]> = BTreeMap::new();
    for p in points {
        let idx = fields.iter().position(|f| *f == p.field);
        if let Some(i) = idx {
            let slot = by_time.entry(p.time).or_insert([None, None, None]);
            slot[i] = Some(p.value);
        }
    }
    let mut out = Vec::new();
    for (time, vals) in by_time {
        let (Some(a), Some(b), Some(c)) = (vals[0], vals[1], vals[2]) else {
            continue;
        };
        let avg = (a + b + c) / 3.0;
        if avg.abs() < 1e-9 {
            continue;
        }
        let dev = (a - avg).abs().max((b - avg).abs()).max((c - avg).abs());
        out.push(FluxPoint {
            time,
            field: out_field.to_string(),
            measurement: "derived".into(),
            value: dev / avg * 100.0,
        });
    }
    out
}

fn derive_load_pct(points: &[FluxPoint], capacity_kva: f64) -> Vec<FluxPoint> {
    if capacity_kva <= 0.0 {
        return Vec::new();
    }
    points
        .iter()
        .filter(|p| p.field == "power_apparent_total_kva")
        .map(|p| FluxPoint {
            time: p.time,
            field: "load_pct".into(),
            measurement: "derived".into(),
            value: p.value / capacity_kva * 100.0,
        })
        .collect()
}

fn derive_hourly_peak(points: &[FluxPoint]) -> Vec<FluxPoint> {
    let mut by_hour: BTreeMap<i64, f64> = BTreeMap::new();
    for p in points.iter().filter(|p| p.field == "power_active_total_kw") {
        let hour = p.time.timestamp().div_euclid(3600) * 3600;
        let slot = by_hour.entry(hour).or_insert(p.value);
        if p.value > *slot {
            *slot = p.value;
        }
    }
    by_hour
        .into_iter()
        .filter_map(|(hour, value)| {
            DateTime::<Utc>::from_timestamp(hour, 0).map(|time| FluxPoint {
                time,
                field: "peak_hour_kw".into(),
                measurement: "derived".into(),
                value,
            })
        })
        .collect()
}

fn hourly_profile(points: &[FluxPoint]) -> Vec<Option<f64>> {
    let mut sums = [0.0_f64; 24];
    let mut counts = [0_usize; 24];
    for p in points.iter().filter(|p| p.field == "power_active_total_kw") {
        let h = p.time.with_timezone(&wib()).hour() as usize;
        if h < 24 {
            sums[h] += p.value;
            counts[h] += 1;
        }
    }
    (0..24)
        .map(|h| (counts[h] > 0).then(|| sums[h] / counts[h] as f64))
        .collect()
}

fn wib_midnight_utc(date: NaiveDate) -> DateTime<Utc> {
    let naive = date.and_hms_opt(0, 0, 0).expect("midnight");
    wib()
        .from_local_datetime(&naive)
        .single()
        .expect("valid WIB")
        .with_timezone(&Utc)
}

fn energy_from_raw(
    raw: &[FluxPoint],
) -> (Vec<FluxPoint>, Vec<FluxPoint>, BTreeMap<NaiveDate, f64>) {
    let mut sorted: Vec<&FluxPoint> = raw.iter().filter(|p| p.field == "energy_wh").collect();
    sorted.sort_by_key(|p| p.time);
    let mut hourly = Vec::new();
    let mut daily: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    let mut prev: Option<&FluxPoint> = None;
    for p in sorted {
        if let Some(pr) = prev {
            let diff = p.value - pr.value;
            if diff > 0.0 {
                let kwh = diff / 10000.0;
                hourly.push(FluxPoint {
                    time: p.time,
                    field: "energy_kwh".into(),
                    measurement: "panel_data_v2".into(),
                    value: kwh,
                });
                let day = p.time.with_timezone(&wib()).date_naive();
                *daily.entry(day).or_insert(0.0) += kwh;
            }
        }
        prev = Some(p);
    }
    let daily_points = daily
        .iter()
        .map(|(day, kwh)| FluxPoint {
            time: wib_midnight_utc(*day),
            field: "energy_day_kwh".into(),
            measurement: "panel_data_v2".into(),
            value: *kwh,
        })
        .collect();
    (hourly, daily_points, daily)
}

#[derive(Debug, Clone, Default)]
struct OutageSummary {
    has_data: bool,
    availability: Option<f64>,
    events: i64,
    downtime_secs: i64,
}

fn outage_summary(points: &[FluxPoint], range_minutes: i64) -> OutageSummary {
    if points.is_empty() {
        return OutageSummary::default();
    }
    let now = Utc::now();
    let start = now - Duration::minutes(range_minutes.max(1));
    let mut sorted: Vec<&FluxPoint> = points.iter().collect();
    sorted.sort_by_key(|p| p.time);
    let mut prev_off = false;
    let mut off_since: Option<DateTime<Utc>> = None;
    let mut events = 0i64;
    let mut downtime = 0i64;
    for p in sorted {
        let t = p.time.clamp(start, now);
        let is_off = p.value == 0.0;
        if is_off && !prev_off {
            off_since = Some(t);
        } else if !is_off && prev_off {
            if let Some(a) = off_since.take() {
                let secs = (t - a).num_seconds().max(0);
                if secs > 0 {
                    downtime += secs;
                    events += 1;
                }
            }
        }
        prev_off = is_off;
    }
    if let Some(a) = off_since {
        let secs = (now - a).num_seconds().max(0);
        if secs > 0 {
            downtime += secs;
            events += 1;
        }
    }
    let period_secs = (range_minutes.max(1) * 60) as f64;
    let availability = (100.0 * (1.0 - downtime as f64 / period_secs)).clamp(0.0, 100.0);
    OutageSummary {
        has_data: true,
        availability: Some(availability),
        events,
        downtime_secs: downtime,
    }
}

fn format_duration_compact(secs: i64) -> String {
    let secs = secs.max(0);
    if secs >= 86_400 {
        format!("{:.1} hari", secs as f64 / 86_400.0)
    } else if secs >= 3_600 {
        format!("{:.1} jam", secs as f64 / 3_600.0)
    } else if secs >= 60 {
        format!("{:.1} mnt", secs as f64 / 60.0)
    } else {
        format!("{secs} dtk")
    }
}

fn fmt_rp(value: f64) -> String {
    let n = value.round() as i64;
    let digits = n.abs().to_string();
    let mut grouped = String::new();
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            grouped.push('.');
        }
        grouped.push(ch);
    }
    let grouped: String = grouped.chars().rev().collect();
    if n < 0 {
        format!("-Rp {grouped}")
    } else {
        format!("Rp {grouped}")
    }
}

fn chart_card(
    title: &'static str,
    subtitle: impl Into<String>,
    badge: &'static str,
    chart: ChartView,
    empty_text: &'static str,
) -> MonitoringChart {
    MonitoringChart {
        title,
        subtitle: subtitle.into(),
        badge,
        chart,
        empty_text,
    }
}

fn stat(
    label: impl Into<String>,
    value: String,
    unit: impl Into<String>,
    sub: impl Into<String>,
    tone: &'static str,
) -> MonitoringStat {
    MonitoringStat {
        label: label.into(),
        value,
        unit: unit.into(),
        sub: sub.into(),
        tone,
        bar_width: None,
        bar_class: "",
        big_text: false,
    }
}

fn daily_rows(
    series: &[FluxPoint],
    energy_daily: &BTreeMap<NaiveDate, f64>,
    capacity_kva: f64,
    tariff: f64,
) -> Vec<DailySummaryRow> {
    let mut days: BTreeSet<NaiveDate> = energy_daily.keys().copied().collect();
    for p in series {
        days.insert(p.time.with_timezone(&wib()).date_naive());
    }
    let mut rows = Vec::new();
    for day in days.into_iter().rev() {
        let on_day = |field: &str| -> Vec<f64> {
            series
                .iter()
                .filter(|p| p.field == field && p.time.with_timezone(&wib()).date_naive() == day)
                .map(|p| p.value)
                .collect()
        };
        let active = on_day("power_active_total_kw");
        let apparent = on_day("power_apparent_total_kva");
        let pf = on_day("power_factor");
        let mut volts = on_day("voltage_l1_v");
        volts.extend(on_day("voltage_l2_v"));
        volts.extend(on_day("voltage_l3_v"));
        let mut currents = on_day("current_l1_a");
        currents.extend(on_day("current_l2_a"));
        currents.extend(on_day("current_l3_a"));
        let avg_kw = mean(&active);
        let peak_kw = active.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let peak_kw = (!active.is_empty()).then_some(peak_kw);
        let load_factor = match (avg_kw, peak_kw) {
            (Some(a), Some(p)) if p > 0.0 => Some(a / p * 100.0),
            _ => None,
        };
        let peak_kva = apparent.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let load_pct =
            (capacity_kva > 0.0 && !apparent.is_empty()).then(|| peak_kva / capacity_kva * 100.0);
        let avg_pf = mean(&pf);
        let min_pf = pf.iter().cloned().fold(f64::INFINITY, f64::min);
        let min_pf = (!pf.is_empty()).then_some(min_pf);
        let avg_v = mean(&volts);
        let min_v = volts.iter().cloned().fold(f64::INFINITY, f64::min);
        let min_v = (!volts.is_empty()).then_some(min_v);
        let max_v = volts.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let max_v = (!volts.is_empty()).then_some(max_v);
        let max_i = currents.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let max_i = (!currents.is_empty()).then_some(max_i);
        let energy = energy_daily.get(&day).copied();
        rows.push(DailySummaryRow {
            date: day.format("%Y-%m-%d").to_string(),
            energy: energy
                .map(|e| format!("{e:.2}"))
                .unwrap_or_else(|| "—".into()),
            cost: energy
                .map(|e| fmt_rp(e * tariff))
                .unwrap_or_else(|| "—".into()),
            avg_kw: fmt_opt(avg_kw, 2),
            peak_kw: fmt_opt(peak_kw, 2),
            load_factor: load_factor
                .map(|v| format!("{v:.1}%"))
                .unwrap_or_else(|| "—".into()),
            load_pct: load_pct
                .map(|v| format!("{v:.1}%"))
                .unwrap_or_else(|| "—".into()),
            pf_avg: fmt_opt(avg_pf, 3),
            pf_min: fmt_opt(min_pf, 3),
            v_avg: fmt_opt(avg_v, 1),
            v_min: fmt_opt(min_v, 1),
            v_max: fmt_opt(max_v, 1),
            max_i: fmt_opt(max_i, 1),
        });
    }
    rows
}

pub fn build_monitoring(inputs: MonitoringInputs<'_>) -> MonitoringDashboard {
    let series = convert_series(inputs.raw_series);
    let has_series = !series.is_empty();
    let latest = latest_map(&series);
    let active_kw = latest.get("power_active_total_kw").copied();
    let apparent_kva = latest.get("power_apparent_total_kva").copied();
    let pf = latest.get("power_factor").copied();
    let hz = latest.get("frequency_hz").copied();
    let unbalance_v = latest_unbalance(&latest, ["voltage_l1_v", "voltage_l2_v", "voltage_l3_v"]);
    let unbalance_i = latest_unbalance(&latest, ["current_l1_a", "current_l2_a", "current_l3_a"]);
    let load_pct = apparent_kva
        .filter(|_| inputs.capacity_kva > 0.0)
        .map(|kva| kva / inputs.capacity_kva * 100.0);
    let out = outage_summary(inputs.power_status, inputs.range_minutes);

    let mut summary_stats = Vec::new();
    summary_stats.push(MonitoringStat {
        label: "Status Listrik PLN".into(),
        value: inputs.pln_label,
        unit: String::new(),
        sub: inputs.pln_sub,
        tone: inputs.pln_tone,
        bar_width: None,
        bar_class: "",
        big_text: true,
    });
    summary_stats.push(stat(
        "Beban Aktif Total",
        fmt_opt(active_kw, 2),
        "kW",
        "Daya aktif total panel terpilih",
        "info",
    ));
    let (load_tone, load_bar_class) = match load_pct {
        Some(v) if v > 80.0 => ("danger", "danger"),
        Some(v) if v > 70.0 => ("warn", "warn"),
        Some(_) => ("ok", "ok"),
        None => ("muted", "ok"),
    };
    summary_stats.push(MonitoringStat {
        label: "Beban vs Kapasitas (%)".into(),
        value: fmt_opt(load_pct, 1),
        unit: "%".into(),
        sub: format!(
            "Kapasitas panel {:.0} kVA · ambang 80%",
            inputs.capacity_kva
        ),
        tone: load_tone,
        bar_width: load_pct.map(|v| v.clamp(0.0, 100.0).round() as i32),
        bar_class: load_bar_class,
        big_text: false,
    });
    let pf_tone = match pf {
        Some(v) if v < 0.85 => "danger",
        Some(v) if v < 0.90 => "warn",
        Some(_) => "ok",
        None => "muted",
    };
    summary_stats.push(stat(
        "Power Factor",
        fmt_opt(pf, 3),
        "",
        "Target ≥ 0.90",
        pf_tone,
    ));
    summary_stats.push(stat(
        "Frekuensi",
        fmt_opt(hz, 2),
        "Hz",
        "Nominal 50 Hz",
        "info",
    ));
    let uv_tone = match unbalance_v {
        Some(v) if v > 2.0 => "danger",
        Some(v) if v > 1.0 => "warn",
        Some(_) => "ok",
        None => "muted",
    };
    summary_stats.push(stat(
        "Unbalance Tegangan",
        fmt_opt(unbalance_v, 2),
        "%",
        "Deviasi maksimum fasa L-N",
        uv_tone,
    ));
    let ui_tone = match unbalance_i {
        Some(v) if v > 20.0 => "danger",
        Some(v) if v > 10.0 => "warn",
        Some(_) => "ok",
        None => "muted",
    };
    summary_stats.push(stat(
        "Unbalance Arus",
        fmt_opt(unbalance_i, 1),
        "%",
        "Deviasi maksimum arus L1/L2/L3",
        ui_tone,
    ));
    if out.has_data {
        let avail = out.availability.unwrap_or(0.0);
        let (tone, sub) = if avail >= 99.0 {
            ("ok", "Berdasarkan alert_data periode")
        } else if avail >= 90.0 {
            ("warn", "Ada downtime pada periode")
        } else {
            ("danger", "Downtime signifikan pada periode")
        };
        summary_stats.push(stat(
            "Ketersediaan Listrik",
            format!("{avail:.2}"),
            "%",
            sub,
            tone,
        ));
        summary_stats.push(stat(
            "Jumlah Pemadaman",
            out.events.to_string(),
            "kali",
            "Transisi ON→OFF alert_data",
            if out.events > 0 { "danger" } else { "ok" },
        ));
        summary_stats.push(stat(
            "Total Downtime",
            format_duration_compact(out.downtime_secs),
            "",
            "Akumulasi durasi padam",
            if out.downtime_secs > 0 {
                "danger"
            } else {
                "muted"
            },
        ));
    } else {
        summary_stats.push(stat(
            "Ketersediaan Listrik",
            "—".into(),
            "%",
            "Belum ada alert_data",
            "muted",
        ));
        summary_stats.push(stat(
            "Jumlah Pemadaman",
            "—".into(),
            "kali",
            "Belum ada alert_data",
            "muted",
        ));
        summary_stats.push(stat(
            "Total Downtime",
            "—".into(),
            "",
            "Belum ada alert_data",
            "muted",
        ));
    }

    let unbalance_v_ll = compute_unbalance(
        &series,
        ["voltage_l12_v", "voltage_l23_v", "voltage_l31_v"],
        "unbalance_v_ll",
    );
    let unbalance_i_series = compute_unbalance(
        &series,
        ["current_l1_a", "current_l2_a", "current_l3_a"],
        "unbalance_i",
    );
    let load_series = derive_load_pct(&series, inputs.capacity_kva);
    let peak_hourly = derive_hourly_peak(&series);

    let quality_charts = vec![
        chart_card(
            "Tegangan L-N",
            "Tegangan fasa L1/L2/L3 terhadap netral",
            "Volt",
            build_chart(
                &series,
                &[
                    ("voltage_l1_v", "L1", BLUE, "V"),
                    ("voltage_l2_v", "L2", TEAL, "V"),
                    ("voltage_l3_v", "L3", AMBER, "V"),
                ],
                880.0,
                220.0,
            ),
            "Belum ada data tegangan L-N pada periode ini.",
        ),
        chart_card(
            "Tegangan L-L",
            "Tegangan antar fasa L12/L23/L31",
            "Volt",
            build_chart(
                &series,
                &[
                    ("voltage_l12_v", "L1-L2", BLUE, "V"),
                    ("voltage_l23_v", "L2-L3", TEAL, "V"),
                    ("voltage_l31_v", "L3-L1", AMBER, "V"),
                ],
                880.0,
                220.0,
            ),
            "Belum ada data tegangan L-L pada periode ini.",
        ),
        chart_card(
            "Frekuensi",
            "Frekuensi jaringan (Hz)",
            "Hz",
            build_chart(
                &series,
                &[("frequency_hz", "Frekuensi", BLUE, "Hz")],
                880.0,
                200.0,
            ),
            "Belum ada data frekuensi.",
        ),
        chart_card(
            "Arus Netral",
            "Arus pada konduktor netral",
            "Ampere",
            build_chart(
                &series,
                &[("current_neutral_a", "Netral", PURPLE, "A")],
                880.0,
                200.0,
            ),
            "Belum ada data arus netral.",
        ),
        chart_card(
            "THD Tegangan L-N (%)",
            "Total harmonic distortion fasa L1/L2/L3",
            "%",
            build_chart(
                &series,
                &[
                    ("thd_voltage_l1_percent", "L1", BLUE, "%"),
                    ("thd_voltage_l2_percent", "L2", TEAL, "%"),
                    ("thd_voltage_l3_percent", "L3", AMBER, "%"),
                ],
                880.0,
                200.0,
            ),
            "Belum ada data THD tegangan L-N.",
        ),
        chart_card(
            "THD Tegangan L-L (%)",
            "Total harmonic distortion antar fasa",
            "%",
            build_chart(
                &series,
                &[
                    ("thd_voltage_l12_percent", "L1-L2", BLUE, "%"),
                    ("thd_voltage_l23_percent", "L2-L3", TEAL, "%"),
                    ("thd_voltage_l31_percent", "L3-L1", AMBER, "%"),
                ],
                880.0,
                200.0,
            ),
            "Belum ada data THD tegangan L-L.",
        ),
        chart_card(
            "Unbalance Tegangan L-L (%)",
            "Deviasi maksimum terhadap rata-rata tegangan antar fasa",
            "%",
            build_chart(
                &unbalance_v_ll,
                &[("unbalance_v_ll", "Unbalance V", RED, "%")],
                880.0,
                200.0,
            ),
            "Belum ada data untuk menghitung unbalance tegangan.",
        ),
        chart_card(
            "Unbalance Arus (%)",
            "Deviasi maksimum terhadap rata-rata arus L1/L2/L3",
            "%",
            build_chart(
                &unbalance_i_series,
                &[("unbalance_i", "Unbalance I", RED, "%")],
                880.0,
                200.0,
            ),
            "Belum ada data untuk menghitung unbalance arus.",
        ),
        chart_card(
            "THD Arus (%)",
            "Total harmonic distortion arus L1/L2/L3",
            "%",
            build_chart(
                &series,
                &[
                    ("thd_current_l1_percent", "L1", BLUE, "%"),
                    ("thd_current_l2_percent", "L2", TEAL, "%"),
                    ("thd_current_l3_percent", "L3", AMBER, "%"),
                ],
                880.0,
                200.0,
            ),
            "Belum ada data THD arus.",
        ),
    ];

    let load_charts = vec![
        chart_card(
            "Daya Total: kW / kVA / kVAr",
            "Daya aktif, semu, dan reaktif total",
            "kW · kVA · kVAr",
            build_chart(
                &series,
                &[
                    ("power_active_total_kw", "kW", INDIGO, "kW"),
                    ("power_apparent_total_kva", "kVA", TEAL, "kVA"),
                    ("power_reactive_total_kvar", "kVAr", AMBER, "kVAr"),
                ],
                880.0,
                220.0,
            ),
            "Belum ada data daya total.",
        ),
        chart_card(
            "Daya Aktif per Fasa (kW)",
            "Kontribusi daya aktif fasa L1/L2/L3",
            "kW",
            build_chart(
                &series,
                &[
                    ("power_active_l1_kw", "L1", BLUE, "kW"),
                    ("power_active_l2_kw", "L2", TEAL, "kW"),
                    ("power_active_l3_kw", "L3", AMBER, "kW"),
                ],
                880.0,
                220.0,
            ),
            "Belum ada data daya aktif per fasa.",
        ),
        chart_card(
            "Load vs Kapasitas (%)",
            format!(
                "Beban semu terhadap kapasitas panel {:.0} kVA",
                inputs.capacity_kva
            ),
            "%",
            build_chart(
                &load_series,
                &[("load_pct", "Load %", RED, "%")],
                880.0,
                200.0,
            ),
            "Belum ada data beban atau kapasitas panel belum diatur.",
        ),
        chart_card(
            "Arus Fasa (A)",
            "Arus L1/L2/L3",
            "Ampere",
            build_chart(
                &series,
                &[
                    ("current_l1_a", "L1", BLUE, "A"),
                    ("current_l2_a", "L2", TEAL, "A"),
                    ("current_l3_a", "L3", AMBER, "A"),
                ],
                880.0,
                200.0,
            ),
            "Belum ada data arus fasa.",
        ),
        chart_card(
            "Power Factor",
            "Faktor daya total",
            "PF",
            build_chart(&series, &[("power_factor", "PF", INDIGO, "")], 880.0, 200.0),
            "Belum ada data power factor.",
        ),
        chart_card(
            "Peak Demand per Jam (kW)",
            "Nilai maksimum daya aktif per jam",
            "kW",
            build_chart(
                &peak_hourly,
                &[("peak_hour_kw", "Peak kW", INDIGO, "kW")],
                880.0,
                200.0,
            ),
            "Belum ada data peak demand.",
        ),
    ];

    let (energy_hourly, energy_daily_points, energy_daily) = energy_from_raw(inputs.energy_raw);
    let total_kwh: f64 = energy_daily.values().sum();
    let total_cost = total_kwh * inputs.tariff;
    let active_values: Vec<f64> = series
        .iter()
        .filter(|p| p.field == "power_active_total_kw")
        .map(|p| p.value)
        .collect();
    let avg_kw = mean(&active_values);
    let peak_kw = active_values
        .iter()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max);
    let peak_kw = (!active_values.is_empty()).then_some(peak_kw);
    let load_factor = match (avg_kw, peak_kw) {
        (Some(a), Some(p)) if p > 0.0 => Some(a / p * 100.0),
        _ => None,
    };
    let pf_values: Vec<f64> = series
        .iter()
        .filter(|p| p.field == "power_factor")
        .map(|p| p.value)
        .collect();
    let min_pf = pf_values.iter().cloned().fold(f64::INFINITY, f64::min);
    let min_pf = (!pf_values.is_empty()).then_some(min_pf);
    let pf_tone = match min_pf {
        Some(v) if v < 0.85 => "danger",
        Some(v) if v < 0.90 => "warn",
        Some(_) => "ok",
        None => "muted",
    };
    let energy_stats = vec![
        stat(
            "Energi Periode",
            format!("{total_kwh:.2}"),
            "kWh",
            "Selisih energy_wh / 10000",
            "info",
        ),
        stat(
            "Estimasi Biaya Energi",
            fmt_rp(total_cost),
            "",
            format!("Tarif Rp {:.0}/kWh", inputs.tariff),
            "warn",
        ),
        stat(
            "Peak Demand",
            fmt_opt(peak_kw, 2),
            "kW",
            "Nilai maksimum daya aktif",
            "info",
        ),
        stat(
            "Rata-rata Beban",
            fmt_opt(avg_kw, 2),
            "kW",
            "Rata-rata periode terpilih",
            "info",
        ),
        stat(
            "Load Factor",
            load_factor
                .map(|v| format!("{v:.1}"))
                .unwrap_or_else(|| "—".into()),
            "%",
            "Rata-rata / Peak Demand",
            "ok",
        ),
        stat(
            "PF Terburuk (min)",
            fmt_opt(min_pf, 3),
            "",
            "Nilai minimum periode",
            pf_tone,
        ),
    ];

    let profile_values = hourly_profile(&series);
    let profile_labels: Vec<String> = (0..24).map(|h| format!("{h:02}")).collect();
    let profile_chart = build_bar_chart(
        &profile_labels,
        &profile_values,
        "Rata-rata kW per jam (WIB)",
        BLUE,
        "kW",
        880.0,
        210.0,
    );
    let energy_charts = vec![
        chart_card(
            "Energi per Jam (kWh)",
            "Konsumsi energi per jam",
            "kWh",
            build_chart(
                &energy_hourly,
                &[("energy_kwh", "Energi", INDIGO, "kWh")],
                880.0,
                200.0,
            ),
            "Belum ada data energi per jam.",
        ),
        chart_card(
            "Energi per Hari (kWh)",
            "Konsumsi energi per hari (WIB)",
            "kWh",
            build_chart(
                &energy_daily_points,
                &[("energy_day_kwh", "Energi", TEAL, "kWh")],
                880.0,
                200.0,
            ),
            "Belum ada data energi per hari.",
        ),
        chart_card(
            "Profil Beban Harian (rata-rata kW per jam, WIB)",
            "Rata-rata daya aktif untuk setiap jam 00–23 WIB",
            "kW",
            profile_chart,
            "Belum ada data profil beban.",
        ),
    ];

    let rows = daily_rows(&series, &energy_daily, inputs.capacity_kva, inputs.tariff);
    let has_daily_rows = !rows.is_empty();
    MonitoringDashboard {
        summary_stats,
        quality_charts,
        load_charts,
        energy_stats,
        energy_charts,
        daily_rows: rows,
        has_daily_rows,
        has_series,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn pt(hour: u32, field: &str, value: f64) -> FluxPoint {
        FluxPoint {
            time: Utc.with_ymd_and_hms(2026, 12, 29, hour, 0, 0).unwrap(),
            field: field.into(),
            measurement: "panel_data_v2".into(),
            value,
        }
    }

    #[test]
    fn power_scaling_load_and_energy_derive_correctly() {
        let raw = vec![
            pt(0, "power_active_total_w", 2911.0),
            pt(0, "power_apparent_total_va", 2952.0),
            pt(0, "voltage_l1_v", 230.0),
            pt(0, "voltage_l2_v", 232.0),
            pt(0, "voltage_l3_v", 234.0),
            pt(0, "energy_wh", 5_000_000.0),
            pt(1, "power_active_total_w", 3500.0),
            pt(1, "power_apparent_total_va", 3600.0),
            pt(1, "voltage_l1_v", 230.0),
            pt(1, "voltage_l2_v", 230.0),
            pt(1, "voltage_l3_v", 230.0),
            pt(1, "energy_wh", 5_002_000.0),
        ];
        let energy = vec![
            pt(0, "energy_wh", 5_000_000.0),
            pt(1, "energy_wh", 5_002_000.0),
        ];
        let dash = build_monitoring(MonitoringInputs {
            raw_series: &raw,
            energy_raw: &energy,
            power_status: &[],
            capacity_kva: 33.0,
            tariff: 1444.7,
            range_minutes: 48 * 60,
            pln_label: "POWER ON".into(),
            pln_tone: "ok",
            pln_sub: "Normal".into(),
        });
        assert!(dash.has_series);
        assert_eq!(dash.summary_stats[1].value, "35.00");
        assert_eq!(dash.summary_stats[2].value, "109.1");
        let energy_kwh = energy_from_raw(&energy).2;
        let total: f64 = energy_kwh.values().sum();
        assert!((total - 0.2).abs() < 1e-9);
        assert!(!dash.daily_rows.is_empty());
    }

    #[test]
    fn outage_summary_counts_transitions_and_downtime() {
        let now = Utc::now();
        let points = vec![
            FluxPoint {
                time: now - Duration::minutes(30),
                field: "power_status".into(),
                measurement: "alert_data".into(),
                value: 1.0,
            },
            FluxPoint {
                time: now - Duration::minutes(20),
                field: "power_status".into(),
                measurement: "alert_data".into(),
                value: 0.0,
            },
            FluxPoint {
                time: now - Duration::minutes(10),
                field: "power_status".into(),
                measurement: "alert_data".into(),
                value: 1.0,
            },
        ];
        let sum = outage_summary(&points, 60);
        assert!(sum.has_data);
        assert_eq!(sum.events, 1);
        assert!((sum.downtime_secs - 600).abs() <= 2);
    }
}
