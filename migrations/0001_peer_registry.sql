-- Run as the schema owner in the dedicated hbbs database before hbbs starts.
BEGIN;
DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_catalog.pg_extension WHERE extname = 'timescaledb') THEN
        RAISE EXCEPTION 'Install the TimescaleDB extension in the hbbs database first';
    END IF;
END
$$;
CREATE SCHEMA IF NOT EXISTS rustdesk_registry;
CREATE TABLE IF NOT EXISTS rustdesk_registry.peer (
    guid bytea PRIMARY KEY,
    id text COLLATE "C" NOT NULL UNIQUE,
    uuid bytea NOT NULL,
    pk bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT CURRENT_TIMESTAMP,
    user_id bytea,
    status bigint,
    note text,
    info text NOT NULL
);
CREATE INDEX IF NOT EXISTS peer_user_idx ON rustdesk_registry.peer(user_id);
CREATE INDEX IF NOT EXISTS peer_created_at_idx ON rustdesk_registry.peer(created_at);
CREATE INDEX IF NOT EXISTS peer_status_idx ON rustdesk_registry.peer(status);
COMMIT;
