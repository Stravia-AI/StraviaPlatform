use super::atomic_test_fixtures::{install, provider};
use super::*;
use crate::storage::{DynStorage, MemoryStorage, SqliteStorage};

const ROOT_LEASE: &str = "00000000-0000-4000-8000-000000000001";
const BOB_LEASE: &str = "00000000-0000-4000-8000-000000000002";
const A_LEASE: &str = "00000000-0000-4000-8000-000000000003";
const B_LEASE: &str = "00000000-0000-4000-8000-000000000004";
const REOPEN_LEASE: &str = "00000000-0000-4000-8000-000000000005";

async fn payload_capacity_scenario(storage: &DynStorage, provider_id: &str) -> anyhow::Result<()> {
    let store = storage.vendor_plugins();
    store
        .fork_atomic_state("capacity", "capacity", None, ROOT_LEASE)
        .await?;
    for conversation in [false, true] {
        let key = crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id,
            data_epoch: 1,
            principal: conversation.then_some("capacity"),
            admission: conversation.then_some("capacity"),
            lease: conversation.then_some(ROOT_LEASE),
            key: "capacity",
        };
        let payload = vec![7; 1_048_576];
        assert!(
            store
                .compare_exchange_atomic_state(&key, 0, Some(&payload))
                .await?
        );
        let saved = store.load_atomic_state(&key).await?;
        assert_eq!(saved.payload.as_deref(), Some(payload.as_slice()));
        assert!(matches!(
            store
                .compare_exchange_atomic_state(&key, saved.revision, Some(&vec![0; 1_048_577]))
                .await,
            Err(PluginStorageError::Limit)
        ));
        let unchanged = store.load_atomic_state(&key).await?;
        assert_eq!(unchanged.revision, saved.revision);
        assert_eq!(unchanged.payload, saved.payload);
    }
    Ok(())
}

async fn scenario(storage: DynStorage) -> anyhow::Result<()> {
    install(&storage, "test-vendor").await?;
    install(&storage, "other-vendor").await?;
    let a = storage
        .providers()
        .create(provider("provider a", "test-vendor"))
        .await?;
    let b = storage
        .providers()
        .create(provider("provider b", "test-vendor"))
        .await?;
    let other = storage
        .providers()
        .create(provider("other", "other-vendor"))
        .await?;
    let store = storage.vendor_plugins();
    payload_capacity_scenario(&storage, &a.id).await?;

    let empty = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id: &a.id,
            data_epoch: 1,
            principal: None,
            admission: None,
            lease: None,
            key: "cell",
        })
        .await?;
    assert_eq!(empty.revision, 0);
    assert_eq!(empty.payload, None);
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                },
                0,
                Some(b"first"),
            )
            .await?
    );
    let first = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id: &a.id,
            data_epoch: 1,
            principal: None,
            admission: None,
            lease: None,
            key: "cell",
        })
        .await?;
    assert_ne!(first.revision, 0);
    assert_eq!(first.payload.as_deref(), Some(&b"first"[..]));
    assert!(
        !store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                },
                0,
                Some(b"stale"),
            )
            .await?
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &a.id,
                data_epoch: 1,
                principal: None,
                admission: None,
                lease: None,
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"first"[..])
    );
    let race_key = crate::plugin::store::AtomicStateKey {
        vendor_id: "test-vendor",
        provider_id: &b.id,
        data_epoch: 1,
        principal: None,
        admission: None,
        lease: None,
        key: "race",
    };
    let (left, right) = tokio::join!(
        store.compare_exchange_atomic_state(&race_key, 0, Some(b"left")),
        store.compare_exchange_atomic_state(&race_key, 0, Some(b"right")),
    );
    assert_ne!(
        left?, right?,
        "exactly one concurrent compare-exchange must win"
    );
    assert!(matches!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &a.id,
                data_epoch: 1,
                principal: None,
                admission: None,
                lease: None,
                key: &"x".repeat(129),
            },)
            .await,
        Err(PluginStorageError::Limit)
    ));
    assert!(matches!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "oversized",
                },
                0,
                Some(&vec![0; 1_048_577]),
            )
            .await,
        Err(PluginStorageError::Limit)
    ));

    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &b.id,
                data_epoch: 1,
                principal: None,
                admission: None,
                lease: None,
                key: "cell",
            },)
            .await?
            .revision,
        0
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "other-vendor",
                provider_id: &other.id,
                data_epoch: 1,
                principal: None,
                admission: None,
                lease: None,
                key: "cell",
            },)
            .await?
            .revision,
        0
    );
    assert!(matches!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "other-vendor",
                provider_id: &a.id,
                data_epoch: 1,
                principal: None,
                admission: None,
                lease: None,
                key: "cell",
            },)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &a.id,
                data_epoch: 2,
                principal: None,
                admission: None,
                lease: None,
                key: "cell",
            },)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));

    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                },
                first.revision,
                None,
            )
            .await?
    );
    let deleted = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id: &a.id,
            data_epoch: 1,
            principal: None,
            admission: None,
            lease: None,
            key: "cell",
        })
        .await?;
    assert!(deleted.revision != 0 && deleted.revision != first.revision);
    assert_eq!(deleted.payload, None);
    assert!(
        !store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                },
                first.revision,
                Some(b"resurrected"),
            )
            .await?
    );
    assert!(
        !store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                },
                0,
                Some(b"aba"),
            )
            .await?
    );
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                },
                deleted.revision,
                Some(b"new"),
            )
            .await?
    );

    store
        .fork_atomic_state("alice", "root", None, ROOT_LEASE)
        .await?;
    store
        .fork_atomic_state("bob", "root", None, BOB_LEASE)
        .await?;
    // 即使准入和租约标识相同，临时主体的清理也不能撤销其他会话。
    let temporary = store.temporary_conversation();
    let owner = temporary.principal().continuation_key();
    store
        .fork_atomic_state(&owner, "root", None, ROOT_LEASE)
        .await?;
    let cell = crate::plugin::store::AtomicStateKey {
        vendor_id: "test-vendor",
        provider_id: &a.id,
        data_epoch: 1,
        principal: Some(&owner),
        admission: Some("root"),
        lease: Some(ROOT_LEASE),
        key: "cell",
    };
    assert!(
        store
            .compare_exchange_atomic_state(&cell, 0, Some(b"temporary"))
            .await?
    );
    temporary.close().await?;
    assert!(matches!(
        store.load_atomic_state(&cell).await,
        Err(PluginStorageError::StaleOperation)
    ));
    store
        .renew_atomic_state_lease("alice", "root", ROOT_LEASE)
        .await?;
    assert!(matches!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &a.id,
                data_epoch: 1,
                principal: Some("alice"),
                admission: Some("root"),
                lease: Some(BOB_LEASE),
                key: "cell",
            },)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .checkpoint_atomic_state("alice", "root", "invalid-checkpoint", BOB_LEASE)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: Some("alice"),
                    admission: Some("root"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                0,
                Some(b"checkpoint"),
            )
            .await?
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &a.id,
                data_epoch: 1,
                principal: Some("bob"),
                admission: Some("root"),
                lease: Some(BOB_LEASE),
                key: "cell",
            },)
            .await?
            .revision,
        0
    );
    store
        .checkpoint_atomic_state("alice", "root", "checkpoint-1", ROOT_LEASE)
        .await?;
    let root = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id: &a.id,
            data_epoch: 1,
            principal: Some("alice"),
            admission: Some("root"),
            lease: Some(ROOT_LEASE),
            key: "cell",
        })
        .await?;
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: Some("alice"),
                    admission: Some("root"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                root.revision,
                Some(b"later"),
            )
            .await?
    );
    store
        .fork_atomic_state("alice", "branch-a", Some("checkpoint-1"), A_LEASE)
        .await?;
    store
        .fork_atomic_state("alice", "branch-b", Some("checkpoint-1"), B_LEASE)
        .await?;
    let branch = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id: &a.id,
            data_epoch: 1,
            principal: Some("alice"),
            admission: Some("branch-a"),
            lease: Some(A_LEASE),
            key: "cell",
        })
        .await?;
    assert_eq!(branch.payload.as_deref(), Some(&b"checkpoint"[..]));
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: Some("alice"),
                    admission: Some("branch-a"),
                    lease: Some(A_LEASE),
                    key: "cell",
                },
                branch.revision,
                Some(b"branch-a"),
            )
            .await?
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &a.id,
                data_epoch: 1,
                principal: Some("alice"),
                admission: Some("branch-b"),
                lease: Some(B_LEASE),
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"checkpoint"[..])
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &a.id,
                data_epoch: 1,
                principal: Some("alice"),
                admission: Some("root"),
                lease: Some(ROOT_LEASE),
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"later"[..])
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &b.id,
                data_epoch: 1,
                principal: Some("alice"),
                admission: Some("branch-a"),
                lease: Some(A_LEASE),
                key: "cell",
            },)
            .await?
            .revision,
        0
    );

    storage.providers().delete(&a.id).await?;
    assert!(matches!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &a.id,
                data_epoch: 1,
                principal: None,
                admission: None,
                lease: None,
                key: "cell",
            },)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                },
                deleted.revision,
                Some(b"late"),
            )
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    Ok(())
}

