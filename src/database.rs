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
        let options = PgConnectOptions::from_str(url).map_err(|_| hbb_common::anyhow::anyhow!("invalid DB_URL"))?
            .ssl_mode(PgSslMode::VerifyFull)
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
