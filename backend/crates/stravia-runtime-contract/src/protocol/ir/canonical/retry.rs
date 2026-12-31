//! 重试身份读取整个 canonical 请求，仅排除本次请求的关联 ID。
//! 每个叶值直接写入摘要；无序对象只保留固定大小的键/值摘要，不复制历史正文。

use super::AiRequest;
use serde::Serialize;
use serde::ser::{
    SerializeMap, SerializeSeq, SerializeStruct, SerializeStructVariant, SerializeTuple,
    SerializeTupleStruct, SerializeTupleVariant,
};

type Hash = [u8; 32];
type Result<T, E = serde_json::Error> = std::result::Result<T, E>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Path {
    Request,
    Parameters,
    Session,
    Other,
}

fn digest(value: &(impl Serialize + ?Sized), path: Path) -> Result<Hash> {
    let mut hasher = blake3::Hasher::new();
    // 保留类型标签与长度帧，只合批写入；重试身份不能替换成历史或 Hook 的条目摘要。
    value.serialize(Identity {
        path,
        hasher: &mut super::Blake3Writer::new(&mut hasher),
    })?;
    Ok(hasher.finalize().into())
}

pub(super) fn request_hash(request: &AiRequest) -> Result<Hash> {
    digest(request, Path::Request)
}

struct Identity<'a, 'h> {
    path: Path,
    hasher: &'a mut super::Blake3Writer<'h>,
}

// 每个值从非零类型标签开始。定长标量直接跟字节，变长值带长度，容器以 0 结束。
impl Identity<'_, '_> {
    fn bytes(&mut self, tag: u8, value: &[u8]) {
        self.hasher.update(&[tag]);
        self.hasher.update(&(value.len() as u64).to_le_bytes());
        self.hasher.update(value);
    }

    fn field<T: Serialize + ?Sized>(&mut self, key: &str, value: &T) -> Result<()> {
        let path = match (self.path, key) {
            (Path::Session, "request_id") => return Ok(()),
            (Path::Request, "parameters") => Path::Parameters,
            (Path::Parameters, "session") => Path::Session,
            _ => Path::Other,
        };
        self.bytes(b'k', key.as_bytes());
        value.serialize(Identity {
            path,
            hasher: self.hasher,
        })
    }

    fn end_container(self) -> Result<()> {
        self.hasher.update(&[0]);
        Ok(())
    }
}

macro_rules! scalar_methods {
    ($($name:ident($ty:ty) => $tag:literal),* $(,)?) => {
        $(fn $name(self, value: $ty) -> Result<()> {
            self.hasher.update(&[$tag]);
            self.hasher.update(&value.to_le_bytes());
            Ok(())
        })*
    };
}

impl<'a, 'h> serde::Serializer for Identity<'a, 'h> {
    type Ok = ();
    type Error = serde_json::Error;
    type SerializeSeq = Self;
    type SerializeTuple = Self;
    type SerializeTupleStruct = Self;
    type SerializeTupleVariant = Self;
    type SerializeMap = Object<'a, 'h>;
    type SerializeStruct = Self;
    type SerializeStructVariant = Self;

    scalar_methods! {
        serialize_i8(i8) => 1, serialize_i16(i16) => 2, serialize_i32(i32) => 3,
        serialize_i64(i64) => 4, serialize_i128(i128) => 5, serialize_u8(u8) => 6,
        serialize_u16(u16) => 7, serialize_u32(u32) => 8, serialize_u64(u64) => 9,
        serialize_u128(u128) => 10, serialize_f32(f32) => 11, serialize_f64(f64) => 12,
    }

    fn serialize_bool(self, value: bool) -> Result<()> {
        self.hasher.update(&[b'b', u8::from(value)]);
        Ok(())
    }

    fn serialize_char(self, value: char) -> Result<()> {
        self.hasher.update(&[b'c']);
        self.hasher.update(&(value as u32).to_le_bytes());
        Ok(())
    }

    fn serialize_str(mut self, value: &str) -> Result<()> {
        self.bytes(b's', value.as_bytes());
        Ok(())
    }

    fn serialize_bytes(mut self, value: &[u8]) -> Result<()> {
        self.bytes(b'x', value);
        Ok(())
    }

