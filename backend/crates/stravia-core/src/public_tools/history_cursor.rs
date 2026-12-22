//! CLI 的历史翻页只接受本实例为当前用户和项目签发的完整位置。
//! Observation 仍拥有目录、文件和检索游标的语义；这里不解析或改写其查询条件。
use super::CLI_HISTORY_CURSOR_KEY_SETTING;
use crate::history_recall::CURSOR_LIMIT;
use aws_lc_rs::hmac;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use stravia_runtime_contract::hook::PlatformToolError;
use stravia_web_access_contract::read_path::HistoryPath;

// 原 JSON、原到期时间（大端毫秒）与完整的 HMAC-SHA256 一起编码为一个 Base64URL 值。
const TRAILER: usize = 8 + 32;

pub(crate) struct HistoryCursors(hmac::Key);

impl HistoryCursors {
    pub(crate) async fn load(settings: &dyn crate::storage::SettingsStore) -> anyhow::Result<Self> {
        let value = match settings
            .get(CLI_HISTORY_CURSOR_KEY_SETTING)
            .await
            .map_err(|_| anyhow::anyhow!("Cannot load CLI history pagination"))?
        {
            Some(value) => value,
            None => {
                let candidate = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
                settings
                    .get_or_insert(CLI_HISTORY_CURSOR_KEY_SETTING, &candidate)
                    .await
                    .map_err(|_| anyhow::anyhow!("Cannot initialize CLI history pagination"))?
            }
        };
        let key = URL_SAFE_NO_PAD
            .decode(value)
            .ok()
            .filter(|bytes| bytes.len() == 32)
            .ok_or_else(|| anyhow::anyhow!("Invalid CLI history signing key"))?;
        Ok(Self(hmac::Key::new(hmac::HMAC_SHA256, &key)))
    }

    /// 首次读取固定期限，后续只沿用原期限。外层仍须逐次检查当前历史读取权。
    pub(super) fn open<'a>(
        &'a self,
        owner: (&'a str, &'a str),
        path: &mut HistoryPath,
        now: i64,
        retention: &crate::history_retention::HistoryRetention,
    ) -> Option<HistoryPage<'a>> {
        let mut page = HistoryPage {
            issuer: self,
            owner,
            expires: retention.deadline(now),
        };
        if let Some(cursor) = &mut path.cursor {
            if cursor.len() > CURSOR_LIMIT {
                return None;
            }
            let payload = URL_SAFE_NO_PAD.decode(cursor.as_bytes()).ok()?;
            let (raw, suffix) = payload.split_at(payload.len().checked_sub(TRAILER)?);
            let (deadline, mac) = suffix.split_at(8);
            page.expires = i64::from_be_bytes(deadline.try_into().ok()?);
            if page.expires <= now {
                return None;
            }
            cursor.clear();
            URL_SAFE_NO_PAD.encode_string(raw, cursor);
            let message = page.message(&path.node.address(), cursor).ok()?;
            hmac::verify(&self.0, &message, mac).ok()?;
        }
        Some(page)
    }
}

pub(super) struct HistoryPage<'a> {
    issuer: &'a HistoryCursors,
    owner: (&'a str, &'a str),
    expires: i64,
}

impl HistoryPage<'_> {
    fn message(&self, address: &str, cursor: &str) -> serde_json::Result<Vec<u8>> {
        serde_json::to_vec(&(self.owner, address, cursor, self.expires))
    }

    // 与验签使用相同的规范游标文本。最终编码、长度上限与路径组装由 Observation 负责。
    pub(super) fn seal(
        &self,
        address: &str,
        position: &mut Vec<u8>,
    ) -> Result<(), PlatformToolError> {
        let raw = URL_SAFE_NO_PAD.encode(position.as_slice());
        let message = self
            .message(address, &raw)
            .map_err(|_| PlatformToolError::new("History pagination unavailable"))?;
        let tag = hmac::sign(&self.issuer.0, &message);
        position.extend_from_slice(&self.expires.to_be_bytes());
        position.extend_from_slice(tag.as_ref());
        Ok(())
    }
}

#[cfg(test)]
mod tests;
