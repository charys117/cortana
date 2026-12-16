//! Test databases: each test gets its own schema in TEST_DATABASE_URL,
//! migrated to HEAD. Tests that need one are skipped when it is unset
//! (CI always sets it).

use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

pub struct TestDb {
    pub pool: PgPool,
    admin: PgPool,
    schema: String,
}

impl TestDb {
    pub async fn new() -> Option<Self> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("TEST_DATABASE_URL not set; skipping database test");
            return None;
        };
        let base: PgConnectOptions = url.parse().expect("TEST_DATABASE_URL");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(base.clone())
            .await
            .expect("connect");
        sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_trgm")
            .execute(&admin)
            .await
            .ok();
        let schema = format!("t_{:016x}", rand::random::<u64>());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let opts = base.options([("search_path", format!("{schema},public").as_str())]);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await
            .unwrap();
        crate::db::migrate(&pool).await.expect("migrate");
        Some(Self {
            pool,
            admin,
            schema,
        })
    }

    pub async fn drop(self) {
        self.pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
    }
}