async fn expire_memory_lease(
    store: &PluginStore,
    pool: &sqlx::SqlitePool,
    principal: &str,
    admission: &str,
    lease: &str,
) -> anyhow::Result<()> {
    let PluginStoreBackend::Memory(memory) = &store.backend else {
        unreachable!()
    };
    let key = (principal.to_owned(), admission.to_owned(), lease.to_owned());
    *memory
        .data
        .write()
        .await
        .atomic_leases
        .get_mut(&key)
        .expect("active lease") = 0;
    let mut tx = pool.begin_write().await?;
    sqlx::query("UPDATE vendor_atomic_leases SET expires_at_ms=0 WHERE principal=$1 AND admission_id=$2 AND lease_id=$3")
        .bind(principal).bind(admission).bind(lease).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

#[tokio::test]
async fn memory_checkpoint_survives_turn_and_compaction_references() -> anyhow::Result<()> {
    use crate::compaction::{Compaction, CompactionRegistration, CompactionTarget};
    use stravia_runtime_contract::{
        Principal,
        turn_chain::{TurnChainStore, TurnCommit, TurnNodeId, TurnNodeKind},
    };

    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    store
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await?;
    install(&storage, "test-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("retained", "test-vendor"))
        .await?;
    let owner = Principal::new("memory-retention");
    let principal = owner.continuation_key();
    let checkpoint = uuid::Uuid::parse_str("00000000-0000-4000-8000-000000000010")?;
    let checkpoint_id = checkpoint.to_string();
    store
        .fork_atomic_state(&principal, "root", None, ROOT_LEASE)
        .await?;
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "provider",
                },
                0,
                Some(b"provider-state"),
            )
            .await?
    );
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some(&principal),
                    admission: Some("root"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                0,
                Some(b"immutable"),
            )
            .await?
    );
    store
        .checkpoint_atomic_state(&principal, "root", &checkpoint_id, ROOT_LEASE)
        .await?;
    let admissions = storage.prompt_admissions();
    store
        .sweep_conversation_atomic_state(i64::MAX, admissions.as_ref())
        .await?;

    let turns = crate::turn_chain::SqlTurnChainStore::sqlite(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    turns
        .commit(TurnCommit {
            id: TurnNodeId::response(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner.clone(),
            payload_version: 1,
            payload: serde_json::json!({"message":"retained"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            atomic_checkpoint_id: Some(checkpoint_id.clone()),
            reusable_prefix: None,
        })
        .await?;
    let state = stravia_protocol_codec::codec::open_responses::decoder::decode_input_item(
        &serde_json::json!({"type":"compaction", "encrypted_content":"retained-state"}),
    )?
    .expect("compaction item");
    let compaction = Compaction::sqlite(pool.clone());
    compaction
        .register(
            &owner,
            CompactionRegistration {
                logical_turn: None,
                user_prompt_metadata: None,
                source_history: None,
                source_window: None,
                atomic_checkpoint_id: Some(checkpoint_id.clone()),
                source_generation_id: None,
                source_record_ids: Vec::new(),
                operation_id: "retention-test".into(),
                target: CompactionTarget {
                    target_key: "target".into(),
                    namespace: "namespace".into(),
                    model: "model".into(),
                    protocol: "open-responses/responses/2026-04-24".into(),
                },
                window: vec![state.clone()],
                state_items: vec![state],
            },
        )
        .await?;
    expire_memory_lease(store, &pool, &principal, "root", ROOT_LEASE).await?;
    store
        .sweep_conversation_atomic_state(i64::MAX, admissions.as_ref())
        .await?;
    store
        .fork_atomic_state(&principal, "probe", Some(&checkpoint_id), A_LEASE)
        .await?;
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some(&principal),
                admission: Some("probe"),
                lease: Some(A_LEASE),
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"immutable"[..])
    );
    expire_memory_lease(store, &pool, &principal, "probe", A_LEASE).await?;

    let future = chrono::Utc::now().timestamp_millis() + 30 * 24 * 60 * 60 * 1000;
    turns.sweep_history(future).await?;
    store
        .sweep_conversation_atomic_state(i64::MAX, admissions.as_ref())
        .await?;
    store
        .fork_atomic_state(&principal, "probe-2", Some(&checkpoint_id), B_LEASE)
        .await?;
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some(&principal),
                admission: Some("probe-2"),
                lease: Some(B_LEASE),
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"immutable"[..])
    );
    expire_memory_lease(store, &pool, &principal, "probe-2", B_LEASE).await?;
    compaction
        .sweep(future, std::time::Duration::from_secs(1))
        .await?;
    store
        .sweep_conversation_atomic_state(i64::MAX, admissions.as_ref())
        .await?;
    assert!(matches!(
        store
            .fork_atomic_state(&principal, "expired", Some(&checkpoint_id), REOPEN_LEASE)
            .await,
        Err(PluginStorageError::MissingLineage)
    ));
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: None,
                admission: None,
                lease: None,
                key: "provider",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"provider-state"[..])
    );
    Ok(())
}

#[tokio::test]
async fn memory_failed_admission_retains_state_until_pruned() -> anyhow::Result<()> {
    use crate::storage::PromptAdmission;
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    store
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await?;
    install(&storage, "test-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("failed", "test-vendor"))
        .await?;
    let admissions = storage.prompt_admissions();
    admissions
        .insert(&PromptAdmission {
            id: "failed".into(),
            principal: "alice".into(),
            parent_id: None,
            atomic_lineage_created: true,
            ordinal: 1,
            user_turn_index: Some(1),
            dialogue_prompt_index: Some(1),
            context_window_id: None,
            context_window_index: None,
            created_at_ms: 1,
            conversation_id: "conversation".into(),
            conversation_created_at_ms: 1,
            logical_turn_id: "turn".into(),
            logical_turn_created_at_ms: 1,
            user_prompt_id: Some("turn".into()),
            user_prompt_created_at_ms: Some(1),
            history_count: 1,
            prefix_digest: "prefix".into(),
            controls_digest: "controls".into(),
        })
        .await?;
    store
        .fork_atomic_state("alice", "failed", None, ROOT_LEASE)
        .await?;
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some("alice"),
                    admission: Some("failed"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                0,
                Some(b"failed-state"),
            )
            .await?
    );
    store
        .checkpoint_atomic_state("alice", "failed", "failed-checkpoint", ROOT_LEASE)
        .await?;
    expire_memory_lease(store, &pool, "alice", "failed", ROOT_LEASE).await?;
    store
        .sweep_conversation_atomic_state(i64::MAX, admissions.as_ref())
        .await?;
    store
        .acquire_atomic_state_lease("alice", "failed", A_LEASE)
        .await?;
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some("alice"),
                admission: Some("failed"),
                lease: Some(A_LEASE),
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"failed-state"[..])
    );
    expire_memory_lease(store, &pool, "alice", "failed", A_LEASE).await?;
    admissions.prune_before(i64::MAX).await?;
    store
        .sweep_conversation_atomic_state(i64::MAX, admissions.as_ref())
        .await?;
    assert!(
        store
            .acquire_atomic_state_lease("alice", "failed", B_LEASE)
            .await
            .is_err()
    );
    assert!(
        store
            .fork_atomic_state("alice", "child", Some("failed-checkpoint"), B_LEASE)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn memory_clear_revokes_leases_but_preserves_referenced_snapshot() -> anyhow::Result<()> {
    use stravia_runtime_contract::{
        Principal,
        turn_chain::{TurnChainStore, TurnCommit, TurnNodeId, TurnNodeKind},
    };
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    store
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await?;
    install(&storage, "test-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("clear", "test-vendor"))
        .await?;
    let owner = Principal::new("clear-owner");
    let principal = owner.continuation_key();
    store
        .fork_atomic_state(&principal, "root", None, ROOT_LEASE)
        .await?;
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "provider",
                },
                0,
                Some(b"provider"),
            )
            .await?
    );
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some(&principal),
                    admission: Some("root"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                0,
                Some(b"retained"),
            )
            .await?
    );
    let snapshot = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id: &provider.id,
            data_epoch: 1,
            principal: Some(&principal),
            admission: Some("root"),
            lease: Some(ROOT_LEASE),
            key: "cell",
        })
        .await?;
    store
        .checkpoint_atomic_state(&principal, "root", "clear-checkpoint", ROOT_LEASE)
        .await?;
    let turns = crate::turn_chain::SqlTurnChainStore::sqlite(
        pool.clone(),
        crate::history_retention::HistoryRetention::for_tests(),
    );
    turns
        .commit(TurnCommit {
            id: TurnNodeId::response(),
            kind: TurnNodeKind::Response,
            parent_id: None,
            principal: owner,
            payload_version: 1,
            payload: serde_json::json!({"message":"retained"}),
            marker_references: Vec::new(),
            redaction_references: Vec::new(),
            compaction_record_ids: Vec::new(),
            atomic_checkpoint_id: Some("clear-checkpoint".into()),
            reusable_prefix: None,
        })
        .await?;
    let admissions = storage.prompt_admissions();
    store
        .clear_conversation_atomic_state(admissions.as_ref())
        .await?;
    assert!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some(&principal),
                admission: Some("root"),
                lease: Some(ROOT_LEASE),
                key: "cell",
            },)
            .await
            .is_err()
    );
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some(&principal),
                    admission: Some("root"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                snapshot.revision,
                Some(b"late"),
            )
            .await
            .is_err()
    );
    assert!(
        store
            .checkpoint_atomic_state(&principal, "root", "late", ROOT_LEASE)
            .await
            .is_err()
    );
    assert!(
        store
            .renew_atomic_state_lease(&principal, "root", ROOT_LEASE)
            .await
            .is_err()
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: None,
                admission: None,
                lease: None,
                key: "provider",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"provider"[..])
    );
    store
        .fork_atomic_state(
            &principal,
            "referenced-child",
            Some("clear-checkpoint"),
            A_LEASE,
        )
        .await?;
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some(&principal),
                admission: Some("referenced-child"),
                lease: Some(A_LEASE),
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"retained"[..])
    );
    Ok(())
}

