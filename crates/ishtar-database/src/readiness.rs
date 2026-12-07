//! PostgreSQL readiness check (`SELECT 1` with a 2 s budget).

use std::time::Duration;

use async_trait::async_trait;
use ishtar_core::ports::Readiness;
use sqlx::PgPool;

/// Readiness probe that verifies the database answers a trivial query.
pub struct PgReadiness {
    pool: PgPool,
}

impl PgReadiness {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl Readiness for PgReadiness {
    async fn check(&self) -> Result<(), String> {
        let query = sqlx::query("SELECT 1").execute(&self.pool);
        match tokio::time::timeout(Duration::from_secs(2), query).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err("database readiness check timed out".to_owned()),
        }
    }
}
