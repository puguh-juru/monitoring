use crate::crypto::random_uuid;
use crate::db;
use crate::influx::{query_flux, FluxPoint, InfluxCredentials};
use crate::state::AppState;
use anyhow::anyhow;
use chrono::{DateTime, Datelike, Duration, FixedOffset, NaiveDate, TimeZone, Utc};
use rust_xlsxwriter::{Color, Format, FormatAlign, Workbook};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const PHASE_V: [&str; 3] = ["voltage_l1_v", "voltage_l2_v", "voltage_l3_v"];
const PHASE_I: [&str; 3] = ["current_l1_a", "current_l2_a", "current_l3_a"];
const THD_V: [&str; 3] = [
    "thd_voltage_l1_percent",
    "thd_voltage_l2_percent",
    "thd_voltage_l3_percent",
];
const THD_I: [&str; 3] = [
    "thd_current_l1_percent",
    "thd_current_l2_percent",
    "thd_current_l3_percent",
];

fn wib() -> FixedOffset {
    FixedOffset::east_opt(7 * 3600).expect("valid offset")
}

pub fn current_wib_date() -> NaiveDate {
    Utc::now().with_timezone(&wib()).date_naive()
}

/// Monday of the previous complete week in WIB.
pub fn previous_week_start(now_utc: DateTime<Utc>) -> NaiveDate {
    let local_date = now_utc.with_timezone(&wib()).date_naive();
    let days_since_monday = local_date.weekday().num_days_from_monday() as i64;
    let this_monday = local_date - Duration::days(days_since_monday);
    this_monday - Duration::days(7)
}

fn wib_start_utc(date: NaiveDate) -> DateTime<Utc> {
    let offset = wib();
    let naive = date.and_hms_opt(0, 0, 0).expect("midnight");
    offset
        .from_local_datetime(&naive)
        .single()
        .expect("valid WIB time")
        .with_timezone(&Utc)
}

fn flux_fields(fields: &[&str]) -> String {
    fields
        .iter()
        .map(|f| format!("r._field == \"{f}\""))
        .collect::<Vec<_>>()
        .join(" or ")
}

fn flux_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

#[allow(clippy::too_many_arguments)]
fn q_window(
    bucket: &str,
    measurement: &str,
    start: DateTime<Utc>,
    stop: DateTime<Utc>,
    fields: &[&str],
    fn_name: &str,
    site: &str,
    panel: &str,
) -> String {
    format!(
        "from(bucket: \"{}\")\n  |> range(start: {}, stop: {})\n  |> filter(fn: (r) => r._measurement == \"{}\")\n  |> filter(fn: (r) => r.site == \"{}\" and r.panel == \"{}\")\n  |> filter(fn: (r) => {})\n  |> aggregateWindow(every: 1h, fn: {}, createEmpty: false)\n  |> keep(columns: [\"_time\", \"_value\", \"_field\", \"_measurement\"])\n  |> sort(columns: [\"_time\"])",
        flux_escape(bucket),
        start.to_rfc3339(),
        stop.to_rfc3339(),
        measurement,
        flux_escape(site),
        flux_escape(panel),
        flux_fields(fields),
        fn_name
    )
}

fn q_status(bucket: &str, start: DateTime<Utc>, stop: DateTime<Utc>) -> String {
    format!(
        "from(bucket: \"{}\")\n  |> range(start: {}, stop: {})\n  |> filter(fn: (r) => r._measurement == \"alert_data\" and r._field == \"power_status\")\n  |> keep(columns: [\"_time\", \"_value\", \"_field\", \"_measurement\"])\n  |> sort(columns: [\"_time\"])",
        bucket,
        start.to_rfc3339(),
        stop.to_rfc3339()
    )
}

pub fn week_date_range(week_start: NaiveDate) -> (DateTime<Utc>, DateTime<Utc>) {
    let start = wib_start_utc(week_start);
    let stop = wib_start_utc(week_start + Duration::days(7));
    (start, stop)
}

