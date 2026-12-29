use super::types::{LiveContentBlock, ObservationStream, ObservationUpdate};
use parking_lot::Mutex;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Weak},
};
use tokio::sync::watch;

const MAX_LIVE_BYTES: usize = 8 * 1024 * 1024;
#[derive(Default)]
struct Mirror {
    blocks: HashMap<String, (u64, LiveContentBlock)>,
    bytes: usize,
    next_order: u64,
    subscribers: HashMap<String, Vec<Weak<Mailbox>>>,
    gaps: HashMap<(String, String), String>,
}
#[derive(Default)]
struct MailboxQueue {
    items: VecDeque<ObservationUpdate>,
    bytes: usize,
}
impl MailboxQueue {
    fn push_back(&mut self, update: ObservationUpdate) {
        self.bytes = self.bytes.saturating_add(update_bytes(&update));
        self.items.push_back(update);
    }
    fn pop_front(&mut self) -> Option<ObservationUpdate> {
        let update = self.items.pop_front()?;
        self.bytes = self.bytes.saturating_sub(update_bytes(&update));
        Some(update)
    }
    fn clear(&mut self) {
        self.items.clear();
        self.bytes = 0;
    }
}
struct Mailbox {
    pending: Mutex<MailboxQueue>,
    signal: watch::Sender<u64>,
}
impl Mailbox {
    fn push(&self, update: ObservationUpdate) {
        let mut queue = self.pending.lock();
        let incoming_bytes = update_bytes(&update);
        if let ObservationUpdate::LiveContent(block) = &update {
            let boundary = queue
                .items
                .iter()
                .rposition(|value| {
                    matches!(value,
                        ObservationUpdate::LiveFinished { run_id, .. } if run_id == &block.run_id
                    )
                })
                .map_or(0, |index| index + 1);
            if let Some(index) = queue.items.iter().enumerate().skip(boundary).find_map(|(index, value)|
                matches!(value, ObservationUpdate::LiveContent(old) if old.block_id == block.block_id).then_some(index)
            ) {
                let replaced_bytes = update_bytes(&queue.items[index]);
                let other_bytes = queue.bytes.saturating_sub(replaced_bytes);
                if other_bytes.saturating_add(incoming_bytes) <= MAX_LIVE_BYTES {
                    queue.items[index] = update;
                    queue.bytes = other_bytes.saturating_add(incoming_bytes);
                    self.signal.send_modify(|value| *value += 1);
                    return;
                }
                queue.items.remove(index);
                queue.bytes = other_bytes;
            }
        }
        if queue.items.len() >= 256 || queue.bytes.saturating_add(incoming_bytes) > MAX_LIVE_BYTES {
            queue.clear();
            let interaction_id = match &update {
                ObservationUpdate::LiveContent(block) => block.interaction_id.clone(),
                ObservationUpdate::LiveGap { interaction_id, .. }
                | ObservationUpdate::LiveFinished { interaction_id, .. } => interaction_id.clone(),
                _ => String::new(),
            };
            queue.push_back(ObservationUpdate::LiveGap {
                interaction_id,
                run_id: String::new(),
                reason: "live_capacity".into(),
            });
        }
        queue.push_back(update);
        self.signal.send_modify(|value| *value += 1);
    }
}
fn update_bytes(update: &ObservationUpdate) -> usize {
    match update {
        ObservationUpdate::LiveContent(block) => block.text.len(),
        ObservationUpdate::LiveSnapshot { blocks } => {
            blocks.iter().map(|block| block.text.len()).sum()
        }
        _ => 0,
    }
}
pub(super) struct LiveState {
    mirror: Mutex<Mirror>,
    shutdown: stravia_runtime_contract::CancellationToken,
}

impl Default for LiveState {
    fn default() -> Self {
        Self {
            mirror: Mutex::new(Mirror::default()),
            shutdown: stravia_runtime_contract::CancellationToken::new(),
        }
    }
}

impl LiveState {
    pub(super) fn close(&self) {
        self.shutdown.cancel();
    }

