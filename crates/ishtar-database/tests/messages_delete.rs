//! Per-message deletion keeps a tombstone so OpenCode mirroring cannot restore it.

use ishtar_core::ports::{MessageRepository, MirroredMessage, MirroredPart, RepoError};
use ishtar_database::PgMessageRepository;
use ishtar_domain::message::{MessageRole, MessageStatus, OutputMode, PartType};
use ishtar_events::EventBus;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

#[sqlx::test]
async fn delete_message_hides_content_and_prevents_mirror_restore(pool: PgPool) {
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let repo = PgMessageRepository::new(pool.clone(), EventBus::new());
    let session_id = Uuid::now_v7();
    let message_id = Uuid::now_v7();

    sqlx::query("INSERT INTO sessions (id, title) VALUES ($1, $2)")
        .bind(session_id)
        .bind("Cleanup")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO messages (id, session_id, opencode_message_id, role, status, content) \
         VALUES ($1, $2, $3, 'user', 'completed', $4)",
    )
    .bind(message_id)
    .bind(session_id)
    .bind("msg_old_test")
    .bind(json!({"text": "old test"}))
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO message_parts (id, message_id, ordinal, part_type, content) \
         VALUES ($1, $2, 0, 'text', $3)",
    )
    .bind(Uuid::now_v7())
    .bind(message_id)
    .bind(json!({"text": "old test", "status": "completed"}))
    .execute(&pool)
    .await
    .unwrap();

    repo.delete_message(session_id, message_id).await.unwrap();

    assert!(repo.list_messages(session_id).await.unwrap().is_empty());
    assert!(
        repo.get_message_with_parts(message_id)
            .await
            .unwrap()
            .is_none()
    );

    let parts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message_parts WHERE message_id = $1")
        .bind(message_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(parts, 0);

    let scrubbed: (serde_json::Value, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT content, deleted_at FROM messages WHERE id = $1")
            .bind(message_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(scrubbed.0, json!({}));
    assert!(scrubbed.1.is_some());

    repo.mirror_message(
        session_id,
        MirroredMessage {
            opencode_message_id: "msg_old_test".to_owned(),
            role: MessageRole::User,
            status: MessageStatus::Completed,
            model_provider: None,
            model_id: None,
            attempt: 1,
            output_mode: OutputMode::Text,
            content: json!({"text": "old test"}),
            parts: vec![MirroredPart {
                part_type: PartType::Text,
                content: json!({"text": "old test", "status": "completed"}),
                metadata: json!({}),
            }],
        },
    )
    .await
    .unwrap();

    assert!(repo.list_messages(session_id).await.unwrap().is_empty());
    let parts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message_parts WHERE message_id = $1")
        .bind(message_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(parts, 0);
}

#[sqlx::test]
async fn streaming_messages_cannot_be_deleted(pool: PgPool) {
    sqlx::migrate!("../../migrations").run(&pool).await.unwrap();
    let repo = PgMessageRepository::new(pool.clone(), EventBus::new());
    let session_id = Uuid::now_v7();
    let message_id = Uuid::now_v7();

    sqlx::query("INSERT INTO sessions (id, title) VALUES ($1, $2)")
        .bind(session_id)
        .bind("Streaming")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO messages (id, session_id, opencode_message_id, role, status, content) \
         VALUES ($1, $2, $3, 'assistant', 'streaming', '{}'::jsonb)",
    )
    .bind(message_id)
    .bind(session_id)
    .bind("msg_streaming")
    .execute(&pool)
    .await
    .unwrap();

    let error = repo
        .delete_message(session_id, message_id)
        .await
        .unwrap_err();
    assert!(matches!(error, RepoError::Conflict(_)));
    assert_eq!(repo.list_messages(session_id).await.unwrap().len(), 1);
}
