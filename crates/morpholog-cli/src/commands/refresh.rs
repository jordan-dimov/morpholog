//! `morpholog refresh snapshots` - keep the as-of snapshot grid.

use morpholog_cli::envelopes::RefreshSnapshotsReport;
use morpholog_postgres::refresh_state_snapshots;

use crate::RefreshSnapshotsArgs;
use crate::commands::{connect, print_json};

/// `refresh snapshots`: keep the as-of snapshot grid. Stdout carries the
/// typed report, stderr a summary with the time it took.
pub(crate) async fn snapshots(args: &RefreshSnapshotsArgs) -> anyhow::Result<()> {
    let pool = connect(&args.db.database_url).await?;
    let started = std::time::Instant::now();
    let refresh = refresh_state_snapshots(&pool, args.every).await?;
    print_json(&RefreshSnapshotsReport::from(&refresh))?;
    eprintln!(
        "snapshots every {} rows: {} built, {} kept, {} removed in {:?}",
        refresh.every,
        refresh.built,
        refresh.kept,
        refresh.removed,
        started.elapsed(),
    );
    Ok(())
}
