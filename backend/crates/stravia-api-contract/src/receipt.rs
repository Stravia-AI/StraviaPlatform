//! 本地成功回执契约。只校验业务数据形状，外层任务错误、提交状态和输出限制由传输端处理。
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum SettingKey {
    OutboundProxy,
    ArtifactSettings,
    RpmAdmission,
    UpdateProxyMode,
    PlatformToolDisplay,
    LogRetentionDays,
    ReversibleRedactionEnabled,
}

fn setting_key(key: &str) -> Option<SettingKey> {
    SettingKey::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(key))
        .ok()
}

pub fn public_setting_key(key: &str) -> bool {
    setting_key(key).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemReceipt {
    Setting,
    Probe,
    Proxy,
    Notes,
    Extensions,
    Update,
}
impl SystemReceipt {
    pub fn accepts(self, data: &Value, key: Option<&str>) -> bool {
        let strings = |v: &Value| {
            v.as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
        };
        let nullable = |v: &Value, k: &str| v.get(k).is_some_and(|v| v.is_null() || v.is_string());
        let rev = data["revision"].is_u64();
        match self {
            Self::Setting => {
                let setting = &data["setting"];
                let value = &setting["value"];
                rev && setting["key"].as_str() == key
                    && match key.and_then(setting_key) {
                        Some(SettingKey::OutboundProxy) => {
                            value["proxies"].as_array().is_some_and(|a| {
                                a.iter().all(|p| {
                                    p["id"].is_string()
                                        && p["name"].is_string()
                                        && p["url"].is_string()
                                        && p["has_credentials"].is_boolean()
                                })
                            })
                        }
                        Some(SettingKey::ArtifactSettings) => {
                            value["client_base_url"].is_string()
                                && value["external_signed_downloads"].is_boolean()
                                && value["worker_s3_presigned_downloads"].is_boolean()
                                && value["image_compression"]["enabled"].is_boolean()
                                && nullable(value, "file_public_base_url")
                                && value
                                    .get("s3")
                                    .is_some_and(|b| b.is_null() || b["bucket"].is_string())
                        }
                        Some(SettingKey::RpmAdmission) => {
                            ["preferred_wait_ms", "total_wait_ms", "queue_capacity"]
                                .iter()
                                .all(|k| value[*k].is_u64())
                                && value["destinations"].as_array().is_some_and(|items| {
                                    items.iter().all(|d| {
                                        d["provider_id"].is_string()
                                            && d["model"].is_string()
                                            && d.get("rpm_limit").is_some_and(|n| {
                                                n.is_null()
                                                    || n.as_i64()
                                                        .is_some_and(|v| i32::try_from(v).is_ok())
                                            })
                                            && ["worker_id", "worker_engine_id"].iter().all(|k| {
                                                d.get(k)
                                                    .is_none_or(|v| v.is_null() || v.is_string())
                                            })
                                    })
                                })
                        }
                        Some(SettingKey::ReversibleRedactionEnabled) => value.is_boolean(),
                        Some(SettingKey::LogRetentionDays) => value.is_u64(),
                        Some(SettingKey::UpdateProxyMode) => value.is_string(),
                        Some(SettingKey::PlatformToolDisplay) => {
                            matches!(value.as_str(), Some("auto" | "off"))
                        }
                        None => false,
                    }
            }
            Self::Proxy => data["source"].is_string() && nullable(data, "detected_url"),
            Self::Probe => {
                data["groups"].as_array().is_some_and(|a| {
                    a.iter().all(|g| {
                        g["ip"].is_string()
                            && nullable(g, "country_code")
                            && strings(&g["services"])
                    })
                }) && strings(&data["failed_services"])
                    && data["total_services"].is_u64()
                    && data["probed_at"].is_string()
            }
            Self::Extensions => data.as_array().is_some_and(|a| {
                a.iter().all(|e| {
                    e["id"].is_string()
                        && match e["capability"].as_str() {
                            Some("protocol_endpoint") => true,
                            Some("vendor_plugin") => ["version", "source", "status"]
                                .iter()
                                .all(|k| e[k].is_string()),
                            _ => false,
                        }
                })
            }),
            Self::Notes => {
                data["current_version"].is_string()
                    && nullable(data, "target_version")
                    && data["channel"].is_string()
                    && data["entries"].as_array().is_some_and(|a| {
                        a.iter()
                            .all(|v| v["version"].is_string() && v["locales"].is_object())
                    })
            }
            Self::Update => {
                rev && data["current_version"].is_string()
                    && matches!(data["channel"].as_str(), Some("release" | "beta"))
                    && matches!(
                        data["check_status"].as_str(),
                        Some("idle" | "available" | "error" | "up-to-date")
                    )
                    && nullable(data, "last_success_at")
                    && data
                        .get("last_failure")
                        .is_some_and(|v| v.is_null() || v["attempted_at"].is_string())
                    && data
                        .get("available_update")
                        .is_some_and(|v| v.is_null() || v["version"].is_string())
                    && data["skipped"].is_boolean()
                    && data["download_supported"].is_boolean()
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaReceipt {
    Generation,
    EligibleRoutes,
    Understanding,
    Platform,
    Title,
    ProviderGroup,
    Preview,
    OmpOptions,
    Prompts,
}
impl MediaReceipt {
    pub fn accepts(self, data: &Value) -> bool {
        let revision = |v: &Value| v["revision"].is_u64();
        let nullable_id =
            |v: &Value| v.is_null() || v.as_str().is_some_and(|s| !s.trim().is_empty());
        let route_summary = |v: &Value| {
            v["id"].is_string() && v["model_id"].is_string() && v["display_name"].is_string()
        };
        let level = |v: &Value| {
            matches!(
                v.as_str(),
                Some("off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max")
            )
        };
        let models = |v: &Value| {
            v.as_array().is_some_and(|rows| {
                rows.iter().all(|row| {
                    route_summary(row)
                        && row["supported_thinking_levels"]
                            .as_array()
                            .is_some_and(|levels| levels.iter().all(level))
                })
            })
        };
        match self {
            Self::Generation => {
                revision(data)
                    && ["image", "speech"].iter().all(|k| {
                        data["config"][*k]["enabled"].is_boolean()
                            && data["validation"][*k]["valid"].is_boolean()
                    })
            }
            Self::EligibleRoutes => data.as_array().is_some_and(|rows| {
                rows.iter().all(|row| {
                    row["id"].is_string()
                        && row
                            .get("name")
                            .is_some_and(|v| v.is_null() || v.is_string())
                })
            }),
            Self::Understanding => {
                ["image", "audio"].iter().all(|k| {
                    let v = &data[*k];
                    revision(v)
                        && v["enabled"].is_boolean()
                        && matches!(
                            v["state"].as_str(),
                            Some("disabled" | "available" | "unavailable")
                        )
                        && v.get("model_id").is_some_and(nullable_id)
                        && v.get("thinking_level")
                            .is_some_and(|v| v.is_null() || level(v))
                        && models(&v["eligible_models"])
                }) && matches!(
                    data["audio"]["mode"].as_str(),
                    Some("native_inference" | "stt_bridge")
                ) && data["audio"]["eligible_stt_routes"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().all(route_summary))
                    && models(&data["audio"]["eligible_text_models"])
                    && ["stt_route_id", "default_language", "default_prompt"]
                        .iter()
                        .all(|key| data["audio"][*key].is_null() || data["audio"][*key].is_string())
                    && (data["audio"]["max_audio_duration_sec"].is_null()
                        || data["audio"]["max_audio_duration_sec"]
                            .as_u64()
                            .is_some_and(|n| u32::try_from(n).is_ok()))
            }
            Self::Platform => {
                revision(data)
                    && data.get("route_id").is_some_and(nullable_id)
                    && data
                        .get("route")
                        .is_some_and(|v| v.is_null() || route_summary(v))
                    && data["eligible_routes"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().all(route_summary))
                    && matches!(
                        data["status"].as_str(),
                        Some("available" | "unset" | "unavailable")
                    )
            }
            Self::Title => data
                .get("title")
                .is_some_and(|v| v.is_string() || v.is_null()),
            Self::ProviderGroup => data["values"].as_object().is_some_and(|v| !v.is_empty()),
            Self::Preview => data["paths"].is_array() && data["preview"].is_string(),
            Self::OmpOptions => {
                data["models"].is_array()
                    && data["imageGeneration"].is_string()
                    && data["imageModelCount"].is_u64()
                    && data["webSearch"].is_string()
            }
            Self::Prompts => data["url"].as_str().is_some_and(|s| !s.is_empty()),
        }
    }
}
