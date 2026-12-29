#!/usr/bin/env python3
"""Update the UI-managed Grafana dashboard `gedungCv3` for 11 panels.

This script does NOT provision dashboards via files. It:
  1. downloads the live dashboard from Grafana,
  2. writes a backup JSON under deploy/grafana/ui-managed/,
  3. adds `site` and `panel` variables and fixes the datasource default,
  4. switches every query to tagged `panel_data_v2` with a site+panel filter
     and applies the load/power 1/10 correction (other formulas/units/layout are
     untouched),
  5. PUTs the dashboard back through the Grafana API and saves the export,
  6. optionally creates a separate UI-managed fleet overview dashboard,
  7. optionally creates dedicated UI-managed dashboards for PANEL-02..PANEL-11
     (`--per-panel`), each cloning the base dashboard with its own default panel.

Usage:
  python3 scripts/update_gedungcv3_dashboard.py \
      --url http://127.0.0.1:3000 --user admin --password admin-dev-password \
      --site site-1 --fleet --per-panel
"""
from __future__ import annotations

import argparse
import base64
import copy
import json
import pathlib
import sys
import urllib.error
import urllib.request

ROOT = pathlib.Path(__file__).resolve().parent.parent
DEFAULT_BACKUP = ROOT / "deploy" / "grafana" / "ui-managed"
DASH_UID = "gedungCv3"
DASH_SLUG = "gedung-c-v3-power-monitoring"
FLEET_UID = "gedungcv3-fleet"
DS_UID = "afyl7prff3mkgb"
DS_NAME = "InfluxDB-Power"
MEASUREMENT_OLD = "panel_data"
MEASUREMENT_NEW = "panel_data_v2"
PANEL_NUMBERS = tuple(range(2, 12))


def api(url: str, user: str, password: str, path: str, method: str = "GET", body=None):
    headers = {"Authorization": "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()}
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url.rstrip("/") + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=30) as resp:
            return json.loads(resp.read().decode() or "{}")
    except urllib.error.HTTPError as e:
        detail = e.read().decode(errors="replace")[:500]
        raise SystemExit(f"Grafana API {method} {path} failed: HTTP {e.code}: {detail}")
    except urllib.error.URLError as e:
        raise SystemExit(f"Cannot reach Grafana at {url}: {e}")


def panel_var(panel: str, index: int) -> dict:
    return {"selected": index == 0, "text": panel, "value": panel}


def textbox_var(name: str, value: str) -> dict:
    return {
        "name": name, "type": "textbox", "query": value,
        "current": {"selected": False, "text": value, "value": value},
        "datasource": None, "multi": None, "includeAll": None, "refresh": None,
        "options": [], "hide": 0, "skipUrlSync": False, "description": None,
    }


def add_panel_filter(query: str) -> tuple[str, bool]:
    """Switch measurement and add r.site/r.panel filter right after range().

    Existing math, scaling, thresholds and variable usage are left byte-for-byte
    untouched. Returns (new_query, changed).
    """
    original = query
    if MEASUREMENT_OLD in query:
        query = query.replace(f'_measurement == "{MEASUREMENT_OLD}"', f'_measurement == "{MEASUREMENT_NEW}"')
    if 'r.panel == "${panel}"' not in query:
        lines = query.split("\n")
        insert_at = None
        for i, line in enumerate(lines):
            if "|> range(" in line:
                insert_at = i + 1
                break
        if insert_at is None:
            for i, line in enumerate(lines):
                if line.lstrip().startswith("from(bucket:"):
                    insert_at = i + 1
                    break
        if insert_at is None:
            raise ValueError(f"cannot find from/range in query: {query[:120]!r}")
        indent = "  "
        lines.insert(insert_at, f'{indent}|> filter(fn: (r) => r.site == "${{site}}" and r.panel == "${{panel}}")')
        query = "\n".join(lines)
    return query, query != original


