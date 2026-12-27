use anyhow::Result;
use std::{path::PathBuf, sync::atomic::AtomicBool};
use stravia_v1_to_v2::{MigrationSource, Progress, migrate_and_verify, verify_only};

#[derive(clap::Args)]
pub struct Args {
    /// Frozen PostgreSQL v1 source. Uses a read-only snapshot.
    #[arg(
        long,
        required_unless_present = "source_sqlite",
        conflicts_with = "source_sqlite"
    )]
    source_pg_url: Option<String>,
    /// Stopped and checkpointed v1 SQLite database file.
    #[arg(long)]
    source_sqlite: Option<PathBuf>,
    /// Dedicated offline PostgreSQL 18 database (builtin C.UTF-8, public).
    /// Imports commit per table. After a failure do not cut over; retry with a fresh target.
    #[arg(long)]
    target_pg_url: String,
    /// Write a JSON summary to a new file, including on preflight failure.
    #[arg(long)]
    report_json: Option<PathBuf>,
}

pub async fn run(args: Args, migrate: bool) -> Result<()> {
    let source = match (&args.source_pg_url, &args.source_sqlite) {
        (Some(url), None) => MigrationSource::Postgres(url),
        (None, Some(path)) => {
            MigrationSource::Sqlite(path, &stravia_core::migrations::V1SqliteUpgrade)
        }
        _ => anyhow::bail!("Expected exactly one v1 source"),
    };
    let cancelled = AtomicBool::new(false);
    let mut progress = Progress::new(&cancelled, |_| {});
    let result = if migrate {
        migrate_and_verify(source, &args.target_pg_url, &mut progress).await
    } else {
        verify_only(source, &args.target_pg_url, &mut progress).await
    };
    if let Some(path) = args.report_json {
        let file = std::fs::File::create_new(path)?;
        match &result {
            Ok(report) => serde_json::to_writer_pretty(file, report)?,
            Err(error) => serde_json::to_writer_pretty(file, &error.report())?,
        }
    }
    println!(
        "Verified {} projected tables; constraints and SHA-256 match.",
        result?.tables.len()
    );
    Ok(())
}
