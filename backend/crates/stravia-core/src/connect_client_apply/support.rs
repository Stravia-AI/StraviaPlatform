use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::ser::{SerializeMap as _, SerializeSeq as _};
use serde_json::{Map as JsonMap, Value as JsonValue, json};
use toml::{Table as TomlTable, Value as TomlValue};

use super::{
    ConnectClientApplyError, ConnectClientApplyPlan, ConnectClientModel, PlannedConnectClientFile,
};

pub(super) enum ConfigPaths<'a> {
    /// 枚举首次安装、升级和迁移前需要读取的所有文件。
    Inspect(&'a BTreeMap<String, String>),
    Local(&'a BTreeMap<String, String>),
    Portable,
    /// 便携安装模板：配置保存在 files，只有静态插件资源进入 downloads。
    Agent,
}

pub(super) fn join_relative(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|segment| !segment.is_empty())
        .fold(root.to_path_buf(), |path, segment| path.join(segment))
}

impl ConfigPaths<'_> {
    pub(super) fn join(&self, root: &Path, name: &str) -> PathBuf {
        match self {
            Self::Portable | Self::Agent => PathBuf::from(format!("{}/{name}", root.display())),
            _ => join_relative(root, name),
        }
    }

    pub(super) fn resolve<const N: usize>(
        &self,
        portable: [&str; N],
        local: impl FnOnce(&BTreeMap<String, String>) -> Result<[PathBuf; N], ConnectClientApplyError>,
    ) -> Result<[PathBuf; N], ConnectClientApplyError> {
        match self {
            Self::Inspect(environment) | Self::Local(environment) => local(environment),
            Self::Portable | Self::Agent => Ok(portable.map(PathBuf::from)),
        }
    }
}

pub(super) fn ensure_json_object_field<'a>(
    parent: &'a mut JsonValue,
    key: &str,
    config_path: &Path,
) -> Result<&'a mut JsonValue, ConnectClientApplyError> {
    let object = parent.as_object_mut().ok_or_else(|| {
        error(
            "merge_error",
            format!("Expected JSON object before `{key}`"),
            Some(config_path),
        )
    })?;
    let entry = object
        .entry(key.to_owned())
        .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    if !entry.is_object() {
        return Err(error(
            "merge_error",
            format!("`{key}` must be a JSON object"),
            Some(config_path),
        ));
    }
    Ok(entry)
}

pub(super) fn ensure_json_array_field<'a>(
    parent: &'a mut JsonValue,
    key: &str,
    config_path: &Path,
) -> Result<&'a mut Vec<JsonValue>, ConnectClientApplyError> {
    let object = parent.as_object_mut().ok_or_else(|| {
        error(
            "merge_error",
            format!("Expected JSON object before `{key}`"),
            Some(config_path),
        )
    })?;
    let entry = object
        .entry(key.to_owned())
        .or_insert_with(|| JsonValue::Array(Vec::new()));
    entry.as_array_mut().ok_or_else(|| {
        error(
            "merge_error",
            format!("`{key}` must be a JSON array"),
            Some(config_path),
        )
    })
}

pub(super) fn insert_optional_context(
    value: &mut JsonMap<String, JsonValue>,
    model: &ConnectClientModel,
    context_key: &str,
) {
    if let Some(context) = model.context_window {
        value.insert(context_key.to_owned(), json!(context));
    }
}

pub(super) fn upsert_json_path(
    document: &mut JsonValue,
    path: &[&str],
    value: JsonValue,
    config_path: &Path,
) -> Result<(), ConnectClientApplyError> {
    let Some((leaf, parents)) = path.split_last() else {
        return Err(error(
            "merge_error",
            "An owned config path is empty",
            Some(config_path),
        ));
    };
    let mut cursor = document;
    for key in parents {
        let object = cursor.as_object_mut().ok_or_else(|| {
            error(
                "merge_error",
                format!("`{}` must contain an object", key),
                Some(config_path),
            )
        })?;
        cursor = object
            .entry((*key).to_owned())
            .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    }
    let object = cursor.as_object_mut().ok_or_else(|| {
        error(
            "merge_error",
            format!("`{leaf}` must be nested in an object"),
            Some(config_path),
        )
    })?;
    object.insert((*leaf).to_owned(), value);
    Ok(())
}

