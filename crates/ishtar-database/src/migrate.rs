//! Migration runner and schema helpers.
//!
//! The migrations live at the workspace root (`migrations/`) and are embedded
//! at compile time with `sqlx::migrate!`. Runtime queries use `query_as`, never
//! the compile-time `query!`/`query_as!` macros, so no `.sqlx` cache is needed.

use std::borrow::Cow;
use std::collections::HashMap;

use sqlx::PgPool;
use sqlx::migrate::{MigrateError, Migration, Migrator};

/// Embedded migrations, applied in lexical order.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Apply every pending migration.
pub async fn run(pool: &PgPool) -> Result<(), MigrateError> {
    let mut recorded_checksums = HashMap::new();

    let migrations_table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations')::text")
            .fetch_one(pool)
            .await
            .map_err(MigrateError::Execute)?;
    if migrations_table.is_some() {
        let applied_migrations: Vec<(i64, Vec<u8>)> =
            sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations WHERE success = true")
                .fetch_all(pool)
                .await
                .map_err(MigrateError::Execute)?;
        recorded_checksums.extend(applied_migrations);
    }

    let migrations = MIGRATOR
        .iter()
        .cloned()
        .map(|migration| {
            let recorded_checksum = recorded_checksums
                .get(&migration.version)
                .map(Vec::as_slice);
            migration_with_recorded_checksum(migration, recorded_checksum)
        })
        .collect();

    let mut migrator = Migrator::DEFAULT;
    migrator.migrations = Cow::Owned(migrations);
    migrator.locking = MIGRATOR.locking;
    migrator.ignore_missing = MIGRATOR.ignore_missing;
    migrator.no_tx = MIGRATOR.no_tx;
    migrator.run(pool).await
}

fn migration_with_recorded_checksum(
    migration: Migration,
    recorded_checksum: Option<&[u8]>,
) -> Migration {
    let Some(recorded_checksum) = recorded_checksum else {
        return migration;
    };
    if migration.checksum.as_ref() == recorded_checksum {
        return migration;
    }

    let original_sql = migration.sql.to_string();
    let lf_sql = original_sql.replace("\r\n", "\n").replace('\r', "\n");
    let crlf_sql = lf_sql.replace('\n', "\r\n");

    for sql in [original_sql, lf_sql, crlf_sql] {
        let candidate = Migration::new(
            migration.version,
            migration.description.clone(),
            migration.migration_type,
            Cow::Owned(sql),
            migration.no_tx,
        );
        if candidate.checksum.as_ref() == recorded_checksum {
            return candidate;
        }
    }

    migration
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

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use sqlx::migrate::{Migration, MigrationType};

    use super::migration_with_recorded_checksum;

    fn migration(sql: &str) -> Migration {
        Migration::new(
            1,
            Cow::Borrowed("foundation"),
            MigrationType::Simple,
            Cow::Owned(sql.to_owned()),
            false,
        )
    }

    #[test]
    fn applied_migration_accepts_byte_equivalent_crlf_checksum() {
        let source_sql = "CREATE TABLE example (id integer);\nSELECT 1;\n";
        let crlf_sql = source_sql.replace('\n', "\r\n");
        let recorded_checksum = migration(&crlf_sql).checksum.into_owned();
        let original_sql = source_sql.to_owned();

        let prepared = migration_with_recorded_checksum(
            migration(source_sql),
            Some(recorded_checksum.as_slice()),
        );

        assert_eq!(prepared.sql.as_ref(), crlf_sql);
        assert_eq!(prepared.checksum.as_ref(), recorded_checksum.as_slice());
        assert_eq!(
            prepared.sql.replace("\r\n", "\n").replace('\r', "\n"),
            original_sql
        );
    }

    #[test]
    fn applied_migration_leaves_matching_checksum_unchanged() {
        let source = migration("SELECT 1;\n");
        let recorded_checksum = source.checksum.clone().into_owned();
        let original_sql = source.sql.clone().into_owned();

        let prepared = migration_with_recorded_checksum(source, Some(recorded_checksum.as_slice()));

        assert_eq!(prepared.sql.as_ref(), original_sql);
        assert_eq!(prepared.checksum.as_ref(), recorded_checksum.as_slice());
    }

    #[test]
    fn applied_migration_with_unknown_checksum_is_not_rewritten() {
        let source = migration("SELECT 1;\n");
        let original_checksum = source.checksum.clone().into_owned();
        let original_sql = source.sql.clone().into_owned();
        let unknown_checksum = vec![0; original_checksum.len()];

        let prepared = migration_with_recorded_checksum(source, Some(unknown_checksum.as_slice()));

        assert_eq!(prepared.sql.as_ref(), original_sql);
        assert_eq!(prepared.checksum.as_ref(), original_checksum.as_slice());
    }

    #[test]
    fn pending_migration_is_not_rewritten() {
        let source = migration("SELECT 1;\n");
        let original_checksum = source.checksum.clone().into_owned();
        let original_sql = source.sql.clone().into_owned();

        let prepared = migration_with_recorded_checksum(source, None);

        assert_eq!(prepared.sql.as_ref(), original_sql);
        assert_eq!(prepared.checksum.as_ref(), original_checksum.as_slice());
    }
}