def ensure_variables(dashboard: dict, site_default: str) -> None:
    tlist = dashboard.setdefault("templating", {}).setdefault("list", [])
    by_name = {v.get("name"): v for v in tlist}
    # Fix stale datasource default while keeping the URL variable `var-ds`.
    ds = by_name.get("ds")
    if ds is not None:
        ds["current"] = {"selected": True, "text": DS_NAME, "value": DS_UID}
        ds["options"] = [{"selected": True, "text": DS_NAME, "value": DS_UID}]
    if "site" not in by_name:
        order = [v.get("name") for v in tlist]
        pos = order.index("bucket") + 1 if "bucket" in order else len(tlist)
        tlist.insert(pos, textbox_var("site", site_default))
    if "panel" not in by_name:
        panels = [panel_var(f"PANEL-{i:02}", i - 1) for i in range(1, 12)]
        panel = {
            "name": "panel",
            "type": "custom",
            "query": ", ".join(f"PANEL-{i:02} : PANEL-{i:02}" for i in range(1, 12)),
            "current": {"selected": True, "text": "PANEL-01", "value": "PANEL-01"},
            "options": panels,
            "datasource": None,
            "multi": False,
            "includeAll": False,
            "refresh": 0,
            "sort": 0,
            "hide": 0,
            "skipUrlSync": False,
            "description": "Pilih panel (tag panel pada panel_data_v2). Kapasitas/tarif diatur lewat var-capacity_kva/var-tariff atau link dari backend.",
        }
        order = [v.get("name") for v in tlist]
        pos = order.index("site") + 1 if "site" in order else len(tlist)
        tlist.insert(pos, panel)


def transform_dashboard(dashboard: dict, site_default: str) -> tuple[int, int]:
    ensure_variables(dashboard, site_default)
    total = changed = 0
    for p in dashboard.get("panels", []):
        for t in p.get("targets") or []:
            q = t.get("query")
            if not isinstance(q, str):
                continue
            total += 1
            new_q, did = add_panel_filter(q)
            if did:
                changed += 1
            t["query"] = new_q
    return total, changed



def panel_dashboard_uid(panel_key: str) -> str:
    suffix = panel_key.removeprefix("PANEL-")
    return f"{DASH_UID}-panel-{suffix}"


def panel_dashboard_title(panel_key: str) -> str:
    return f"Gedung C v3 - Power Monitoring - {panel_key}"


def panel_dashboard_slug(panel_key: str) -> str:
    suffix = panel_key.removeprefix("PANEL-")
    return f"{DASH_SLUG}-panel-{suffix}"


def build_panel_dashboard(base: dict, panel_key: str, site_default: str) -> dict:
    """Clone the migrated base dashboard for one dedicated panel.

    All 61 queries (formulas, thresholds, units, layout) stay identical to
    `gedungCv3`; only uid/title, default variable values and the `panel`
    variable's selected option are tailored to `panel_key`.
    """
    dash = copy.deepcopy(base)
    dash["id"] = None
    dash["version"] = 0
    dash["uid"] = panel_dashboard_uid(panel_key)
    dash["title"] = panel_dashboard_title(panel_key)
    suffix = panel_key.removeprefix("PANEL-").lower()
    tags = [t for t in (dash.get("tags") or []) if not str(t).startswith("panel-")]
    tags.append(f"panel-{suffix}")
    dash["tags"] = tags
    tlist = dash.setdefault("templating", {}).setdefault("list", [])
    by_name = {v.get("name"): v for v in tlist}
    ds = by_name.get("ds")
    if ds is not None:
        ds["current"] = {"selected": True, "text": DS_NAME, "value": DS_UID}
        ds["options"] = [{"selected": True, "text": DS_NAME, "value": DS_UID}]
    site = by_name.get("site")
    if site is None:
        site = textbox_var("site", site_default)
        tlist.insert(0, site)
    else:
        site["current"] = {"selected": False, "text": site_default, "value": site_default}
    panel = by_name.get("panel")
    if panel is None:
        raise ValueError("base dashboard is missing the `panel` variable; run base migration first")
    options = []
    for i in range(1, 12):
        key = f"PANEL-{i:02}"
        options.append({"selected": key == panel_key, "text": key, "value": key})
    panel["current"] = {"selected": True, "text": panel_key, "value": panel_key}
    panel["options"] = options
    panel["query"] = ", ".join(f"PANEL-{i:02} : PANEL-{i:02}" for i in range(1, 12))
    panel["description"] = (
        f"Dashboard khusus {panel_key} (default {panel_key}). "
        "Variabel kapasitas/tarif mengikuti link dari backend atau dapat diubah manual."
    )
    return dash


