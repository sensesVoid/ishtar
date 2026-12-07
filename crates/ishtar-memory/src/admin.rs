//! `MemoryWritePort` adapter (MEM-05): the audited human write path
//! over the supervised sidecar.
//!
//! Every method routes through the [`MemoryRouter`] to the scope's
//! SQLite file (creating the schema on first use via `ensure_db`),
//! then speaks one JSON-RPC write to the sidecar. Writes are never
//! retried by the supervisor: a timed-out `remember`/`correct` is
//! safe to retry under the same idempotency key (the sidecar stores
//! `ishtar:idem:<key>` → fact id in `meta`), while `archive`/
//! `reverse` idempotency is owned by the ISHTAR-side replay store in
//! the admin service.

use async_trait::async_trait;
use ishtar_core::ports::{CorrectedFact, MemoryPort, MemoryWritePort, RememberedFact, ScopeRef};

use crate::adapter::{MemGodsMemoryAdapter, convert_item, map_error};
use crate::protocol::{CorrectParams, RememberParams, ReverseParams};

/// The Mem_Gods write adapter: a [`MemGodsMemoryAdapter`] (sidecar +
/// router) behind the core [`MemoryWritePort`]. The read port stays
/// on the adapter itself; this struct exists so write access is a
/// distinct, explicitly-wiredable port (Phase 3: only the local
/// user's admin service receives it). Cheap to clone.
#[derive(Clone)]
pub struct MemGodsMemoryAdmin {
    adapter: MemGodsMemoryAdapter,
}

impl MemGodsMemoryAdmin {
    /// Wire a write adapter from the read adapter (shared sidecar
    /// supervisor and scope router).
    pub fn new(adapter: MemGodsMemoryAdapter) -> Self {
        Self { adapter }
    }

    /// The underlying read adapter (shared sidecar + router).
    pub fn adapter(&self) -> &MemGodsMemoryAdapter {
        &self.adapter
    }
}

#[async_trait]
impl MemoryWritePort for MemGodsMemoryAdmin {
    async fn remember(
        &self,
        scope: ScopeRef,
        statement: &str,
        kind: &str,
        source: Option<&str>,
        idempotency_key: &str,
    ) -> Result<RememberedFact, ishtar_core::MemoryError> {
        let db_path = self.adapter.scoped_db_path(scope).await?;
        let response = self
            .adapter
            .sidecar()
            .remember(&RememberParams {
                db_path: db_path.to_string_lossy().into_owned(),
                scope: scope.label(),
                statement: statement.to_owned(),
                kind: kind.to_owned(),
                source: source.map(str::to_owned),
                idempotency_key: Some(idempotency_key.to_owned()),
            })
            .await
            .map_err(map_error)?;
        Ok(RememberedFact {
            item: convert_item(response.item, scope),
            created: response.created,
        })
    }

    async fn correct(
        &self,
        scope: ScopeRef,
        old_id: i64,
        statement: &str,
        actor: &str,
        idempotency_key: &str,
    ) -> Result<CorrectedFact, ishtar_core::MemoryError> {
        let db_path = self.adapter.scoped_db_path(scope).await?;
        let response = self
            .adapter
            .sidecar()
            .correct(&CorrectParams {
                db_path: db_path.to_string_lossy().into_owned(),
                scope: scope.label(),
                old_id,
                statement: statement.to_owned(),
                actor: Some(actor.to_owned()),
                idempotency_key: Some(idempotency_key.to_owned()),
            })
            .await
            .map_err(map_error)?;
        Ok(CorrectedFact {
            item: convert_item(response.item, scope),
            outcome: response.outcome,
        })
    }

    async fn reverse(
        &self,
        scope: ScopeRef,
        fact_id: i64,
        actor: &str,
    ) -> Result<(), ishtar_core::MemoryError> {
        let db_path = self.adapter.scoped_db_path(scope).await?;
        self.adapter
            .sidecar()
            .reverse(&ReverseParams {
                db_path: db_path.to_string_lossy().into_owned(),
                scope: scope.label(),
                fact_id,
                actor: Some(actor.to_owned()),
            })
            .await
            .map_err(map_error)?;
        Ok(())
    }

    async fn archive(
        &self,
        scope: ScopeRef,
        fact_id: i64,
        actor: &str,
    ) -> Result<(), ishtar_core::MemoryError> {
        let db_path = self.adapter.scoped_db_path(scope).await?;
        self.adapter
            .sidecar()
            .archive(&ReverseParams {
                db_path: db_path.to_string_lossy().into_owned(),
                scope: scope.label(),
                fact_id,
                actor: Some(actor.to_owned()),
            })
            .await
            .map_err(map_error)?;
        Ok(())
    }

    async fn get_fact(
        &self,
        scope: ScopeRef,
        id: i64,
    ) -> Result<Option<ishtar_core::MemoryItem>, ishtar_core::MemoryError> {
        MemoryPort::get_fact(&self.adapter, scope, id).await
    }
}