    fn serialize_none(self) -> Result<()> {
        self.serialize_unit()
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<()> {
        self.hasher.update(b"n");
        Ok(())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<()> {
        self.serialize_unit()
    }

    fn serialize_unit_variant(
        mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
    ) -> Result<()> {
        self.bytes(b'u', variant.as_bytes());
        Ok(())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<()> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<()> {
        self.bytes(b'v', variant.as_bytes());
        value.serialize(Self {
            path: Path::Other,
            ..self
        })
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self> {
        self.hasher.update(b"[");
        Ok(Self {
            path: Path::Other,
            ..self
        })
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self> {
        self.serialize_seq(None)
    }

    fn serialize_tuple_struct(self, _name: &'static str, _len: usize) -> Result<Self> {
        self.serialize_seq(None)
    }

    fn serialize_tuple_variant(
        mut self,
        _name: &'static str,
        _index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self> {
        self.bytes(b't', variant.as_bytes());
        Ok(self)
    }

    fn serialize_map(self, len: Option<usize>) -> Result<Object<'a, 'h>> {
        Ok(Object {
            hasher: self.hasher,
            entries: Vec::with_capacity(len.unwrap_or_default()),
            pending_key: None,
        })
    }

    fn serialize_struct(mut self, name: &'static str, _len: usize) -> Result<Self> {
        // 类型域也区分 serde 的私有 Number 表示与同形业务 JSON，避免身份碰撞。
        self.bytes(b'{', name.as_bytes());
        Ok(self)
    }

    fn serialize_struct_variant(
        mut self,
        name: &'static str,
        _index: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Self> {
        self.bytes(b'e', variant.as_bytes());
        self.serialize_struct(name, len)
    }
}

macro_rules! sequence_impl {
    ($trait:ident, $method:ident) => {
        impl $trait for Identity<'_, '_> {
            type Ok = ();
            type Error = serde_json::Error;
            fn $method<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
                value.serialize(Identity {
                    path: Path::Other,
                    hasher: self.hasher,
                })
            }
            fn end(self) -> Result<()> {
                self.end_container()
            }
        }
    };
}

sequence_impl!(SerializeSeq, serialize_element);
sequence_impl!(SerializeTuple, serialize_element);
sequence_impl!(SerializeTupleStruct, serialize_field);
sequence_impl!(SerializeTupleVariant, serialize_field);

struct Object<'a, 'h> {
    hasher: &'a mut super::Blake3Writer<'h>,
    entries: Vec<(Hash, Hash)>,
    pending_key: Option<Hash>,
}

impl SerializeMap for Object<'_, '_> {
    type Ok = ();
    type Error = serde_json::Error;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<()> {
        if self.pending_key.is_some() {
            return Err(serde::ser::Error::custom(
                "retry identity map key is repeated",
            ));
        }
        self.pending_key = Some(digest(key, Path::Other)?);
        Ok(())
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        let key = self.pending_key.take().ok_or_else(|| {
            <serde_json::Error as serde::ser::Error>::custom("retry identity map key is missing")
        })?;
        self.entries.push((key, digest(value, Path::Other)?));
        Ok(())
    }

    fn end(mut self) -> Result<()> {
        if self.pending_key.is_some() {
            return Err(serde::ser::Error::custom(
                "retry identity map value is missing",
            ));
        }
        self.entries.sort_unstable();
        self.hasher.update(b"m");
        self.hasher
            .update(&(self.entries.len() as u64).to_le_bytes());
        for (key, value) in self.entries {
            self.hasher.update(&key);
            self.hasher.update(&value);
        }
        Ok(())
    }
}

macro_rules! struct_impl {
    ($trait:ident) => {
        impl $trait for Identity<'_, '_> {
            type Ok = ();
            type Error = serde_json::Error;
            fn serialize_field<T: Serialize + ?Sized>(
                &mut self,
                key: &'static str,
                value: &T,
            ) -> Result<()> {
                self.field(key, value)
            }
            fn end(self) -> Result<()> {
                self.end_container()
            }
        }
    };
}
struct_impl!(SerializeStruct);
struct_impl!(SerializeStructVariant);

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::json;

    use super::*;

    #[test]
    fn scalar_tags_and_stream_boundaries_are_unambiguous() {
        let hashes = [
            digest(&1u8, Path::Other),
            digest(&1i8, Path::Other),
            digest(&true, Path::Other),
            digest("1", Path::Other),
            digest(&["a\0", "b"], Path::Other),
            digest(&["a", "\0b"], Path::Other),
            digest(&[vec![1], vec![2]], Path::Other),
            digest(&[vec![1, 2], vec![]], Path::Other),
        ]
        .map(Result::unwrap);
        for (i, hash) in hashes.iter().enumerate() {
            assert!(!hashes[i + 1..].contains(hash));
        }
    }

    #[test]
    fn unordered_business_schema_and_parameter_maps_have_one_identity() {
        let mut first = AiRequest::new("model", Vec::new());
        first.tools = Some(vec![crate::protocol::ir::ToolSpec {
            name: "lookup".into(),
            description: None,
            parameters: serde_json::from_str(r#"{"outer":{"a":1,"b":[true,null]},"tail":"text"}"#)
                .unwrap(),
            strict: None,
            defer_loading: None,
        }]);
        first.parameters.logit_bias = Some(HashMap::from([("a".into(), 1.0), ("b".into(), 2.0)]));
        first.parameters.metadata = Some(
            [("a".into(), "first".into()), ("b".into(), "second".into())]
                .into_iter()
                .collect(),
        );
        let mut reordered = first.clone();
        reordered.tools.as_mut().unwrap()[0].parameters =
            serde_json::from_str(r#"{"tail":"text","outer":{"b":[true,null],"a":1}}"#).unwrap();
        reordered.parameters.logit_bias =
            Some(HashMap::from([("b".into(), 2.0), ("a".into(), 1.0)]));
        reordered.parameters.metadata = Some(
            [("b".into(), "second".into()), ("a".into(), "first".into())]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            request_hash(&first).unwrap(),
            request_hash(&reordered).unwrap()
        );

        reordered
            .parameters
            .logit_bias
            .as_mut()
            .unwrap()
            .insert("a".into(), 3.0);
        assert_ne!(
            request_hash(&first).unwrap(),
            request_hash(&reordered).unwrap()
        );
    }

    #[test]
    fn only_session_request_id_is_excluded() {
        use crate::protocol::ir::SessionParameters;
        let mut first = AiRequest::new("model", Vec::new());
        first.parameters.session.request_id = Some("attempt-1".into());
        let mut retried = first.clone();
        retried.parameters.session.request_id = Some("attempt-2".into());
        assert_eq!(
            request_hash(&first).unwrap(),
            request_hash(&retried).unwrap()
        );
        retried.parameters.session.request_id = None;
        assert_eq!(
            request_hash(&first).unwrap(),
            request_hash(&retried).unwrap()
        );

        let mutations: [fn(&mut SessionParameters); 7] = [
            |s| s.id = Some("session".into()),
            |s| s.parent_id = Some("parent".into()),
            |s| s.forked_from_id = Some("fork".into()),
            |s| s.context_window_id = Some("window".into()),
            |s| s.turn_id = Some("turn".into()),
            |s| s.parent_turn_id = Some("parent-turn".into()),
            |s| s.root_turn_id = Some("root-turn".into()),
        ];
        for mutate in mutations {
            let mut changed = first.clone();
            mutate(&mut changed.parameters.session);
            assert_ne!(
                request_hash(&first).unwrap(),
                request_hash(&changed).unwrap()
            );
        }

        // 同名业务键不属于会话关联 ID，不能跟随路径过滤一起丢失。
        let mut changed = first.clone();
        changed.parameters.metadata = Some(
            [("request_id".into(), "business-value".into())]
                .into_iter()
                .collect(),
        );
        assert_ne!(
            request_hash(&first).unwrap(),
            request_hash(&changed).unwrap()
        );
    }

    #[test]
    fn inheritance_resets_participate_in_retry_identity() {
        use crate::protocol::ir::ParameterReset;
        let first = AiRequest::new("model", Vec::new());
        let mut changed = first.clone();
        changed.parameters.resets = vec![ParameterReset::NativeTools];
        assert_ne!(
            request_hash(&first).unwrap(),
            request_hash(&changed).unwrap()
        );
        changed.parameters.resets = vec![ParameterReset::ReasoningSummary];
        assert_ne!(
            request_hash(&first).unwrap(),
            request_hash(&changed).unwrap()
        );
    }

    #[test]
    fn business_json_types_order_and_private_number_lookalikes_stay_distinct() {
        let number: serde_json::Value = serde_json::from_str("18446744073709551617").unwrap();
        let payloads = [
            number,
            json!({"$serde_json::private::Number": "18446744073709551617"}),
            json!("18446744073709551617"),
            json!([1, 2]),
            json!([2, 1]),
            json!({"0": 1, "1": 2}),
            json!(null),
            json!("null"),
        ];
        let hashes: Vec<_> = payloads
            .into_iter()
            .map(|payload| {
                let mut request = AiRequest::new("model", Vec::new());
                request.tools = Some(vec![crate::protocol::ir::ToolSpec {
                    name: "lookup".into(),
                    description: None,
                    parameters: payload,
                    strict: None,
                    defer_loading: None,
                }]);
                request_hash(&request).unwrap()
            })
            .collect();
        for (index, hash) in hashes.iter().enumerate() {
            assert!(!hashes[index + 1..].contains(hash));
        }
    }
}