def create_panel_dashboards(
    args,
    base_dash: dict,
    base_queries: list[str],
    folder_uid: str,
    backup_dir: pathlib.Path,
) -> list[tuple[str, str, str, int]]:
    panels_dir = backup_dir / "panels"
    panels_dir.mkdir(parents=True, exist_ok=True)
    created: list[tuple[str, str, str, int]] = []
    for num in PANEL_NUMBERS:
        panel_key = f"PANEL-{num:02}"
        clone = build_panel_dashboard(base_dash, panel_key, args.site)
        clone_queries = [
            t.get("query")
            for p in clone.get("panels", [])
            for t in (p.get("targets") or [])
            if isinstance(t.get("query"), str)
        ]
        if clone_queries != base_queries:
            raise SystemExit(f"{panel_key}: cloned queries differ from base dashboard")
        payload = {
            "dashboard": clone,
            "overwrite": True,
            "message": f"per-panel dashboard {panel_key} (UI-managed, panel_data_v2)",
        }
        if folder_uid:
            payload["folderUid"] = folder_uid
        saved = api(args.url, args.user, args.password, "/api/dashboards/db", "POST", payload)
        uid = saved.get("uid") or clone["uid"]
        # Confirm the live dashboard resolves to the intended default panel.
        live = api(args.url, args.user, args.password, f"/api/dashboards/uid/{uid}")["dashboard"]
        live_panel = next((v for v in live.get("templating", {}).get("list", []) if v.get("name") == "panel"), None)
        if not live_panel or (live_panel.get("current") or {}).get("value") != panel_key:
            raise SystemExit(f"{panel_key}: live dashboard default panel mismatch for {uid}")
        export_dash = dict(clone)
        export_dash["id"] = None
        export_dash["version"] = 0
        (panels_dir / f"{uid.lower()}.json").write_text(
            json.dumps(export_dash, indent=1, ensure_ascii=False), encoding="utf-8"
        )
        created.append((panel_key, uid, saved.get("status"), saved.get("version")))
    return created


# Load/power readings are displayed 10x too high with the original formulas for
# the current data convention. These targeted replacements divide all load/power
# values by 10 while leaving voltage, current, PF, THD, energy, cost and status
# queries untouched. Keep this idempotent: already-correct queries are no-ops.
LOAD_QUERY_FIXES = {
    "Beban Aktif Total": [
        ("r._value / 10000.0", "r._value / 100000.0"),
    ],
    "Beban vs Kapasitas (%)": [
        (
            "r._value / (float(v: ${capacity_kva}) * 10.0) * 100.0",
            "r._value / (float(v: ${capacity_kva}) * 100.0) * 100.0",
        ),
    ],
    "Daya Total: kW / kVA / kVAr": [
        (
            "r.kW / 10.0, kVA: r.kVA / 10.0, kVAr: r.kVAr / 10.0",
            "r.kW / 100.0, kVA: r.kVA / 100.0, kVAr: r.kVAr / 100.0",
        ),
    ],
    "Daya Aktif per Fasa (kW)": [
        ("r._value / 10000.0", "r._value / 100000.0"),
    ],
    "Load vs Kapasitas (%)": [
        (
            "r._value / (float(v: ${capacity_kva}) * 100.0) * 1000.0",
            "r._value / (float(v: ${capacity_kva}) * 100.0) * 100.0",
        ),
    ],
    "Peak Demand per Jam (kW)": [
        ("r._value / 10000.0", "r._value / 100000.0"),
    ],
    "Peak Demand": [
        ("r._value / 10000.0", "r._value / 100000.0"),
    ],
    "Rata-rata Beban": [
        ("r._value / 10000.0", "r._value / 100000.0"),
    ],
    "Profil Beban Harian (rata-rata kW per jam, WIB)": [
        ("r._value / 10000.0", "r._value / 100000.0"),
    ],
}

# Target refIds in the daily summary table whose power values need the same 1/10
# correction (kW/kVA/kVAr columns are plain numbers there, not MW-scaled fields).
DAILY_LOAD_REFS = ("C", "D", "E", "H")