#[derive(Debug, Clone, Default)]
pub struct DailyRow {
    pub date: NaiveDate,
    pub kwh: Option<f64>,
    pub cost_idr: Option<f64>,
    pub avg_kw: Option<f64>,
    pub peak_kw: Option<f64>,
    pub load_factor: Option<f64>,
    pub load_vs_capacity_pct: Option<f64>,
    pub avg_v: Option<f64>,
    pub min_v: Option<f64>,
    pub max_v: Option<f64>,
    pub avg_pf: Option<f64>,
    pub min_pf: Option<f64>,
    pub max_i: Option<f64>,
    pub max_thd_v: Option<f64>,
    pub max_thd_i: Option<f64>,
    pub downtime_min: f64,
}

#[derive(Debug, Clone)]
pub struct OutageEvent {
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    pub duration_min: f64,
}

#[derive(Debug, Clone, Default)]
pub struct ReportData {
    pub daily: Vec<DailyRow>,
    pub events: Vec<OutageEvent>,
    pub hourly_kw: Vec<(u32, f64)>,
    pub availability_pct: Option<f64>,
    pub down_total_min: f64,
}

fn mean(vals: &[f64]) -> Option<f64> {
    (!vals.is_empty()).then(|| vals.iter().sum::<f64>() / vals.len() as f64)
}

fn daily_map(points: &[FluxPoint], fields: &[&str]) -> BTreeMap<NaiveDate, Vec<f64>> {
    let mut map: BTreeMap<NaiveDate, Vec<f64>> = BTreeMap::new();
    for p in points {
        if fields.contains(&p.field.as_str()) {
            map.entry(p.time.with_timezone(&wib()).date_naive())
                .or_default()
                .push(p.value);
        }
    }
    map
}

fn max_by_day(points: &[FluxPoint], fields: &[&str]) -> BTreeMap<NaiveDate, f64> {
    let mut out: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    for p in points {
        if fields.contains(&p.field.as_str()) {
            let d = p.time.with_timezone(&wib()).date_naive();
            let e = out.entry(d).or_insert(p.value);
            if p.value > *e {
                *e = p.value;
            }
        }
    }
    out
}

fn min_by_day(points: &[FluxPoint], fields: &[&str]) -> BTreeMap<NaiveDate, f64> {
    let mut out: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    for p in points {
        if fields.contains(&p.field.as_str()) {
            let d = p.time.with_timezone(&wib()).date_naive();
            let e = out.entry(d).or_insert(p.value);
            if p.value < *e {
                *e = p.value;
            }
        }
    }
    out
}

fn energy_by_day(points: &[FluxPoint]) -> BTreeMap<NaiveDate, f64> {
    let mut sorted: Vec<&FluxPoint> = points.iter().filter(|p| p.field == "energy_wh").collect();
    sorted.sort_by_key(|p| p.time);
    let mut out: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    let mut prev: Option<&FluxPoint> = None;
    for p in sorted {
        if let Some(pr) = prev {
            let d = p.time.with_timezone(&wib()).date_naive();
            let dh = p.value - pr.value;
            if dh > 0.0 {
                *out.entry(d).or_insert(0.0) += dh;
            }
        }
        prev = Some(p);
    }
    out.into_iter().map(|(d, wh)| (d, wh / 1000.0)).collect()
}

fn outage_events(
    points: &[FluxPoint],
    start: DateTime<Utc>,
    stop: DateTime<Utc>,
) -> (Vec<OutageEvent>, BTreeMap<NaiveDate, f64>) {
    let mut status: Vec<&FluxPoint> = points
        .iter()
        .filter(|p| p.field == "power_status" && p.time <= stop)
        .collect();
    status.sort_by_key(|p| p.time);
    let mut events = Vec::new();
    let mut down_by_day: BTreeMap<NaiveDate, f64> = BTreeMap::new();
    let mut off_since: Option<DateTime<Utc>> = None;
    let mut prev_off = false;
    for p in status {
        let is_off = p.value == 0.0;
        if is_off && !prev_off {
            off_since = Some(p.time.max(start));
        } else if !is_off && prev_off {
            if let Some(a) = off_since.take() {
                let b = p.time.min(stop).max(a);
                let dur = (b - a).num_seconds() as f64 / 60.0;
                events.push(OutageEvent {
                    start: a,
                    end: Some(b),
                    duration_min: dur,
                });
                add_downtime_by_day(&mut down_by_day, a, b);
            }
        }
        prev_off = is_off;
    }
    if let Some(a) = off_since {
        let dur = (stop - a).num_seconds() as f64 / 60.0;
        events.push(OutageEvent {
            start: a,
            end: None,
            duration_min: dur,
        });
        add_downtime_by_day(&mut down_by_day, a, stop);
    }
    (events, down_by_day)
}