    pub(super) fn subscribe(&self, interaction: String) -> ObservationStream {
        if self.shutdown.is_cancelled() {
            return Box::pin(futures::stream::empty());
        }
        let (signal, receiver) = watch::channel(0);
        let mailbox = Arc::new(Mailbox {
            pending: Mutex::new(MailboxQueue::default()),
            signal,
        });
        {
            let mut mirror = self.mirror.lock();
            mirror.subscribers.retain(|_, subscribers| {
                subscribers.retain(|weak| weak.strong_count() > 0);
                !subscribers.is_empty()
            });
            mailbox
                .pending
                .lock()
                .push_back(ObservationUpdate::LiveSnapshot {
                    blocks: ordered(&mirror, Some(&interaction)),
                });
            let mut gaps: Vec<_> = mirror
                .gaps
                .iter()
                .filter(|((id, _), _)| id == &interaction)
                .collect();
            gaps.sort_unstable_by(|((_, left), _), ((_, right), _)| left.cmp(right));
            for ((interaction_id, run_id), reason) in gaps {
                mailbox
                    .pending
                    .lock()
                    .push_back(ObservationUpdate::LiveGap {
                        interaction_id: interaction_id.clone(),
                        run_id: run_id.clone(),
                        reason: reason.clone(),
                    });
            }
            mirror
                .subscribers
                .entry(interaction)
                .or_default()
                .push(Arc::downgrade(&mailbox));
        }
        let shutdown = self.shutdown.clone();
        Box::pin(futures::stream::unfold(
            (mailbox, receiver, shutdown),
            |(mailbox, mut receiver, shutdown)| async move {
                loop {
                    if shutdown.is_cancelled() {
                        return None;
                    }
                    receiver.borrow_and_update();
                    let next = mailbox.pending.lock().pop_front();
                    if let Some(update) = next {
                        return Some((update, (mailbox, receiver, shutdown)));
                    }
                    tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => return None,
                        changed = receiver.changed() => {
                            if changed.is_err() {
                                return None;
                            }
                        }
                    }
                }
            },
        ))
    }
    pub(super) fn emit(&self, update: ObservationUpdate) {
        let interaction = match &update {
            ObservationUpdate::LiveContent(block) => &block.interaction_id,
            ObservationUpdate::LiveGap { interaction_id, .. }
            | ObservationUpdate::LiveFinished { interaction_id, .. } => interaction_id,
            ObservationUpdate::Event(_)
            | ObservationUpdate::Change(_)
            | ObservationUpdate::ResetRequired { .. }
            | ObservationUpdate::LiveSnapshot { .. } => return,
        };
        let mut mirror = self.mirror.lock();
        match &update {
            ObservationUpdate::LiveGap {
                interaction_id,
                run_id,
                reason,
            } => {
                mirror
                    .gaps
                    .insert((interaction_id.clone(), run_id.clone()), reason.clone());
            }
            ObservationUpdate::LiveFinished {
                interaction_id,
                run_id,
            } => {
                mirror
                    .gaps
                    .remove(&(interaction_id.clone(), run_id.clone()));
            }
            ObservationUpdate::LiveContent(_)
            | ObservationUpdate::Event(_)
            | ObservationUpdate::Change(_)
            | ObservationUpdate::ResetRequired { .. }
            | ObservationUpdate::LiveSnapshot { .. } => {}
        }
        if let Some(subscribers) = mirror.subscribers.get_mut(interaction) {
            subscribers.retain(|weak| {
                if let Some(mailbox) = weak.upgrade() {
                    mailbox.push(update.clone());
                    true
                } else {
                    false
                }
            });
        }
    }
    pub(super) fn publish(&self, id: &str) {
        let mirror = self.mirror.lock();
        let Some((_, block)) = mirror.blocks.get(id) else {
            return;
        };
        if let Some(subscribers) = mirror.subscribers.get(&block.interaction_id) {
            for mailbox in subscribers.iter().filter_map(Weak::upgrade) {
                mailbox.push(ObservationUpdate::LiveContent(block.clone()));
            }
        }
    }
    pub(super) fn invalidate(&self, interactions: &[String]) {
        let mut mirror = self.mirror.lock();
        mirror
            .blocks
            .retain(|_, (_, block)| !interactions.contains(&block.interaction_id));
        mirror
            .gaps
            .retain(|(interaction, _), _| !interactions.contains(interaction));
        mirror.bytes = mirror
            .blocks
            .values()
            .map(|(_, block)| block.text.len())
            .sum();
        for interaction in interactions {
            if let Some(subscribers) = mirror.subscribers.get(interaction) {
                for mailbox in subscribers.iter().filter_map(Weak::upgrade) {
                    mailbox.pending.lock().clear();
                    mailbox.push(ObservationUpdate::LiveSnapshot { blocks: Vec::new() });
                    mailbox.push(ObservationUpdate::LiveGap {
                        interaction_id: interaction.clone(),
                        run_id: String::new(),
                        reason: "history_invalidated".into(),
                    });
                }
            }
        }
    }
    pub(super) fn replace(&self, block: LiveContentBlock) -> bool {
        let mut mirror = self.mirror.lock();
        let previous = mirror
            .blocks
            .get(&block.block_id)
            .map_or(0, |(_, value)| value.text.len());
        let bytes = mirror.bytes - previous + block.text.len();
        if bytes > MAX_LIVE_BYTES {
            return false;
        }
        mirror.bytes = bytes;
        let order = if let Some((order, _)) = mirror.blocks.get(&block.block_id) {
            *order
        } else {
            let order = mirror.next_order;
            mirror.next_order += 1;
            order
        };
        mirror.blocks.insert(block.block_id.clone(), (order, block));
        true
    }
    pub(super) fn append(&self, id: &str, text: &str, revision: u64) -> bool {
        let mut mirror = self.mirror.lock();
        if mirror.bytes.saturating_add(text.len()) > MAX_LIVE_BYTES {
            return false;
        }
        let Some((_, block)) = mirror.blocks.get_mut(id) else {
            return false;
        };
        block.text.push_str(text);
        block.revision = revision;
        mirror.bytes += text.len();
        true
    }
    pub(super) fn remove(&self, id: &str) {
        let mut mirror = self.mirror.lock();
        if let Some((_, block)) = mirror.blocks.remove(id) {
            mirror.bytes -= block.text.len();
        }
    }
}

