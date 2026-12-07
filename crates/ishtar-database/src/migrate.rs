//! Migration runner and schema helpers.
//!
//! The migrations live at the workspace root (`migrations/`) and are embedded
//! at compile time with `sqlx::migrate!`. Runtime queries use `query_as`, never
//! the compile-time `query!`/`query_as!` macros, so no `.sqlx` cache is needed.

use sqlx::PgPool;

/// Embedded migrations, applied in lexical order.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Apply every pending migration.
pub async fn run(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    MIGRATOR.run(pool).await
}

/// Verify the foundation schema is present without applying anything.
///
/// Used in `prod` when `ISHTAR_RUN_MIGRATIONS=false`: startup refuses to
/// continue if `projects` is missing, which means the schema is behind.
pub async fn ensure_current(pool: &PgPool) -> Result<(), sqlx::Error> {
    let table: Option<String> = sqlx::query_scalar("SELECT to_regclass('public.projects')::text")
        .fetch_one(pool)
        .await?;
    match table {
        Some(_) => Ok(()),
        None => Err(sqlx::Error::RowNotFound),
    }
}