fn add_downtime_by_day(
    map: &mut BTreeMap<NaiveDate, f64>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) {
    let offset = wib();
    let mut cur = start.with_timezone(&offset);
    let stop_local = end.with_timezone(&offset);
    while cur < stop_local {
        let next_midnight = (cur.date_naive() + Duration::days(1))
            .and_hms_opt(0, 0, 0)
            .expect("midnight");
        let next_local = offset
            .from_local_datetime(&next_midnight)
            .single()
            .expect("valid local");
        let seg_end = next_local.min(stop_local);
        let mins = (seg_end - cur).num_seconds() as f64 / 60.0;
        *map.entry(cur.date_naive()).or_insert(0.0) += mins;
        cur = seg_end;
    }
}

/// Build report data from InfluxDB. All timestamps are handled in UTC and
/// bucketed to WIB days/hours.
#[allow(clippy::too_many_arguments)]
pub async fn collect_report(
    http: &reqwest::Client,
    creds: &InfluxCredentials,
    bucket: &str,
    week_start: NaiveDate,
    capacity_kva: f64,
    tariff: f64,
    site_slug: &str,
    panel_key: &str,
) -> anyhow::Result<ReportData> {
    let (start, stop) = week_date_range(week_start);
    let mean_fields = [
        "power_active_total_w",
        "power_factor",
        "voltage_l1_v",
        "voltage_l2_v",
        "voltage_l3_v",
    ];
    let max_fields = [
        "power_active_total_w",
        "current_l1_a",
        "current_l2_a",
        "current_l3_a",
        "thd_voltage_l1_percent",
        "thd_voltage_l2_percent",
        "thd_voltage_l3_percent",
        "thd_current_l1_percent",
        "thd_current_l2_percent",
        "thd_current_l3_percent",
    ];
    let min_fields = [
        "power_factor",
        "voltage_l1_v",
        "voltage_l2_v",
        "voltage_l3_v",
    ];

    let mean_pts = query_flux(
        http,
        creds,
        &q_window(
            bucket,
            "panel_data_v2",
            start,
            stop,
            &mean_fields,
            "mean",
            site_slug,
            panel_key,
        ),
    )
    .await
    .map_err(|e| anyhow!(e))?;
    let max_pts = query_flux(
        http,
        creds,
        &q_window(
            bucket,
            "panel_data_v2",
            start,
            stop,
            &max_fields,
            "max",
            site_slug,
            panel_key,
        ),
    )
    .await
    .map_err(|e| anyhow!(e))?;
    let min_pts = query_flux(
        http,
        creds,
        &q_window(
            bucket,
            "panel_data_v2",
            start,
            stop,
            &min_fields,
            "min",
            site_slug,
            panel_key,
        ),
    )
    .await
    .map_err(|e| anyhow!(e))?;
    let energy_pts = query_flux(
        http,
        creds,
        &q_window(
            bucket,
            "panel_data_v2",
            start,
            stop,
            &["energy_wh"],
            "last",
            site_slug,
            panel_key,
        ),
    )
    .await
    .map_err(|e| anyhow!(e))?;
    let status_pts = query_flux(http, creds, &q_status(bucket, start, stop))
        .await
        .map_err(|e| anyhow!(e))?;

    let kw_mean = daily_map(&mean_pts, &["power_active_total_w"]);
    let kw_peak = max_by_day(&max_pts, &["power_active_total_w"]);
    let kw_peak = kw_peak
        .into_iter()
        .map(|(d, v)| (d, v / 1000.0))
        .collect::<BTreeMap<_, _>>();
    let kw_mean = kw_mean
        .into_iter()
        .map(|(d, vals)| (d, mean(&vals).map(|v| v / 1000.0)))
        .collect::<BTreeMap<_, _>>();
    let kwh = energy_by_day(&energy_pts);
    let avg_v = daily_map(&mean_pts, &PHASE_V)
        .into_iter()
        .map(|(d, vals)| (d, mean(&vals)))
        .collect::<BTreeMap<_, _>>();
    let min_v = min_by_day(&min_pts, &PHASE_V);
    let max_v = max_by_day(&max_pts, &PHASE_V);
    let max_v = max_v
        .into_iter()
        .map(|(d, v)| (d, Some(v)))
        .collect::<BTreeMap<_, _>>();
    let avg_pf = daily_map(&mean_pts, &["power_factor"])
        .into_iter()
        .map(|(d, vals)| (d, mean(&vals)))
        .collect::<BTreeMap<_, _>>();
    let min_pf = min_by_day(&min_pts, &["power_factor"])
        .into_iter()
        .map(|(d, v)| (d, Some(v)))
        .collect::<BTreeMap<_, _>>();
    let max_i = max_by_day(&max_pts, &PHASE_I)
        .into_iter()
        .map(|(d, v)| (d, Some(v)))
        .collect::<BTreeMap<_, _>>();
    let max_thd_v = max_by_day(&max_pts, &THD_V)
        .into_iter()
        .map(|(d, v)| (d, Some(v)))
        .collect::<BTreeMap<_, _>>();
    let max_thd_i = max_by_day(&max_pts, &THD_I)
        .into_iter()
        .map(|(d, v)| (d, Some(v)))
        .collect::<BTreeMap<_, _>>();

    let (events, down_by_day) = outage_events(&status_pts, start, stop);
    let down_total_min: f64 = down_by_day.values().sum();
    let total_secs = (stop - start).num_seconds() as f64;
    let availability = if total_secs > 0.0 {
        let avail = 100.0 * (1.0 - (down_total_min * 60.0) / total_secs);
        Some(avail.max(0.0))
    } else {
        None
    };

    let mut days: BTreeSet<NaiveDate> = BTreeSet::new();
    for d in 0..7 {
        let date = week_start + Duration::days(d);
        if kwh.contains_key(&date)
            || kw_mean.get(&date).and_then(|v| *v).is_some()
            || down_by_day.contains_key(&date)
            || events
                .iter()
                .any(|e| e.start.with_timezone(&wib()).date_naive() == date)
        {
            days.insert(date);
        }
    }
    let mut daily = Vec::new();
    for date in days {
        let avg = kw_mean.get(&date).copied().flatten();
        let peak = kw_peak.get(&date).copied();
        let energy = kwh.get(&date).copied();
        daily.push(DailyRow {
            date,
            kwh: energy,
            cost_idr: energy.map(|k| k * tariff),
            avg_kw: avg,
            peak_kw: peak,
            load_factor: match (avg, peak) {
                (Some(a), Some(p)) if p > 0.0 => Some(a / p),
                _ => None,
            },
            load_vs_capacity_pct: peak.map(|p| p / capacity_kva * 100.0),
            avg_v: avg_v.get(&date).copied().flatten(),
            min_v: min_v.get(&date).copied(),
            max_v: max_v.get(&date).copied().flatten(),
            avg_pf: avg_pf.get(&date).copied().flatten(),
            min_pf: min_pf.get(&date).copied().flatten(),
            max_i: max_i.get(&date).copied().flatten(),
            max_thd_v: max_thd_v.get(&date).copied().flatten(),
            max_thd_i: max_thd_i.get(&date).copied().flatten(),
            downtime_min: down_by_day.get(&date).copied().unwrap_or(0.0),
        });
    }

    // Hourly load profile: average MW over all days in the week per WIB hour.
    let mut by_hour: BTreeMap<u32, Vec<f64>> = BTreeMap::new();
    for p in &mean_pts {
        if p.field == "power_active_total_w" {
            use chrono::Timelike;
            let h = p.time.with_timezone(&wib()).hour();
            by_hour.entry(h).or_default().push(p.value / 1000.0);
        }
    }
    let hourly_kw = by_hour
        .into_iter()
        .filter_map(|(h, vals)| mean(&vals).map(|m| (h, m)))
        .collect();

    Ok(ReportData {
        daily,
        events,
        hourly_kw,
        availability_pct: availability,
        down_total_min,
    })
}

