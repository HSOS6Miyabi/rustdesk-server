use hbb_common::ResultType;
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
    ConnectOptions, PgPool,
};
use std::{str::FromStr, time::Duration};

#[derive(Clone)]
pub struct Database {
    pool: PgPool,
}

#[derive(Default, sqlx::FromRow)]
pub struct Peer {
    pub guid: Vec<u8>,
    pub id: String,
    pub uuid: Vec<u8>,
    pub pk: Vec<u8>,
    pub user: Option<Vec<u8>>,
    pub info: String,
    pub status: Option<i64>,
}

fn peer_registry_connection_options(
    url: &str,
    socket_dir: &str,
    socket_uid: &str,
) -> ResultType<PgConnectOptions> {
    let options = PgConnectOptions::from_str(url)
        .map_err(|_| hbb_common::anyhow::anyhow!("invalid DB_URL"))?;
    if socket_dir.is_empty() && socket_uid.is_empty() {
        return Ok(options.ssl_mode(PgSslMode::VerifyFull));
    }
    if options.get_host() != "localhost" || options.get_socket().is_some() {
        hbb_common::bail!("the peer registry Unix socket requires a localhost-only DB_URL");
    }
    let uid = socket_uid
        .parse::<u32>()
        .ok()
        .filter(|uid| *uid > 0)
        .ok_or_else(|| hbb_common::anyhow::anyhow!("configure the non-root DB_UNIX_SOCKET_UID"))?;
    verify_peer_registry_socket(socket_dir, options.get_port(), uid)?;
    // SQLx dials the explicit UDS path only; it does not fall back to TCP.
    // TCP configurations never reach this branch and always use VerifyFull.
    Ok(options.socket(socket_dir).ssl_mode(PgSslMode::Disable))
}

#[cfg(unix)]
fn trusted_socket_directory(owner: u32, group: u32, mode: u32, pg_uid: u32) -> bool {
    // The PostgreSQL root-group sticky convention protects the socket from
    // other group writers; group 0 is part of this host's root trust boundary.
    (owner == 0 || owner == pg_uid)
        && mode & 0o002 == 0
        && (mode & 0o020 == 0 || (group == 0 && mode & 0o1000 != 0))
}

#[cfg(unix)]
fn verify_peer_registry_socket(dir: &str, port: u16, uid: u32) -> ResultType<()> {
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, MetadataExt},
        path::Path,
    };

    let path = Path::new(dir);
    if !path.is_absolute()
        || path == Path::new("/")
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        hbb_common::bail!("configure an absolute DB_UNIX_SOCKET_DIR");
    }
    for parent in path.ancestors() {
        let metadata = fs::symlink_metadata(parent)
            .map_err(|_| hbb_common::anyhow::anyhow!("peer registry socket directory unavailable"))?;
        if !metadata.is_dir()
            || !trusted_socket_directory(metadata.uid(), metadata.gid(), metadata.mode(), uid)
        {
            hbb_common::bail!("peer registry socket has an untrusted directory");
        }
    }
    let socket = fs::symlink_metadata(path.join(format!(".s.PGSQL.{port}")))
        .map_err(|_| hbb_common::anyhow::anyhow!("peer registry Unix socket unavailable"))?;
    if !socket.file_type().is_socket() || socket.uid() != uid {
        hbb_common::bail!("peer registry socket does not match its configured owner");
    }
    Ok(())
}

#[cfg(not(unix))]
fn verify_peer_registry_socket(_dir: &str, _port: u16, _uid: u32) -> ResultType<()> {
    hbb_common::bail!("peer registry Unix sockets require a Unix host")
}

