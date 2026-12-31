use serde_json::Value;
use std::fmt;

/// 业务分类由失败来源决定，不从文案或公开错误码推断。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdminErrorKind {
    Invalid,
    NotFound,
    Conflict,
}

#[derive(Debug)]
pub struct AdminError {
    pub kind: AdminErrorKind,
    pub code: Option<&'static str>,
    pub message: String,
    pub params: Value,
    // 单项接口沿用默认错误码，批量绑定才区分缺失的资源。
    batch_code: Option<&'static str>,
}

impl fmt::Display for AdminError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(code) = self.code {
            write!(f, "{code}: ")?;
        }
        f.write_str(&self.message)
    }
}
impl std::error::Error for AdminError {}

impl AdminErrorKind {
    pub(crate) fn error(self, code: &'static str, message: &str, params: Value) -> anyhow::Error {
        AdminError {
            kind: self,
            code: Some(code),
            message: message.into(),
            params,
            batch_code: None,
        }
        .into()
    }

    pub(crate) fn plain(self, message: impl Into<String>) -> AdminError {
        AdminError {
            kind: self,
            code: None,
            message: message.into(),
            params: Value::Null,
            batch_code: None,
        }
    }
}

impl AdminError {
    pub fn missing_api_key() -> Self {
        AdminErrorKind::NotFound.plain("api key not found")
    }
    pub(crate) fn missing_provider(id: &str) -> Self {
        Self {
            batch_code: Some("PROVIDER_NOT_FOUND"),
            ..AdminErrorKind::NotFound.plain(format!("provider not found: {id}"))
        }
    }

    pub(crate) fn missing_model() -> Self {
        Self {
            batch_code: Some("PROVIDER_MODEL_NOT_FOUND"),
            ..AdminErrorKind::NotFound.plain("Provider Model not found")
        }
    }

    pub(crate) fn at_item(&mut self, index: usize) {
        if self.code.is_none() {
            self.code = self.batch_code;
            if self.code.is_none() {
                self.kind = AdminErrorKind::Invalid;
                self.code = Some("ROUTE_BIND_FAILED");
            }
        }
        if !self.params.is_object() {
            self.params = serde_json::json!({});
        }
        self.params["item_index"] = index.into();
    }
}