fn write_opt(
    ws: &mut rust_xlsxwriter::Worksheet,
    row: u32,
    col: u16,
    val: Option<f64>,
    fmt: Option<&Format>,
) -> anyhow::Result<()> {
    match val {
        Some(v) if v.is_finite() => {
            if let Some(f) = fmt {
                ws.write_number_with_format(row, col, v, f)?;
            } else {
                ws.write_number(row, col, v)?;
            }
        }
        _ => {
            ws.write_string(row, col, "-")?;
        }
    }
    Ok(())
}

/// Generate the weekly XLSX file and insert a report row.
pub async fn generate_weekly_report(
    state: &AppState,
    week_start: NaiveDate,
    created_by: Option<Uuid>,
    panel_key: &str,
) -> anyhow::Result<(Uuid, String)> {
    let profile: Option<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT url, org, token_enc, bucket, name FROM influx_profiles WHERE is_active LIMIT 1",
    )
    .fetch_optional(&state.pool)
    .await?;
    let Some((url, org, token_enc, bucket, _name)) = profile else {
        anyhow::bail!("belum ada profil InfluxDB aktif");
    };
    let token = state.keys.decrypt_secret(Some(&token_enc))?;
    let creds = InfluxCredentials {
        url,
        org,
        token,
        timeout_ms: 30_000,
    };
    // Per-panel report: capacity/tariff come from the node metadata so panels
    // with different ratings never share the wrong load%/cost assumptions.
    let panel: Option<(String, Option<f64>, Option<f64>, String)> = sqlx::query_as(
        "SELECT s.slug, n.capacity_kva, n.tariff, n.name
         FROM nodes n JOIN gateway_pairs p ON p.id=n.pair_id JOIN sites s ON s.id=p.site_id
         WHERE n.kind='node-panel' AND n.node_id=$1 AND n.archived_at IS NULL LIMIT 1",
    )
    .bind(panel_key)
    .fetch_optional(&state.pool)
    .await?;
    let Some((site_slug, capacity_kva, tariff, panel_name)) = panel else {
        anyhow::bail!("node panel '{panel_key}' tidak ditemukan atau sudah diarsipkan");
    };
    let capacity_kva = capacity_kva.unwrap_or(33.0);
    let tariff = tariff.unwrap_or(1444.7);
    let data = collect_report(
        &state.http,
        &creds,
        &bucket,
        week_start,
        capacity_kva,
        tariff,
        &site_slug,
        panel_key,
    )
    .await?;

    let wib_off = wib();
    let mut wb = Workbook::new();
    let header_fmt = Format::new()
        .set_bold()
        .set_background_color(Color::RGB(0x002C4E))
        .set_font_color(Color::White)
        .set_align(FormatAlign::Center)
        .set_text_wrap();
    let title_fmt = Format::new().set_bold().set_font_size(14);
    let bold = Format::new().set_bold();
    let num1 = Format::new().set_num_format("0.0");
    let num2 = Format::new().set_num_format("0.00");
    let num0 = Format::new().set_num_format("#,##0");

    // Ringkasan
    let ws = wb.add_worksheet();
    ws.set_name("Ringkasan")?;
    ws.write_string_with_format(0, 0, "Laporan Mingguan Monitoring Daya", &title_fmt)?;
    let end_excl = week_start + Duration::days(7);
    let period = format!("{} s/d {}", week_start, end_excl - Duration::days(1));
    let total_kwh: f64 = data.daily.iter().filter_map(|r| r.kwh).sum();
    let total_cost: f64 = data.daily.iter().filter_map(|r| r.cost_idr).sum();
    let peak_row = data
        .daily
        .iter()
        .filter(|r| r.peak_kw.is_some())
        .max_by(|a, b| {
            a.peak_kw
                .partial_cmp(&b.peak_kw)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    let avg_pfs: Vec<f64> = data.daily.iter().filter_map(|r| r.avg_pf).collect();
    let min_pfs: Vec<f64> = data.daily.iter().filter_map(|r| r.min_pf).collect();
    let summary: Vec<(&str, String)> = vec![
        ("Periode", period),
        ("Panel", format!("{} ({})", panel_key, panel_name)),
        ("Situs", site_slug.clone()),
        ("Bucket", bucket.clone()),
        ("Total energi (kWh)", format!("{total_kwh:.1}")),
        ("Estimasi biaya energi (Rp)", format!("{total_cost:.0}")),
        (
            "Peak demand (kW)",
            peak_row
                .and_then(|r| r.peak_kw)
                .map(|v| format!("{v:.2}"))
                .unwrap_or_else(|| "-".into()),
        ),
        (
            "Tanggal peak demand",
            peak_row
                .map(|r| r.date.to_string())
                .unwrap_or_else(|| "-".into()),
        ),
        ("Kapasitas (kVA)", format!("{capacity_kva:.1}")),
        (
            "PF rata-rata",
            mean(&avg_pfs)
                .map(|v| format!("{v:.3}"))
                .unwrap_or_else(|| "-".into()),
        ),
        (
            "PF terendah",
            min_pfs
                .iter()
                .cloned()
                .reduce(f64::min)
                .map(|v| format!("{v:.3}"))
                .unwrap_or_else(|| "-".into()),
        ),
        ("Jumlah pemadaman", data.events.len().to_string()),
        (
            "Total downtime (menit)",
            format!("{:.1}", data.down_total_min),
        ),
        (
            "Ketersediaan (%)",
            data.availability_pct
                .map(|v| format!("{v:.4}"))
                .unwrap_or_else(|| "-".into()),
        ),
    ];
    ws.write_string_with_format(2, 0, "Indikator", &header_fmt)?;
    ws.write_string_with_format(2, 1, "Nilai", &header_fmt)?;
    for (i, (k, v)) in summary.iter().enumerate() {
        let r = 3 + i as u32;
        ws.write_string_with_format(r, 0, *k, &bold)?;
        ws.write_string(r, 1, v)?;
    }
    ws.set_column_width(0, 34)?;
    ws.set_column_width(1, 34)?;

    // Harian
    let ws = wb.add_worksheet();
    ws.set_name("Harian")?;
    let headers = [
        "Tanggal",
        "Energi (kWh)",
        "Biaya (Rp)",
        "Rata-rata (kW)",
        "Peak Demand (kW)",
        "Load Factor",
        "Load vs Kapasitas (%)",
        "V rata-rata (V)",
        "V min (V)",
        "V max (V)",
        "PF rata-rata",
        "PF min",
        "Arus max (A)",
        "THDv max (%)",
        "THDi max (%)",
        "Downtime (menit)",
    ];
    for (c, h) in headers.iter().enumerate() {
        ws.write_string_with_format(0, c as u16, *h, &header_fmt)?;
    }
    for (i, d) in data.daily.iter().enumerate() {
        let r = 1 + i as u32;
        ws.write_string(r, 0, d.date.to_string())?;
        write_opt(ws, r, 1, d.kwh, Some(&num1))?;
        write_opt(ws, r, 2, d.cost_idr, Some(&num0))?;
        write_opt(ws, r, 3, d.avg_kw, Some(&num2))?;
        write_opt(ws, r, 4, d.peak_kw, Some(&num2))?;
        write_opt(ws, r, 5, d.load_factor, None)?;
        write_opt(ws, r, 6, d.load_vs_capacity_pct, Some(&num1))?;
        write_opt(ws, r, 7, d.avg_v, Some(&num1))?;
        write_opt(ws, r, 8, d.min_v, Some(&num1))?;
        write_opt(ws, r, 9, d.max_v, Some(&num1))?;
        write_opt(ws, r, 10, d.avg_pf, Some(&num2))?;
        write_opt(ws, r, 11, d.min_pf, Some(&num2))?;
        write_opt(ws, r, 12, d.max_i, Some(&num1))?;
        write_opt(ws, r, 13, d.max_thd_v, Some(&num2))?;
        write_opt(ws, r, 14, d.max_thd_i, Some(&num1))?;
        write_opt(ws, r, 15, Some(d.downtime_min), Some(&num1))?;
    }
    ws.set_column_width(0, 13)?;

    // Peristiwa
    let ws = wb.add_worksheet();
    ws.set_name("Peristiwa Listrik Padam")?;
    for (c, h) in ["Mulai (WIB)", "Selesai (WIB)", "Durasi (menit)"]
        .iter()
        .enumerate()
    {
        ws.write_string_with_format(0, c as u16, *h, &header_fmt)?;
    }
    for (i, e) in data.events.iter().enumerate() {
        let r = 1 + i as u32;
        ws.write_string(
            r,
            0,
            e.start
                .with_timezone(&wib_off)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
        )?;
        ws.write_string(
            r,
            1,
            e.end
                .map(|t| {
                    t.with_timezone(&wib_off)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_else(|| "masih padam".into()),
        )?;
        ws.write_number_with_format(r, 2, e.duration_min, &num1)?;
    }
    ws.set_column_width(0, 22)?;
    ws.set_column_width(1, 22)?;
    ws.set_column_width(2, 16)?;

    // Profil beban
    let ws = wb.add_worksheet();
    ws.set_name("Profil Beban Per Jam")?;
    ws.write_string_with_format(0, 0, "Jam (WIB)", &header_fmt)?;
    ws.write_string_with_format(0, 1, "Rata-rata (kW)", &header_fmt)?;
    for (i, (h, v)) in data.hourly_kw.iter().enumerate() {
        let r = 1 + i as u32;
        ws.write_string(r, 0, format!("{h:02}:00"))?;
        ws.write_number_with_format(r, 1, *v, &num2)?;
    }
    ws.set_column_width(0, 12)?;
    ws.set_column_width(1, 18)?;

    let filename = format!("laporan-mingguan-{panel_key}-{week_start}.xlsx");
    let report_id = random_uuid();
    let dir = state.cfg.artifact_dir.join("reports");
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join(format!("{report_id}.xlsx"));
    wb.save(&path)?;
    sqlx::query("INSERT INTO reports(id, week_start, filename, panel_key, created_by) VALUES ($1,$2,$3,$4,$5)")
        .bind(report_id)
        .bind(week_start)
        .bind(&filename)
        .bind(panel_key)
        .bind(created_by)
        .execute(&state.pool)
        .await?;
    db::audit(
        &state.pool,
        created_by,
        "web",
        "report.generate",
        "report",
        &report_id.to_string(),
        json!({"week_start": week_start.to_string(), "panel": panel_key}),
        None,
    )
    .await
    .ok();
    Ok((report_id, filename))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_week_start_is_monday_in_wib() {
        // Monday 2026-12-28 01:00 WIB = Sunday 2026-12-27 18:00 UTC → previous Monday is 2026-12-21.
        let t = DateTime::parse_from_rfc3339("2026-12-27T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            previous_week_start(t),
            NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()
        );
        // Sunday 2026-12-27 23:00 UTC is already Monday 2026-12-28 06:00 WIB → still previous Monday 2026-12-21.
        let t = DateTime::parse_from_rfc3339("2026-12-27T23:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            previous_week_start(t),
            NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()
        );
        // Monday 2026-12-28 10:00 WIB → previous week starts 2026-12-21.
        let t = DateTime::parse_from_rfc3339("2026-12-28T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            previous_week_start(t),
            NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()
        );
        // Tuesday 2026-12-29 10:00 WIB → previous week starts 2026-12-21.
        let t = DateTime::parse_from_rfc3339("2026-12-29T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            previous_week_start(t),
            NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()
        );
    }

    #[test]
    fn week_range_is_wib_midnight_in_utc() {
        let ws = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let (s, e) = week_date_range(ws);
        assert_eq!(s.to_rfc3339(), "2026-12-20T17:00:00+00:00");
        assert_eq!(e.to_rfc3339(), "2026-12-27T17:00:00+00:00");
    }

    #[test]
    fn outage_durations_split_across_wib_days() {
        let ws = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let (start, stop) = week_date_range(ws);
        let p1 = FluxPoint {
            time: start + Duration::hours(23),
            field: "power_status".into(),
            measurement: "alert_data".into(),
            value: 0.0,
        };
        let p2 = FluxPoint {
            time: start + Duration::hours(25),
            field: "power_status".into(),
            measurement: "alert_data".into(),
            value: 1.0,
        };
        let (events, by_day) = outage_events(&[p1, p2], start, stop);
        assert_eq!(events.len(), 1);
        assert!((events[0].duration_min - 120.0).abs() < 1e-9);
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        assert!((by_day[&d1] - 60.0).abs() < 1e-9);
        assert!((by_day[&d2] - 60.0).abs() < 1e-9);
    }

    #[test]
    fn energy_differences_ignore_meter_resets() {
        let ws = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let (start, _) = week_date_range(ws);
        let mk = |h: i64, v: f64| FluxPoint {
            time: start + Duration::hours(h),
            field: "energy_wh".into(),
            measurement: "panel_data".into(),
            value: v,
        };
        let pts = vec![mk(0, 1000.0), mk(1, 1500.0), mk(2, 200.0), mk(3, 700.0)];
        let map = energy_by_day(&pts);
        let d = ws;
        assert!(
            (map[&d] - 1.0).abs() < 1e-9,
            "0.5 kWh + 0.5 kWh after reset"
        );
    }
}