def apply_load_scaling(dashboard: dict) -> int:
    changed = 0
    for p in dashboard.get("panels", []):
        title = p.get("title") or ""
        fixes = LOAD_QUERY_FIXES.get(title)
        if fixes:
            for t in p.get("targets") or []:
                q = t.get("query")
                if not isinstance(q, str):
                    continue
                new_q = q
                for old, new in fixes:
                    new_q = new_q.replace(old, new)
                if new_q != q:
                    t["query"] = new_q
                    changed += 1
        if title == "Peak Demand":
            defaults = p.setdefault("fieldConfig", {}).setdefault("defaults", {})
            if defaults.get("unit") != "megwatt":
                defaults["unit"] = "megwatt"
                changed += 1
            if isinstance(p.get("description"), str):
                p["description"] = p["description"].replace("/ 10000", "/ 100000")
        if title == "Beban Aktif Total" and isinstance(p.get("description"), str):
            p["description"] = p["description"].replace(
                "power_active_total_w / 1000", "power_active_total_w / 100000 (MW)"
            )
        if title == "Ringkasan Harian - Laporan Mingguan":
            for t in p.get("targets") or []:
                q = t.get("query")
                if not isinstance(q, str):
                    continue
                new_q = q
                if t.get("refId") in DAILY_LOAD_REFS:
                    new_q = new_q.replace("r._value / 10000.0", "r._value / 100.0")
                elif t.get("refId") == "G":
                    new_q = new_q.replace(
                        "PeakkVA: r._value / 10000.0, LoadPct: r._value / 10000.0 / float(v: ${capacity_kva}) * 100.0",
                        "PeakkVA: r._value / 100.0, LoadPct: r._value / 100.0 / float(v: ${capacity_kva}) * 100.0",
                    )
                if new_q != q:
                    t["query"] = new_q
                    changed += 1
    return changed

