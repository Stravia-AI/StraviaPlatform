use super::*;
use serde_json::Value;

pub(super) fn register() -> (Router<Gateway>, Vec<Value>) {
    (Router::new(), Vec::new())
}