#[tokio::test]
async fn attaching_memory_history_fences_preexisting_operations() -> anyhow::Result<()> {
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    let admissions = storage.prompt_admissions();
    install(&storage, "test-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("pre-attach", "test-vendor"))
        .await?;
    let old_epoch = admissions.history_epoch().await?;
    store
        .fork_atomic_state_at_epoch("alice", "old", None, ROOT_LEASE, old_epoch)
        .await?;
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some("alice"),
                    admission: Some("old"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                0,
                Some(b"old"),
            )
            .await?
    );
    store
        .attach_atomic_history_pool(pool.clone(), admissions.as_ref())
        .await?;
    let current = admissions.history_epoch().await?;
    assert!(current > old_epoch);
    let persisted: i64 = sqlx::query_scalar("SELECT epoch FROM prompt_admission_epoch WHERE id=1")
        .fetch_one(&pool)
        .await?;
    assert_eq!(persisted, current);
    assert!(persisted > 0);
    let sql_storage = SqliteStorage::from_pool(pool.clone());
    assert_eq!(
        crate::storage::Storage::prompt_admissions(&sql_storage)
            .history_epoch()
            .await?,
        current
    );
    assert!(
        store
            .fork_atomic_state_at_epoch("alice", "late", None, A_LEASE, old_epoch)
            .await
            .is_err()
    );
    assert!(
        store
            .acquire_atomic_state_lease_at_epoch("alice", "old", A_LEASE, old_epoch)
            .await
            .is_err()
    );
    assert!(
        store
            .acquire_atomic_state_lease_at_epoch("alice", "old", A_LEASE, current)
            .await
            .is_err()
    );
    assert!(
        store
            .renew_atomic_state_lease("alice", "old", ROOT_LEASE)
            .await
            .is_err()
    );
    assert!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some("alice"),
                admission: Some("old"),
                lease: Some(ROOT_LEASE),
                key: "cell",
            },)
            .await
            .is_err()
    );
    store
        .fork_atomic_state_at_epoch("alice", "fresh", None, B_LEASE, current)
        .await?;
    Ok(())
}

#[tokio::test]
async fn memory_acquire_does_not_recreate_missing_mirrored_lineage() -> anyhow::Result<()> {
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    store
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await?;
    install(&storage, "test-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("missing-mirror", "test-vendor"))
        .await?;
    store
        .fork_atomic_state("alice", "root", None, ROOT_LEASE)
        .await?;
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some("alice"),
                    admission: Some("root"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                0,
                Some(b"original"),
            )
            .await?
    );
    let cell = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id: &provider.id,
            data_epoch: 1,
            principal: Some("alice"),
            admission: Some("root"),
            lease: Some(ROOT_LEASE),
            key: "cell",
        })
        .await?;
    let mut tx = pool.begin_write().await?;
    sqlx::query("DELETE FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2")
        .bind("alice")
        .bind("root")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert!(matches!(
        store
            .renew_atomic_state_lease("alice", "root", ROOT_LEASE)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(
        store
            .acquire_atomic_state_lease("alice", "root", A_LEASE)
            .await
            .is_err()
    );
    assert!(matches!(
        store
            .fork_atomic_state("alice", "root", None, B_LEASE)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some("alice"),
                admission: Some("root"),
                lease: Some(ROOT_LEASE),
                key: "cell",
            },)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some("alice"),
                    admission: Some("root"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                cell.revision,
                Some(b"stale mutation"),
            )
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .checkpoint_atomic_state("alice", "root", "stale-checkpoint", ROOT_LEASE)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2",
    )
    .bind("alice")
    .bind("root")
    .fetch_one(&pool)
    .await?;
    assert_eq!(count, 0);
    Ok(())
}

#[tokio::test]
async fn memory_release_requires_mirrored_lease() -> anyhow::Result<()> {
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    store
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await?;
    store
        .fork_atomic_state("alice", "root", None, ROOT_LEASE)
        .await?;
    store
        .checkpoint_atomic_state("alice", "root", "parent", ROOT_LEASE)
        .await?;
    store
        .fork_atomic_state("alice", "child", Some("parent"), A_LEASE)
        .await?;
    for (from, to, expected) in [(A_LEASE, B_LEASE, false), (B_LEASE, A_LEASE, true)] {
        let mut tx = pool.begin_write().await?;
        let changed = sqlx::query("UPDATE vendor_atomic_leases SET lease_id=$1 WHERE principal='alice' AND admission_id='child' AND lease_id=$2")
            .bind(to).bind(from).execute(&mut *tx).await?;
        assert_eq!(changed.rows_affected(), 1);
        tx.commit().await?;
        assert_eq!(
            store
                .release_uncommitted_fork("alice", "child", "parent", A_LEASE)
                .await?,
            expected
        );
    }
    Ok(())
}

