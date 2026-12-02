//! Strict request syntax and target model capability validation for STT.

use stravia_worker_contract::{ModelCapabilityMetadata, SttResponseFormat, TimestampGranularity};

use super::types::{AudioTranscriptionError, AudioTranscriptionFormFields};

/// Validates request-level parameter syntax and mutual-exclusion rules before routing.
pub fn validate_request_syntax(
    fields: &AudioTranscriptionFormFields,
) -> Result<(), AudioTranscriptionError> {
    if fields.model.trim().is_empty() {
        return Err(AudioTranscriptionError::invalid_request(
            Some("model".to_owned()),
            "missing_required_parameter",
            "Missing required parameter: 'model'",
        ));
    }

    if fields.language.is_some() && !fields.languages.is_empty() {
        return Err(AudioTranscriptionError::unsupported_parameter(
            Some("languages".to_owned()),
            "'language' and 'languages[]' cannot both be specified in the same request",
        ));
    }

    if fields.response_format == SttResponseFormat::Unknown {
        return Err(AudioTranscriptionError::unsupported_parameter(
            Some("response_format".to_owned()),
            "Unsupported response_format; expected one of: json, text, verbose_json, srt, vtt, diarized_json",
        ));
    }

    if let Some(temp) = fields.temperature
        && (!temp.is_finite() || !(0.0..=1.0).contains(&temp))
    {
        return Err(AudioTranscriptionError::invalid_request(
            Some("temperature".to_owned()),
            "invalid_value",
            "temperature must be a finite number between 0.0 and 1.0",
        ));
    }

    if fields
        .timestamp_granularities
        .contains(&TimestampGranularity::Unknown)
    {
        return Err(AudioTranscriptionError::unsupported_parameter(
            Some("timestamp_granularities".to_owned()),
            "Unsupported timestamp_granularities value; expected 'segment' or 'word'",
        ));
    }

    for inc in &fields.include {
        if inc != "logprobs" {
            return Err(AudioTranscriptionError::unsupported_parameter(
                Some("include".to_owned()),
                format!("Unsupported include parameter '{inc}'; only 'logprobs' is supported"),
            ));
        }
    }

    if !fields.known_speaker_references.is_empty()
        && fields.known_speaker_references.len() != fields.known_speaker_names.len()
    {
        return Err(AudioTranscriptionError::invalid_request(
            Some("known_speaker_references".to_owned()),
            "invalid_value",
            "known_speaker_references[] must match the length of known_speaker_names[]",
        ));
    }

    Ok(())
}

