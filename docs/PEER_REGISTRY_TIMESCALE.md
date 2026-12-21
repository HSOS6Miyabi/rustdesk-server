# hbbs peer registry cutover

This changes the signaling database only. The RustDesk API has a separate
database, schema, configuration and migration. hbbr does not use this schema.
Each hbbs registry must still have one active signaling writer: the in-process
route/cache and its per-peer registration locks are not a distributed cache.
A shared PostgreSQL endpoint is not authorization to scale hbbs writers.

The registry is an ordinary Postgres table in a TimescaleDB-enabled database.
Global GUID and exact device ID uniqueness must not depend on a timestamp;
a time-partitioned hypertable would require the partition key in both unique
constraints. Protocol IDs can be up to 253 bytes. Existing SQLite VARCHAR
limits were not enforced, so import uses TEXT without truncation or normalization.
No new index was needed: cold lookup uses the unique ID index and updates use
the GUID primary key. The three legacy metadata indexes remain for continuity
and can be reassessed only against measured operator/consumer workloads.

1. Provision a dedicated hbbs database with TimescaleDB, distinct from the API
   database. As the dedicated database owner, install the extension and run
   `psql -X -w -v ON_ERROR_STOP=1 -f migrations/0001_peer_registry.sql` against it.
   For versions with durable manual relay configuration, also apply
   `migrations/0002_manual_relay_settings.sql` offline as the same schema owner.
   Grant the same existing runtime role SELECT/INSERT/UPDATE only on that new
   dedicated instance's table; do not expand schema ownership or unrelated grants.
   For non-managed durable force-relay settings, also apply
   `migrations/0003_force_relay_settings.sql` offline as that same owner,
   and grant the existing runtime role SELECT/INSERT/UPDATE only on its table.
   Grant the hbbs runtime login schema USAGE and table SELECT/INSERT/UPDATE only;
   it needs neither schema ownership nor UPDATE of other databases.
2. Freeze writes by stopping the old hbbs before taking the final SQLite
   read-only snapshot. Use the actual existing db_v2.sqlite3 and its associated
   WAL if present, not a copy of only the main file while writers are active.
   Leave the old SQLite source and the existing hbbs signing key untouched.
3. Set the libpq destination through a protected PGSERVICE/pgpass or equivalent;
   TCP must verify certificate and hostname (PGSSLMODE=verify-full plus trusted
   root). Run `python3 tools/migrate_peer_sqlite.py /path/to/db_v2.sqlite3`.
   The importer streams one consistent snapshot, serializes imports against
   destination writes, validates field types, and inserts only into an empty
   registry. It compares all nine fields both directions in the same transaction.
   An exact rerun is accepted; a partial, changed or unrelated destination is
   rejected without overwrite. Date values without offsets are interpreted as
   UTC, the SQLite default. Nonrepresentable values are rejected, not truncated.
4. Configure the new hbbs with the mandatory PostgreSQL DB_URL via a protected
   service configuration, and a trusted CA via its PostgreSQL connection opts.
   Do not pass passwords as command-line arguments. TCP always uses VerifyFull
   regardless of a weaker sslmode supplied in the URL. The runtime rejects
   SQLite paths and missing TimescaleDB. Keep MAX_DATABASE_CONNECTIONS=1 initially
   and only tune measured queue wait; each replica's connections must count
   towards the DB budget. For a same-host Unix socket only, set
   `DB_UNIX_SOCKET_DIR=/run/postgresql` (or the verified local directory) and
   `DB_UNIX_SOCKET_UID` to the PostgreSQL socket file owner UID. Use
   `localhost` as the `DB_URL` hostname and preserve the actual port, database,
   and runtime credentials. Bind the socket directory read-only into a
   container. The path must be controlled by root or that PostgreSQL UID,
   with no world-writable parents; any group-writable directory must be
   root-group-owned and sticky. Never use an untrusted group or shared tmp
   directory. The driver dials only this Unix socket in that mode. If it is
   missing or mismatched, startup fails, with no TCP fallback.
5. Before wider rollout, confirm imported existing-ID auth and key behavior,
   start/restart, cold lookup, new registration, failed writes, IPv4/IPv6 and
   mixed transport registration; verify the API policy separately. Keep the
   old SQLite file read-only for provenance, not as a live fallback. Starting
   an old writer after the PG writer has accepted new changes would split state.

This patch's Rust integration tests take RUSTDESK_TEST_PG only in an explicitly
provisioned disposable database. Production rollout also needs existing
native/Compose registration harnesses updated to supply TimescaleDB and
verified test TLS, Cargo.lock refreshed, and the artifact builds and full tests
run. API-side test databases are independent and must not be implicitly changed
by this signaling patch.


## Packaged startup

For the combined Compose image, supply `DB_URL` for hbbs and the separate
`RUSTDESK_API_POSTGRESQL_HOST`, `RUSTDESK_API_POSTGRESQL_USER`,
`RUSTDESK_API_POSTGRESQL_PASSWORD` (and, if needed, port/database name) for API.
Both target databases must enable TimescaleDB. API and hbbs should keep separate
least-privilege roles. Neither image provisions PostgreSQL or accepts SQLite as
an online engine. For remote connections, use TLS with server identity
verification and the necessary trusted CA in the container. A Unix socket is
explicit opt-in: preserve the existing trusted socket ownership policy and
mount its directory separately.

For separately installed hbbs, set `DB_URL` in a root-protected environment
file at `/etc/rustdesk-server/hbbs.env` and restart only hbbs. The relay does not
use the database. Do not send credentials in support logs or the deployment docs.

## Durable manual relay configuration

For a dedicated single-writer hbbs registry in non-managed mode, an existing
administrator's accepted manual relay list is saved to ordinary PostgreSQL before
it is published to the signal loop. It uses the existing list validation and
administrator boundary, not a new endpoint. The same saved list is idempotent
(no extra database call); validation failure or unconfirmed database save is
reported without publishing a new runtime list in this process. If a database
commit response is lost, the durable value is uncertain; do not assume rollback.
The last confirmed saved value is no longer trusted for duplicate suppression;
any next explicit normal administrator save must re-confirm the requested value,
even if it equals that earlier value. Successful confirmation restores the
no-query duplicate path. A cancelled write is treated as uncertain as well.
A confirmed save followed by failure to enqueue is reported separately as
saved but application unconfirmed. The now-durable list may take effect on the
next normal startup; enqueue success is not a claim of synchronous application.
At startup the override is considered only for the same
fingerprint of the explicit startup relay configuration. A changed startup
configuration wins and retires the old override; returning to the prior
configuration does not unexpectedly resurrect it. If a saved list no longer
passes the existing validation on restart, the explicit startup configuration
is used instead. Managed relay feed, health, configured fallback, access and
login policy are unchanged; managed mode never reads or writes this table.
The normal startup migration above is required for non-managed mode.