def fleet_dashboard(site_default: str) -> dict:
    ds_ref = {"type": "influxdb", "uid": "${ds}"}
    table_query = f'''from(bucket: "${{bucket}}")
  |> range(start: -24h)
  |> filter(fn: (r) => r._measurement == "{MEASUREMENT_NEW}")
  |> filter(fn: (r) => r.site == "${{site}}")
  |> filter(fn: (r) => r._field == "voltage_l1_v" or r._field == "power_active_total_w" or r._field == "power_apparent_total_va" or r._field == "power_factor" or r._field == "frequency_hz")
  |> group(columns: ["panel", "_field"])
  |> last()
  |> group(columns: ["panel"])
  |> pivot(rowKey: ["panel"], columnKey: ["_field"], valueColumn: "_value")
  |> map(fn: (r) => ({{
      "Panel": r.panel,
      "Daya (kW)": (r.power_active_total_w + 0.0) / 100.0,
      "Beban (kVA)": (r.power_apparent_total_va + 0.0) / 100.0,
      "PF": r.power_factor,
      "Tegangan L1 (V)": r.voltage_l1_v,
      "Frekuensi (Hz)": r.frequency_hz,
    }}))
  |> keep(columns: ["Panel", "Daya (kW)", "Beban (kVA)", "PF", "Tegangan L1 (V)", "Frekuensi (Hz)"])'''
    power_query = f'''from(bucket: "${{bucket}}")
  |> range(start: v.timeRangeStart, stop: v.timeRangeStop)
  |> filter(fn: (r) => r._measurement == "{MEASUREMENT_NEW}")
  |> filter(fn: (r) => r.site == "${{site}}")
  |> filter(fn: (r) => r._field == "power_active_total_w")
  |> aggregateWindow(every: v.windowPeriod, fn: mean, createEmpty: false)
  |> map(fn: (r) => ({{r with _value: r._value / 100.0}}))
  |> rename(columns: {{_value: "kW"}})
  |> keep(columns: ["_time", "panel", "kW"])'''
    voltage_query = f'''from(bucket: "${{bucket}}")
  |> range(start: v.timeRangeStart, stop: v.timeRangeStop)
  |> filter(fn: (r) => r._measurement == "{MEASUREMENT_NEW}")
  |> filter(fn: (r) => r.site == "${{site}}")
  |> filter(fn: (r) => r._field == "voltage_l1_v")
  |> aggregateWindow(every: v.windowPeriod, fn: mean, createEmpty: false)
  |> rename(columns: {{_value: "L1 (V)"}})
  |> keep(columns: ["_time", "panel", "L1 (V)"])'''
    return {
        "uid": FLEET_UID,
        "title": "Gedung C Fleet Overview - 11 Panel",
        "tags": ["power", "gedung-c", "fleet", "influxdb", "flux"],
        "editable": True,
        "schemaVersion": 39,
        "version": 0,
        "refresh": "30s",
        "time": {"from": "now-6h", "to": "now"},
        "timezone": "browser",
        "annotations": {"list": []},
        "links": [{
            "title": "Buka dashboard per panel",
            "type": "link",
            "url": f"/d/{DASH_UID}/{DASH_SLUG}?orgId=1&from=now-2d&to=now&timezone=Asia%2FJakarta&var-ds=${{ds}}&var-bucket=${{bucket}}&var-site=${{site}}",
            "keepTime": True,
            "includeVars": True,
            "targetBlank": False,
        }],
        "templating": {"list": [
            {
                "name": "ds", "type": "datasource", "query": "influxdb",
                "current": {"selected": True, "text": DS_NAME, "value": DS_UID},
                "options": [{"selected": True, "text": DS_NAME, "value": DS_UID}],
                "datasource": None, "multi": False, "includeAll": False, "refresh": 1, "hide": 0,
            },
            textbox_var("bucket", "powermeter-bucket"),
            textbox_var("site", site_default),
        ]},
        "panels": [
            {"id": 1, "type": "row", "title": "Fleet Overview — 11 Panel (tag panel_data_v2)", "collapsed": False, "gridPos": {"x": 0, "y": 0, "w": 24, "h": 1}, "panels": []},
            {
                "id": 2, "type": "table", "title": "Ringkasan Panel (nilai terakhir, konversi kW sama dengan gedungCv3)",
                "datasource": ds_ref, "gridPos": {"x": 0, "y": 1, "w": 24, "h": 10},
                "targets": [{"datasource": ds_ref, "refId": "A", "query": table_query}],
                "transformations": [],
                "fieldConfig": {
                    "defaults": {"custom": {"align": "auto", "cellOptions": {"type": "auto"}, "footer": {"reducers": []}, "inspect": False}},
                    "overrides": [],
                },
                "options": {"cellHeight": "sm", "showHeader": True},
            },
            {
                "id": 3, "type": "timeseries", "title": "Daya Aktif per Panel (kW)",
                "datasource": ds_ref, "gridPos": {"x": 0, "y": 11, "w": 12, "h": 10},
                "targets": [{"datasource": ds_ref, "refId": "A", "query": power_query}],
                "fieldConfig": {
                    "defaults": {"unit": "kwatt", "decimals": 2, "custom": {"drawStyle": "line", "fillOpacity": 8, "lineWidth": 2, "showPoints": "never"}},
                    "overrides": [],
                },
                "options": {"legend": {"calcs": ["lastNotNull"], "displayMode": "table", "placement": "bottom", "showLegend": True}, "tooltip": {"mode": "multi", "sort": "desc"}},
            },
            {
                "id": 4, "type": "timeseries", "title": "Tegangan L1 per Panel (V)",
                "datasource": ds_ref, "gridPos": {"x": 12, "y": 11, "w": 12, "h": 10},
                "targets": [{"datasource": ds_ref, "refId": "A", "query": voltage_query}],
                "fieldConfig": {
                    "defaults": {"unit": "volt", "decimals": 1, "custom": {"drawStyle": "line", "fillOpacity": 0, "lineWidth": 1}},
                    "overrides": [],
                },
                "options": {"legend": {"calcs": ["lastNotNull"], "displayMode": "table", "placement": "bottom", "showLegend": True}, "tooltip": {"mode": "multi", "sort": "desc"}},
            },
        ],
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", default="http://127.0.0.1:3000")
    ap.add_argument("--user", default="admin")
    ap.add_argument("--password", default="admin-dev-password")
    ap.add_argument("--site", default="site-1", help="default value of the `site` dashboard variable")
    ap.add_argument("--backup-dir", default=str(DEFAULT_BACKUP))
    ap.add_argument("--fleet", action="store_true", help="also create/update Gedung C fleet overview dashboard")
    ap.add_argument("--per-panel", action="store_true", help="create/update dedicated dashboards for PANEL-02..PANEL-11")
    ap.add_argument("--skip-update", action="store_true", help="only backup/check; do not PUT")
    ap.add_argument("--restore-backup", action="store_true", help="re-import the backed-up UI dashboard before updating (e.g. after Grafana volume reset)")
    args = ap.parse_args()

    backup_dir = pathlib.Path(args.backup_dir)
    backup_dir.mkdir(parents=True, exist_ok=True)
    backup_path = backup_dir / "gedungcv3-backup-before-multipanel.json"
    if args.restore_backup:
        if not backup_path.exists():
            raise SystemExit(f"backup not found: {backup_path}")
        restored = json.loads(backup_path.read_text(encoding="utf-8"))
        restored["id"] = None
        restored["version"] = 0
        res = api(args.url, args.user, args.password, "/api/dashboards/db", "POST", {
            "dashboard": restored, "overwrite": True,
            "message": "restore UI-managed gedungCv3 backup before multi-panel update",
        })
        print(f"backup restored: uid={res.get('uid')} version={res.get('version')}")
    got = api(args.url, args.user, args.password, f"/api/dashboards/uid/{DASH_UID}")
    meta = got.get("meta", {})
    dash = got["dashboard"]
    folder_uid = meta.get("folderUid") or ""

    if not backup_path.exists():
        backup = dict(dash)
        backup["id"] = None
        backup["version"] = 0
        backup_path.write_text(json.dumps(backup, indent=1, ensure_ascii=False), encoding="utf-8")
        print(f"backup saved: {backup_path}")
    else:
        print(f"backup already exists (kept): {backup_path}")

    total, changed = transform_dashboard(dash, args.site)
    load_changed = apply_load_scaling(dash)
    legacy_needle = f'_measurement == "{MEASUREMENT_OLD}"'
    all_v2 = all(
        legacy_needle not in (t.get("query") or "")
        for p in dash.get("panels", []) for t in (p.get("targets") or []) if isinstance(t.get("query"), str)
    )
    all_filtered = all(
        'r.panel == "${panel}"' in (t.get("query") or "") and 'r.site == "${site}"' in (t.get("query") or "")
        for p in dash.get("panels", []) for t in (p.get("targets") or []) if isinstance(t.get("query"), str)
    )
    vars_now = [v.get("name") for v in dash.get("templating", {}).get("list", [])]
    print(f"dashboard={dash.get('title')!r} uid={dash.get('uid')} queries={total} changed={changed} load_fixes_applied={load_changed}")
    print(f"variables={vars_now} all_panel_data_v2={all_v2} all_filtered={all_filtered}")
    if not (all_v2 and all_filtered):
        print("ERROR: dashboard still has unfiltered or legacy queries", file=sys.stderr)
        return 1
    if args.skip_update:
        return 0

    payload = {"dashboard": dash, "overwrite": True, "message": "multi-panel: 11 panels, tagged panel_data_v2, site+panel filters"}
    if folder_uid:
        payload["folderUid"] = folder_uid
    saved = api(args.url, args.user, args.password, "/api/dashboards/db", "POST", payload)
    print(f"dashboard updated: {saved.get('status')} version={saved.get('version')} uid={saved.get('uid')}")
    export_path = backup_dir / "gedungcv3-multipanel.json"
    export_dash = dict(dash)
    export_dash["id"] = None
    export_dash["version"] = 0
    export_path.write_text(json.dumps(export_dash, indent=1, ensure_ascii=False), encoding="utf-8")
    print(f"export saved: {export_path}")

    if args.fleet:
        fleet = fleet_dashboard(args.site)
        saved_fleet = api(args.url, args.user, args.password, "/api/dashboards/db", "POST", {
            "dashboard": fleet, "overwrite": True, "folderUid": folder_uid,
            "message": "fleet overview for 11 panels (UI-managed)",
        })
        print(f"fleet dashboard saved: {saved_fleet.get('status')} version={saved_fleet.get('version')} uid={saved_fleet.get('uid')}")
        (backup_dir / "gedungcv3-fleet.json").write_text(json.dumps(fleet, indent=1, ensure_ascii=False), encoding="utf-8")

    if args.per_panel:
        base_queries = [
            t.get("query")
            for p in dash.get("panels", [])
            for t in (p.get("targets") or [])
            if isinstance(t.get("query"), str)
        ]
        created = create_panel_dashboards(args, dash, base_queries, folder_uid, backup_dir)
        for panel_key, uid, status, version in created:
            print(f"panel dashboard saved: {panel_key} uid={uid} status={status} version={version}")
        print(f"per-panel dashboards saved: {len(created)} (PANEL-02..PANEL-11)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
