use serde::Serialize;
use stravia_worker_contract::{
    ScoreKind, TaskError, TaskErrorCode, TaskOutcome, TaskResultOutput, TextModelMetadata,
    TextResultItem, TextTaskResult, fits_inline,
};

use super::request::Request;

/// 整批校验完成的客户端响应。向量按输入顺序，排名按分数降序再按原始索引升序。
#[derive(Serialize)]
pub struct TextResponse {
    model: String,
    usage: Usage,
    #[serde(flatten)]
    output: Output,
}

#[derive(Serialize)]
struct Usage {
    prompt_tokens: i64,
    total_tokens: i64,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Output {
    Embeddings {
        object: &'static str,
        data: Vec<Embedding>,
    },
    Rerank {
        score_kind: ScoreKind,
        results: Vec<Rank>,
    },
}

#[derive(Serialize)]
struct Embedding {
    object: &'static str,
    index: u32,
    embedding: Vec<f32>,
}

#[derive(Serialize)]
struct Rank {
    index: u32,
    relevance_score: f32,
}

fn invalid() -> TaskError {
    TaskError::new(TaskErrorCode::ExecutionFailed, "Invalid text result")
}

impl TextResponse {
    pub(super) fn input_tokens(&self) -> i64 {
        self.usage.total_tokens
    }

    pub(super) fn checked(
        request: &Request,
        metadata: &TextModelMetadata,
        outcome: TaskOutcome,
    ) -> Result<Self, TaskError> {
        let payload = match outcome {
            TaskOutcome::Failed { error } => return Err(error),
            TaskOutcome::Succeeded {
                output: TaskResultOutput::Inline { payload, .. },
                ..
            } => payload,
            _ => return Err(invalid()),
        };
        if !fits_inline(&payload) {
            return Err(invalid());
        }
        let result: TextTaskResult = serde_json::from_value(payload).map_err(|_| invalid())?;
        if !result.matches_batch(metadata, request.count) {
            return Err(invalid());
        }
        let tokens = result.input_tokens as i64;
        let output = match (metadata.dimensions, metadata.score_kind) {
            (Some(_), None) => {
                let mut data = Vec::with_capacity(request.count);
                for item in result.items {
                    let TextResultItem::Embedding { index, embedding } = item else {
                        return Err(invalid());
                    };
                    data.push(Embedding {
                        object: "embedding",
                        index,
                        embedding,
                    });
                }
                Output::Embeddings {
                    object: "list",
                    data,
                }
            }
            (None, Some(score_kind)) => {
                let mut results = Vec::with_capacity(request.count);
                for item in result.items {
                    let TextResultItem::Rerank {
                        index,
                        relevance_score,
                    } = item
                    else {
                        return Err(invalid());
                    };
                    results.push(Rank {
                        index,
                        relevance_score,
                    });
                }
                // +0 与 -0 同分；仅在排除非有限值后才使用 partial_cmp。
                results.sort_unstable_by(|a, b| {
                    b.relevance_score
                        .partial_cmp(&a.relevance_score)
                        .expect("finite scores")
                        .then(a.index.cmp(&b.index))
                });
                if let Some(n) = request.top_n {
                    results.truncate(n);
                }
                Output::Rerank {
                    score_kind,
                    results,
                }
            }
            _ => return Err(invalid()),
        };
        Ok(Self {
            model: request.model.clone(),
            usage: Usage {
                prompt_tokens: tokens,
                total_tokens: tokens,
            },
            output,
        })
    }
}
