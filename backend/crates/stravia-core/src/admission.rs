use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;

use crate::error::GatewayError;
use stravia_runtime_contract::Principal;

const WINDOW: Duration = Duration::from_secs(60);

/// 单实例入口 RPM。用户与 Principal 各有独立窗口，结束或取消不返还额度。
pub struct PrincipalAdmission {
    state: Mutex<HashMap<String, PrincipalWindow>>,
    users: Mutex<HashMap<String, PrincipalWindow>>,
}

/// 已配置跨项目上限的个人所有者。仅用于限流，不替代推理 Principal。
pub(crate) struct UserRpm<'a> {
    pub id: &'a str,
    pub limit: i32,
}

struct PrincipalWindow {
    limit: Option<i32>,
    starts: VecDeque<(Instant, u64)>,
}

/// 同一预留跨三层使用同一序号。同一时刻的并发请求和重建后的窗口不能相互退款。
#[must_use]
pub(crate) struct RootReservation(Option<Box<dyn FnOnce() + Send + Sync>>);

impl RootReservation {
    pub(crate) fn commit(mut self) {
        self.0 = None;
    }
}

impl Drop for RootReservation {
    fn drop(&mut self) {
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

/// 单实例 Project RPM：与 PrincipalAdmission 对称，按 `project_id` 限制聚合入口流量。
pub struct ProjectAdmission {
    state: Mutex<HashMap<String, PrincipalWindow>>,
}

impl ProjectAdmission {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
        }
    }

    pub fn set_limit(&self, project_id: &str, rpm_limit: Option<i32>) {
        let mut state = self.state.lock();
        if let Some(window) = state.get_mut(project_id) {
            if window.limit.is_none() || rpm_limit.is_none() {
                window.starts.clear();
            }
            window.limit = rpm_limit;
        } else {
            state.insert(
                project_id.to_owned(),
                PrincipalWindow {
                    limit: rpm_limit,
                    starts: VecDeque::new(),
                },
            );
        }
    }

    pub fn remove_project(&self, project_id: &str) {
        self.state.lock().remove(project_id);
    }

    pub fn retain_projects(&self, active_ids: &std::collections::HashSet<String>) {
        self.state.lock().retain(|id, _| active_ids.contains(id));
    }
}

