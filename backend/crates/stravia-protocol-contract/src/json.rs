//! 大型 JSON 值的紧凑序列化。只需要长度时不分配正文，写正文时不再预扫描。

use std::io::{self, Write};

use serde::Serialize;

struct JsonWriter<W> {
    output: W,
    len: usize,
}

impl<W: Write> Write for JsonWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let next = self
            .len
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("JSON size exceeds address space"))?;
        self.output.write_all(bytes)?;
        self.len = next;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

/// 返回紧凑 JSON 的 UTF-8 字节数，不分配完整正文。
pub fn serialized_len<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<usize> {
    let mut writer = JsonWriter {
        output: io::sink(),
        len: 0,
    };
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.len)
}

/// 单遍编码。容量仅是初始提示，协议限额仍由宿主按实际字节数判定。
pub fn to_vec<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<Vec<u8>> {
    let mut writer = JsonWriter {
        output: Vec::with_capacity(1024),
        len: 0,
    };
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn writes_once_and_matches_compact_utf8() {
        struct Once(Cell<bool>, String);
        impl Serialize for Once {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                assert!(!self.0.replace(true));
                serializer.serialize_str(&self.1)
            }
        }
        let value = Once(Cell::new(false), "多语🙂\n\"\\\0".repeat(32_768));
        let expected = serde_json::to_vec(&value.1).unwrap();
        assert_eq!(serialized_len(&value.1).unwrap(), expected.len());
        assert_eq!(to_vec(&value).unwrap(), expected);
    }

    #[test]
    fn size_overflow_preserves_the_error_before_writing() {
        let mut writer = JsonWriter {
            output: Vec::new(),
            len: usize::MAX,
        };
        let error = serde_json::to_writer(&mut writer, &true).unwrap_err();
        assert_eq!(error.to_string(), "JSON size exceeds address space");
        assert!(writer.output.is_empty());
    }
}
