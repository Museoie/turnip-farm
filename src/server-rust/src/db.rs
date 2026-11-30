//! The PostgreSQL connection pool, a port of the pool the Bun server builds
//! in `src/index.ts` (`new SQL(config.databaseUrl)`).
//!
//! The server does NOT run migrations: the harness runs `dbmate migrate`
//! before starting, and production runs it in the image's start command.
//! The pool is created lazily — building it opens no connections — so a
//! server with an unreachable database still starts and answers `/healthz`
//! (see `conformance/tests/boot.test.ts`).

use anyhow::Context;
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use tokio_postgres::NoTls;

/// The pool type route handlers share through `AppState`.
pub type DbPool = Pool;

/// Builds the pool from `DATABASE_URL`. Opens no connections: the first
/// checkout does that, and a failure there is a per-request error, not a
/// startup failure.
pub fn create_pool(database_url: &str) -> anyhow::Result<DbPool> {
    let pg_config: tokio_postgres::Config = database_url
        .parse()
        .context("DATABASE_URL is not a valid Postgres connection string")?;
    let manager = Manager::from_config(
        pg_config,
        NoTls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );
    Ok(Pool::builder(manager).max_size(20).build()?)
}