pub(super) fn parse_yaml_sequence(
    path: &Path,
    existing: Option<&Vec<u8>>,
) -> Result<Vec<JsonValue>, ConnectClientApplyError> {
    let Some(bytes) = existing else {
        return Ok(Vec::new());
    };
    let text = std::str::from_utf8(bytes)
        .map_err(|cause| error("parse_error", cause.to_string(), Some(path)))?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let document = serde_saphyr::from_str::<JsonValue>(text)
        .map_err(|cause| error("parse_error", cause.to_string(), Some(path)))?;
    match document {
        JsonValue::Null => Ok(Vec::new()),
        JsonValue::Array(items) => {
            if items.iter().any(|item| !item.is_object()) {
                return Err(error(
                    "parse_error",
                    "Each patch entry must be a YAML mapping",
                    Some(path),
                ));
            }
            Ok(items)
        }
        _ => Err(error(
            "parse_error",
            "The global config must contain a YAML sequence",
            Some(path),
        )),
    }
}

pub(super) fn parse_yaml(
    path: &Path,
    existing: Option<&Vec<u8>>,
) -> Result<JsonValue, ConnectClientApplyError> {
    let Some(bytes) = existing else {
        return Ok(JsonValue::Object(JsonMap::new()));
    };
    let text = std::str::from_utf8(bytes)
        .map_err(|cause| error("parse_error", cause.to_string(), Some(path)))?;
    let document = serde_saphyr::from_str::<JsonValue>(text)
        .map_err(|cause| error("parse_error", cause.to_string(), Some(path)))?;
    if !document.is_object() {
        return Err(error(
            "parse_error",
            "The global config must contain a YAML mapping",
            Some(path),
        ));
    }
    Ok(document)
}

pub(super) fn serialize_yaml(
    path: &Path,
    document: &JsonValue,
) -> Result<Vec<u8>, ConnectClientApplyError> {
    serde_saphyr::to_string(&YamlJsonValue(document))
        .map(String::into_bytes)
        .map_err(|cause| error("serialize_error", cause.to_string(), Some(path)))
}

// `serde_json/arbitrary_precision` exposes numbers to non-JSON serializers as a
// private tagged struct. Adapt them explicitly so YAML receives scalar values.
struct YamlJsonValue<'a>(&'a JsonValue);

impl Serialize for YamlJsonValue<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self.0 {
            JsonValue::Null => serializer.serialize_unit(),
            JsonValue::Bool(value) => serializer.serialize_bool(*value),
            JsonValue::Number(value) => {
                if let Some(value) = value.as_i64() {
                    serializer.serialize_i64(value)
                } else if let Some(value) = value.as_u64() {
                    serializer.serialize_u64(value)
                } else if let Some(value) = value.as_i128() {
                    serializer.serialize_i128(value)
                } else if let Some(value) = value.as_u128() {
                    serializer.serialize_u128(value)
                } else if let Some(value) = value.as_f64() {
                    serializer.serialize_f64(value)
                } else {
                    Err(serde::ser::Error::custom(format!(
                        "JSON number cannot be represented as a YAML scalar: {value}"
                    )))
                }
            }
            JsonValue::String(value) => serializer.serialize_str(value),
            JsonValue::Array(values) => {
                let mut sequence = serializer.serialize_seq(Some(values.len()))?;
                for value in values {
                    sequence.serialize_element(&YamlJsonValue(value))?;
                }
                sequence.end()
            }
            JsonValue::Object(values) => {
                let mut map = serializer.serialize_map(Some(values.len()))?;
                for (key, value) in values {
                    map.serialize_entry(key, &YamlJsonValue(value))?;
                }
                map.end()
            }
        }
    }
}

