//! Admission through the public loader, using executable controlled Components.
use stravia_runtime_contract::identifier::encode_digest;
use stravia_runtime_contract::protocol::ir::canonical::{hash_bytes, hash_hex};
use stravia_vendor_runtime::{LoadError, VendorRuntime};

fn descriptor() -> serde_json::Value {
    serde_json::json!({
        "vendor_id": "admission-probe", "version": "1.0.0", "display_name": "Admission probe",
        "canonical_format_version": 1, "kind": "dedicated",
        "providers": [{
            "provider_id": "admission-probe", "display_name": "Admission probe",
            "capabilities": ["infer"],
            "channels": [{"id": "default", "name": {"en-US": "Default"},
                "protocol": "test", "capabilities": ["infer"]}]
        }]
    })
}

// The non-descriptor exports have their real sealed WIT signatures, but trap if
// called: admission must not generate a model request to test compatibility.
fn component(json: &str, imports: &str, trap_descriptor: bool) -> Vec<u8> {
    let escaped: String = json.bytes().map(|byte| format!("\\{byte:02x}")).collect();
    let length: String = (json.len() as u32)
        .to_le_bytes()
        .iter()
        .map(|byte| format!("\\{byte:02x}"))
        .collect();
    let body = if trap_descriptor {
        "unreachable"
    } else {
        "i32.const 8"
    };
    wat::parse_str(format!(r#"(component
        {imports}
        (type $payload-definition (record (field "format" u32) (field "body" (list u8))))
        (export $payload "canonical-payload" (type $payload-definition))
        (type $operation-definition (enum "infer" "compact" "search" "media-image" "auth"
            "discover" "allowance" "config-validation" "connection-check"))
        (export $operation "operation-kind" (type $operation-definition))
        (type $model-error-definition (variant (case "authentication-error") (case "authorization-error")
            (case "not-found-error") (case "rate-limit-error") (case "quota-exceeded")
            (case "invalid-request") (case "server-error") (case "service-unavailable")
            (case "timeout") (case "content-filtered") (case "context-length-exceeded")
            (case "model-not-available") (case "stream-mid-error") (case "unexpected-eof")
            (case "unknown") (case "other" string)))
        (export $model-error "model-error-kind" (type $model-error-definition))
        (type $upstream-definition (record (field "model-error-kind" (option $model-error))
            (field "retry-after-milliseconds" (option u64))
            (field "transport-failure" (option string))))
        (export $upstream "upstream-failure" (type $upstream-definition))
        (type $error-kind-definition (variant (case "unsupported") (case "invalid")
            (case "invalid-response") (case "auth") (case "continuation-not-found")
            (case "continuation-unavailable") (case "protected-reasoning-rejected")
            (case "upstream" $upstream) (case "trapped") (case "cancelled")
            (case "deadline-exceeded") (case "resource-exhausted") (case "provider-not-found")))
        (export $error-kind "error-kind" (type $error-kind-definition))
        (type $error-definition (record (field "kind" $error-kind) (field "message" string)
            (field "upstream-status" (option u16))))
        (export $error "plugin-error" (type $error-definition))
        (type $provider-definition (record (field "provider-id" string) (field "channel" string)
            (field "base-url" string) (field "protocol" string) (field "options" (list u8))
            (field "secrets" (list u8)) (field "model" (option string))
            (field "model-metadata" (option (list u8)))
            (field "client-headers" (list (tuple string string)))
            (field "operation-metadata" (list u8))))
        (export $provider "provider-snapshot" (type $provider-definition))
        (type $input-definition (record (field "provider" $provider) (field "input" $payload)))
        (export $input "operation-input" (type $input-definition))
        (core module $m
            (memory (export "memory") 1)
            (data (i32.const 8) "\20\00\00\00{length}")
            (data (i32.const 32) "{escaped}")
            (func (export "descriptor") (result i32) {body})
            (func (export "indirect") (param i32) (result i32) unreachable)
            (func (export "sync") (param i32 i32 i32) (result i32) unreachable)
            (func (export "realloc") (param i32 i32 i32 i32) (result i32) unreachable))
        (core instance $i (instantiate $m))
        (func (export "descriptor") (result string)
            (canon lift (core func $i "descriptor") (memory (core memory $i "memory"))))
        (func (export "select-protocol") (param "operation" $operation) (param "channel" string)
            (param "provider" $provider) (param "request" $payload)
            (result (result string (error $error)))
            (canon lift (core func $i "indirect") (memory (core memory $i "memory")) (realloc (core func $i "realloc"))))
        (func (export "execute") (param "operation" $operation) (param "channel" string)
            (param "input" $input) (result (result (list u8) (error $error)))
            (canon lift (core func $i "indirect") (memory (core memory $i "memory")) (realloc (core func $i "realloc"))))
        (func (export "sync-catalog") (param "input" $payload)
            (result (result $payload (error $error)))
            (canon lift (core func $i "sync") (memory (core memory $i "memory")) (realloc (core func $i "realloc")))))"#))
        .expect("controlled vendor component")
}

#[tokio::test]
async fn executable_old_stable_imports_and_build_metadata_are_admitted() {
    let runtime = VendorRuntime::new().expect("runtime");
    for name in [
        "stravia:net/http@1.0.0",
        "stravia:state/store@1.0.0",
        "stravia:vendor/host@1.0.0+released",
        "stravia:platform/helpers@2.0.0",
        "wasi:random/random@0.2.0",
        "wasi:random/random@0.2.13+toolchain",
    ] {
        let bytes = component(
            &descriptor().to_string(),
            &format!("(import \"{name}\" (instance))"),
            false,
        );
        let loaded = runtime
            .load(&bytes)
            .await
            .unwrap_or_else(|error| panic!("{name}: {error:?}"));
        assert_eq!(loaded.descriptor().vendor_id, "admission-probe");
        assert_eq!(loaded.identity(), encode_digest(&hash_bytes(&bytes)));
        assert!(
            runtime
                .cached_rejection(&hash_hex(&hash_bytes(&bytes)))
                .is_none()
        );
    }
}

#[tokio::test]
async fn actual_function_and_resource_types_and_required_exports_are_checked() {
    let runtime = VendorRuntime::new().expect("runtime");
    for source in [
        "(component)",
        r#"(component (import "stravia:vendor/host@1.0.0" (instance
            (export "read-private-state" (func (result u32))))))"#,
        r#"(component (import "stravia:net/http@1.0.0" (instance
            (export "response" (type (sub resource)))
            (export "[method]response.status" (func (param "self" (borrow 0)) (result string))))))"#,
        r#"(component (core module $m (func (export "descriptor") (result i32) i32.const 0))
            (core instance $i (instantiate $m))
            (func (export "descriptor") (result u32) (canon lift (core func $i "descriptor"))))"#,
    ] {
        let bytes = wat::parse_str(source).expect("controlled type mismatch");
        assert!(matches!(
            runtime.load(&bytes).await,
            Err(LoadError::IncompatibleComponent(_))
        ));
        let digest = hash_hex(&hash_bytes(&bytes));
        assert!(matches!(
            runtime.cached_rejection(&digest),
            Some(LoadError::IncompatibleComponent(_))
        ));
    }
}