impl PrincipalAdmission {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
            users: Mutex::new(HashMap::new()),
        }
    }

    /// 仅在持久化解除上限后丢弃旧窗口；调整正数上限保留已经准入的记录。
    pub fn clear_user_window(&self, user_id: &str) {
        self.users.lock().remove(user_id);
    }

    pub fn set_limit(&self, principal_id: &str, rpm_limit: Option<i32>) {
        let mut state = self.state.lock();
        if let Some(window) = state.get_mut(principal_id) {
            // 不限期间没有可重建的历史；受限数值调整保留已准入窗口。
            if window.limit.is_none() || rpm_limit.is_none() {
                window.starts.clear();
            }
            window.limit = rpm_limit;
        } else {
            state.insert(
                principal_id.to_owned(),
                PrincipalWindow {
                    limit: rpm_limit,
                    starts: VecDeque::new(),
                },
            );
        }
    }

    pub fn remove_principal(&self, principal_id: &str) {
        self.state.lock().remove(principal_id);
    }

    pub fn retain_principals(&self, active_ids: &std::collections::HashSet<String>) {
        self.state.lock().retain(|id, _| active_ids.contains(id));
    }

    #[cfg(test)]
    pub(crate) fn acquire(
        &self,
        principal: &Principal,
        rpm_limit: Option<i32>,
    ) -> Result<(), GatewayError> {
        if rpm_limit.is_none() {
            return Ok(());
        }
        let mut state = self.state.lock();
        let window = state
            .entry(principal.api_key_id().unwrap().to_owned())
            .or_insert_with(|| PrincipalWindow {
                limit: rpm_limit,
                starts: VecDeque::new(),
            });
        let now = Instant::now();
        window
            .check(rpm_limit, now)
            .map_err(|retry_after_secs| GatewayError::PrincipalRpmExceeded { retry_after_secs })?;
        window.starts.push_back((now, 0));
        Ok(())
    }

    pub(crate) fn reserve_with_project(
        self: &Arc<Self>,
        projects: &Arc<ProjectAdmission>,
        project_id: &str,
        project_limit: Option<i32>,
        principal: &Principal,
        key_limit: Option<i32>,
        user: Option<UserRpm<'_>>,
    ) -> Result<RootReservation, GatewayError> {
        let owner = user.as_ref().map(|u| u.id.to_owned());
        let Some(seq) = self.record(
            projects,
            project_id,
            project_limit,
            principal,
            key_limit,
            user,
        )?
        else {
            return Ok(RootReservation(None));
        };
        let projects = Arc::clone(projects);
        let keys = Arc::clone(self);
        let project = project_id.to_owned();
        let key = principal.api_key_id().map(str::to_owned);
        Ok(RootReservation(Some(Box::new(move || {
            // 与预留顺序一致，不跨 await 持锁。
            let mut projects = projects.state.lock();
            let mut principals = keys.state.lock();
            let mut users = keys.users.lock();
            for window in [
                projects.get_mut(&project),
                key.and_then(|id| principals.get_mut(&id)),
                owner.and_then(|id| users.get_mut(&id)),
            ]
            .into_iter()
            .flatten()
            {
                window.starts.retain(|entry| entry.1 != seq);
            }
        }))))
    }

    pub(crate) fn acquire_with_project(
        &self,
        project_admission: &ProjectAdmission,
        project_id: &str,
        project_rpm_limit: Option<i32>,
        principal: &Principal,
        principal_rpm_limit: Option<i32>,
        user: Option<UserRpm<'_>>,
    ) -> Result<(), GatewayError> {
        self.record(
            project_admission,
            project_id,
            project_rpm_limit,
            principal,
            principal_rpm_limit,
            user,
        )
        .map(|_| ())
    }

    /// 所有适用层均通过后才记录同一个根请求。共享 Key 没有个人窗口。
    fn record(
        &self,
        project_admission: &ProjectAdmission,
        project_id: &str,
        project_rpm_limit: Option<i32>,
        principal: &Principal,
        principal_rpm_limit: Option<i32>,
        user: Option<UserRpm<'_>>,
    ) -> Result<Option<u64>, GatewayError> {
        if project_rpm_limit.is_none() && principal_rpm_limit.is_none() && user.is_none() {
            return Ok(None);
        }
        // 固定加锁顺序，在锁内采时保证并发请求按时间入队。
        let mut projects = project_admission.state.lock();
        let mut keys = self.state.lock();
        let mut users = user.map(|user| (self.users.lock(), user));
        let now = Instant::now();
        let project = PrincipalWindow::checked(&mut projects, project_id, project_rpm_limit, now)
            .map_err(|retry_after_secs| GatewayError::ProjectRpmExceeded {
            retry_after_secs,
        })?;
        let key = match principal.api_key_id() {
            Some(id) => PrincipalWindow::checked(&mut keys, id, principal_rpm_limit, now).map_err(
                |retry_after_secs| GatewayError::PrincipalRpmExceeded { retry_after_secs },
            )?,
            None => None,
        };
        let owner = match &mut users {
            Some((windows, user)) => {
                PrincipalWindow::checked(windows, user.id, Some(user.limit), now).map_err(
                    |retry_after_secs| GatewayError::UserRpmExceeded { retry_after_secs },
                )?
            }
            None => None,
        };
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        for window in [project, key, owner].into_iter().flatten() {
            window.starts.push_back((now, seq));
        }
        Ok(Some(seq))
    }
}