impl Database {
    pub async fn new(url: &str) -> ResultType<Database> {
        if !url.starts_with("postgresql://") && !url.starts_with("postgres://") {
            hbb_common::bail!("DB_URL must be a PostgreSQL URL; migrate legacy SQLite offline");
        }
        let n = crate::common::get_arg_or("MAX_DATABASE_CONNECTIONS", "1".to_owned())
            .parse::<u32>()
            .map_err(|_| hbb_common::anyhow::anyhow!("MAX_DATABASE_CONNECTIONS must be a positive integer"))?;
        if n == 0 {
            hbb_common::bail!("MAX_DATABASE_CONNECTIONS must be positive");
        }
        let options = peer_registry_connection_options(
            url,
            &crate::common::get_arg_or("DB_UNIX_SOCKET_DIR", String::new()),
            &crate::common::get_arg_or("DB_UNIX_SOCKET_UID", String::new()),
        )?
            .application_name("rustdesk-hbbs")
            .disable_statement_logging();
        let pool = PgPoolOptions::new()
            .max_connections(n)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await
            .map_err(|_| hbb_common::anyhow::anyhow!("could not connect to the peer registry"))?;
        let timescale = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_extension WHERE extname = 'timescaledb')",
        )
        .fetch_one(&pool)
        .await
        .map_err(|_| hbb_common::anyhow::anyhow!("could not check the peer registry engine"))?;
        if !timescale {
            hbb_common::bail!("TimescaleDB must be installed in the peer registry database");
        }
        // Validate the selected table exists and the role can read it; provisioning is offline.
        sqlx::query("SELECT guid, id, uuid, pk, user_id, status, note, info, created_at FROM rustdesk_registry.peer LIMIT 0")
            .execute(&pool)
            .await
            .map_err(|_| hbb_common::anyhow::anyhow!("peer registry schema is missing or unreadable"))?;
        Ok(Database { pool })
    }

    /// Compare the exact boot configuration fingerprint. A changed explicit
    /// startup configuration invalidates a stale override once, so it cannot
    /// unexpectedly reappear if the operator later returns to that configuration.
    pub(crate) async fn load_manual_relay_settings(
        &self,
        fingerprint: &[u8; 32],
    ) -> ResultType<Option<Vec<String>>> {
        Ok(sqlx::query_scalar::<_, Vec<String>>(
            "WITH stale AS (UPDATE rustdesk_registry.manual_relay_settings SET current_for_boot=FALSE \
             WHERE singleton AND current_for_boot AND boot_fingerprint <> $1) \
             SELECT servers FROM rustdesk_registry.manual_relay_settings \
             WHERE singleton AND current_for_boot AND boot_fingerprint = $1",
        )
        .bind(fingerprint.as_slice())
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| hbb_common::anyhow::anyhow!("manual relay configuration is unreadable"))?)
    }

    pub(crate) async fn save_manual_relay_settings(
        &self,
        fingerprint: &[u8; 32],
        servers: &[String],
    ) -> ResultType<()> {
        sqlx::query(
            "INSERT INTO rustdesk_registry.manual_relay_settings(singleton,boot_fingerprint,servers,current_for_boot) \
             VALUES(TRUE,$1,$2,TRUE) ON CONFLICT(singleton) DO UPDATE SET \
             boot_fingerprint=EXCLUDED.boot_fingerprint,servers=EXCLUDED.servers,current_for_boot=TRUE \
             WHERE NOT rustdesk_registry.manual_relay_settings.current_for_boot OR \
             rustdesk_registry.manual_relay_settings.boot_fingerprint IS DISTINCT FROM EXCLUDED.boot_fingerprint OR \
             rustdesk_registry.manual_relay_settings.servers IS DISTINCT FROM EXCLUDED.servers",
        )
        .bind(fingerprint.as_slice())
        .bind(servers)
        .execute(&self.pool)
        .await
        .map_err(|_| hbb_common::anyhow::anyhow!("manual relay configuration was not confirmed saved"))?;
        Ok(())
    }

    pub(crate) async fn load_force_relay_settings(&self, boot_floor: bool) -> ResultType<Option<bool>> {
        sqlx::query_scalar::<_, bool>(
            "WITH stale AS (UPDATE rustdesk_registry.force_relay_settings SET current_for_boot=FALSE WHERE singleton AND current_for_boot AND boot_floor <> $1)
             SELECT enabled FROM rustdesk_registry.force_relay_settings WHERE singleton AND current_for_boot AND boot_floor=$1",
        )
        .bind(boot_floor)
        .fetch_optional(&self.pool).await
        .map_err(|_| hbb_common::anyhow::anyhow!("force relay configuration is unreadable"))
    }

    pub(crate) async fn save_force_relay_settings(&self, boot_floor: bool, enabled: bool) -> ResultType<()> {
        sqlx::query(
            "INSERT INTO rustdesk_registry.force_relay_settings(singleton,boot_floor,enabled,current_for_boot)
             VALUES(TRUE,$1,$2,TRUE) ON CONFLICT(singleton) DO UPDATE SET
             boot_floor=EXCLUDED.boot_floor,enabled=EXCLUDED.enabled,current_for_boot=TRUE
             WHERE NOT rustdesk_registry.force_relay_settings.current_for_boot OR rustdesk_registry.force_relay_settings.boot_floor IS DISTINCT FROM EXCLUDED.boot_floor
             OR rustdesk_registry.force_relay_settings.enabled IS DISTINCT FROM EXCLUDED.enabled",
        )
        .bind(boot_floor).bind(enabled)
        .execute(&self.pool).await
        .map_err(|_| hbb_common::anyhow::anyhow!("force relay configuration was not confirmed saved"))?;
        Ok(())
    }

    pub async fn get_peer(&self, id: &str) -> ResultType<Option<Peer>> {
        Ok(sqlx::query_as::<_, Peer>(
            "SELECT guid, id, uuid, pk, user_id AS \"user\", status, info FROM rustdesk_registry.peer WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| hbb_common::anyhow::anyhow!("could not read peer from registry"))?)
    }

    pub async fn insert_peer(
        &self,
        id: &str,
        uuid: &[u8],
        pk: &[u8],
        info: &str,
    ) -> ResultType<Vec<u8>> {
        let guid = uuid::Uuid::new_v4().as_bytes().to_vec();
        sqlx::query("INSERT INTO rustdesk_registry.peer(guid, id, uuid, pk, info) VALUES($1, $2, $3, $4, $5)")
            .bind(guid.as_slice())
            .bind(id)
            .bind(uuid)
            .bind(pk)
            .bind(info)
            .execute(&self.pool)
            .await
            .map_err(|_| hbb_common::anyhow::anyhow!("could not insert peer in registry"))?;
        Ok(guid)
    }

    pub async fn update_pk(
        &self,
        guid: &[u8],
        id: &str,
        pk: &[u8],
        info: &str,
    ) -> ResultType<()> {
        let updated = sqlx::query("UPDATE rustdesk_registry.peer SET id = $1, pk = $2, info = $3 WHERE guid = $4")
            .bind(id)
            .bind(pk)
            .bind(info)
            .bind(guid)
            .execute(&self.pool)
            .await
            .map_err(|_| hbb_common::anyhow::anyhow!("could not update peer in registry"))?;
        if updated.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound.into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hbb_common::tokio;

    #[cfg(unix)]
    #[test]
    fn local_socket_path_permissions_allow_only_root_or_postgres_owners() {
        for (owner, group, mode, allowed) in [
            (0, 0, 0o755, true),
            (70, 0, 0o1775, true),
            (70, 70, 0o750, true),
            (71, 0, 0o1755, false),
            (70, 70, 0o1775, false),
            (70, 0, 0o775, false),
            (70, 0, 0o1777, false),
        ] {
            assert_eq!(super::trusted_socket_directory(owner, group, mode, 70), allowed);
        }
    }

    #[test]
    fn tcp_registry_keeps_verify_full_and_rejects_socket_with_remote_host() {
        let url = "postgres://rustdesk@127.0.0.1:5432/registry?sslmode=disable";
        let opts = super::peer_registry_connection_options(url, "", "").unwrap();
        assert!(opts.get_socket().is_none());
        assert!(matches!(opts.get_ssl_mode(), super::PgSslMode::VerifyFull));
        assert!(super::peer_registry_connection_options(url, "/run/postgresql", "70").is_err());
        assert!(super::peer_registry_connection_options(
            "postgres://rustdesk@localhost/registry", "", "70"
        )
        .is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires a provisioned disposable Unix-only TimescaleDB"]
    async fn unix_socket_only_registry_checks_owner_and_opens_native_timescale() {
        use sqlx::ConnectOptions;
        let path = std::env::var("DB_UNIX_SOCKET_DIR").unwrap();
        let uid = std::env::var("DB_UNIX_SOCKET_UID").unwrap();
        assert!(path.starts_with("/run/rd-peer-registry."));
        let url = "postgres://rustdesk:test-only-password@localhost:55433/rustdesk_gate_unix";
        let options = super::peer_registry_connection_options(url, &path, &uid).unwrap();
        assert!(options
            .ssl_mode(super::PgSslMode::VerifyFull)
            .connect()
            .await
            .is_err());
        let wrong_uid = (uid.parse::<u32>().unwrap() + 1).to_string();
        assert!(super::peer_registry_connection_options(url, &path, &wrong_uid).is_err());
        let scratch = std::path::Path::new(&path).parent().unwrap();
        let alias = scratch.join("socket-alias");
        assert!(super::peer_registry_connection_options(url, alias.to_str().unwrap(), &uid).is_err());
        let alternate = "postgres://rustdesk@test.invalid:55433/rustdesk_gate_unix?host=localhost";
        assert!(super::peer_registry_connection_options(
            &format!("{alternate}&host=/run/not-the-configured-socket"), &path, &uid
        ).is_err());
        let regular_file = "postgres://rustdesk@localhost:55434/rustdesk_gate_unix";
        assert!(super::peer_registry_connection_options(regular_file, &path, &uid).is_err());
        let db = super::Database::new(url).await.unwrap();
        let socket: bool = sqlx::query_scalar("SELECT inet_client_addr() IS NULL")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert!(socket);
        let guid = db.insert_peer("socket-fixture", b"", b"", "{}").await.unwrap();
        let peer = db.get_peer("socket-fixture").await.unwrap().unwrap();
        assert_eq!(peer.guid, guid);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires the disposable Unix-only TimescaleDB registry fixture"]
    async fn force_relay_configuration_native_restart_and_failure() {
        use crate::force_relay::{ForceRelaySettings, UpdateError};
        use std::sync::atomic::{AtomicBool, Ordering};
        let path = std::env::var("DB_UNIX_SOCKET_DIR").unwrap();
        assert!(path.starts_with("/run/rd-peer-registry."));
        let url = "postgres://rustdesk:test-only-password@localhost:55433/rustdesk_gate_unix";
        let db = super::Database::new(url).await.unwrap();
        let observer = super::Database::new(url).await.unwrap();
        let current = AtomicBool::new(false);
        let cfg = ForceRelaySettings::load(&db, false, false).await.unwrap().unwrap();
        assert!(!cfg.initial().await);
        cfg.save_and_apply(&db, true, &current).await.unwrap();
        assert!(current.load(Ordering::SeqCst));
        assert!(ForceRelaySettings::load(&observer, false, false).await.unwrap().unwrap().initial().await);
        let xmin = sqlx::query_scalar::<_, String>("SELECT xmin::text FROM rustdesk_registry.force_relay_settings WHERE singleton")
            .fetch_one(&observer.pool).await.unwrap();
        db.pool.close().await;
        cfg.save_and_apply(&db, true, &current).await.unwrap();
        assert!(ForceRelaySettings::load(&db, true, true).await.unwrap().is_none());
        assert_eq!(xmin, sqlx::query_scalar::<_, String>("SELECT xmin::text FROM rustdesk_registry.force_relay_settings WHERE singleton")
            .fetch_one(&observer.pool).await.unwrap());
        assert_eq!(cfg.save_and_apply(&db, false, &current).await, Err(UpdateError::SaveUnconfirmed));
        assert!(current.load(Ordering::SeqCst));
        observer.save_force_relay_settings(false, false).await.unwrap();
        cfg.save_and_apply(&observer, true, &current).await.unwrap();
        assert!(ForceRelaySettings::load(&observer, false, false).await.unwrap().unwrap().initial().await);
        let (a, b) = tokio::join!(cfg.save_and_apply(&observer, false, &current), cfg.save_and_apply(&observer, true, &current));
        assert!(a.is_ok() && b.is_ok());
        assert_eq!(ForceRelaySettings::load(&observer, false, false).await.unwrap().unwrap().initial().await, current.load(Ordering::SeqCst));
        cfg.save_and_apply(&observer, false, &current).await.unwrap();
        assert!(!ForceRelaySettings::load(&observer, false, false).await.unwrap().unwrap().initial().await);
        let floor = ForceRelaySettings::load(&observer, false, true).await.unwrap().unwrap();
        current.store(floor.initial().await, Ordering::SeqCst);
        assert!(current.load(Ordering::SeqCst));
        assert_eq!(floor.save_and_apply(&db, false, &current).await, Err(UpdateError::StartupFloor));
        assert!(current.load(Ordering::SeqCst));
        floor.save_and_apply(&observer, true, &current).await.unwrap();
        assert!(ForceRelaySettings::load(&observer, false, true).await.unwrap().unwrap().initial().await);
        assert!(!ForceRelaySettings::load(&observer, false, false).await.unwrap().unwrap().initial().await);
        assert!(ForceRelaySettings::load(&observer, false, true).await.unwrap().unwrap().initial().await);
        println!("synthetic configuration floor, restart, managed/no-SQL, serialized updates and uncertain-save reconfirmation passed");
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires the disposable Unix-only TimescaleDB registry fixture"]
    async fn manual_relay_configuration_native_restart_and_failure() {
        use crate::manual_relay::{ManualRelaySettings, ManualRelayUpdateError};
        let path = std::env::var("DB_UNIX_SOCKET_DIR").unwrap();
        assert!(path.starts_with("/run/rd-peer-registry."));
        let url = "postgres://rustdesk:test-only-password@localhost:55433/rustdesk_gate_unix";
        let db = super::Database::new(url).await.unwrap();
        let observer = super::Database::new(url).await.unwrap();
        let on_socket: bool = sqlx::query_scalar("SELECT inet_client_addr() IS NULL")
            .fetch_one(&observer.pool)
            .await
            .unwrap();
        assert!(on_socket);
        let manual = ManualRelaySettings::load(&db, false, "fixture-boot-a")
            .await
            .unwrap()
            .unwrap();
        assert!(manual.saved().await.is_none());
        // These are inert values already accepted by the synthetic state adapter;
        // no DNS resolution, relay sockets, client operations or real addresses.
        let initial = vec!["synthetic-list-a".to_owned(), "synthetic-list-b".to_owned()];
        let mut applied = Vec::new();
        let wal0: String = sqlx::query_scalar("SELECT pg_current_wal_insert_lsn()::text")
            .fetch_one(&observer.pool)
            .await
            .unwrap();
        manual
            .save_and_publish(&db, std::future::ready(Ok(initial.clone())), |list| {
                applied.push(list);
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(applied.last(), Some(&initial));
        let row_xmin: String = sqlx::query_scalar(
            "SELECT xmin::text FROM rustdesk_registry.manual_relay_settings WHERE singleton",
        )
        .fetch_one(&observer.pool)
        .await
        .unwrap();
        let wal1: String = sqlx::query_scalar("SELECT pg_current_wal_insert_lsn()::text")
            .fetch_one(&observer.pool)
            .await
            .unwrap();
        let saved_written: i64 =
            sqlx::query_scalar("SELECT pg_wal_lsn_diff($1::pg_lsn,$2::pg_lsn)::bigint")
                .bind(&wal1)
                .bind(&wal0)
                .fetch_one(&observer.pool)
                .await
                .unwrap();
        assert!(saved_written > 0);
        // A closed real DB pool proves repeated accepted selection never queries
        // or writes; a different requested list must fail before publish.
        db.pool.close().await;
        manual
            .save_and_publish(&db, std::future::ready(Ok(initial.clone())), |list| {
                applied.push(list);
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(applied.len(), 2);
        assert_eq!(
            manual.save_and_publish(
                &db,
                std::future::ready(Err(hbb_common::anyhow::anyhow!("synthetic validation failure"))),
                |_| { panic!("invalid configuration was published") }
            ).await,
            Err(ManualRelayUpdateError::ValidationFailed)
        );
        assert_eq!(
            manual.save_and_publish(
                &db,
                std::future::ready(Ok(vec!["synthetic-different".into()])),
                |_| { panic!("failed configuration was published") }
            ).await,
            Err(ManualRelayUpdateError::SaveUnconfirmed)
        );
        assert_eq!(manual.saved().await, Some(initial.clone()));
        // A failed/uncertain save must invalidate the skip cache. Even the
        // formerly confirmed list must attempt a save and fail on this closed pool.
        assert_eq!(
            manual.save_and_publish(
                &db,
                std::future::ready(Ok(initial.clone())),
                |_| panic!("unconfirmed old list was published"),
            ).await,
            Err(ManualRelayUpdateError::SaveUnconfirmed)
        );
        assert_eq!(applied.len(), 2);
        assert!(ManualRelaySettings::load(&db, true, "fixture-boot-b")
            .await
            .unwrap()
            .is_none());
        let after_xmin: String = sqlx::query_scalar(
            "SELECT xmin::text FROM rustdesk_registry.manual_relay_settings WHERE singleton",
        )
        .fetch_one(&observer.pool)
        .await
        .unwrap();
        assert_eq!(row_xmin, after_xmin);
        let wal2: String = sqlx::query_scalar("SELECT pg_current_wal_insert_lsn()::text")
            .fetch_one(&observer.pool)
            .await
            .unwrap();
        let duplicate_wal: i64 =
            sqlx::query_scalar("SELECT pg_wal_lsn_diff($1::pg_lsn,$2::pg_lsn)::bigint")
                .bind(&wal2)
                .bind(&wal1)
                .fetch_one(&observer.pool)
                .await
                .unwrap();
        println!("synthetic manual configuration first-write WAL bytes={saved_written}; duplicate/failure/managed cluster WAL bytes={duplicate_wal}; duplicate and managed prove no DB call on closed pool");
        let reopened = super::Database::new(url).await.unwrap();
        let same = ManualRelaySettings::load(&reopened, false, "fixture-boot-a")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(same.saved().await, Some(initial.clone()));
        let same_xmin: String = sqlx::query_scalar(
            "SELECT xmin::text FROM rustdesk_registry.manual_relay_settings WHERE singleton",
        )
        .fetch_one(&observer.pool)
        .await
        .unwrap();
        assert_eq!(row_xmin, same_xmin);
        // A confirmed database commit followed by a closed application queue does
        // not update the running selection, but is durable for the next startup.
        let committed = vec!["synthetic-committed-list".to_owned()];
        let error = same.save_and_publish(
            &reopened,
            std::future::ready(Ok(committed.clone())),
            |_| Err(hbb_common::anyhow::anyhow!("synthetic queue closed")),
        ).await.unwrap_err();
        assert_eq!(error, ManualRelayUpdateError::SavedApplicationUnconfirmed);
        assert_eq!(error.message(), "Manual relay configuration saved; application was not confirmed\n");
        assert_eq!(applied.len(), 2);
        assert_eq!(applied.last(), Some(&initial));
        assert_eq!(same.saved().await, Some(committed.clone()));
        let next_start = super::Database::new(url).await.unwrap();
        assert_eq!(ManualRelaySettings::load(&next_start, false, "fixture-boot-a").await.unwrap().unwrap().saved().await, Some(committed));
        println!("synthetic committed value with failed application is distinctly reported and restored at next startup");
        // Model the database side of a lost commit response using the real
        // independently confirmed fixture write above: the original adapter still
        // remembers the earlier list, but its durable cache is now untrusted.
        // An explicit same-as-last-confirmed retry must re-confirm that list.
        manual.save_and_publish(&next_start, std::future::ready(Ok(initial.clone())), |list| {
            applied.push(list);
            Ok(())
        }).await.unwrap();
        assert_eq!(applied.last(), Some(&initial));
        let reconfirmed = ManualRelaySettings::load(&reopened, false, "fixture-boot-a").await.unwrap().unwrap();
        assert_eq!(reconfirmed.saved().await, Some(initial.clone()));
        // The successful re-confirmation restores the duplicate no-query path.
        next_start.pool.close().await;
        manual.save_and_publish(&next_start, std::future::ready(Ok(initial.clone())), |list| {
            applied.push(list);
            Ok(())
        }).await.unwrap();
        assert_eq!(applied.len(), 4);
        println!("synthetic unknown-save cache re-confirmed the prior list against real durable state; subsequent duplicate succeeds on closed pool");
        let changed = ManualRelaySettings::load(&reopened, false, "fixture-boot-b")
            .await
            .unwrap()
            .unwrap();
        assert!(changed.saved().await.is_none());
        let reverted = ManualRelaySettings::load(&reopened, false, "fixture-boot-a")
            .await
            .unwrap()
            .unwrap();
        assert!(
            reverted.saved().await.is_none(),
            "a retired override must not reappear"
        );
    }

    #[tokio::test]
    async fn rejects_sqlite_runtime_urls() {
        for url in ["./db_v2.sqlite3", "sqlite::memory:", "sqlite://peers.db"] {
            assert!(super::Database::new(url).await.is_err());
        }
    }

    #[tokio::test]
    #[ignore = "requires an explicitly provisioned disposable TimescaleDB via RUSTDESK_TEST_PG"]
    async fn peer_round_trip_preserves_identity() {
        let url = std::env::var("RUSTDESK_TEST_PG").expect("test database URL must be configured");
        let db = super::Database::new(&url).await.unwrap();
        let id = format!("{}{}", "a".repeat(217), uuid::Uuid::new_v4());
        let guid = db.insert_peer(&id, b"\0fixture", b"\0original", "{ }").await.unwrap();
        assert!(db.insert_peer(&id, b"other", b"other", "{}").await.is_err());
        db.update_pk(&guid, &id, b"\0updated", "{ }").await.unwrap();
        let peer = db.get_peer(&id).await.unwrap().unwrap();
        assert_eq!(peer.guid, guid);
        assert_eq!(peer.uuid, b"\0fixture");
        assert_eq!(peer.pk, b"\0updated");
        assert_eq!(peer.info, "{ }");
        assert!(db.update_pk(b"missing", &id, b"", "{}").await.is_err());
    }
}
