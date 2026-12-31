use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use stravia_runtime_contract::{CancellationToken, Deadline};
use stravia_vendor_runtime::{LoadError, VendorRuntime};
use stravia_vendor_sdk::{AiRequest, Operation, ProviderSnapshot};

#[tokio::test]
async fn rejects_guest_async_types_before_descriptor_admission() {
    let bytes = wat::parse_str("(component (type (future string)))").expect("async component");
    let mut config = wasmtime::Config::new();
    config.wasm_component_model(true);
    config.wasm_component_model_async(true);
    let engine = wasmtime::Engine::new(&config).expect("async-capable fixture engine");
    wasmtime::component::Component::from_binary(&engine, &bytes)
        .expect("fixture must be a valid component when guest async types are enabled");

    let runtime = VendorRuntime::new().expect("runtime");
    assert!(matches!(
        runtime.load(&bytes).await,
        Err(LoadError::InvalidComponent(_))
    ));
}

#[tokio::test]
async fn rejects_forbidden_wasi_interfaces_and_versions() {
    let runtime = VendorRuntime::new().expect("runtime");
    let mut names = Vec::new();
    for version in ["0.2.0", "0.2.9", "0.2.12", "0.2.13"] {
        for interface in [
            "filesystem/types",
            "filesystem/preopens",
            "sockets/tcp",
            "sockets/udp",
            "sockets/network",
            "sockets/instance-network",
            "http/outgoing-handler",
            "io/streams-impostor",
            "random/random-extra",
            "cli/environment-extra",
        ] {
            names.push(format!("wasi:{interface}@{version}"));
        }
    }
    for version in ["0.1.12", "0.3.0", "0.20.0", "1.2.0", "0.2.13-rc.1"] {
        names.push(format!("wasi:random/random@{version}"));
    }
    names.extend([
        "wasi:random/random".into(),
        "impostor:random/random@0.2.12".into(),
        "wasi:random/random@0.2.12-extra".into(),
        "wasi:random/random@0.2.12-rc.1+build".into(),
    ]);
    for name in names {
        // A valid component with no guest exports: import admission must reject
        // it before descriptor instantiation can fail for a different reason.
        let bytes = wat::parse_str(format!("(component (import \"{name}\" (instance)))"))
            .expect("valid minimal component");
        match runtime.load(&bytes).await {
            Err(LoadError::ForbiddenImport(actual)) => assert_eq!(actual, name),
            Err(other) => panic!("{name}: expected ForbiddenImport, got {other:?}"),
            Ok(_) => panic!("{name}: forbidden import was admitted"),
        }
    }
}

#[tokio::test]
async fn accepts_compatible_vendor_abi_before_descriptor_admission() {
    let runtime = VendorRuntime::new().expect("runtime");
    for version in ["1.0.0", "1.0.1", "1.0.99"] {
        for interface in [
            "vendor/host",
            "vendor/types",
            "net/types",
            "net/http",
            "net/websocket",
            "state/store",
            "codec/transform",
            "inference/http",
            "codec/open-responses",
        ] {
            let name = format!("stravia:{interface}@{version}");
            let bytes = wat::parse_str(format!("(component (import \"{name}\" (instance)))"))
                .expect("valid component without guest exports");
            match runtime.load(&bytes).await {
                Err(LoadError::IncompatibleComponent(_)) => {}
                Err(other) => panic!("{name}: compatible ABI rejected before exports: {other:?}"),
                Ok(_) => panic!("{name}: component without descriptor was admitted"),
            }
        }
    }
    for version in ["2.0.0", "2.0.1", "2.0.99"] {
        for interface in ["platform/helpers", "platform/anthropic-thinking"] {
            let name = format!("stravia:{interface}@{version}");
            let bytes = wat::parse_str(format!("(component (import \"{name}\" (instance)))"))
                .expect("valid component without guest exports");
            match runtime.load(&bytes).await {
                Err(LoadError::IncompatibleComponent(_)) => {}
                Err(other) => panic!("{name}: compatible ABI rejected before exports: {other:?}"),
                Ok(_) => panic!("{name}: component without descriptor was admitted"),
            }
        }
    }
    for interface in [
        "net/types",
        "net/http",
        "net/websocket",
        "state/store",
        "state/volatile",
        "state/journal",
    ] {
        for version in ["1.1.0", "1.1.3"] {
            let name = format!("stravia:{interface}@{version}");
            let bytes =
                wat::parse_str(format!("(component (import \"{name}\" (instance)))")).unwrap();
            match runtime.load(&bytes).await {
                Err(LoadError::IncompatibleComponent(_)) => {}
                Err(other) => panic!("{name}: compatible ABI rejected before exports: {other:?}"),
                Ok(_) => panic!("{name}: component without descriptor was admitted"),
            }
        }
    }
}

