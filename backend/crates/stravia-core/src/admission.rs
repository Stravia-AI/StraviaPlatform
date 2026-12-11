use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::time::Instant;

use crate::error::GatewayError;
use stravia_runtime_contract::Principal;

const WINDOW: Duration = Duration::from_secs(60);

/// 单实例 Principal RPM：检查与记录在同一锁内完成，结束或取消不返还额度。
pub(crate) struct PrincipalAdmission {
    state: Mutex<HashMap<String, PrincipalWindow>>,
}

struct PrincipalWindow {
    limit: Option<i32>,
    starts: VecDeque<Instant>,
}

/// 单实例 Project RPM：与 PrincipalAdmission 对称，按 `project_id` 限制聚合入口流量。
pub(crate) struct ProjectAdmission {
    state: Mutex<HashMap<String, PrincipalWindow>>,
}

impl ProjectAdmission {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn set_limit(&self, project_id: &str, rpm_limit: Option<i32>) {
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

    pub(crate) fn remove_project(&self, project_id: &str) {
        self.state.lock().remove(project_id);
    }

    pub(crate) fn retain_projects(&self, active_ids: &std::collections::HashSet<String>) {
        self.state.lock().retain(|id, _| active_ids.contains(id));
    }
}

impl PrincipalAdmission {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn set_limit(&self, principal_id: &str, rpm_limit: Option<i32>) {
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

    pub(crate) fn remove_principal(&self, principal_id: &str) {
        self.state.lock().remove(principal_id);
    }

    pub(crate) fn retain_principals(&self, active_ids: &std::collections::HashSet<String>) {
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
            .entry(principal.api_key_id().to_owned())
            .or_insert_with(|| PrincipalWindow {
                limit: rpm_limit,
                starts: VecDeque::new(),
            });
        let now = Instant::now();
        window.check(rpm_limit, now).map_err(|retry_after_secs| {
            GatewayError::PrincipalRpmExceeded { retry_after_secs }
        })?;
        window.starts.push_back(now);
        Ok(())
    }

    /// 原子校验并同时扣减 Project 与 Principal 两层 RPM 窗口；任一层超限时均不消耗另一层额度。
    pub(crate) fn acquire_with_project(
        &self,
        project_admission: &ProjectAdmission,
        project_id: &str,
        project_rpm_limit: Option<i32>,
        principal: &Principal,
        principal_rpm_limit: Option<i32>,
    ) -> Result<(), GatewayError> {
        if project_rpm_limit.is_none() && principal_rpm_limit.is_none() {
            return Ok(());
        }
        let now = Instant::now();
        let mut project_state = project_admission.state.lock();
        let mut principal_state = self.state.lock();

        if project_rpm_limit.is_some() {
            let window = project_state
                .entry(project_id.to_owned())
                .or_insert_with(|| PrincipalWindow {
                    limit: project_rpm_limit,
                    starts: VecDeque::new(),
                });
            window
                .check(project_rpm_limit, now)
                .map_err(|retry_after_secs| GatewayError::ProjectRpmExceeded {
                    retry_after_secs,
                })?;
        }
        if principal_rpm_limit.is_some() {
            let window = principal_state
                .entry(principal.api_key_id().to_owned())
                .or_insert_with(|| PrincipalWindow {
                    limit: principal_rpm_limit,
                    starts: VecDeque::new(),
                });
            window
                .check(principal_rpm_limit, now)
                .map_err(|retry_after_secs| GatewayError::PrincipalRpmExceeded {
                    retry_after_secs,
                })?;
        }

        if project_rpm_limit.is_some()
            && let Some(window) = project_state.get_mut(project_id)
        {
            window.starts.push_back(now);
        }
        if principal_rpm_limit.is_some()
            && let Some(window) = principal_state.get_mut(principal.api_key_id())
        {
            window.starts.push_back(now);
        }
        Ok(())
    }
}

impl PrincipalWindow {
    fn check(&mut self, effective_limit: Option<i32>, now: Instant) -> Result<(), u64> {
        let Some(limit) = effective_limit else {
            return Ok(());
        };
        let Ok(limit) = usize::try_from(limit).map_err(|_| ()).and_then(|v| {
            if v > 0 {
                Ok(v)
            } else {
                Err(())
            }
        }) else {
            return Err(1);
        };
        while self
            .starts
            .front()
            .is_some_and(|start| now.duration_since(*start) >= WINDOW)
        {
            self.starts.pop_front();
        }
        if self.starts.len() >= limit {
            // 降低限额后可能需要多个旧记录离窗，不能只提示最老记录的时间。
            let expires = self.starts[self.starts.len() - limit] + WINDOW;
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
        admission.set_limit(principal.api_key_id(), Some(10));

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

    #[test]
    fn dual_acquire_enforces_both_layers_atomically() {
        let principal_admission = PrincipalAdmission::new();
        let project_admission = ProjectAdmission::new();
        let key_a = Principal::new("key-a");
        let key_b = Principal::new("key-b");

        // Project limit = 2, key_a limit = 1, key_b limit = 5.
        principal_admission
            .acquire_with_project(&project_admission, "proj-1", Some(2), &key_a, Some(1))
            .unwrap();

        // Second call from key_a fails on Principal RPM and must NOT consume the 2nd project slot.
        let err = principal_admission
            .acquire_with_project(&project_admission, "proj-1", Some(2), &key_a, Some(1))
            .unwrap_err();
        assert!(matches!(err, GatewayError::PrincipalRpmExceeded { .. }));

        // key_b can still use the 2nd project slot.
        principal_admission
            .acquire_with_project(&project_admission, "proj-1", Some(2), &key_b, Some(5))
            .unwrap();

        // Third call from key_b fails on Project RPM.
        let err = principal_admission
            .acquire_with_project(&project_admission, "proj-1", Some(2), &key_b, Some(5))
            .unwrap_err();
        assert!(matches!(err, GatewayError::ProjectRpmExceeded { .. }));
    }
}
