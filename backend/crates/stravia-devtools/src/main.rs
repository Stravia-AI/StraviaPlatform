use anyhow::Result;
use clap::{Parser, Subcommand};
use stravia_devtools::migrate_data;
use tracing_subscriber::EnvFilter;

mod capture_client;
mod fixture;
mod migrate_v2;
mod plugin_catalog;
mod protocol;
mod record;
mod replay;
mod scenarios;

mod schema;
mod verify_egress_shape;
mod vocab;

#[derive(Parser)]
#[command(
    name = "stravia-tools",
    version,
    about = "CLI suite for Stravia development and E2E testing",
    long_about = "Commands for protocol-conversion testing and schema review:\n\
                  - record: scenario-driven recording against real LLM endpoints\n\
                  - replay: persistent stub upstream that replays fixtures by replay_model\n\
                  - migrate-data: verified offline copy, with optional structural storage deduplication\n\
                  - dump-schema: print the final-state DDL for a storage backend"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Verify released WIT snapshots and backwards compatibility.
    WitCompat,
    /// Capture a real client's TLS and HTTP fingerprint on loopback only.
    CaptureClient(capture_client::CaptureArgs),
    /// Verify a packaged component's egress shape against a capture without networking.
    VerifyEgressShape(verify_egress_shape::VerifyEgressShapeArgs),
    /// Generate and validate a signed-catalog-ready set of plugin assets (sign separately).
    PluginCatalog(plugin_catalog::Args),
    /// Plan or explicitly apply an offline data-root migration without modifying source data.
    MigrateData(migrate_data::MigrateDataArgs),
    /// Import a frozen v1 database into an empty PG 18 database, then verify.
    MigrateV2(migrate_v2::Args),
    /// Compare a frozen v1 database with a migrated PG 18 database offline.
    VerifyV2(migrate_v2::Args),
    /// Scenario-driven recorder: replays fixed scenarios against a real LLM and writes .jsonl fixtures
    Record(record::RecordArgs),
    /// Persistent stub upstream: serves recorded fixtures via in-memory replay_model HashMap
    Replay(replay::ReplayArgs),
    /// Print scenario metadata (anchor + expected_fields per protocol) as JSON — consumed by pytest
    PrintScenarios,
    /// Export final-state PostgreSQL or SQLite DDL after applying all migrations in isolation.
    DumpSchema(schema::DumpSchemaArgs),
    /// Offline generator for the frozen v1 2048-word compact LLM identifier vocabulary.
    GenerateVocab(vocab::GenerateVocabArgs),
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    let cli = Cli::parse();
    match cli.command {
        Command::WitCompat => stravia_devtools::wit_compat::run(),
        Command::CaptureClient(args) => capture_client::run(args).await,
        Command::VerifyEgressShape(args) => verify_egress_shape::run(args).await,
        Command::PluginCatalog(args) => plugin_catalog::run(args).await,
        Command::MigrateData(args) => migrate_data::run(args).await,
        Command::MigrateV2(args) => migrate_v2::run(args, true).await,
        Command::VerifyV2(args) => migrate_v2::run(args, false).await,
        Command::Record(args) => record::run(args).await,
        Command::Replay(args) => replay::run(args).await,
        Command::PrintScenarios => print_scenarios(),
        Command::DumpSchema(args) => schema::run(args).await,
        Command::GenerateVocab(args) => vocab::run(args).await,
    }
}

fn print_scenarios() -> Result<()> {
    use protocol::ProtocolKind;
    let protocols = [
        ProtocolKind::OpenAiChat,
        ProtocolKind::OpenResponses,
        ProtocolKind::AnthropicMessages,
        ProtocolKind::GoogleContent,
    ];
    let entries: Vec<serde_json::Value> = scenarios::SCENARIOS
        .iter()
        .map(|s| {
            let expected: serde_json::Map<String, serde_json::Value> = protocols
                .iter()
                .map(|p| {
                    (
                        p.as_short_name().to_string(),
                        serde_json::json!(s.expected_fields_for(*p)),
                    )
                })
                .collect();
            serde_json::json!({
                "name": s.name,
                "anchor": s.anchor,
                "stream": s.stream,
                "uses_reasoning_model": s.uses_reasoning_model,
                "expected_fields": expected,
            })
        })
        .collect();
    let body = serde_json::json!({
        "version": fixture::FIXTURE_VERSION,
        "scenarios": entries,
        "protocols": protocols.iter().map(|p| p.as_short_name()).collect::<Vec<_>>(),
    });
    println!("{}", serde_json::to_string_pretty(&body)?);
    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();
}
