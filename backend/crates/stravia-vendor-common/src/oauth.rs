//! Guest 侧 OAuth 通用操作。端点、回调地址校验、状态结构与凭据映射由插件决定。

use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{
    Engine,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use stravia_vendor_sdk::{ErrorKind, GuestHost, PluginError};
use uuid::Uuid;

use crate::common::plugin_error;

/// 保留各插件的 UUID v4 随机源和拼接顺序。
pub fn random_hex(uuid_count: usize) -> String {
    (0..uuid_count)
        .map(|_| Uuid::new_v4().simple().to_string())
        .collect()
}

/// `N` 为编码前字节数。UUID v4 每 16 字节贡献 122 位随机量。
pub fn random_base64url<const N: usize>() -> String {
    let mut bytes = [0; N];
    for chunk in bytes.chunks_mut(16) {
        chunk.copy_from_slice(&Uuid::new_v4().as_bytes()[..chunk.len()]);
    }
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn pkce_s256_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

pub fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

pub fn write_state(host: &GuestHost, state: &impl Serialize) -> Result<(), PluginError> {
    let bytes = serde_json::to_vec(state)
        .map_err(|_| plugin_error(ErrorKind::Invalid, "OAuth state could not be encoded"))?;
    host.write_private_state(&bytes)
}

pub fn read_state<T: DeserializeOwned>(
    host: &GuestHost,
    label: &str,
    kind: ErrorKind,
) -> Result<T, PluginError> {
    let bytes = host
        .read_private_state()?
        .ok_or_else(|| plugin_error(kind.clone(), format!("{label} session state is missing")))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| plugin_error(kind, format!("{label} session state is invalid")))
}

/// 仅用于读取提示性字段，未验证签名，不能作为身份或权限证明。
pub fn unverified_jwt_claims(token: &str, allow_padding: bool) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|error| {
            if allow_padding {
                URL_SAFE.decode(payload)
            } else {
                Err(error)
            }
        })
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn encode_form(params: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params.iter().copied())
        .finish()
}

pub fn build_url(base: &str, params: &[(&str, &str)]) -> String {
    format!("{base}?{}", encode_form(params))
}

/// RFC 3986 的未保留字符与表单编码不同，空格也不能编码成 `+`。
pub fn encode_rfc3986(params: &[(&str, &str)]) -> String {
    encode_form(params)
        .replace('+', "%20")
        .replace('*', "%2A")
        .replace("%7E", "~")
}

#[derive(Clone, Copy)]
pub enum Callback {
    Query,
    QueryAndFragment,
}

impl Callback {
    /// 保留首个值（query 优先），仍校验重复项。不能使用会宽松替换非法 UTF-8 的解码器。
    pub fn parse(self, url: &str) -> Result<BTreeMap<String, String>, PluginError> {
        let raw = url.trim();
        if !raw.contains("://") {
            return Err(plugin_error(
                ErrorKind::Invalid,
                "OAuth callback must be an absolute URL",
            ));
        }
        let query = raw.split_once('?').and_then(|(_, s)| s.split('#').next());
        let fragment = match self {
            Self::Query => None,
            Self::QueryAndFragment => raw.split_once('#').map(|(_, s)| s),
        };
        let mut values = BTreeMap::new();
        for section in query.into_iter().chain(fragment) {
            for pair in section.split('&') {
                let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
                values
                    .entry(self.decode(key)?)
                    .or_insert(self.decode(value)?);
            }
        }
        Ok(values)
    }

    fn decode(self, value: &str) -> Result<String, PluginError> {
        let (encoding_error, utf8_error) = match self {
            Self::Query => (
                "OAuth callback contains invalid percent-encoding",
                "OAuth callback is not valid UTF-8",
            ),
            Self::QueryAndFragment => (
                "OAuth callback contains invalid percent encoding",
                "OAuth callback is not UTF-8",
            ),
        };
        let mut bytes = value.bytes();
        let mut decoded = Vec::with_capacity(value.len());
        while let Some(byte) = bytes.next() {
            decoded.push(match byte {
                b'+' => b' ',
                b'%' => {
                    let hex = [
                        bytes.next().unwrap_or_default(),
                        bytes.next().unwrap_or_default(),
                    ];
                    std::str::from_utf8(&hex)
                        .ok()
                        .and_then(|s| u8::from_str_radix(s, 16).ok())
                        .ok_or_else(|| plugin_error(ErrorKind::Invalid, encoding_error))?
                }
                _ => byte,
            });
        }
        String::from_utf8(decoded).map_err(|_| plugin_error(ErrorKind::Invalid, utf8_error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifier_encodings_preserve_vendor_lengths() {
        for count in 1..=3 {
            let hex = random_hex(count);
            assert_eq!(hex.len(), count * 32);
            assert!(
                hex.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            );
        }
        for (verifier, size) in [
            (random_base64url::<32>(), 32),
            (random_base64url::<96>(), 96),
        ] {
            assert_eq!(URL_SAFE_NO_PAD.decode(&verifier).unwrap().len(), size);
            assert_eq!(pkce_s256_challenge(&verifier).len(), 43);
        }
    }

    #[test]
    fn callback_precedence_and_strict_decoding() {
        let url = "http://localhost/?code=a%2Bb+c&code=d#code=e&state=s";
        assert!(!Callback::Query.parse(url).unwrap().contains_key("state"));
        let fields = Callback::QueryAndFragment.parse(url).unwrap();
        assert_eq!(fields["code"], "a+b c");
        assert_eq!(fields["state"], "s");
        for invalid in ["%", "%0", "%gg", "%FF"] {
            assert!(
                Callback::Query
                    .parse(&format!("http://localhost/?a=x&a={invalid}"))
                    .is_err()
            );
        }
    }

    #[test]
    fn form_and_rfc3986_keep_distinct_wire_encodings() {
        let params = &[("a", "~ *+%7E")];
        assert_eq!(encode_form(params), "a=%7E+*%2B%257E");
        assert_eq!(encode_rfc3986(params), "a=~%20%2A%2B%257E");
    }

    #[test]
    fn jwt_padding_is_opt_in() {
        assert!(unverified_jwt_claims(".e30=.", false).is_none());
        assert_eq!(
            unverified_jwt_claims(".e30=.", true),
            Some(serde_json::json!({}))
        );
    }
}