pub(super) fn yaml_plan(
    path: PathBuf,
    document: JsonValue,
    preview: JsonValue,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let bytes = serialize_yaml(&path, &document)?;
    let preview =
        String::from_utf8(serialize_yaml(&path, &preview)?).expect("YAML serializer emits UTF-8");
    let path_string = path.display().to_string();
    Ok(ConnectClientApplyPlan {
        downloads: Vec::new(),
        paths: vec![path_string.clone()],
        preview: format!("# {path_string}\n{preview}"),
        files: vec![PlannedConnectClientFile {
            path: path_string,
            bytes,
            root: path
                .parent()
                .expect("global config path has a parent")
                .display()
                .to_string(),
        }],
    })
}

pub(super) fn merge_dotenv(
    path: &Path,
    existing: Option<&Vec<u8>>,
    key: &str,
    value: &str,
) -> Result<Vec<u8>, ConnectClientApplyError> {
    let text = match existing {
        Some(bytes) => std::str::from_utf8(bytes)
            .map_err(|cause| error("parse_error", cause.to_string(), Some(path)))?,
        None => "",
    };
    let mut next = Vec::new();
    let mut replaced = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            next.push(line.to_owned());
            continue;
        }
        let Some((line_key, _)) = line.split_once('=') else {
            return Err(error(
                "parse_error",
                format!("Invalid environment entry `{line}`"),
                Some(path),
            ));
        };
        if line_key.trim() == key {
            if !replaced {
                next.push(format!("{key}={value}"));
                replaced = true;
            }
        } else {
            next.push(line.to_owned());
        }
    }
    if !replaced {
        next.push(format!("{key}={value}"));
    }
    Ok(format!("{}\n", next.join("\n")).into_bytes())
}

pub(super) fn parse_json(
    path: &Path,
    existing: Option<&Vec<u8>>,
    allow_json5: bool,
) -> Result<JsonValue, ConnectClientApplyError> {
    let Some(bytes) = existing else {
        return Ok(JsonValue::Object(JsonMap::new()));
    };
    let text = std::str::from_utf8(bytes)
        .map_err(|cause| error("parse_error", cause.to_string(), Some(path)))?;
    if allow_json5 {
        json5::from_str(text).map_err(|cause| error("parse_error", cause.to_string(), Some(path)))
    } else {
        serde_json::from_str(text)
            .map_err(|cause| error("parse_error", cause.to_string(), Some(path)))
    }
}

pub(super) fn json_plan(
    path: PathBuf,
    document: JsonValue,
    preview: JsonValue,
) -> Result<ConnectClientApplyPlan, ConnectClientApplyError> {
    let bytes = serde_json::to_vec_pretty(&document)
        .map_err(|cause| error("serialize_error", cause.to_string(), Some(&path)))?;
    let preview = serde_json::to_string_pretty(&preview)
        .map_err(|cause| error("serialize_error", cause.to_string(), Some(&path)))?;
    let path_string = path.display().to_string();
    Ok(ConnectClientApplyPlan {
        downloads: Vec::new(),
        paths: vec![path_string.clone()],
        preview: format!("# {path_string}\n{preview}"),
        files: vec![PlannedConnectClientFile {
            path: path_string,
            bytes,
            root: path
                .parent()
                .expect("global config path has a parent")
                .display()
                .to_string(),
        }],
    })
}

pub(super) fn xdg_config_root(
    environment: &BTreeMap<String, String>,
) -> Result<PathBuf, ConnectClientApplyError> {
    if let Some(configured) = environment
        .get("XDG_CONFIG_HOME")
        .filter(|value| !value.trim().is_empty())
    {
        let root = PathBuf::from(configured);
        if root.is_absolute() {
            return Ok(root);
        }
        return Err(error(
            "invalid_global_path",
            "XDG_CONFIG_HOME must contain an absolute directory",
            Some(&root),
        ));
    }
    if cfg!(windows)
        && let Some(configured) = environment
            .get("APPDATA")
            .filter(|value| !value.trim().is_empty())
    {
        let root = PathBuf::from(configured);
        if root.is_absolute() {
            return Ok(root);
        }
    }
    Ok(user_home(environment)?.join(".config"))
}

