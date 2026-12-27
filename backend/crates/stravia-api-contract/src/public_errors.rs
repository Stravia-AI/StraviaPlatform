//! 只允许输出本地契约中明确公开的业务码，不以远端目录作为白名单。
//! 同一个声明用于处理器文档和 CLI 的按域投影；传输错误再按各自规则放行。
macro_rules! domain {
    ($($name:ident: [$($code:literal),+]),+ $(,)?) => {
        $(pub const $name: &[&str] = &[$($code),+];)+
        fn declared(code: &str) -> bool { $($name.contains(&code))||+ }
    };
}

fn common(code: &str) -> bool {
    matches!(
        code,
        "OPERATION_COMMITTED" | "INTERNAL_ERROR" | "STORAGE_ERROR" | "auth_unavailable"
    )
}

pub mod web {
    domain! {
        CREATE: ["WEB_PROVIDER_NAME_CONFLICT", "WEB_PROVIDER_SINGLETON_CONFLICT"],
        GET: ["WEB_PROVIDER_NOT_FOUND"],
        UPDATE: ["WEB_PROVIDER_NOT_FOUND", "WEB_PROVIDER_NAME_CONFLICT"],
        DELETE: ["WEB_PROVIDER_NOT_FOUND", "WEB_PROVIDER_DELETE_FORBIDDEN"],
        ACCESS: ["WEB_PROVIDER_UNAVAILABLE"],
        SEARCH: ["WEB_SEARCH_CONFIG_CONFLICT", "WEB_SEARCH_ROUTE_UNAVAILABLE", "WEB_SEARCH_INVALID_CONFIG"],
    }

    pub fn public(code: &str) -> bool {
        declared(code)
            || super::common(code)
            || code == "upstream_unavailable"
            || code
                .strip_prefix("HTTP_")
                .is_some_and(|n| n.len() == 3 && n.bytes().all(|b| b.is_ascii_digit()))
    }
}

pub mod redaction {
    domain! {
        RULES: ["credential_rules_unavailable"],
        DISABLE: ["credential_rule_unknown", "credential_disabled_rules_unavailable"],
        TEST: ["credential_test_failed"],
        CUSTOM_LIST: ["custom_credential_rule_unavailable"],
        CUSTOM_CREATE: ["custom_credential_rule_unavailable", "custom_credential_rule_invalid", "custom_credential_rule_conflict"],
        CUSTOM_UPDATE: ["custom_credential_rule_unavailable", "custom_credential_rule_not_found", "custom_credential_rule_invalid", "custom_credential_rule_conflict"],
        CUSTOM_DELETE: ["custom_credential_rule_unavailable", "custom_credential_rule_not_found"],
        DISCOVERY_LIST: ["observation_unavailable", "credential_discovery_cursor_invalid"],
        DISCOVERY_HIT: ["observation_unavailable", "credential_discovery_reference_invalid", "credential_discovery_not_found", "credential_reveal_forbidden"],
        DISCOVERY_REUSES: ["observation_unavailable", "credential_discovery_reference_invalid", "credential_discovery_not_found", "credential_discovery_cursor_invalid"],
    }

    pub fn public(code: &str) -> bool {
        declared(code)
            || super::common(code)
            || matches!(code, "HTTP_422" | "HTTP_400" | "HTTP_403" | "HTTP_409")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_error_domains_do_not_leak_into_each_other() {
        assert!(web::public("HTTP_503"));
        assert!(!web::public("HTTP_503_extra"));
        assert!(!web::public("credential_test_failed"));
        assert!(!redaction::public("WEB_PROVIDER_NOT_FOUND"));
        assert!(!redaction::public("HTTP_503"));
        assert!(redaction::public("credential_discovery_reference_invalid"));
    }
}
