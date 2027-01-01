//! Gateway-local plugin preferences. These can only restrict automatic injection.

use axum::http::HeaderMap;
use stravia_runtime_contract::hook::{
    GenerateExposureScope, ReadExposureScope, TransparentInjectionSnapshot,
};

pub(super) const HEADER: &str = "x-stravia-skip-injection";
const INVALID: &str = "X-Stravia-Skip-Injection must be * alone or a comma-separated list of: \
    web_search, web_search.query, web_search.fetch, media_understanding, \
    media_understanding.image, media_understanding.audio, media_generation, \
    media_generation.image, media_generation.speech, history_recall.";

/// Return the capabilities allowed by all header fields combined, before Key and
/// platform restrictions. Reject the entire declaration without echoing its value.
pub(super) fn parse(headers: &HeaderMap) -> Result<TransparentInjectionSnapshot, &'static str> {
    let (mut query, mut fetch, mut image, mut audio, mut history) = (true, true, true, true, true);
    let mut generate = GenerateExposureScope {
        image: true,
        speech: true,
    };
    let mut wildcard = false;
    let mut specific = false;
    for field in headers.get_all(HEADER) {
        let value = std::str::from_utf8(field.as_bytes()).map_err(|_| INVALID)?;
        for item in value.split(',') {
            match item.trim_matches([' ', '\t']) {
                "*" => {
                    wildcard = true;
                    continue;
                }
                "web_search" => (query, fetch) = (false, false),
                "web_search.query" => query = false,
                "web_search.fetch" => fetch = false,
                "media_understanding" => (image, audio) = (false, false),
                "media_understanding.image" => image = false,
                "media_understanding.audio" => audio = false,
                "media_generation" => (generate.image, generate.speech) = (false, false),
                "media_generation.image" => generate.image = false,
                "media_generation.speech" => generate.speech = false,
                "history_recall" => history = false,
                _ => return Err(INVALID),
            }
            specific = true;
        }
    }
    if wildcard {
        return if specific {
            Err(INVALID)
        } else {
            Ok(TransparentInjectionSnapshot::default())
        };
    }
    let read = ReadExposureScope::branches(query, fetch, image, audio).with_skills();
    Ok(TransparentInjectionSnapshot {
        enabled: true,
        read: if history { read.with_history() } else { read },
        generate,
    })
}
