use std::fmt;

use serde::de::{SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use stravia_worker_contract::{
    EmbeddingTaskPayload, MAX_INLINE_PAYLOAD_BYTES, MAX_TEXT_BATCH, RerankTaskPayload, TaskPayload,
    fits_inline,
};

use super::{TextEndpoint, TextRetrievalError as Error};

// 不用 untagged 缓冲整个数组：大量极短字符串也必须在批量上限处停止分配。
struct TextBatch;

impl<'de> Visitor<'de> for TextBatch {
    type Value = Vec<String>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("text or an array of texts")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(vec![value.to_owned()])
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut batch = Vec::new();
        while let Some(text) = seq.next_element::<String>()? {
            if batch.len() == MAX_TEXT_BATCH {
                return Err(serde::de::Error::custom("batch too large"));
            }
            batch.push(text);
        }
        Ok(batch)
    }
}

fn input<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    d.deserialize_any(TextBatch)
}

fn documents<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    d.deserialize_seq(TextBatch)
}

fn top_n<'de, D: Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    usize::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Embeddings {
    model: String,
    #[serde(deserialize_with = "input")]
    input: Vec<String>,
    #[serde(default, deserialize_with = "encoding")]
    encoding_format: Option<String>,
}

fn encoding<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rerank {
    model: String,
    query: String,
    #[serde(deserialize_with = "documents")]
    documents: Vec<String>,
    #[serde(default, deserialize_with = "top_n")]
    top_n: Option<usize>,
}

pub(super) struct Request {
    pub model: String,
    pub payload: TaskPayload,
    pub count: usize,
    pub top_n: Option<usize>,
}

fn validate_batch(batch: &[String], field: &'static str) -> Result<(), Error> {
    if batch.is_empty() || batch.iter().any(|text| text.trim().is_empty()) {
        return Err(Error::invalid(
            field,
            "Provide at least one text. Every text must contain non-whitespace characters.",
        ));
    }
    Ok(())
}

impl Request {
    pub fn parse(endpoint: TextEndpoint, body: &[u8]) -> Result<Self, Error> {
        if body.len() > MAX_INLINE_PAYLOAD_BYTES {
            return Err(Error::too_large());
        }
        let request = match endpoint {
            TextEndpoint::Embeddings => {
                let req: Embeddings = serde_json::from_slice(body).map_err(|_| Error::new(
                    400, "invalid_request_error", format!("Expected only model, input (a string or up to {MAX_TEXT_BATCH} strings) and optional encoding_format (float). Split larger batches."),
                ))?;
                if req.encoding_format.as_deref().is_some_and(|v| v != "float") {
                    return Err(Error::invalid(
                        "encoding_format",
                        "Only float encoding is supported.",
                    ));
                }
                validate_batch(&req.input, "input")?;
                Self {
                    model: req.model,
                    count: req.input.len(),
                    top_n: None,
                    payload: TaskPayload::Embedding(EmbeddingTaskPayload {
                        input: req.input,
                        space_id: String::new(),
                    }),
                }
            }
            TextEndpoint::Rerank => {
                let req: Rerank = serde_json::from_slice(body).map_err(|_| Error::new(
                    400, "invalid_request_error", format!("Expected only model, query, documents (up to {MAX_TEXT_BATCH} strings) and optional top_n (a positive integer). Split larger batches."),
                ))?;
                if req.query.trim().is_empty() {
                    return Err(Error::invalid("query", "Provide a non-blank query."));
                }
                validate_batch(&req.documents, "documents")?;
                if req.top_n.is_some_and(|n| n == 0 || n > req.documents.len()) {
                    return Err(Error::invalid(
                        "top_n",
                        "top_n must be between 1 and the number of documents.",
                    ));
                }
                Self {
                    model: req.model,
                    count: req.documents.len(),
                    top_n: req.top_n,
                    payload: TaskPayload::Rerank(RerankTaskPayload {
                        query: req.query,
                        documents: req.documents,
                        space_id: String::new(),
                    }),
                }
            }
        };
        if request.model.trim().is_empty() {
            return Err(Error::invalid("model", "Provide a route ID."));
        }
        Ok(request)
    }

    pub fn bind(&mut self, space_id: String) -> Result<(), Error> {
        match &mut self.payload {
            TaskPayload::Embedding(p) => p.space_id = space_id,
            TaskPayload::Rerank(p) => p.space_id = space_id,
            _ => unreachable!("text request"),
        }
        if !fits_inline(&self.payload) {
            return Err(Error::too_large());
        }
        Ok(())
    }
}