pub(super) fn configured_root(
    environment: &BTreeMap<String, String>,
    variable: &str,
    default_directory: &str,
) -> Result<PathBuf, ConnectClientApplyError> {
    let root = if let Some(configured) = environment
        .get(variable)
        .filter(|value| !value.trim().is_empty())
    {
        PathBuf::from(configured)
    } else {
        join_relative(&user_home(environment)?, default_directory)
    };
    require_absolute_root(root, variable)
}

pub(super) fn require_absolute_root(
    root: PathBuf,
    variable: &str,
) -> Result<PathBuf, ConnectClientApplyError> {
    if root.is_absolute() {
        Ok(root)
    } else {
        Err(error(
            "invalid_global_path",
            format!("{variable} must contain an absolute directory"),
            Some(&root),
        ))
    }
}

pub(super) fn user_home(
    environment: &BTreeMap<String, String>,
) -> Result<PathBuf, ConnectClientApplyError> {
    let variable = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = environment
        .get(variable)
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            error(
                "global_path_unavailable",
                format!("{variable} is not available in the current OS user environment"),
                None,
            )
        })?;
    if !home.is_absolute() {
        return Err(error(
            "invalid_global_path",
            format!("{variable} must contain an absolute directory"),
            Some(&home),
        ));
    }
    Ok(home)
}

pub(super) fn parse_toml(
    path: &Path,
    existing: Option<&Vec<u8>>,
) -> Result<TomlValue, ConnectClientApplyError> {
    let Some(bytes) = existing else {
        return Ok(TomlValue::Table(TomlTable::new()));
    };
    let text = std::str::from_utf8(bytes)
        .map_err(|cause| error("parse_error", cause.to_string(), Some(path)))?;
    let value = toml::from_str::<TomlValue>(text)
        .map_err(|cause| error("parse_error", cause.to_string(), Some(path)))?;
    if !value.is_table() {
        return Err(error(
            "parse_error",
            "The global config must contain a TOML table",
            Some(path),
        ));
    }
    Ok(value)
}

pub(super) fn ensure_toml_table<'a>(
    parent: &'a mut TomlTable,
    key: &str,
) -> Result<&'a mut TomlTable, ConnectClientApplyError> {
    let value = parent
        .entry(key.to_owned())
        .or_insert_with(|| TomlValue::Table(TomlTable::new()));
    value
        .as_table_mut()
        .ok_or_else(|| error("merge_error", format!("`{key}` must be a table"), None))
}

pub(super) fn output_modalities(model: &ConnectClientModel) -> &'static [&'static str] {
    use crate::db::models::RoutePurpose;
    match model.purpose {
        Some(RoutePurpose::Inference | RoutePurpose::AudioTranscription) => &["text"],
        Some(RoutePurpose::ImageGeneration) => &["image"],
        Some(RoutePurpose::AudioSpeech) => &["audio"],
        Some(RoutePurpose::WebSearch | RoutePurpose::Embedding | RoutePurpose::Rerank) | None => {
            &[]
        }
    }
}

pub(crate) fn input_modalities(
    model: &ConnectClientModel,
    transparent_image_input_enabled: bool,
) -> Vec<&'static str> {
    if transparent_image_input_enabled || model.supports_image_input {
        vec!["text", "image"]
    } else {
        vec!["text"]
    }
}

pub(super) fn error(
    code: &'static str,
    message: impl Into<String>,
    path: Option<&Path>,
) -> ConnectClientApplyError {
    ConnectClientApplyError {
        code,
        message: message.into(),
        path: path.map(|path| path.display().to_string()),
    }
}