impl PrincipalWindow {
    fn checked<'a>(
        state: &'a mut HashMap<String, Self>,
        id: &str,
        limit: Option<i32>,
        now: Instant,
    ) -> Result<Option<&'a mut Self>, u64> {
        if limit.is_none() {
            return Ok(None);
        }
        if !state.contains_key(id) {
            state.insert(
                id.to_owned(),
                Self {
                    limit,
                    starts: VecDeque::new(),
                },
            );
        }
        let window = state.get_mut(id).expect("window was just initialized");
        window.check(limit, now)?;
        Ok(Some(window))
    }

    fn check(&mut self, effective_limit: Option<i32>, now: Instant) -> Result<(), u64> {
        let Some(limit) = effective_limit else {
            return Ok(());
        };
        let Ok(limit) = usize::try_from(limit)
            .map_err(|_| ())
            .and_then(|v| if v > 0 { Ok(v) } else { Err(()) })
        else {
            return Err(1);
        };
        while self
            .starts
            .front()
            .is_some_and(|start| now.duration_since(start.0) >= WINDOW)
        {
            self.starts.pop_front();
        }
        if self.starts.len() >= limit {
            // 降低限额后可能需要多个旧记录离窗，不能只提示最老记录的时间。
            let expires = self.starts[self.starts.len() - limit].0 + WINDOW;
            let remaining = expires.duration_since(now);
            let retry_after_secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            return Err(retry_after_secs);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_honors_dynamically_tightened_rpm_limit() {
        let admission = PrincipalAdmission::new();
        let principal = Principal::new("key-1");
        admission.set_limit(principal.api_key_id().unwrap(), Some(10));

        admission.acquire(&principal, Some(1)).unwrap();
        let err = admission.acquire(&principal, Some(1)).unwrap_err();
        assert!(matches!(err, GatewayError::PrincipalRpmExceeded { .. }));

        // 非收紧请求仍可使用原限额
        admission.acquire(&principal, Some(10)).unwrap();
    }

    #[test]
    fn acquire_honors_tightening_after_relaxed_window_creation() {
        let admission = PrincipalAdmission::new();
        let principal = Principal::new("key-2");

        admission.acquire(&principal, Some(5)).unwrap();
        let err = admission.acquire(&principal, Some(1)).unwrap_err();
        assert!(matches!(err, GatewayError::PrincipalRpmExceeded { .. }));
    }

    #[tokio::test(start_paused = true)]
    async fn user_rpm_releases_each_root_at_sixty_seconds_and_isolates_owners() {
        let keys = PrincipalAdmission::new();
        let projects = ProjectAdmission::new();
        let admit = |owner: &str, project: &str, key: &str| {
            keys.acquire_with_project(
                &projects,
                project,
                None,
                &Principal::new(key),
                None,
                Some(UserRpm {
                    id: owner,
                    limit: 2,
                }),
            )
        };
        admit("alice", "a", "a1").unwrap();
        tokio::time::advance(Duration::from_secs(20)).await;
        admit("alice", "b", "b1").unwrap();
        admit("bob", "a", "a2").unwrap();
        tokio::time::advance(Duration::from_millis(39_999)).await;
        assert!(matches!(
            admit("alice", "a", "a1"),
            Err(GatewayError::UserRpmExceeded {
                retry_after_secs: 1
            })
        ));
        tokio::time::advance(Duration::from_millis(1)).await;
        admit("alice", "b", "b1").unwrap();
        assert!(matches!(
            admit("alice", "a", "a1"),
            Err(GatewayError::UserRpmExceeded {
                retry_after_secs: 20
            })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn rollback_only_releases_the_reserved_root_across_all_layers() {
        let keys = Arc::new(PrincipalAdmission::new());
        let projects = Arc::new(ProjectAdmission::new());
        let key = Principal::new("key");
        let reserve = || {
            keys.reserve_with_project(
                &projects,
                "project",
                Some(2),
                &key,
                Some(2),
                Some(UserRpm {
                    id: "owner",
                    limit: 2,
                }),
            )
        };
        let pending = reserve().unwrap();
        reserve().unwrap().commit();
        assert!(matches!(
            reserve(),
            Err(GatewayError::ProjectRpmExceeded { .. })
        ));
        drop(pending);
        let slot = reserve().unwrap();
        drop(slot);
        assert!(matches!(
            keys.acquire(&key, Some(1)),
            Err(GatewayError::PrincipalRpmExceeded { .. })
        ));
        assert!(matches!(
            keys.acquire_with_project(&projects, "project", Some(1), &key, None, None),
            Err(GatewayError::ProjectRpmExceeded { .. })
        ));
        assert!(matches!(
            keys.acquire_with_project(
                &projects,
                "other",
                None,
                &key,
                None,
                Some(UserRpm {
                    id: "owner",
                    limit: 1
                })
            ),
            Err(GatewayError::UserRpmExceeded { .. })
        ));
    }

    #[test]
    fn dual_acquire_enforces_both_layers_atomically() {
        let principal_admission = PrincipalAdmission::new();
        let project_admission = ProjectAdmission::new();
        let key_a = Principal::new("key-a");
        let key_b = Principal::new("key-b");

        // Project limit = 2, key_a limit = 1, key_b limit = 5.
        principal_admission
            .acquire_with_project(&project_admission, "proj-1", Some(2), &key_a, Some(1), None)
            .unwrap();

        // Second call from key_a fails on Principal RPM and must NOT consume the 2nd project slot.
        let err = principal_admission
            .acquire_with_project(&project_admission, "proj-1", Some(2), &key_a, Some(1), None)
            .unwrap_err();
        assert!(matches!(err, GatewayError::PrincipalRpmExceeded { .. }));

        // key_b can still use the 2nd project slot.
        principal_admission
            .acquire_with_project(&project_admission, "proj-1", Some(2), &key_b, Some(5), None)
            .unwrap();

        // Third call from key_b fails on Project RPM.
        let err = principal_admission
            .acquire_with_project(&project_admission, "proj-1", Some(2), &key_b, Some(5), None)
            .unwrap_err();
        assert!(matches!(err, GatewayError::ProjectRpmExceeded { .. }));
    }
}
