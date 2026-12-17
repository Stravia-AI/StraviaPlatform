// OpenAI tungstenite fork 4fffad3 client.rs::request_with_compression
// (source-derived) and Codex 0.167.0 loopback capture codex-ws-default-final1.json.
// Redacted values are replaced with deterministic non-secret examples.
#[tokio::test]
async fn representative_client_handshakes_replay_ordered_fields_on_wire() {
    const OPENAI: &[(&str, &str)] = &[
        ("Host", "$host"),
        ("Connection", "Upgrade"),
        ("Upgrade", "websocket"),
        ("Sec-WebSocket-Version", "13"),
        ("Sec-WebSocket-Key", ""),
        (
            "sec-websocket-extensions",
            "permessage-deflate; client_max_window_bits",
        ),
    ];
    const CODEX: &[(&str, &str)] = &[
        ("Host", "$host"),
        ("Connection", "Upgrade"),
        ("Upgrade", "websocket"),
        ("Sec-WebSocket-Version", "13"),
        ("Sec-WebSocket-Key", ""),
        ("authorization", "Bearer fixture"),
        (
            "user-agent",
            "codex_exec/0.167.0 (NixOS 26.5.0; x86_64) dumb (codex_exec; 0.167.0)",
        ),
        ("originator", "codex_exec"),
        ("openai-beta", "responses_websockets=2026-02-06"),
        ("x-codex-turn-metadata", "fixture"),
        ("x-codex-beta-features", "remote_compaction_v2"),
        ("x-client-request-id", "fixture"),
        ("session-id", "fixture"),
        ("thread-id", "fixture"),
        ("x-codex-window-id", "fixture"),
        (
            "sec-websocket-extensions",
            "permessage-deflate; client_max_window_bits",
        ),
    ];
    super::replay_ordered_fields("openai-fork", OPENAI).await;
    super::replay_ordered_fields("codex", CODEX).await;
}