#[tokio::test]
async fn rejects_incompatible_vendor_abi_before_descriptor_admission() {
    let runtime = VendorRuntime::new().expect("runtime");
    for version in ["0.4.0", "0.5.2", "0.6.0", "0.6.1", "2.0.0"] {
        for interface in [
            "vendor/host",
            "vendor/types",
            "net/types",
            "net/http",
            "net/websocket",
            "state/store",
            "codec/transform",
            "inference/http",
            "codec/open-responses",
        ] {
            let name = format!("stravia:{interface}@{version}");
            let bytes = wat::parse_str(format!("(component (import \"{name}\" (instance)))"))
                .expect("valid incompatible-ABI component");
            match runtime.load(&bytes).await {
                Err(error @ LoadError::IncompatibleAbi { .. }) => {
                    assert!(error.to_string().contains("rebuild"), "{error}");
                }
                Err(other) => panic!("{name}: expected IncompatibleAbi, got {other:?}"),
                Ok(_) => panic!("{name}: incompatible ABI was admitted"),
            }
        }
    }
    for version in ["0.6.0", "1.0.0", "3.0.0"] {
        for interface in ["platform/helpers", "platform/anthropic-thinking"] {
            let name = format!("stravia:{interface}@{version}");
            let bytes = wat::parse_str(format!("(component (import \"{name}\" (instance)))"))
                .expect("valid incompatible-ABI component");
            match runtime.load(&bytes).await {
                Err(error @ LoadError::IncompatibleAbi { .. }) => {
                    assert!(error.to_string().contains("rebuild"), "{error}");
                }
                Err(other) => panic!("{name}: expected IncompatibleAbi, got {other:?}"),
                Ok(_) => panic!("{name}: incompatible ABI was admitted"),
            }
        }
    }
}

#[tokio::test]
async fn rejects_newer_minor_with_structured_error() {
    let runtime = VendorRuntime::new().expect("runtime");
    for (interface, required, available) in [
        ("vendor/host", "1.1.3", "1.0.0"),
        ("vendor/types", "1.1.3", "1.0.0"),
        ("net/types", "1.2.3", "1.1.0"),
        ("net/http", "1.2.3", "1.1.0"),
        ("net/websocket", "1.2.3", "1.1.0"),
        ("state/store", "1.2.3", "1.1.0"),
        ("state/volatile", "1.2.3", "1.1.0"),
        ("state/journal", "1.2.3", "1.1.0"),
        ("inference/http", "1.1.0", "1.0.0"),
        ("codec/transform", "1.1.0", "1.0.0"),
        ("codec/open-responses", "1.1.0", "1.0.0"),
        ("platform/helpers", "2.1.0", "2.0.0"),
        ("platform/anthropic-thinking", "2.1.0", "2.0.0"),
    ] {
        let interface = format!("stravia:{interface}");
        let name = format!("{interface}@{required}");
        let bytes = wat::parse_str(format!("(component (import \"{name}\" (instance)))"))
            .expect("valid newer-ABI component");
        match runtime.load(&bytes).await {
            Err(LoadError::RequiresNewerHost {
                interface: actual,
                required: actual_required,
                available: actual_available,
            }) => {
                assert_eq!(actual, interface);
                assert_eq!(actual_required, required);
                assert_eq!(actual_available, available);
            }
            Err(other) => panic!("{name}: expected RequiresNewerHost, got {other:?}"),
            Ok(_) => panic!("{name}: newer ABI was admitted"),
        }
    }
}

