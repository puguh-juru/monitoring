-- Multi-panel support: per-panel identity/capacity/tariff + report panel filter.
-- panel_data_v2 tags (site, gateway, panel) live in InfluxDB; the backend
-- backfills/dual-writes them while keeping the legacy panel_data measurement.

ALTER TABLE nodes ADD COLUMN IF NOT EXISTS panel_id INTEGER;
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS capacity_kva DOUBLE PRECISION;
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS tariff DOUBLE PRECISION;

ALTER TABLE reports ADD COLUMN IF NOT EXISTS panel_key TEXT;

-- Backfill metadata for panel nodes that existed before this migration.
UPDATE nodes
SET panel_id = COALESCE(
        panel_id,
        CASE WHEN node_id ~ '[0-9]+$' THEN substring(node_id FROM '([0-9]+)$')::int ELSE 1 END
    ),
    capacity_kva = COALESCE(capacity_kva, 33),
    tariff = COALESCE(tariff, 1444.7)
WHERE kind = 'node-panel';

-- Panel tag values must be unique among active panels in a bucket so the
-- dashboard's `panel` variable selects exactly one meter. panel_id is unique
-- per gateway pair (the payload field is 16-bit).
CREATE UNIQUE INDEX IF NOT EXISTS nodes_active_panel_node_id_unique
    ON nodes (lower(node_id))
    WHERE kind = 'node-panel' AND archived_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS nodes_pair_panel_id_unique
    ON nodes (pair_id, panel_id)
    WHERE kind = 'node-panel' AND panel_id IS NOT NULL AND archived_at IS NULL;