fn ordered(mirror: &Mirror, interaction: Option<&str>) -> Vec<LiveContentBlock> {
    let mut blocks: Vec<_> = mirror
        .blocks
        .values()
        .filter(|(_, block)| interaction.is_none_or(|id| block.interaction_id == id))
        .collect();
    blocks.sort_unstable_by_key(|(order, _)| *order);
    blocks.into_iter().map(|(_, block)| block.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn block(interaction: &str, revision: u64, text: &str) -> LiveContentBlock {
        LiveContentBlock {
            block_id: format!("{interaction}-block"),
            interaction_id: interaction.into(),
            run_id: format!("{interaction}-run"),
            kind: "client_visible_content_delta".into(),
            model_turn_id: None,
            attempt_id: None,
            occurred_at: 1,
            receive_order: None,
            revision,
            text: text.into(),
        }
    }

    #[tokio::test]
    #[ignore = "requires private PostgreSQL 18 cluster"]
    async fn pg18_writer_falls_back_for_active_day_and_invalidates_after_drop() -> anyhow::Result<()>
    {
        use crate::interaction_observation::InteractionObservation;
        use stravia_runtime_contract::replica_lease::{
            ReplicaLease, ReplicaLeaseRegistration, ReplicaRole,
        };
        let dir = tempfile::tempdir()?;
        let (_template, db) = crate::test_db::pg18().await?;
        let pool = sqlx::PgPool::from_native(db.pool().primary().clone());
        let observation = InteractionObservation::new(
            None,
            Some(pool.clone()),
            dir.path().to_path_buf(),
            crate::history_retention::HistoryRetention::new(1),
            false,
            crate::test_db::noop_generations(),
        )
        .await;
        let lease = db.pool().replica_lease(ReplicaLeaseRegistration::new(
            "writer",
            ReplicaRole::Gateway,
        ));
        lease.acquire().await?;
        let now = chrono::Utc::now();
        let day = now.date_naive().pred_opt().unwrap();
        sqlx::query("INSERT INTO interaction_observations(partition_day,id,principal,root_id,root_run_id,first_route_id,status,started_at,last_active_at)
            SELECT $1,id,'reader',id,id,'route',status,$1::date,$1::date FROM (VALUES ('old','completed'),('active','running')) AS t(id,status)")
            .bind(day).execute(&pool).await?;
        observation
            .inner
            .live_content
            .replace(block("active", 1, "body"));
        let maintain = || {
            observation.maintain_partitions(
                db.pool(),
                &lease,
                now + chrono::TimeDelta::days(1),
                std::num::NonZeroU32::MIN,
            )
        };
        maintain().await?;
        let mut stream = observation.subscribe_live("active".into());
        assert!(
            matches!(stream.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.len()==1)
        );
        let rows = observation
            .purge_history(Some(now.timestamp_millis()))
            .await?;
        assert_eq!(rows.deleted_interactions, 1);
        sqlx::query("UPDATE interaction_observations SET status='completed' WHERE id='active'")
            .execute(&pool)
            .await?;
        // 更早的一天被独立读者占用，不应打断后续日期的清理和 live 失效。
        let earlier = day.pred_opt().unwrap();
        for spec in stravia_db::CE_DAILY_PARTITION_SPECS {
            db.pool()
                .partition_maintainer()
                .ensure_import_partitions(spec, &[earlier])
                .await?;
        }
        let mut reader = pool.begin().await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT 1 FROM observation_events_p{} LIMIT 1",
            earlier.format("%Y%m%d")
        )))
        .execute(&mut *reader)
        .await?;
        let busy = maintain().await.unwrap_err();
        assert!(busy.to_string().contains("55P03"), "{busy}");
        reader.rollback().await?;
        assert!(
            matches!(observation.subscribe_live("active".into()).next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.is_empty())
        );
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NULL")
                .bind(format!(
                    "interaction_observations_p{}",
                    day.format("%Y%m%d")
                ))
                .fetch_one(&pool)
                .await?
        );
        lease.release().await?;
        observation.shutdown().await;
        db.cleanup().await?;
        Ok(())
    }

    #[tokio::test]
    async fn scoped_snapshot_and_slow_consumer_receive_latest_without_unrelated_body() {
        let state = LiveState::default();
        state.replace(block("a", 1, "first"));
        state.replace(block("b", 1, "private-b"));
        let mut a = state.subscribe("a".into());
        let mut b = state.subscribe("b".into());
        assert!(
            matches!(a.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.len() == 1 && blocks[0].text == "first")
        );
        assert!(
            matches!(b.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.len() == 1 && blocks[0].text == "private-b")
        );
        for revision in 2..=300 {
            state.replace(block("a", revision, &format!("latest-{revision}")));
            state.publish("a-block");
        }
        state.replace(block("b", 2, "b-only"));
        state.publish("b-block");
        state.emit(ObservationUpdate::LiveFinished {
            interaction_id: "a".into(),
            run_id: "a-run".into(),
        });
        state.replace(block("a", 301, "late-revision"));
        state.publish("a-block");
        assert!(
            matches!(a.next().await, Some(ObservationUpdate::LiveContent(block)) if block.revision == 300 && block.text == "latest-300")
        );
        assert!(
            matches!(a.next().await, Some(ObservationUpdate::LiveFinished { run_id, .. }) if run_id == "a-run")
        );
        assert!(
            matches!(a.next().await, Some(ObservationUpdate::LiveContent(block)) if block.revision == 301 && block.text == "late-revision")
        );
        assert!(
            matches!(b.next().await, Some(ObservationUpdate::LiveContent(block)) if block.text == "b-only")
        );
    }

    #[tokio::test]
    async fn subscription_sees_current_unpublished_append_and_invalidation_discards_pending_body() {
        let state = LiveState::default();
        state.replace(block("a", 1, "head"));
        assert!(state.append("a-block", " tail", 2));
        let mut stream = state.subscribe("a".into());
        assert!(
            matches!(stream.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks[0].text == "head tail" && blocks[0].revision == 2)
        );
        state.publish("a-block");
        state.invalidate(&["a".into()]);
        assert!(
            matches!(stream.next().await, Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.is_empty())
        );
        assert!(
            matches!(stream.next().await, Some(ObservationUpdate::LiveGap { reason, .. }) if reason == "history_invalidated")
        );
    }

    #[tokio::test]
    async fn close_terminates_active_and_subsequent_subscriptions() {
        let state = LiveState::default();
        let mut active = state.subscribe("a".into());
        assert!(matches!(
            active.next().await,
            Some(ObservationUpdate::LiveSnapshot { blocks }) if blocks.is_empty()
        ));
        state.close();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(1), active.next())
            .await
            .expect("live subscription must end promptly on close");
        assert!(ended.is_none());

        let mut subsequent = state.subscribe("a".into());
        assert!(subsequent.next().await.is_none());
    }
}