#[tokio::test]
async fn rejects_unknown_and_unstable_vendor_interfaces() {
    let runtime = VendorRuntime::new().expect("runtime");
    for name in ["stravia:vendor/host@1.0.0-rc.1"] {
        let bytes = wat::parse_str(format!("(component (import \"{name}\" (instance)))"))
            .expect("valid component");
        assert!(
            matches!(runtime.load(&bytes).await, Err(LoadError::ForbiddenImport(actual)) if actual == name)
        );
    }
}

#[tokio::test]
async fn rejects_unknown_stable_first_party_capabilities_as_newer_host() {
    let runtime = VendorRuntime::new().expect("runtime");
    for interface in ["stravia:future/store", "stravia:net/other"] {
        let name = format!("{interface}@1.0.0");
        let bytes = wat::parse_str(format!("(component (import \"{name}\" (instance)))")).unwrap();
        match runtime.load(&bytes).await {
            Err(LoadError::RequiresNewerHost {
                interface: actual,
                required,
                available,
            }) => {
                assert_eq!(actual, interface);
                assert_eq!(required, "1.0.0");
                assert_eq!(available, "unavailable");
            }
            other => panic!(
                "expected missing capability for {name}, got {:?}",
                other.err()
            ),
        }
    }
}

#[tokio::test]
async fn rejects_malformed_interface_versions_before_admission() {
    let runtime = VendorRuntime::new().expect("runtime");
    for version in ["0.2.", "0.2.01", "0.2.18446744073709551616"] {
        let bytes = wat::parse_str(format!(
            "(component (import \"wasi:random/random@{version}\" (instance)))"
        ))
        .expect("component text");
        assert!(
            matches!(
                runtime.load(&bytes).await,
                Err(LoadError::InvalidComponent(_))
            ),
            "malformed interface version must fail component validation: {version}"
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum WasiImports {
    Uniform(&'static str),
    Mixed,
}

fn base_component() -> Vec<u8> {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("target/vendor-plugins");
    let manifest_path = directory.join("manifest.json");
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(&manifest_path)
            .unwrap_or_else(|error| panic!("read {}: {error}", manifest_path.display())),
    )
    .expect("valid vendor manifest");
    let entry = manifest
        .as_array()
        .expect("manifest entries")
        .iter()
        .find(|entry| entry["vendor_id"] == "base")
        .expect("manifest must contain the real base component");
    let path = directory.join(entry["file"].as_str().expect("base component filename"));
    std::fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn redirect_imports(text: &str, mode: WasiImports) -> Vec<u8> {
    let mut redirected = String::with_capacity(text.len());
    let mut old = 0;
    let mut new = 0;
    for line in text.split_inclusive('\n') {
        // wasmprinter emits outer component imports with exactly this indent.
        // Change only the quoted external name, not identifiers, inner core
        // imports, data strings, or embedded custom-section metadata.
        if let Some(rest) = line.strip_prefix("  (import \"wasi:") {
            let end = rest.find('"').expect("WASI import name terminator");
            let name = &rest[..end];
            let (interface, version) = name.rsplit_once('@').expect("versioned WASI import");
            assert!(
                matches!(version, "0.2.9" | "0.2.12"),
                "unexpected base WASI import version: {name}"
            );
            let target = match mode {
                WasiImports::Uniform(version) => version,
                // io, clocks, and stdio share resource identities. Keep the
                // whole resource-connected family together; random has no
                // resources and can safely use the other host version.
                WasiImports::Mixed if interface.starts_with("random/") => "0.2.13",
                WasiImports::Mixed => "0.2.0",
            };
            if target == "0.2.0" {
                old += 1;
            } else {
                new += 1;
            }
            redirected.push_str("  (import \"wasi:");
            redirected.push_str(interface);
            redirected.push('@');
            redirected.push_str(target);
            redirected.push_str(&rest[end..]);
        } else {
            redirected.push_str(line);
        }
    }
    match mode {
        WasiImports::Uniform("0.2.0") => assert!(old > 0 && new == 0, "0.2.0 imports required"),
        WasiImports::Uniform(_) => assert!(new > 0 && old == 0, "requested patch imports required"),
        WasiImports::Mixed => assert!(old > 0 && new > 0, "both WASI versions required"),
    }
    wat::parse_str(&redirected).expect("round-trip real base component")
}

#[tokio::test]
#[ignore = "opt-in: first build the real target/vendor-plugins base component"]
async fn real_base_executes_with_stable_wasi_patches_and_mixed_imports() {
    let text = wasmprinter::print_bytes(base_component()).expect("print real base component");
    let runtime = VendorRuntime::new().expect("runtime");
    let provider = ProviderSnapshot {
        provider_id: "openai".into(),
        channel: "default".into(),
        base_url: "https://upstream.invalid/v1".into(),
        protocol: "openai-compatible".into(),
        options: BTreeMap::new(),
        credentials: BTreeMap::new(),
        model: None,
        model_metadata: None,
        client_headers: Vec::new(),
        operation_metadata: BTreeMap::new(),
    };
    // OpenAI 供应商对含内容的请求选择 Responses；返回值由插件计算，不是对输入协议的回显。
    let request = AiRequest::new(
        "model",
        vec![stravia_runtime_contract::protocol::ir::AiItem::output_text(
            "input",
        )],
    );
    for mode in [
        WasiImports::Uniform("0.2.0"),
        WasiImports::Uniform("0.2.9"),
        WasiImports::Uniform("0.2.10"),
        WasiImports::Uniform("0.2.11"),
        WasiImports::Uniform("0.2.12"),
        WasiImports::Uniform("0.2.13"),
        WasiImports::Uniform("0.2.12+vendor-build"),
        WasiImports::Mixed,
    ] {
        let bytes = redirect_imports(&text, mode);
        let plugin = runtime
            .load(&bytes)
            .await
            .unwrap_or_else(|error| panic!("{mode:?}: real base load failed: {error:?}"));
        let protocol = runtime
            .select_protocol(
                &plugin,
                Operation::Infer,
                &provider,
                &request,
                CancellationToken::new(),
                Deadline::from_now(Duration::from_secs(60)),
            )
            .await
            .unwrap_or_else(|error| panic!("{mode:?}: real protocol selection failed: {error}"));
        assert_eq!(protocol, "open-responses/responses/2026-04-24", "{mode:?}");
    }

    // The prepared blueprint belongs to the component's Engine, not to the
    // runtime driving the call: loading on one runtime and selecting on
    // another must keep working, including after `with_descriptor` pins the
    // effective profile set.
    let bytes = redirect_imports(&text, WasiImports::Uniform("0.2.12"));
    let loaded = runtime.load(&bytes).await.expect("foreign-engine fixture");
    let pinned = loaded.with_descriptor(loaded.descriptor().clone());
    assert_eq!(pinned.identity(), loaded.identity());
    let foreign_runtime = VendorRuntime::new().expect("foreign runtime");
    for plugin in [&loaded, &pinned] {
        let protocol = foreign_runtime
            .select_protocol(
                plugin,
                Operation::Infer,
                &provider,
                &request,
                CancellationToken::new(),
                Deadline::from_now(Duration::from_secs(60)),
            )
            .await
            .expect("foreign runtime reuses the prepared blueprint");
        assert_eq!(protocol, "open-responses/responses/2026-04-24");
    }

    // Keep all real guest exports intact. A newer patch name alone is allowed,
    // but a function absent from this host must still prevent instantiation.
    let end = text.rfind(')').expect("outer component terminator");
    let mut incompatible = String::with_capacity(text.len() + 150);
    incompatible.push_str(&text[..end]);
    incompatible.push_str(
        "\n  (import \"wasi:random/insecure@0.2.13\" \
         (instance (export \"not-yet-implemented\" (func (result u64)))))\n",
    );
    incompatible.push_str(&text[end..]);
    let bytes = wat::parse_str(&incompatible).expect("component requiring an unavailable function");
    match runtime.load(&bytes).await {
        Err(LoadError::IncompatibleComponent(_)) => {}
        Err(other) => panic!("expected incompatible interface, got {other:?}"),
        Ok(_) => panic!("an unavailable WASI function was admitted"),
    }
}