/// Enforces the Strict capability matrix against the selected Worker model's metadata.
///
/// Any unsupported capability returns `400 unsupported_parameter` immediately
/// without silent degradation or parameter dropping.
pub fn validate_worker_model_capabilities(
    fields: &AudioTranscriptionFormFields,
    caps: &ModelCapabilityMetadata,
) -> Result<(), AudioTranscriptionError> {
    if fields.response_format == SttResponseFormat::DiarizedJson && !caps.supports_diarization {
        return Err(AudioTranscriptionError::unsupported_parameter(
            Some("response_format".to_owned()),
            "Selected model does not support diarization (response_format='diarized_json')",
        ));
    }

    if (!fields.known_speaker_names.is_empty() || !fields.known_speaker_references.is_empty())
        && !caps.supports_diarization
    {
        return Err(AudioTranscriptionError::unsupported_parameter(
            Some("known_speaker_names".to_owned()),
            "Selected model does not support speaker diarization (known_speaker_names[]/known_speaker_references[])",
        ));
    }

    let requires_timestamps = !fields.timestamp_granularities.is_empty()
        || matches!(
            fields.response_format,
            SttResponseFormat::Srt | SttResponseFormat::Vtt | SttResponseFormat::VerboseJson
        );
    if requires_timestamps && !caps.supports_timestamps {
        let param = if !fields.timestamp_granularities.is_empty() {
            "timestamp_granularities"
        } else {
            "response_format"
        };
        return Err(AudioTranscriptionError::unsupported_parameter(
            Some(param.to_owned()),
            format!("Selected model does not support timestamps required by {param}"),
        ));
    }

    if fields
        .timestamp_granularities
        .contains(&TimestampGranularity::Word)
        && !caps.supports_word_timestamps
    {
        return Err(AudioTranscriptionError::unsupported_parameter(
            Some("timestamp_granularities".to_owned()),
            "Selected model does not support word-level timestamps",
        ));
    }

    if fields.include.iter().any(|v| v == "logprobs") && !caps.supports_logprobs {
        return Err(AudioTranscriptionError::unsupported_parameter(
            Some("include".to_owned()),
            "Selected model does not support logprobs (include[]=logprobs)",
        ));
    }

    if fields.stream && !caps.supports_streaming {
        return Err(AudioTranscriptionError::unsupported_parameter(
            Some("stream".to_owned()),
            "Selected model does not support streaming transcription (stream=true)",
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_fields() -> AudioTranscriptionFormFields {
        AudioTranscriptionFormFields {
            model: "whisper-local".to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn language_and_languages_conflict_is_rejected_with_unsupported_parameter() {
        let mut fields = base_fields();
        fields.language = Some("en".to_owned());
        fields.languages = vec!["en".to_owned(), "zh".to_owned()];

        let err = validate_request_syntax(&fields).unwrap_err();
        assert_eq!(err.http_status_code(), 400);
        assert_eq!(err.error_code(), "unsupported_parameter");
    }

    #[test]
    fn strict_capability_matrix_rejects_every_unsupported_feature() {
        let bare_caps = ModelCapabilityMetadata::default();

        // 1. diarized_json
        let mut f = base_fields();
        f.response_format = SttResponseFormat::DiarizedJson;
        assert_eq!(
            validate_worker_model_capabilities(&f, &bare_caps)
                .unwrap_err()
                .error_code(),
            "unsupported_parameter"
        );

        // 2. known_speaker_names
        let mut f = base_fields();
        f.known_speaker_names = vec!["Alice".to_owned()];
        assert_eq!(
            validate_worker_model_capabilities(&f, &bare_caps)
                .unwrap_err()
                .error_code(),
            "unsupported_parameter"
        );

        // 3. timestamp_granularities, srt, vtt, verbose_json
        for fmt in [
            SttResponseFormat::Srt,
            SttResponseFormat::Vtt,
            SttResponseFormat::VerboseJson,
        ] {
            let mut f = base_fields();
            f.response_format = fmt;
            assert_eq!(
                validate_worker_model_capabilities(&f, &bare_caps)
                    .unwrap_err()
                    .error_code(),
                "unsupported_parameter"
            );
        }
        let mut f = base_fields();
        f.timestamp_granularities = vec![TimestampGranularity::Segment];
        assert_eq!(
            validate_worker_model_capabilities(&f, &bare_caps)
                .unwrap_err()
                .error_code(),
            "unsupported_parameter"
        );

        // 4. word timestamps without supports_word_timestamps
        let seg_only = ModelCapabilityMetadata {
            supports_timestamps: true,
            supports_word_timestamps: false,
            ..Default::default()
        };
        let mut f = base_fields();
        f.timestamp_granularities = vec![TimestampGranularity::Word];
        assert_eq!(
            validate_worker_model_capabilities(&f, &seg_only)
                .unwrap_err()
                .error_code(),
            "unsupported_parameter"
        );

        // 5. include[]=logprobs
        let mut f = base_fields();
        f.include = vec!["logprobs".to_owned()];
        assert_eq!(
            validate_worker_model_capabilities(&f, &bare_caps)
                .unwrap_err()
                .error_code(),
            "unsupported_parameter"
        );

        // 6. stream=true
        let mut f = base_fields();
        f.stream = true;
        assert_eq!(
            validate_worker_model_capabilities(&f, &bare_caps)
                .unwrap_err()
                .error_code(),
            "unsupported_parameter"
        );

        // 7. Full capabilities pass all checks
        let full_caps = ModelCapabilityMetadata {
            supports_streaming: true,
            supports_timestamps: true,
            supports_word_timestamps: true,
            supports_diarization: true,
            supports_logprobs: true,
            ..Default::default()
        };
        let mut f = base_fields();
        f.response_format = SttResponseFormat::DiarizedJson;
        f.known_speaker_names = vec!["Alice".to_owned()];
        f.timestamp_granularities = vec![TimestampGranularity::Word];
        f.include = vec!["logprobs".to_owned()];
        f.stream = true;
        assert!(validate_worker_model_capabilities(&f, &full_caps).is_ok());
    }
}
