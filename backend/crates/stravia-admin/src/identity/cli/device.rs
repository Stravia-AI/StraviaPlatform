//! Server 设备申请仅在本进程短暂有效。浏览器只拿到短码和绑定当前会话的确认标识。
use super::{
    AccessToken, AdminPrincipal, CLIENT, CliAuth, CliError, CliGrant, digest, random_token,
};
use parking_lot::Mutex;
use serde::Serialize;
use std::{collections::HashMap, sync::Arc};

const LIFETIME: i64 = 600;
const INTERVAL: i64 = 5;
const MAX_REQUESTS: usize = 1024;
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// 同一 Server 的设备端和已登录浏览器必须共享这一份有界申请表。
#[derive(Clone)]
pub struct DeviceFlow {
    auth: CliAuth,
    requests: Arc<Mutex<HashMap<String, Request>>>,
}

struct Request {
    user_code: String,
    expires: i64,
    next_poll: i64,
    interval: i64,
    decision: Decision,
}

enum Decision {
    Pending,
    Approved(CliGrant),
    Denied,
}

/// 仅向申请终端返回一次。device_code 不得显示；有效期和轮询间隔单位为秒。
#[derive(Serialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    verification_uri: String,
    expires_in: i64,
    interval: i64,
}

/// 浏览器必须展示规范短码并连同确认标识一起提交，不能仅凭短码批准。
#[derive(Serialize)]
pub struct DeviceConsent {
    pub user_code: String,
    pub request_id: String,
    projects: Vec<super::CliProject>,
    username: Option<String>,
}

/// 只有等待和降速允许继续轮询；其余错误应终止本次登录。
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    #[error("authorization_pending")]
    Pending,
    #[error("slow_down")]
    SlowDown,
    #[error("access_denied")]
    Denied,
    #[error("expired_token")]
    Expired,
    #[error("temporarily_unavailable")]
    Full,
    #[error(transparent)]
    Auth(#[from] CliError),
}

fn short_code() -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut bytes = [0_u8; 10];
    rand::fill(&mut bytes);
    let mut code = String::with_capacity(11);
    for (i, byte) in bytes.into_iter().enumerate() {
        if i == 5 {
            code.push('-');
        }
        code.push(ALPHABET[usize::from(byte & 31)] as char);
    }
    code
}

fn confirmation(key: &str, user: &AdminPrincipal) -> String {
    digest(&format!("{key}\0{}\0{}", user.user_id, user.session_id))
}

impl DeviceFlow {
    /// 创建独立的 Server 申请表；已签发授权由传入的 CliAuth 管理。
    pub fn new(auth: CliAuth) -> Self {
        Self {
            auth,
            requests: Arc::default(),
        }
    }

    /// 只为固定客户端申请，验证页使用宿主已校验的外部 Origin。容量耗尽不驱逐有效请求。
    pub fn start(&self, client: &str, origin: &str) -> Result<DeviceCode, DeviceError> {
        if client != CLIENT {
            return Err(CliError::InvalidRequest.into());
        }
        let device_code = random_token();
        let mut requests = self.requests.lock();
        let now = (self.auth.clock)();
        requests.retain(|_, request| request.expires > now);
        if requests.len() >= MAX_REQUESTS {
            return Err(DeviceError::Full);
        }
        let user_code = loop {
            let code = short_code();
            if !requests.values().any(|r| r.user_code == code) {
                break code;
            }
        };
        requests.insert(
            digest(&device_code),
            Request {
                user_code: user_code.clone(),
                expires: now + LIFETIME,
                next_poll: now,
                interval: INTERVAL,
                decision: Decision::Pending,
            },
        );
        Ok(DeviceCode {
            device_code,
            user_code,
            verification_uri: format!("{origin}/cli/authorize?device"),
            expires_in: LIFETIME,
            interval: INTERVAL,
        })
    }

    /// 已认证用户输入短码后查看项目；未知、已处理和过期请求均不能确认。
    pub async fn verify(
        &self,
        user: &AdminPrincipal,
        code: &str,
    ) -> Result<DeviceConsent, CliError> {
        let code = code.trim();
        let (user_code, request_id) = {
            let requests = self.requests.lock();
            let now = (self.auth.clock)();
            let (key, request) = requests
                .iter()
                .find(|(_, r)| {
                    r.expires > now
                        && matches!(r.decision, Decision::Pending)
                        && r.user_code.eq_ignore_ascii_case(code)
                })
                .ok_or(CliError::InvalidGrant)?;
            (request.user_code.clone(), confirmation(key, user))
        };
        Ok(DeviceConsent {
            user_code,
            request_id,
            projects: self.auth.accessible_projects(user).await?,
            username: user.username.clone(),
        })
    }

    /// 仅接受同一申请和登录会话的首次决定；权限检查期间不持锁，提交时再次检查期限。
    pub async fn decide(
        &self,
        user: &AdminPrincipal,
        code: &str,
        request_id: &str,
        approved: bool,
        project_id: Option<String>,
    ) -> Result<(), CliError> {
        let decision = if approved {
            Decision::Approved(self.auth.approved_grant(user, project_id).await?)
        } else {
            Decision::Denied
        };
        let mut requests = self.requests.lock();
        let now = (self.auth.clock)();
        let (_, request) = requests
            .iter_mut()
            .find(|(key, r)| {
                r.expires > now
                    && matches!(r.decision, Decision::Pending)
                    && r.user_code == code
                    && confirmation(key, user) == request_id
            })
            .ok_or(CliError::InvalidGrant)?;
        request.decision = decision;
        Ok(())
    }

    /// 仅持有设备凭据者可领取。先原子取走批准结果，再走共用的一次性授权码签发和兑换。
    pub async fn poll(
        &self,
        client: &str,
        grant_type: &str,
        device_code: &str,
    ) -> Result<AccessToken, DeviceError> {
        if client != CLIENT || grant_type != DEVICE_GRANT || device_code.len() != 43 {
            return Err(CliError::InvalidRequest.into());
        }
        let key = digest(device_code);
        let grant = {
            let mut requests = self.requests.lock();
            let now = (self.auth.clock)();
            let request = requests
                .get_mut(&key)
                .filter(|r| r.expires > now)
                .ok_or(DeviceError::Expired)?;
            match request.decision {
                Decision::Pending => {
                    if now < request.next_poll {
                        request.interval += 5;
                        request.next_poll = now + request.interval;
                        return Err(DeviceError::SlowDown);
                    }
                    request.next_poll = now + request.interval;
                    return Err(DeviceError::Pending);
                }
                Decision::Denied => return Err(DeviceError::Denied),
                Decision::Approved(_) => {}
            }
            let Some(Request {
                decision: Decision::Approved(grant),
                ..
            }) = requests.remove(&key)
            else {
                unreachable!("approved request held under the same lock")
            };
            grant
        };
        // 用设备凭据摘要和独立的 grant URI 绑定内部授权码，不生成或访问回跳地址。
        let code = self.auth.save_code(&grant, &key, DEVICE_GRANT).await?;
        Ok(self.auth.exchange_code(&code, &key, DEVICE_GRANT).await?)
    }
}
