-- Run offline as the owner of the dedicated, single-writer hbbs registry.
BEGIN;
DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_catalog.pg_extension WHERE extname = 'timescaledb')
       OR pg_catalog.to_regclass('rustdesk_registry.peer') IS NULL THEN
        RAISE EXCEPTION 'Provision the dedicated TimescaleDB peer registry first';
    END IF;
END
$$;
CREATE TABLE IF NOT EXISTS rustdesk_registry.manual_relay_settings (
    singleton boolean PRIMARY KEY CHECK (singleton),
    boot_fingerprint bytea NOT NULL CHECK (octet_length(boot_fingerprint) = 32),
    servers text[] NOT NULL,
    current_for_boot boolean NOT NULL DEFAULT TRUE
);
COMMIT;
