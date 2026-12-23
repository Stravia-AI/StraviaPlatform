//! 与设备码一样仅在单实例内短暂有效。公开申请编号与交给终端的消费凭据相互独立。
use super::{AdminPrincipal, CliError, digest, random_token, system_time_seconds};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

const TTL: Duration = Duration::from_secs(300);
const MAX_ENTRIES: usize = 1024;
const MAX_ACTIVE_PER_USER: usize = 8;

#[derive(Clone, PartialEq, Eq)]
pub struct Binding {
    operation_id: &'static str,
    target_key: String,
    project_id: String,
    canonical_body_hash: String,
}

impl Binding {
    /// 调用方先按操作的强类型契约消除别名、拒绝重复及未知字段，再绑定所有有效参数。
    pub fn new(
        operation_id: &'static str,
        target_key: String,
        project_id: String,
        mut params: Value,
    ) -> Self {
        params.sort_all_objects();
        Self {
            operation_id,
            target_key,
            project_id,
            canonical_body_hash: digest(&params.to_string()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Approved,
    Denied,
    Consumed,
}

struct Entry {
    binding: Binding,
    user_id: String,
    grant_id: String,
    credential_hash: String,
    deadline: Instant,
    expires_at: i64,
    status: Status,
    finished_at: Option<Instant>,
}

#[derive(Clone, Default)]
pub struct StepUpApproval(Arc<Mutex<HashMap<String, Entry>>>);

#[derive(Serialize)]
pub struct Prompt {
    pub id: String,
    pub requester: String,
    pub operation_id: &'static str,
    pub target_key: String,
    pub project_id: String,
    pub expires_at: i64,
    pub status: Status,
}

pub struct Issued {
    pub id: String,
    pub credential: String,
    pub expires_at: i64,
}

impl StepUpApproval {
    pub fn start(&self, user: &AdminPrincipal, binding: Binding) -> Result<Issued, CliError> {
        let mut entries = self.0.lock();
        let now = Instant::now();
        entries.retain(|_, e| e.deadline > now);
        if entries
            .values()
            .filter(|e| {
                e.user_id == user.user_id && matches!(e.status, Status::Pending | Status::Approved)
            })
            .count()
            >= MAX_ACTIVE_PER_USER
        {
            return Err(CliError::Unavailable(anyhow::anyhow!(
                "approval queue full"
            )));
        }
        // 终态仅供查询。按结束时间回收，不让早创建但刚结束的申请先消失。
        if entries.len() >= MAX_ENTRIES {
            let oldest = entries
                .iter()
                .filter_map(|(id, e)| e.finished_at.map(|at| (at, id)))
                .min_by_key(|(at, _)| *at)
                .map(|(_, id)| id.clone())
                .ok_or_else(|| CliError::Unavailable(anyhow::anyhow!("approval queue full")))?;
            entries.remove(&oldest);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let credential = format!("{id}.{}", random_token());
        let expires_at = system_time_seconds() + TTL.as_secs() as i64;
        audit(user, &binding, "requested");
        entries.insert(
            id.clone(),
            Entry {
                binding,
                user_id: user.user_id.clone(),
                grant_id: user.session_id.clone(),
                credential_hash: digest(&credential),
                deadline: now + TTL,
                expires_at,
                status: Status::Pending,
                finished_at: None,
            },
        );
        Ok(Issued {
            id,
            credential,
            expires_at,
        })
    }

    pub fn status(&self, user: &AdminPrincipal, id: &str) -> Result<Status, CliError> {
        self.0
            .lock()
            .get(id)
            .filter(|e| {
                e.user_id == user.user_id
                    && e.grant_id == user.session_id
                    && e.deadline > Instant::now()
            })
            .map(|e| e.status)
            .ok_or(CliError::Forbidden)
    }

    /// 无编号时取桌面当前最早的一条待处理申请，避免弹窗中途替换目标。
    pub fn prompt(&self, user: &AdminPrincipal, id: Option<&str>) -> Option<Prompt> {
        let entries = self.0.lock();
        let now = Instant::now();
        let (id, e) = entries
            .iter()
            .filter(|(key, e)| {
                e.user_id == user.user_id
                    && e.deadline > now
                    && id.map_or(e.status == Status::Pending, |id| id == key.as_str())
            })
            .min_by_key(|(_, e)| e.deadline)?;
        Some(Prompt {
            id: id.clone(),
            requester: user
                .username
                .clone()
                .unwrap_or_else(|| user.user_id.clone()),
            operation_id: e.binding.operation_id,
            target_key: e.binding.target_key.clone(),
            project_id: e.binding.project_id.clone(),
            expires_at: e.expires_at,
            status: e.status,
        })
    }

    pub fn decide(&self, user: &AdminPrincipal, id: &str, approved: bool) -> Result<(), CliError> {
        let mut entries = self.0.lock();
        let entry = entries
            .get_mut(id)
            .filter(|e| {
                e.user_id == user.user_id
                    && e.deadline > Instant::now()
                    && e.status == Status::Pending
            })
            .ok_or(CliError::Forbidden)?;
        entry.status = if approved {
            Status::Approved
        } else {
            entry.finished_at = Some(Instant::now());
            Status::Denied
        };
        audit(
            user,
            &entry.binding,
            if approved { "approved" } else { "denied" },
        );
        Ok(())
    }

    /// 验证与消费持有同一把锁；后续业务失败也不能恢复已消费凭据。
    pub fn consume(&self, user: &AdminPrincipal, binding: &Binding, credential: &str) -> bool {
        let mut entries = self.0.lock();
        let valid = credential
            .split_once('.')
            .and_then(|(id, _)| entries.get_mut(id))
            .is_some_and(|e| {
                if e.status != Status::Approved
                    || e.user_id != user.user_id
                    || e.grant_id != user.session_id
                    || &e.binding != binding
                    || !stravia_worker::crypto::constant_time_eq(
                        e.credential_hash.as_bytes(),
                        digest(credential).as_bytes(),
                    )
                    || e.deadline <= Instant::now()
                {
                    return false;
                }
                e.status = Status::Consumed;
                e.finished_at = Some(Instant::now());
                true
            });
        drop(entries);
        audit(user, binding, if valid { "consumed" } else { "rejected" });
        valid
    }
}

fn audit(user: &AdminPrincipal, binding: &Binding, outcome: &str) {
    tracing::info!(target:"stravia::audit",principal_user_id=%user.user_id,operation_id=binding.operation_id,target_key=%binding.target_key,project_id=%binding.project_id,outcome,"CLI step-up approval");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn user(id: &str) -> AdminPrincipal {
        AdminPrincipal {
            user_id: id.into(),
            session_id: "grant".into(),
            username: None,
            roles: vec![],
            project_scopes: None,
        }
    }
    fn binding() -> Binding {
        Binding::new(
            "reveal",
            "key-id".into(),
            "project".into(),
            json!({"a":1,"nested":{"b":true,"secret":"private-value"}}),
        )
    }
    #[test]
    fn step_up_binding_and_expiry() {
        let store = StepUpApproval::default();
        let alice = user("alice");
        let other = user("bob");
        let issued = store.start(&alice, binding()).unwrap();
        let token = &issued.credential;
        assert!(!store.consume(&alice, &binding(), token));
        assert!(store.decide(&other, &issued.id, true).is_err());
        let summary = serde_json::to_string(&store.prompt(&alice, None)).unwrap();
        assert!(!summary.contains("private-value") && !summary.contains(token));
        store.decide(&alice, &issued.id, true).unwrap();
        assert!(!store.consume(&other, &binding(), token));
        assert!(!store.consume(&alice, &binding(), &format!("{token}x")));
        for changed in [
            Binding {
                target_key: "other".into(),
                ..binding()
            },
            Binding {
                operation_id: "other",
                ..binding()
            },
            Binding {
                project_id: "other".into(),
                ..binding()
            },
            Binding::new("reveal", "key-id".into(), "project".into(), json!({"a":2})),
        ] {
            assert!(!store.consume(&alice, &changed, token));
        }
        store.0.lock().get_mut(&issued.id).unwrap().deadline = Instant::now();
        assert!(!store.consume(&alice, &binding(), token));
        assert!(store.status(&alice, &issued.id).is_err());
    }
    #[test]
    fn step_up_capacity_is_per_user_and_preserves_approved_entries() {
        let store = StepUpApproval::default();
        let alice = user("alice");
        let issue = store.start(&alice, binding()).unwrap();
        store.decide(&alice, &issue.id, true).unwrap();
        let mut bob = user("bob");
        for grant in 0..MAX_ACTIVE_PER_USER {
            bob.session_id = grant.to_string();
            store.start(&bob, binding()).unwrap();
        }
        bob.session_id = "another-grant".into();
        assert!(store.start(&bob, binding()).is_err());
        for i in MAX_ACTIVE_PER_USER + 1..MAX_ENTRIES {
            store.start(&user(&i.to_string()), binding()).unwrap();
        }
        assert!(store.start(&user("eve"), binding()).is_err());
        store
            .0
            .lock()
            .values_mut()
            .find(|entry| entry.user_id == bob.user_id)
            .unwrap()
            .deadline = Instant::now();
        store.start(&bob, binding()).unwrap();
        assert_eq!(store.0.lock().len(), MAX_ENTRIES);
        assert!(store.consume(&alice, &binding(), &issue.credential));
    }

    #[test]
    fn step_up_reclaims_oldest_terminal_when_full() {
        let store = StepUpApproval::default();
        let alice = user("alice");
        let before = Instant::now();
        let first = store.start(&alice, binding()).unwrap();
        let second = store.start(&alice, binding()).unwrap();
        store.decide(&alice, &second.id, true).unwrap();
        assert!(store.consume(&alice, &binding(), &second.credential));
        store.decide(&alice, &first.id, false).unwrap();
        for _ in 2..MAX_ENTRIES {
            let item = store.start(&alice, binding()).unwrap();
            store.decide(&alice, &item.id, false).unwrap();
        }
        {
            let mut entries = store.0.lock();
            for entry in entries.values_mut() {
                assert!(entry.finished_at.is_some());
                entry.finished_at = Some(before + Duration::from_secs(2));
            }
            entries.get_mut(&second.id).unwrap().finished_at = Some(before);
            entries.get_mut(&first.id).unwrap().finished_at = Some(before + Duration::from_secs(1));
        }
        let active = store.start(&alice, binding()).unwrap();
        assert!(store.status(&alice, &second.id).is_err());
        assert!(matches!(
            store.status(&alice, &first.id),
            Ok(Status::Denied)
        ));
        store.start(&alice, binding()).unwrap();
        assert!(store.status(&alice, &first.id).is_err());
        assert!(matches!(
            store.status(&alice, &active.id),
            Ok(Status::Pending)
        ));
        assert_eq!(store.0.lock().len(), MAX_ENTRIES);
    }

    #[test]
    fn step_up_atomic_and_terminal() {
        let store = StepUpApproval::default();
        let alice = user("alice");
        for approved in [false, true] {
            let issued = store.start(&alice, binding()).unwrap();
            store.decide(&alice, &issued.id, approved).unwrap();
            assert!(store.decide(&alice, &issued.id, true).is_err());
            let barrier = std::sync::Barrier::new(2);
            let consume = || {
                barrier.wait();
                store.consume(&alice, &binding(), &issued.credential)
            };
            std::thread::scope(|scope| {
                let a = scope.spawn(consume);
                let b = scope.spawn(consume);
                assert_eq!(
                    a.join().unwrap() as usize + b.join().unwrap() as usize,
                    approved as usize
                );
            });
            assert!(!store.consume(&alice, &binding(), &issued.credential));
        }
    }
}
