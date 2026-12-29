#!/usr/bin/env python3
"""Convert the original Grafana 13 schema-v2 dashboard export into a legacy
JSON dashboard file that Grafana file provisioning (and older Grafana) accepts.

Usage:
  python3 convert_v2_to_legacy.py source-v2-dashboard.json monitoring-panel-alert.json
"""
import json
import sys

DATASOURCE_UID = "afyl7prff3mkgb"
BUCKET = "powermeter-bucket"


def clean_options(options):
    # Drop v13-only visual options that legacy schema does not use.
    if not isinstance(options, dict):
        return {}
    drop = {"effects", "endpointMarker", "sizing", "percentChangeColorMode", "wideLayout"}
    return {k: v for k, v in options.items() if k not in drop}


def convert(src):
    layout = src.get("layout", {}).get("spec", {}).get("items", [])
    elements = src.get("elements", {})
    panels = []
    next_id = 1
    for item in layout:
        spec = item.get("spec", {})
        name = spec.get("element", {}).get("name")
        el = elements.get(name, {})
        if el.get("kind") != "Panel":
            continue
        ps = el.get("spec", {})
        title = (ps.get("title") or "").strip()
        if not title or title == "New panel":
            continue
        queries_in = ps.get("data", {}).get("spec", {}).get("queries", [])
        targets = []
        for i, q in enumerate(queries_in):
            qspec = q.get("spec", {})
            if qspec.get("hidden"):
                continue
            ds = qspec.get("query", {}).get("spec", {})
            flux = ds.get("query")
            if not isinstance(flux, str):
                continue
            flux = flux.replace('from(bucket: "TEST")', f'from(bucket: "{BUCKET}")')
            targets.append({
                "datasource": {"type": "influxdb", "uid": DATASOURCE_UID},
                "query": flux,
                "refId": qspec.get("refId") or chr(ord("A") + i),
            })
        if not targets:
            continue
        vc = ps.get("vizConfig", {})
        group = vc.get("group", "stat")
        vspec = vc.get("spec", {})
        ptype = {
            "timeseries": "timeseries",
            "stat": "stat",
            "gauge": "gauge",
            "table": "table",
            "text": "text",
        }.get(group, "stat")
        fc = vspec.get("fieldConfig", {}) or {}
        defaults = fc.get("defaults", {}) or {}
        # Keep legacy override matcher names exactly as exported (`_value <field>`
        # matches the field naming the Influx/Flux datasource returns for these
        # queries). Stripping the prefix loses the human-friendly display names.
        overrides = fc.get("overrides", []) or []
        panel_id = ps.get("id") or next_id
        next_id = max(next_id, panel_id + 1)
        panels.append({
            "id": panel_id,
            "type": ptype,
            "title": title,
            "description": ps.get("description", "") or "",
            "datasource": {"type": "influxdb", "uid": DATASOURCE_UID},
            "gridPos": {
                "x": spec.get("x", 0),
                "y": spec.get("y", 0),
                "w": spec.get("width", 12),
                "h": spec.get("height", 8),
            },
            "fieldConfig": {"defaults": defaults, "overrides": overrides},
            "options": clean_options(vspec.get("options", {})),
            "targets": targets,
            "transformations": ps.get("data", {}).get("spec", {}).get("transformations", []) or [],
        })
    ts = src.get("timeSettings", {}) or {}
    return {
        "annotations": {"list": []},
        "editable": True,
        "fiscalYearStartMonth": 0,
        "graphTooltip": 0,
        "id": None,
        "links": [],
        "panels": panels,
        "refresh": ts.get("autoRefresh", "") or "",
        "schemaVersion": 39,
        "tags": ["power-monitoring", "juru"],
        "templating": {"list": []},
        "time": {"from": ts.get("from", "now-6h"), "to": ts.get("to", "now")},
        "timepicker": {},
        "timezone": "browser",
        "title": "Monitoring Panel & Alert Gedung A & B",
        "uid": "power-monitoring-panel-3phase",
        "version": 1,
    }


if __name__ == "__main__":
    if len(sys.argv) != 3:
        print(__doc__)
        sys.exit(2)
    data = convert(json.load(open(sys.argv[1], encoding="utf-8")))
    with open(sys.argv[2], "w", encoding="utf-8") as f:
        json.dump(data, f, indent=1)
    print(f"wrote {sys.argv[2]}: {len(data['panels'])} panels")
