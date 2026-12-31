use serde_json::json;
use stravia_vendor_sdk::{DiscoverResponse, DiscoveredModel};

pub(crate) fn merge_entry(
    response: &mut DiscoverResponse,
    id: &str,
    display_name: &str,
    editable: bool,
    restricted: bool,
) {
    let input: &[&str] = if editable {
        &["text", "image"]
    } else {
        &["text"]
    };
    if let Some(model) = response.models.iter_mut().find(|model| model.id == id) {
        crate::add_media_image_capability(model);
        let modalities = model
            .metadata
            .entry("modalities".into())
            .or_insert_with(|| json!({}));
        if !modalities.is_object() {
            *modalities = json!({});
        }
        let modalities = modalities.as_object_mut().unwrap();
        for (key, additions) in [("input", input), ("output", &["image"][..])] {
            let field = modalities.entry(key).or_insert_with(|| json!([]));
            if !field.is_array() {
                *field = json!([]);
            }
            let values = field.as_array_mut().unwrap();
            if key == "input" && !editable {
                values.retain(|value| value.as_str() != Some("image"));
            }
            for &addition in additions {
                if !values.iter().any(|value| value.as_str() == Some(addition)) {
                    values.push(json!(addition));
                }
            }
        }
    } else if !restricted && response.next_cursor.is_none() {
        response.models.push(DiscoveredModel {
            id: id.to_owned(),
            display_name: display_name.to_owned(),
            family: None,
            selector: Some(id.to_owned()),
            capabilities: vec!["media_image".into()],
            metadata: [
                ("schema_version".into(), json!(2)),
                ("operations".into(), json!(["image_generation"])),
                (
                    "modalities".into(),
                    json!({"input": input, "output": ["image"]}),
                ),
            ]
            .into_iter()
            .collect(),
        });
    }
}
