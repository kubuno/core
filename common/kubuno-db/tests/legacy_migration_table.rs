//! An older core kept its migration history in the unqualified
//! `_sqlx_migrations` table, which on real installs sat in `public`. The
//! history must be carried over to `<schema>._sqlx_migrations` instead of
//! replaying migration 1 on an upgrade.
//!
//! Runs only when `KUBUNO_PG_TEST_URL` is set; it creates and drops the schema
//! `legacyhist` and drops `public._sqlx_migrations`, so point it at a scratch
//! database.

use kubuno_db::{params, DbPool, DbSettings};

const SCHEMA: &str = "legacyhist";

fn settings(url: String) -> DbSettings {
    DbSettings {
        engine: "postgres".to_string(),
        url: Some(url),
        host: None,
        port: None,
        user: None,
        password: None,
        database: None,
        path: None,
        schema_prefix: None,
        max_connections: 2,
        min_connections: 0,
        connect_timeout: std::time::Duration::from_secs(10),
        run_migrations: true,
    }
}

async fn migrate(pool: &DbPool) -> Result<(), sqlx::migrate::MigrateError> {
    kubuno_db::migrations!(
        "tests/prefix_migrations/postgres",
        "tests/prefix_migrations/mysql",
        "tests/prefix_migrations/sqlite",
    )
    .run(pool, SCHEMA)
    .await
}

async fn count(pool: &DbPool, table: &str) -> i64 {
    pool.fetch_scalar(&format!("SELECT count(*) FROM {table}"), params![])
        .await
        .expect("count")
}

#[tokio::test]
async fn legacy_public_history_is_adopted() {
    let Ok(url) = std::env::var("KUBUNO_PG_TEST_URL") else {
        eprintln!("skipping: KUBUNO_PG_TEST_URL not set");
        return;
    };
    let pool = kubuno_db::connect(&settings(url), SCHEMA).await.expect("connect");
    for sql in [
        "DROP SCHEMA IF EXISTS legacyhist CASCADE",
        "DROP TABLE IF EXISTS public._sqlx_migrations",
        "CREATE SCHEMA legacyhist",
    ] {
        pool.execute(sql, params![]).await.expect(sql);
    }

    // A fresh install, then rewind it to the layout an older core left behind.
    migrate(&pool).await.expect("first run");
    pool.execute(
        "CREATE TABLE public._sqlx_migrations AS SELECT * FROM legacyhist._sqlx_migrations",
        params![],
    )
    .await
    .expect("legacy copy");
    pool.execute("DROP TABLE legacyhist._sqlx_migrations", params![])
        .await
        .expect("drop qualified table");

    // The upgrade must not replay `CREATE TABLE widgets`.
    migrate(&pool).await.expect("upgrade run");
    let adopted = count(&pool, "legacyhist._sqlx_migrations").await;
    assert!(adopted > 0, "history copied over");
    assert_eq!(adopted, count(&pool, "public._sqlx_migrations").await);

    // Idempotent, and the legacy table stays.
    migrate(&pool).await.expect("second upgrade run");
    assert_eq!(adopted, count(&pool, "legacyhist._sqlx_migrations").await);

    for sql in ["DROP SCHEMA legacyhist CASCADE", "DROP TABLE public._sqlx_migrations"] {
        pool.execute(sql, params![]).await.expect(sql);
    }
}