#[tokio::test]
async fn memory_fork_rejects_mismatched_mirrored_checkpoint_provenance() -> anyhow::Result<()> {
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    store
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await?;
    store
        .fork_atomic_state("alice", "root", None, ROOT_LEASE)
        .await?;
    store
        .checkpoint_atomic_state("alice", "root", "parent", ROOT_LEASE)
        .await?;
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "UPDATE vendor_atomic_checkpoints SET lease_id=$1 WHERE principal=$2 AND checkpoint_id=$3",
    )
    .bind(BOB_LEASE)
    .bind("alice")
    .bind("parent")
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    assert!(matches!(
        store
            .fork_atomic_state("alice", "wrong-lease", Some("parent"), A_LEASE)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    let mut tx = pool.begin_write().await?;
    sqlx::query("UPDATE vendor_atomic_checkpoints SET lease_id=$1, admission_id=$2 WHERE principal=$3 AND checkpoint_id=$4")
        .bind(ROOT_LEASE).bind("wrong-admission").bind("alice").bind("parent").execute(&mut *tx).await?;
    tx.commit().await?;
    assert!(matches!(
        store
            .fork_atomic_state("alice", "wrong-admission", Some("parent"), B_LEASE)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    Ok(())
}

#[tokio::test]
async fn volatile_cells_are_revoked_by_reset_uninstall_and_provider_deletion() -> anyhow::Result<()>
{
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    let volatile = super::super::volatile_state::VolatileStore::for_installation(
        &uuid::Uuid::new_v4().to_string(),
    );
    store.attach_volatile_store(volatile.clone());
    install(&storage, "test-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("volatile", "test-vendor"))
        .await?;
    let fence = store
        .open_atomic_provider_fence("test-vendor", &provider.id, 1)
        .await?;
    let guard = volatile.read().await;
    let before_reset = guard
        .open("test-vendor", &provider.id, 1, fence, "cell".into())
        .unwrap();
    assert!(
        before_reset
            .compare_exchange(0, Some(b"old".to_vec()))
            .await
            .is_ok_and(|changed| changed)
    );
    drop(guard);
    let installed = store
        .list()
        .await?
        .into_iter()
        .find(|p| p.vendor_id == "test-vendor")
        .unwrap();
    let mut replacement = installed.clone();
    replacement.revision = 2;
    store
        .install(
            &replacement,
            Some(1),
            &[ProviderReset {
                impact: DataReset {
                    provider_id: provider.id.clone(),
                    private_state: true,
                    ..DataReset::default()
                },
                expected_vendor: "test-vendor".into(),
                retained_adapter_credentials: "{}".into(),
                retained_options: "{}".into(),
            }],
        )
        .await?;
    assert!(before_reset.load().await.is_err());
    assert!(
        before_reset
            .compare_exchange(1, Some(b"late".to_vec()))
            .await
            .is_err()
    );
    let fence = store
        .open_atomic_provider_fence("test-vendor", &provider.id, 1)
        .await?;
    let guard = volatile.read().await;
    let before_uninstall = guard
        .open("test-vendor", &provider.id, 1, fence, "cell".into())
        .unwrap();
    assert_eq!(before_uninstall.load().await.unwrap().revision, 0);
    drop(guard);
    store.uninstall("test-vendor", 2).await?;
    assert!(before_uninstall.load().await.is_err());
    install(&storage, "test-vendor").await?;
    let fence = store
        .open_atomic_provider_fence("test-vendor", &provider.id, 1)
        .await?;
    let guard = volatile.read().await;
    let before_delete = guard
        .open("test-vendor", &provider.id, 1, fence, "cell".into())
        .unwrap();
    drop(guard);
    storage.providers().delete(&provider.id).await?;
    assert!(before_delete.load().await.is_err());
    assert!(
        before_delete
            .compare_exchange(0, Some(b"late".to_vec()))
            .await
            .is_err()
    );
    Ok(())
}

async fn same_epoch_reset_invalidates_absent_cell_fence(
    storage: &DynStorage,
) -> anyhow::Result<()> {
    install(storage, "reset-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("reset provider", "reset-vendor"))
        .await?;
    let store = storage.vendor_plugins();
    let (first, second) = tokio::join!(
        store.open_atomic_provider_fence("reset-vendor", &provider.id, 1),
        store.open_atomic_provider_fence("reset-vendor", &provider.id, 1),
    );
    let old = first?;
    assert_eq!(old, second?);
    assert!(matches!(
        store
            .open_atomic_provider_fence("reset-vendor", &provider.id, 2)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .open_atomic_provider_fence("wrong-vendor", &provider.id, 1)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert_eq!(
        store
            .load_atomic_state_fenced(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "reset-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "absent",
                },
                old,
            )
            .await?
            .revision,
        0
    );
    let mut next = store
        .list()
        .await?
        .into_iter()
        .find(|p| p.vendor_id == "reset-vendor")
        .unwrap();
    next.revision = 2;
    store
        .install(
            &next,
            Some(1),
            &[ProviderReset {
                impact: DataReset {
                    provider_id: provider.id.clone(),
                    private_state: true,
                    ..DataReset::default()
                },
                expected_vendor: "reset-vendor".into(),
                retained_adapter_credentials: "{}".into(),
                retained_options: "{}".into(),
            }],
        )
        .await?;
    assert!(matches!(
        store
            .load_atomic_state_fenced(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "reset-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "absent",
                },
                old,
            )
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .compare_exchange_atomic_state_fenced(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "reset-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "absent",
                },
                0,
                Some(b"late"),
                old,
            )
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    let fresh = store
        .open_atomic_provider_fence("reset-vendor", &provider.id, 1)
        .await?;
    assert_ne!(fresh, old);
    assert!(
        store
            .compare_exchange_atomic_state_fenced(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "reset-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "absent",
                },
                0,
                Some(b"fresh"),
                fresh,
            )
            .await?
    );
    Ok(())
}

async fn same_admission_checkpoint_scenario(storage: &DynStorage) -> anyhow::Result<()> {
    install(storage, "checkpoint-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("checkpoint provider", "checkpoint-vendor"))
        .await?;
    let store = storage.vendor_plugins();
    store
        .fork_atomic_state("owner", "parent", None, ROOT_LEASE)
        .await?;
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "checkpoint-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some("owner"),
                    admission: Some("parent"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                0,
                Some(b"before"),
            )
            .await?
    );
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "checkpoint-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some("owner"),
                    admission: Some("parent"),
                    lease: Some(ROOT_LEASE),
                    key: "second",
                },
                0,
                Some(b"second-before"),
            )
            .await?
    );
    store
        .acquire_atomic_state_lease("owner", "parent", A_LEASE)
        .await?;
    store
        .checkpoint_atomic_state("owner", "parent", "snapshot", A_LEASE)
        .await?;
    store
        .fork_atomic_state("owner", "child", Some("snapshot"), B_LEASE)
        .await?;
    let parent = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "checkpoint-vendor",
            provider_id: &provider.id,
            data_epoch: 1,
            principal: Some("owner"),
            admission: Some("parent"),
            lease: Some(ROOT_LEASE),
            key: "cell",
        })
        .await?;
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "checkpoint-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some("owner"),
                    admission: Some("parent"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                parent.revision,
                Some(b"after"),
            )
            .await?
    );
    let second = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "checkpoint-vendor",
            provider_id: &provider.id,
            data_epoch: 1,
            principal: Some("owner"),
            admission: Some("parent"),
            lease: Some(ROOT_LEASE),
            key: "second",
        })
        .await?;
    assert!(
        store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "checkpoint-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some("owner"),
                    admission: Some("parent"),
                    lease: Some(ROOT_LEASE),
                    key: "second",
                },
                second.revision,
                Some(b"second-after"),
            )
            .await?
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "checkpoint-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some("owner"),
                admission: Some("child"),
                lease: Some(B_LEASE),
                key: "second",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"second-before"[..])
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "checkpoint-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some("owner"),
                admission: Some("child"),
                lease: Some(B_LEASE),
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"before"[..])
    );
    let parent = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "checkpoint-vendor",
            provider_id: &provider.id,
            data_epoch: 1,
            principal: Some("owner"),
            admission: Some("parent"),
            lease: Some(ROOT_LEASE),
            key: "cell",
        })
        .await?;
    let parent_key = crate::plugin::store::AtomicStateKey {
        vendor_id: "checkpoint-vendor",
        provider_id: &provider.id,
        data_epoch: 1,
        principal: Some("owner"),
        admission: Some("parent"),
        lease: Some(ROOT_LEASE),
        key: "cell",
    };
    let (changed, checkpoint) = tokio::join!(
        store.compare_exchange_atomic_state(&parent_key, parent.revision, Some(b"concurrent"),),
        store.checkpoint_atomic_state("owner", "parent", "concurrent-snapshot", A_LEASE),
    );
    assert!(changed?);
    checkpoint?;
    store
        .fork_atomic_state(
            "owner",
            "concurrent-child",
            Some("concurrent-snapshot"),
            REOPEN_LEASE,
        )
        .await?;
    let snapshot = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "checkpoint-vendor",
            provider_id: &provider.id,
            data_epoch: 1,
            principal: Some("owner"),
            admission: Some("concurrent-child"),
            lease: Some(REOPEN_LEASE),
            key: "cell",
        })
        .await?;
    assert!(
        snapshot.payload.as_deref() == Some(&b"after"[..])
            || snapshot.payload.as_deref() == Some(&b"concurrent"[..])
    );
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "checkpoint-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some("owner"),
                admission: Some("parent"),
                lease: Some(ROOT_LEASE),
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"concurrent"[..])
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_model_turn_cursor_reopen_and_fencing() -> anyhow::Result<()> {
    use crate::plugin::execution::AtomicConversationContext;
    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let store = PluginStore::sqlite(pool.clone());
    let context = AtomicConversationContext {
        principal: "cursor-reopen".into(),
        admission_id: stravia_runtime_contract::identifier::GenerationChainId::new().into_string(),
        atomic_lease_id: stravia_runtime_contract::identifier::GenerationChainId::new()
            .into_string(),
    };
    let admission = context.admission_id.clone();
    let lease = context.atomic_lease_id.clone();
    store
        .fork_atomic_state(&context.principal, &admission, None, &lease)
        .await?;
    let legacy: Option<String> = sqlx::query_scalar("SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal=$1 AND admission_id=$2")
        .bind(&context.principal).bind(&admission).fetch_one(&pool).await?;
    assert!(legacy.is_none());
    let initial = store
        .register_model_turn(&context, "first", "a", None)
        .await?;
    assert_eq!(initial.index, 0);
    let (left, right) = tokio::join!(
        store.register_model_turn(&context, "first", "b", Some(0)),
        store.register_model_turn(&context, "first", "c", Some(0))
    );
    assert_eq!(left?.index, 0);
    assert_eq!(right?.index, 0);
    let completed = crate::plugin::atomic_lease::PendingModelTurn::Completed(
        crate::plugin::store::EffectiveProvider {
            vendor_id: "synthetic".into(),
            provider_id: "b".into(),
            oauth_connection_id: None,
        },
    );
    store
        .register_model_turns_batch(&context, std::slice::from_ref(&completed))
        .await?;
    drop(store);
    pool.close().await;
    let pool = crate::db::init_pool(directory.path()).await?;
    let store = PluginStore::sqlite(pool.clone());
    let persisted = store
        .register_model_turn(&context, "first", "a", Some(0))
        .await?;
    assert_eq!((persisted.index, persisted.mixed_providers), (0, true));
    assert_eq!(persisted.effective_provider.unwrap().provider_id, "b");
    let next = store
        .register_model_turn(&context, "second", "a", None)
        .await?;
    assert_eq!((next.index, next.mixed_providers), (1, true));
    let mut tx = pool.begin_write().await?;
    sqlx::query("UPDATE vendor_atomic_leases SET expires_at_ms=0 WHERE principal=$1 AND admission_id=$2 AND lease_id=$3")
        .bind(&context.principal).bind(&admission).bind(&lease).execute(&mut *tx).await?;
    tx.commit().await?;
    assert!(matches!(
        store
            .register_model_turn(&context, "third", "a", None)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    let mut tx = pool.begin_write().await?;
    sqlx::query("UPDATE vendor_atomic_leases SET expires_at_ms=$4 WHERE principal=$1 AND admission_id=$2 AND lease_id=$3")
        .bind(&context.principal).bind(&admission).bind(&lease).bind(chrono::Utc::now().timestamp_millis() + 120_000).execute(&mut *tx).await?;
    sqlx::query("UPDATE prompt_admission_epoch SET epoch=epoch+1 WHERE id=1")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert!(matches!(
        store
            .register_model_turns_batch(&context, &[completed])
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .register_model_turn(&context, "third", "a", None)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    Ok(())
}

async fn model_turn_cursor_scenario(storage: &DynStorage) -> anyhow::Result<()> {
    use crate::plugin::execution::AtomicConversationContext;
    let store = storage.vendor_plugins();
    install(storage, "cursor-vendor").await?;
    let provider_a = storage
        .providers()
        .create(provider("cursor a", "cursor-vendor"))
        .await?
        .id;
    let provider_b = storage
        .providers()
        .create(provider("cursor b", "cursor-vendor"))
        .await?
        .id;
    let retry_context = AtomicConversationContext {
        principal: "cursor-retry".into(),
        admission_id: stravia_runtime_contract::identifier::GenerationChainId::new().into_string(),
        atomic_lease_id: stravia_runtime_contract::identifier::GenerationChainId::new()
            .into_string(),
    };
    store
        .fork_atomic_state(
            &retry_context.principal,
            &retry_context.admission_id,
            None,
            &retry_context.atomic_lease_id,
        )
        .await?;
    assert!(matches!(
        store
            .register_model_turn(&retry_context, "old", &provider_a, Some(0))
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert_eq!(
        store
            .register_model_turn(&retry_context, "old", &provider_a, None)
            .await?
            .index,
        0
    );
    assert_eq!(
        store
            .register_model_turn(&retry_context, "new", &provider_a, None)
            .await?
            .index,
        1
    );
    assert!(matches!(
        store
            .register_model_turn(&retry_context, "new", &provider_a, Some(0))
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .register_model_turn(&retry_context, "old", &provider_a, Some(1))
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    assert!(matches!(
        store
            .register_model_turn(&retry_context, "old", &provider_a, Some(2))
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    let retry = store
        .register_model_turn(&retry_context, "old", &provider_b, Some(0))
        .await?;
    assert_eq!((retry.index, retry.mixed_providers), (0, true));
    let latest = store
        .register_model_turn(&retry_context, "new", &provider_a, Some(1))
        .await?;
    assert_eq!((latest.index, latest.mixed_providers), (1, true));
    let next = store
        .register_model_turn(&retry_context, "third", &provider_a, None)
        .await?;
    assert_eq!((next.index, next.mixed_providers), (2, true));
    let admission = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let branch = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let lease = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let branch_lease = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let context = AtomicConversationContext {
        principal: "cursor-test".into(),
        admission_id: admission.clone(),
        atomic_lease_id: lease.clone(),
    };
    let branch_context = AtomicConversationContext {
        principal: "cursor-test".into(),
        admission_id: branch.clone(),
        atomic_lease_id: branch_lease.clone(),
    };
    store
        .fork_atomic_state("cursor-test", &admission, None, &lease)
        .await?;
    let first = store
        .register_model_turn(&context, "turn-1", &provider_a, None)
        .await?;
    assert_eq!((first.index, first.mixed_providers), (0, false));
    let repeat = store
        .register_model_turn(&context, "turn-1", &provider_a, Some(0))
        .await?;
    assert_eq!((repeat.index, repeat.mixed_providers), (0, false));
    let mixed = store
        .register_model_turn(&context, "turn-1", &provider_b, Some(0))
        .await?;
    assert_eq!((mixed.index, mixed.mixed_providers), (0, true));
    assert!(mixed.effective_provider.is_none());
    let effective = crate::plugin::store::EffectiveProvider {
        vendor_id: "synthetic".into(),
        provider_id: provider_b.to_string(),
        oauth_connection_id: None,
    };
    store
        .register_model_turns_batch(
            &context,
            &[crate::plugin::atomic_lease::PendingModelTurn::Completed(
                effective.clone(),
            )],
        )
        .await?;
    store
        .checkpoint_atomic_state("cursor-test", &admission, "cursor-checkpoint", &lease)
        .await?;
    // 未提交的失败只归还自己占用的分支，保留可重新打开的 lineage。
    let fork = |id| store.fork_atomic_state("cursor-test", id, Some("cursor-checkpoint"), id);
    let release = |id| store.release_uncommitted_fork("cursor-test", id, "cursor-checkpoint", id);
    let branched = async |id: &str| -> anyhow::Result<bool> {
        let context = AtomicConversationContext {
            principal: "cursor-test".into(),
            admission_id: id.into(),
            atomic_lease_id: id.into(),
        };
        Ok(store
            .register_model_turn(&context, id, &provider_a, None)
            .await?
            .lineage_branched)
    };
    fork("failed").await?;
    assert!(release("failed").await?);
    assert!(!release("failed").await?);
    store
        .acquire_atomic_state_lease("cursor-test", "failed", "reopened")
        .await?;
    let (left, right) = tokio::join!(fork("left"), fork("right"));
    left?;
    right?;
    assert_ne!(branched("left").await?, branched("right").await?);
    assert!(release("left").await?);
    assert!(!release("left").await?);
    fork("third").await?;
    assert!(branched("third").await?);
    assert!(release("third").await?);
    assert!(release("right").await?);
    let next = store
        .register_model_turn(&context, "turn-2", &provider_a, None)
        .await?;
    assert_eq!((next.index, next.mixed_providers), (1, true));
    store
        .fork_atomic_state(
            "cursor-test",
            &branch,
            Some("cursor-checkpoint"),
            &branch_lease,
        )
        .await?;
    let inherited = store
        .register_model_turn(&branch_context, "turn-1", &provider_a, Some(0))
        .await?;
    assert_eq!(inherited.effective_provider.as_ref(), Some(&effective));
    assert_eq!(
        (
            inherited.index,
            inherited.mixed_providers,
            inherited.lineage_branched
        ),
        (0, true, false)
    );
    let advanced = store
        .register_model_turn(&branch_context, "branch-turn", &provider_b, None)
        .await?;
    assert_eq!(advanced.effective_provider.as_ref(), Some(&effective));
    assert_eq!(
        (
            advanced.index,
            advanced.mixed_providers,
            advanced.lineage_branched
        ),
        (1, true, false)
    );
    store
        .checkpoint_atomic_state("cursor-test", &branch, "child-checkpoint", &branch_lease)
        .await?;
    assert!(
        !store
            .release_uncommitted_fork("cursor-test", &branch, "cursor-checkpoint", &branch_lease)
            .await?
    );
    // Second fork from the same checkpoint must mark the new lineage as branched = true
    // across Memory, mirrored SQLite, SQLite, and PostgreSQL.
    let second_branch =
        stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let second_branch_lease =
        stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let second_branch_context = AtomicConversationContext {
        principal: "cursor-test".into(),
        admission_id: second_branch.clone(),
        atomic_lease_id: second_branch_lease.clone(),
    };
    store
        .fork_atomic_state(
            "cursor-test",
            &second_branch,
            Some("cursor-checkpoint"),
            &second_branch_lease,
        )
        .await?;
    let branched_turn = store
        .register_model_turn(
            &second_branch_context,
            "second-branch-turn",
            &provider_a,
            None,
        )
        .await?;
    assert_eq!(
        (
            branched_turn.index,
            branched_turn.mixed_providers,
            branched_turn.lineage_branched
        ),
        (1, true, true)
    );
    let original = store
        .register_model_turn(&context, "turn-2", &provider_a, Some(1))
        .await?;
    assert_eq!(
        (
            original.index,
            original.mixed_providers,
            original.lineage_branched,
            original.trajectory_epoch,
        ),
        (1, true, false, 0)
    );
    // 同供应商跨账号/跨 provider 切换与切回（B -> A -> B -> B）验证 trajectory_epoch 推进与持久化：
    // 已有生效连接为 provider_b（epoch 0）-> 切至 provider_a（epoch 1）-> 切回 provider_b（epoch 2）-> 连续 provider_b（仍 epoch 2）。
    let effective_a = crate::plugin::store::EffectiveProvider {
        vendor_id: "synthetic".into(),
        provider_id: provider_a.to_string(),
        oauth_connection_id: None,
    };
    store
        .register_model_turns_batch(
            &context,
            &[
                crate::plugin::atomic_lease::PendingModelTurn::Completed(effective_a.clone()),
                crate::plugin::atomic_lease::PendingModelTurn::Completed(effective.clone()),
                crate::plugin::atomic_lease::PendingModelTurn::Completed(effective.clone()),
            ],
        )
        .await?;
    let switched_back = store
        .read_model_turn_cursor(&context)
        .await?
        .expect("cursor persisted after A->B->A batch");
    assert_eq!(switched_back.effective_provider.as_ref(), Some(&effective));
    assert_eq!(switched_back.trajectory_epoch, 2);

    // 同一 provider 更换 oauth_connection_id 也应视为生效连接变化并递增 trajectory_epoch。
    let effective_b_oauth = crate::plugin::store::EffectiveProvider {
        vendor_id: "synthetic".into(),
        provider_id: provider_b.to_string(),
        oauth_connection_id: Some("oauth-acct-2".into()),
    };
    store
        .register_model_turns_batch(
            &context,
            &[crate::plugin::atomic_lease::PendingModelTurn::Completed(
                effective_b_oauth.clone(),
            )],
        )
        .await?;
    let oauth_switched = store
        .read_model_turn_cursor(&context)
        .await?
        .expect("cursor persisted after oauth switch");
    assert_eq!(
        oauth_switched.effective_provider.as_ref(),
        Some(&effective_b_oauth)
    );
    assert_eq!(oauth_switched.trajectory_epoch, 3);

    // checkpoint 分叉应完整继承 trajectory_epoch，并与原谱系隔离演化。
    store
        .checkpoint_atomic_state("cursor-test", &admission, "epoch-checkpoint", &lease)
        .await?;
    let epoch_branch = stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let epoch_branch_lease =
        stravia_runtime_contract::identifier::GenerationChainId::new().into_string();
    let epoch_branch_context = AtomicConversationContext {
        principal: "cursor-test".into(),
        admission_id: epoch_branch.clone(),
        atomic_lease_id: epoch_branch_lease.clone(),
    };
    store
        .fork_atomic_state(
            "cursor-test",
            &epoch_branch,
            Some("epoch-checkpoint"),
            &epoch_branch_lease,
        )
        .await?;
    let inherited_epoch = store
        .read_model_turn_cursor(&epoch_branch_context)
        .await?
        .expect("forked lineage inherits trajectory_epoch");
    assert_eq!(inherited_epoch.trajectory_epoch, 3);
    let fenced = AtomicConversationContext {
        atomic_lease_id: stravia_runtime_contract::identifier::GenerationChainId::new()
            .into_string(),
        ..context.clone()
    };
    assert!(matches!(
        store
            .register_model_turn(&fenced, "turn-3", &provider_a, None)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    Ok(())
}

#[test]
fn model_turn_cursor_json_backward_compatibility() -> anyhow::Result<()> {
    // 历史持久化 JSON（不含 trajectory_epoch）必须无缝反序列化为 trajectory_epoch == 0。
    let legacy_json = r#"{"version":1,"model_turn_id":"turn-1","index":2,"first_provider_id":"prov-a","mixed_providers":true,"effective_provider":{"vendor_id":"openai-codex","provider_id":"prov-a","oauth_connection_id":null}}"#;
    let cursor: crate::plugin::store::ModelTurnCursor = serde_json::from_str(legacy_json)?;
    assert_eq!(cursor.index, 2);
    assert_eq!(cursor.trajectory_epoch, 0);
    // trajectory_epoch == 0 序列化时省略字段，保持与历史格式兼容。
    let reencoded = serde_json::to_string(&cursor)?;
    assert!(!reencoded.contains("trajectory_epoch"));

    // 发生切换后 trajectory_epoch >= 1 持久化并完整往返。
    let upgraded_json = r#"{"version":1,"model_turn_id":"turn-2","index":3,"first_provider_id":"prov-a","mixed_providers":true,"effective_provider":{"vendor_id":"openai-codex","provider_id":"prov-b","oauth_connection_id":"conn-2"},"trajectory_epoch":2}"#;
    let upgraded: crate::plugin::store::ModelTurnCursor = serde_json::from_str(upgraded_json)?;
    assert_eq!(upgraded.trajectory_epoch, 2);
    let encoded_upgraded = serde_json::to_string(&upgraded)?;
    assert!(encoded_upgraded.contains("\"trajectory_epoch\":2"));
    Ok(())
}

#[tokio::test]
async fn memory_mirrored_batch_rejection_does_not_publish_a_partial_cursor() -> anyhow::Result<()> {
    use crate::plugin::{atomic_lease::PendingModelTurn, execution::AtomicConversationContext};
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    store
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await?;
    let context = AtomicConversationContext {
        principal: "batch".into(),
        admission_id: ROOT_LEASE.into(),
        atomic_lease_id: A_LEASE.into(),
    };
    store
        .fork_atomic_state(
            &context.principal,
            &context.admission_id,
            None,
            &context.atomic_lease_id,
        )
        .await?;
    let mut tx = pool.begin_write().await?;
    sqlx::query("CREATE TRIGGER reject_completed BEFORE UPDATE OF model_turn_cursor ON vendor_atomic_lineages WHEN json_extract(NEW.model_turn_cursor, '$.effective_provider') IS NOT NULL BEGIN SELECT RAISE(ABORT, 'reject completion'); END").execute(&mut *tx).await?;
    tx.commit().await?;
    let turns = [
        PendingModelTurn::Register {
            model_turn_id: "failed".into(),
            provider_id: "a".into(),
        },
        PendingModelTurn::Completed(EffectiveProvider {
            vendor_id: "fixture".into(),
            provider_id: "a".into(),
            oauth_connection_id: None,
        }),
    ];
    assert!(matches!(
        store.register_model_turns_batch(&context, &turns).await,
        Err(PluginStorageError::Storage)
    ));
    let persisted: Option<String> = sqlx::query_scalar(
        "SELECT model_turn_cursor FROM vendor_atomic_lineages WHERE principal='batch'",
    )
    .fetch_one(&pool)
    .await?;
    assert!(persisted.is_none());
    let cursor = store
        .register_model_turn(&context, "first", "b", None)
        .await?;
    assert_eq!(cursor.index, 0);
    assert!(!cursor.mixed_providers);
    assert!(cursor.effective_provider.is_none());
    Ok(())
}

#[tokio::test]
async fn memory_mirrored_model_turn_cursor_checkpoint() -> anyhow::Result<()> {
    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    storage
        .vendor_plugins()
        .attach_atomic_history_pool(pool, storage.prompt_admissions().as_ref())
        .await?;
    model_turn_cursor_scenario(&storage).await
}

#[tokio::test]
async fn memory_mirrored_read_model_turn_cursor_rejects_stale_mirror() -> anyhow::Result<()> {
    use crate::plugin::atomic_lease::PendingModelTurn;
    use crate::plugin::execution::AtomicConversationContext;
    use crate::plugin::store::EffectiveProvider;

    let pool = crate::test_support::migrated_sqlite_pool().await?;
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    let store = storage.vendor_plugins();
    store
        .attach_atomic_history_pool(pool.clone(), storage.prompt_admissions().as_ref())
        .await?;

    let expired_ctx = AtomicConversationContext {
        principal: "memory-mirror-cursor".into(),
        admission_id: stravia_runtime_contract::identifier::GenerationChainId::new().into_string(),
        atomic_lease_id: stravia_runtime_contract::identifier::GenerationChainId::new()
            .into_string(),
    };
    let deleted_ctx = AtomicConversationContext {
        principal: "memory-mirror-cursor".into(),
        admission_id: stravia_runtime_contract::identifier::GenerationChainId::new().into_string(),
        atomic_lease_id: stravia_runtime_contract::identifier::GenerationChainId::new()
            .into_string(),
    };

    for ctx in [&expired_ctx, &deleted_ctx] {
        store
            .fork_atomic_state(
                &ctx.principal,
                &ctx.admission_id,
                None,
                &ctx.atomic_lease_id,
            )
            .await?;
        store
            .register_model_turns_batch(
                ctx,
                &[
                    PendingModelTurn::Register {
                        model_turn_id: "turn-0".into(),
                        provider_id: "provider-a".into(),
                    },
                    PendingModelTurn::Completed(EffectiveProvider {
                        vendor_id: "base".into(),
                        provider_id: "provider-a".into(),
                        oauth_connection_id: None,
                    }),
                ],
            )
            .await?;
        let cursor = store
            .read_model_turn_cursor(ctx)
            .await?
            .expect("mirrored cursor should be readable while lease and lineage are valid");
        assert_eq!(
            cursor
                .effective_provider
                .as_ref()
                .map(|provider| provider.provider_id.as_str()),
            Some("provider-a")
        );
    }

    // 1. 镜像 SQLite 租约过期后，只读游标必须返回 StaleOperation。
    let mut tx = pool.begin_write().await?;
    sqlx::query(
        "UPDATE vendor_atomic_leases SET expires_at_ms = 0 \
         WHERE principal = $1 AND admission_id = $2 AND lease_id = $3",
    )
    .bind(&expired_ctx.principal)
    .bind(&expired_ctx.admission_id)
    .bind(&expired_ctx.atomic_lease_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    assert!(matches!(
        store.read_model_turn_cursor(&expired_ctx).await,
        Err(PluginStorageError::StaleOperation)
    ));

    // 2. 镜像 SQLite lineage 行被删除后，只读游标必须返回 StaleOperation。
    let mut tx = pool.begin_write().await?;
    sqlx::query("DELETE FROM vendor_atomic_lineages WHERE principal = $1 AND admission_id = $2")
        .bind(&deleted_ctx.principal)
        .bind(&deleted_ctx.admission_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert!(matches!(
        store.read_model_turn_cursor(&deleted_ctx).await,
        Err(PluginStorageError::StaleOperation)
    ));
    Ok(())
}

#[tokio::test]
async fn memory_atomic_state_isolation_and_lifecycle() -> anyhow::Result<()> {
    let storage: DynStorage = Arc::new(MemoryStorage::new(vec![], vec![], vec![]));
    model_turn_cursor_scenario(&storage).await?;
    same_epoch_reset_invalidates_absent_cell_fence(&storage).await?;
    same_admission_checkpoint_scenario(&storage).await?;
    scenario(storage).await
}

#[tokio::test]
async fn pg18_atomic_state_isolation_and_lifecycle() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage: DynStorage = Arc::new(crate::storage::pg18::Pg18DomainStore::new(
        db.pool().clone(),
    ));
    model_turn_cursor_scenario(&storage).await?;
    same_epoch_reset_invalidates_absent_cell_fence(&storage).await?;
    same_admission_checkpoint_scenario(&storage).await?;
    scenario(storage).await?;
    db.cleanup().await
}

#[tokio::test]
async fn pg18_admission_distinguishes_missing_checkpoint_and_stale_writers() -> anyhow::Result<()> {
    let db = stravia_core_test_support::Pg18V2TestDb::open_from_env_or_local(&[]).await?;
    let storage: DynStorage = Arc::new(crate::storage::pg18::Pg18DomainStore::new(
        db.pool().clone(),
    ));
    let store = storage.vendor_plugins();
    let epoch = storage.prompt_admissions().history_epoch().await?;
    let prompt = crate::storage::PromptAdmission {
        id: "missing-parent".into(),
        principal: "alice".into(),
        parent_id: None,
        atomic_lineage_created: true,
        ordinal: 1,
        user_turn_index: Some(1),
        dialogue_prompt_index: Some(1),
        context_window_id: None,
        context_window_index: None,
        created_at_ms: 1,
        conversation_id: "conversation".into(),
        conversation_created_at_ms: 1,
        logical_turn_id: "turn".into(),
        logical_turn_created_at_ms: 1,
        user_prompt_id: Some("turn".into()),
        user_prompt_created_at_ms: Some(1),
        history_count: 1,
        prefix_digest: "prefix".into(),
        controls_digest: "controls".into(),
    };
    for expected in [epoch, epoch + 1] {
        let error = store
            .fork_atomic_state_and_insert_prompt_admission(
                Some("gone".into()),
                ROOT_LEASE.into(),
                expected,
                prompt.clone(),
            )
            .await
            .unwrap_err();
        let error = error.downcast::<PluginStorageError>()?;
        if expected == epoch {
            assert!(matches!(error, PluginStorageError::MissingLineage));
        } else {
            assert!(matches!(error, PluginStorageError::StaleOperation));
        }
    }
    store
        .fork_atomic_state_and_insert_prompt_admission(
            None,
            ROOT_LEASE.into(),
            epoch,
            prompt.clone(),
        )
        .await?;
    sqlx::query("UPDATE vendor_atomic_leases SET expires_at='epoch' WHERE admission_id=$1")
        .bind(&prompt.id)
        .execute(db.pool().primary())
        .await?;
    let error = store
        .fork_atomic_state_and_insert_prompt_admission(None, ROOT_LEASE.into(), epoch, prompt)
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<PluginStorageError>(),
        Some(PluginStorageError::StaleOperation)
    ));
    db.cleanup().await
}

#[tokio::test]
async fn sqlite_atomic_state_isolation_and_lifecycle() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let storage: DynStorage = Arc::new(SqliteStorage::from_pool(pool));
    model_turn_cursor_scenario(&storage).await?;
    same_epoch_reset_invalidates_absent_cell_fence(&storage).await?;
    same_admission_checkpoint_scenario(&storage).await?;
    scenario(storage).await
}

#[tokio::test]
#[ignore = "requires STRAVIA_TEST_POSTGRES_URL pointing to an isolated test PostgreSQL"]
async fn postgres_atomic_operations_do_not_serialize_on_unrelated_provider() -> anyhow::Result<()> {
    let url = std::env::var("STRAVIA_TEST_POSTGRES_URL")?;
    let isolated = stravia_core_test_support::Pg18V2TestDb::clone_from_admin_url(&url, &[]).await?;
    let pool = sqlx::PgPool::from_native(isolated.pool().primary().clone());
    let result: anyhow::Result<()> = async {
        let storage: DynStorage = Arc::new(crate::storage::pg18::Pg18DomainStore::new(
            isolated.pool().clone(),
        ));
        model_turn_cursor_scenario(&storage).await?;
        same_epoch_reset_invalidates_absent_cell_fence(&storage).await?;
        same_admission_checkpoint_scenario(&storage).await?;
        install(&storage, "test-vendor").await?;
        let a = storage
            .providers()
            .create(provider("lock owner", "test-vendor"))
            .await?;
        let b = storage
            .providers()
            .create(provider("unrelated", "test-vendor"))
            .await?;
        let store = storage.vendor_plugins();
        payload_capacity_scenario(&storage, &a.id).await?;
        assert!(
            store
                .compare_exchange_atomic_state(
                    &crate::plugin::store::AtomicStateKey {
                        vendor_id: "test-vendor",
                        provider_id: &a.id,
                        data_epoch: 1,
                        principal: None,
                        admission: None,
                        lease: None,
                        key: "cell",
                    },
                    0,
                    Some(b"first"),
                )
                .await?
        );
        assert!(
            store
                .compare_exchange_atomic_state(
                    &crate::plugin::store::AtomicStateKey {
                        vendor_id: "test-vendor",
                        provider_id: &b.id,
                        data_epoch: 1,
                        principal: None,
                        admission: None,
                        lease: None,
                        key: "cell",
                    },
                    0,
                    Some(b"second"),
                )
                .await?
        );
        let (fence_a, fence_b) = tokio::join!(
            store.open_atomic_provider_fence("test-vendor", &a.id, 1),
            store.open_atomic_provider_fence("test-vendor", &b.id, 1),
        );
        let (fence_a, fence_b) = (fence_a?, fence_b?);
        // v2 的代次由 provider 独立分配。推进 A 后，B 的既有代次必须仍然有效。
        let advanced = store
            .pg18_store()?
            .advance_plugin_fence("test-vendor", &a.id, 1)
            .await?;
        assert_eq!(advanced.previous, Some(fence_a));
        assert!(advanced.current > fence_a);
        let fence_a = advanced.current;
        let mut transaction = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('provider:' || $1),hashtext($2))")
            .bind("test-vendor")
            .bind(&a.id)
            .execute(&mut *transaction)
            .await?;
        let (first, second, write_b, open_a, open_b) =
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                let cell_a = crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &a.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                };
                let cell_b = crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &b.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                };
                let other_b = crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &b.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "other",
                };
                tokio::join!(
                    store.load_atomic_state(&cell_a),
                    store.load_atomic_state(&cell_b),
                    store.compare_exchange_atomic_state(&other_b, 0, Some(b"b")),
                    store.open_atomic_provider_fence("test-vendor", &a.id, 1),
                    store.open_atomic_provider_fence("test-vendor", &b.id, 1),
                )
            })
            .await?;
        assert!(write_b?);
        assert_eq!(open_a?, fence_a);
        assert_eq!(open_b?, fence_b);
        assert_eq!(first?.payload.as_deref(), Some(&b"first"[..]));
        assert_eq!(second?.payload.as_deref(), Some(&b"second"[..]));
        transaction.rollback().await?;
        Ok(())
    }
    .await;
    isolated.cleanup().await?;
    result
}

#[tokio::test]
async fn sqlite_existing_fence_does_not_wait_for_writer() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let storage: DynStorage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    install(&storage, "fence-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("fence provider", "fence-vendor"))
        .await?;
    let store = storage.vendor_plugins();
    let fence = store
        .open_atomic_provider_fence("fence-vendor", &provider.id, 1)
        .await?;
    let mut outside = sqlx::sqlite::SqliteConnection::connect_with(&pool.connect_options()).await?;
    let mut transaction = outside.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE vendor_atomic_revision SET revision=revision WHERE id=1")
        .execute(&mut *transaction)
        .await?;
    let opened = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        store.open_atomic_provider_fence("fence-vendor", &provider.id, 1),
    )
    .await??;
    assert_eq!(opened, fence);
    transaction.rollback().await?;
    Ok(())
}

#[tokio::test]
async fn sqlite_committed_install_and_uninstall_survive_journal_cleanup_failure()
-> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let storage: DynStorage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    install(&storage, "cleanup-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("cleanup provider", "cleanup-vendor"))
        .await?;
    let store = storage.vendor_plugins();
    let old = store
        .open_atomic_provider_fence("cleanup-vendor", &provider.id, 1)
        .await?;
    // Break only the later GC query, not the install/reset transaction.
    let mut tx = pool.begin_write().await?;
    sqlx::query("ALTER TABLE vendor_atomic_boundary_facts RENAME TO unavailable_boundary_facts")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    assert!(store.sweep_atomic_journal().await.is_err());
    let mut next = store
        .list()
        .await?
        .into_iter()
        .find(|p| p.vendor_id == "cleanup-vendor")
        .unwrap();
    next.revision = 2;
    store
        .install(
            &next,
            Some(1),
            &[ProviderReset {
                impact: DataReset {
                    provider_id: provider.id.clone(),
                    private_state: true,
                    ..DataReset::default()
                },
                expected_vendor: "cleanup-vendor".into(),
                retained_adapter_credentials: "{}".into(),
                retained_options: "{}".into(),
            }],
        )
        .await?;
    assert_eq!(
        store
            .list()
            .await?
            .into_iter()
            .find(|p| p.vendor_id == "cleanup-vendor")
            .unwrap()
            .revision,
        2
    );
    assert!(matches!(
        store
            .validate_atomic_provider_fence("cleanup-vendor", &provider.id, 1, old)
            .await,
        Err(PluginStorageError::StaleOperation)
    ));
    store.uninstall("cleanup-vendor", 2).await?;
    assert!(
        !store
            .list()
            .await?
            .iter()
            .any(|p| p.vendor_id == "cleanup-vendor")
    );
    Ok(())
}

#[tokio::test]
async fn sqlite_atomic_state_survives_reopen() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let pool = crate::test_support::migrated_sqlite_file_pool(directory.path()).await?;
    let storage: DynStorage = Arc::new(SqliteStorage::from_pool(pool.clone()));
    install(&storage, "test-vendor").await?;
    let provider = storage
        .providers()
        .create(provider("persistent", "test-vendor"))
        .await?;
    assert!(
        storage
            .vendor_plugins()
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                },
                0,
                Some(b"persisted"),
            )
            .await?
    );
    let before = storage
        .vendor_plugins()
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id: &provider.id,
            data_epoch: 1,
            principal: None,
            admission: None,
            lease: None,
            key: "cell",
        })
        .await?;
    storage
        .vendor_plugins()
        .fork_atomic_state("alice", "root", None, ROOT_LEASE)
        .await?;
    assert!(
        storage
            .vendor_plugins()
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: Some("alice"),
                    admission: Some("root"),
                    lease: Some(ROOT_LEASE),
                    key: "cell",
                },
                0,
                Some(b"snapshot"),
            )
            .await?
    );
    storage
        .vendor_plugins()
        .checkpoint_atomic_state("alice", "root", "saved-checkpoint", ROOT_LEASE)
        .await?;
    drop(storage);
    pool.close().await;
    let reopened = crate::db::init_pool(directory.path()).await?;
    let store = PluginStore::sqlite(reopened);
    let after = store
        .load_atomic_state(&crate::plugin::store::AtomicStateKey {
            vendor_id: "test-vendor",
            provider_id: &provider.id,
            data_epoch: 1,
            principal: None,
            admission: None,
            lease: None,
            key: "cell",
        })
        .await?;
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.payload.as_deref(), Some(&b"persisted"[..]));
    assert!(
        !store
            .compare_exchange_atomic_state(
                &crate::plugin::store::AtomicStateKey {
                    vendor_id: "test-vendor",
                    provider_id: &provider.id,
                    data_epoch: 1,
                    principal: None,
                    admission: None,
                    lease: None,
                    key: "cell",
                },
                0,
                None,
            )
            .await?
    );
    store
        .fork_atomic_state(
            "alice",
            "after-reopen",
            Some("saved-checkpoint"),
            REOPEN_LEASE,
        )
        .await?;
    assert_eq!(
        store
            .load_atomic_state(&crate::plugin::store::AtomicStateKey {
                vendor_id: "test-vendor",
                provider_id: &provider.id,
                data_epoch: 1,
                principal: Some("alice"),
                admission: Some("after-reopen"),
                lease: Some(REOPEN_LEASE),
                key: "cell",
            },)
            .await?
            .payload
            .as_deref(),
        Some(&b"snapshot"[..])
    );
    Ok(())
}