#[tokio::test]
async fn descriptor_and_canonical_failures_are_negative_cached_but_traps_are_not() {
    let runtime = VendorRuntime::new().expect("runtime");
    let mut future = descriptor();
    future["canonical_format_version"] = 2.into();
    let mut invalid = descriptor();
    invalid["vendor_id"] = "INVALID ID".into();
    for (json, kind) in [
        ("not json".to_owned(), 0),
        (invalid.to_string(), 1),
        (future.to_string(), 2),
    ] {
        let bytes = component(&json, "", false);
        let digest = hash_hex(&hash_bytes(&bytes));
        let error = runtime.load(&bytes).await.err().expect("contract rejected");
        let cached = runtime
            .cached_rejection(&digest)
            .expect("deterministic rejection cached");
        match kind {
            0 => assert!(matches!(
                (error, cached),
                (LoadError::DescriptorJson(_), LoadError::DescriptorJson(_))
            )),
            1 => assert!(matches!(
                (error, cached),
                (
                    LoadError::DescriptorInvalid(_),
                    LoadError::DescriptorInvalid(_)
                )
            )),
            _ => assert!(matches!(
                (error, cached),
                (
                    LoadError::CanonicalFormat {
                        actual: 2,
                        expected: 1
                    },
                    LoadError::CanonicalFormat {
                        actual: 2,
                        expected: 1
                    }
                )
            )),
        }
    }
    let bytes = component(&descriptor().to_string(), "", true);
    assert!(matches!(
        runtime.load(&bytes).await,
        Err(LoadError::DescriptorExecution(_))
    ));
    assert!(
        runtime
            .cached_rejection(&hash_hex(&hash_bytes(&bytes)))
            .is_none()
    );
}

#[tokio::test]
async fn rejection_records_survive_restart_and_corruption_never_authorizes_loading() {
    let workspace = tempfile::tempdir().expect("workspace");
    let directory = workspace.path().join("admissions");
    let bytes =
        wat::parse_str("(component (import \"stravia:net/http@1.2.0\" (instance)))").unwrap();
    let digest = hash_hex(&hash_bytes(&bytes));
    let cold = VendorRuntime::new()
        .unwrap()
        .with_admission_records(&directory);
    assert!(matches!(
        cold.load(&bytes).await,
        Err(LoadError::RequiresNewerHost { .. })
    ));
    drop(cold);
    let warm = VendorRuntime::new()
        .unwrap()
        .with_admission_records(&directory);
    assert!(matches!(
        warm.cached_rejection(&digest),
        Some(LoadError::RequiresNewerHost { .. })
    ));
    let path = directory.join(format!("{digest}.rejected.json"));
    std::fs::write(&path, b"{ truncated").unwrap();
    assert!(warm.cached_rejection(&digest).is_none());
    assert!(matches!(
        warm.load(&bytes).await,
        Err(LoadError::RequiresNewerHost { .. })
    ));
    drop(warm);
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record["host"] = "different-executable-same-display-version".into();
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    let rebuilt = VendorRuntime::new()
        .unwrap()
        .with_admission_records(&directory);
    assert!(rebuilt.cached_rejection(&digest).is_none());
    assert!(matches!(
        rebuilt.load(&bytes).await,
        Err(LoadError::RequiresNewerHost { .. })
    ));
    assert!(rebuilt.cached_rejection("not-a-digest").is_none());
}

#[tokio::test]
async fn transient_execution_and_storage_errors_do_not_blacklist_components() {
    let runtime = VendorRuntime::new().unwrap();
    let bytes = component(&descriptor().to_string(), "", false);
    let digest = hash_hex(&hash_bytes(&bytes));
    for error in [
        LoadError::CompilationCache("temporary storage failure".into()),
        LoadError::DescriptorExecution("descriptor scheduling deadline elapsed".into()),
    ] {
        runtime.record_rejection(&digest, &error).await.unwrap();
        assert!(runtime.cached_rejection(&digest).is_none());
    }
    assert_eq!(
        runtime.load(&bytes).await.unwrap().descriptor().vendor_id,
        "admission-probe"
    );
}
