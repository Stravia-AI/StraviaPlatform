use super::*;
use serde_json::json;

#[test]
fn legacy_parity_before_and_after_v2_round_trip() -> anyhow::Result<()> {
    let labels = [
        "infer",
        "media_image",
        "image_output",
        "search",
        "audio_speech",
        "audio_transcription",
    ];
    for mask in 0..1usize << labels.len() {
        let mut capabilities = vec!["unknown", "/v1/responses", "reasoning"];
        capabilities.extend(
            labels
                .iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, label)| *label),
        );
        for output in [
            None,
            Some(vec![]),
            Some(vec!["text"]),
            Some(vec!["image"]),
            Some(vec!["image", "text"]),
            Some(vec!["audio"]),
        ] {
            let mut legacy = json!({"capabilities": capabilities});
            if let Some(output) = &output {
                legacy["modalities"] = json!({"output":output});
            }
            let metadata: ProviderModelMetadata = serde_json::from_value(legacy)?;
            let value = metadata.to_value()?;
            assert_eq!(value["schema_version"], 2);
            assert!(value.get("capabilities").is_none());
            assert_eq!(
                value["features"],
                json!(["unknown", "/v1/responses", "reasoning"])
            );
            assert!(value["modalities"].get("input").is_none());
            assert_eq!(
                value["modalities"].get("output").cloned(),
                output.as_ref().map(|o| json!(o))
            );
            let decoded: ProviderModelMetadata = serde_json::from_value(value)?;
            assert_eq!(decoded, metadata);
            for channel in [false, true] {
                let output = output.as_deref().unwrap_or_default();
                let expected = RoutePurpose::ALL
                    .into_iter()
                    .filter(|purpose| match purpose {
                        RoutePurpose::Inference => {
                            output.contains(&"text")
                                && (mask == 0 || capabilities.contains(&"infer"))
                        }
                        RoutePurpose::ImageGeneration => output.contains(&"image"),
                        RoutePurpose::WebSearch => {
                            channel && (mask == 0 || capabilities.contains(&"search"))
                        }
                        RoutePurpose::AudioSpeech => capabilities.contains(&"audio_speech"),
                        RoutePurpose::AudioTranscription => {
                            capabilities.contains(&"audio_transcription")
                        }
                        RoutePurpose::Embedding | RoutePurpose::Rerank => false,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    eligible_route_purposes(&decoded, channel).collect::<Vec<_>>(),
                    expected
                );
            }
        }
    }
    Ok(())
}

#[test]
fn operations_override_modalities_and_presets_are_exact() -> anyhow::Result<()> {
    for (id, operation) in [
        ("whisper-1", AudioTranscription),
        ("tts-1", AudioSpeech),
        ("gpt-image-1", ImageGeneration),
        ("search", WebSearch),
    ] {
        let model = ProviderModelMetadata::from_source_value(id, json!({}))?;
        assert_eq!(model.operations, [operation]);
        assert!(!model.has_specification());
        assert_eq!(model.provenance["operations"], DeclarationSource::Preset);
        assert_eq!(
            eligible_route_purposes(&model, true).collect::<Vec<_>>(),
            [operation.purpose()]
        );
        let custom = ProviderModelMetadata::from_source_value(
            &format!("{id}-zy"),
            json!({"schema_version":2}),
        )?;
        assert!(custom.operations.is_empty());
    }
    for id in ["rerank", "text-embedding-3-small"] {
        let model = ProviderModelMetadata::from_source_value(
            id,
            json!({"modalities":{"output":["text"]}}),
        )?;
        assert!(model.operations.is_empty());
    }
    let explicit = ProviderModelMetadata::from_value(
        "m",
        json!({"operations":["infer"], "modalities":{"output":["image"]}}),
    )?;
    assert_eq!(
        eligible_route_purposes(&explicit, true).collect::<Vec<_>>(),
        [RoutePurpose::Inference]
    );
    Ok(())
}

#[test]
fn discovery_pin_and_restore_keep_field_origins_and_empty_arrays() -> anyhow::Result<()> {
    let template = json!({"operations":["infer"],"modalities":{"input":["text"],"output":["text"]},"features":["unknown"]});
    let upstream =
        json!({"modalities":{"input":[]},"operations":[],"provenance":{"operations":"user"}});
    let source = ProviderModelMetadata::from_discovery("tts-1", Some(template), upstream)?;
    assert_eq!(
        source.to_value()?["modalities"],
        json!({"input":[],"output":["text"]})
    );
    assert!(source.operations.is_empty());
    assert_eq!(source.provenance["operations"], DeclarationSource::Upstream);
    assert_eq!(
        source.provenance["modalities.input"],
        DeclarationSource::Upstream
    );
    assert_eq!(
        source.provenance["modalities.output"],
        DeclarationSource::Catalog
    );
    assert_eq!(source.provenance["features"], DeclarationSource::Catalog);
    let changes = BTreeMap::from([
        ("operations".into(), json!(["audio_speech"])),
        ("modalities.output".into(), json!([])),
    ]);
    let edited = apply_provider_model_changes(&source, &changes)?;
    let fields = change_fields(&changes)?;
    let merged = merge_source_specification(&edited, &source, &fields)?;
    assert_eq!(merged.operations, [AudioSpeech]);
    assert_eq!(merged.to_value()?["modalities"]["output"], json!([]));
    assert_eq!(merged.features, ["unknown"]);
    assert_eq!(merged.provenance["operations"], DeclarationSource::User);
    assert_eq!(
        restore_source_fields(&merged, &source, &fields.into_iter().collect::<Vec<_>>())?,
        source
    );
    assert!(
        apply_provider_model_changes(
            &source,
            &BTreeMap::from([("operations".into(), json!(["search"]))])
        )
        .is_err()
    );
    Ok(())
}
