//! `morpholog generate views` - emit a typed, read-only SQL view surface
//! over `morpholog.claims` for a `.morph` programme's base predicates.
//!
//! A thin wrapper over [`morpholog_postgres::render_views`]: parse,
//! validate, hash, render, then write to `--out` or print raw to stdout for
//! piping to `psql`, and with `--describe` write the surface's description
//! beside it. Both are rendered before either is written, and each file
//! lands whole or not at all. The SQL knowledge lives in
//! `morpholog-postgres`.
//!
//! Refusal is whole-run, as in `generate python-client`: every identifier
//! that cannot be emitted is printed to stderr, and nothing is written.

use std::collections::BTreeMap;
use std::io::Write as _;

use morpholog_postgres::{DerivedSource, render_views};

use crate::commands::{AlreadyReported, parse_or_report, validate_or_report};
use crate::{DerivedSourceArg, GenerateViewsArgs};

pub(crate) fn run(args: &GenerateViewsArgs) -> anyhow::Result<()> {
    if let (Some(out), Some(describe)) = (&args.out, &args.describe)
        && out == describe
    {
        anyhow::bail!(
            "--out and --describe name the same file ({}); the script would overwrite the description",
            out.display()
        );
    }
    let parsed = parse_or_report(&args.file)?;
    let validated = validate_or_report(&parsed)?;
    let hash = crate::commands::hash::canonical_hash(&parsed.program);

    let source = |arg: DerivedSourceArg| match arg {
        DerivedSourceArg::Cache => DerivedSource::Cache,
        DerivedSourceArg::Live => DerivedSource::Live,
    };
    let mut overrides = BTreeMap::new();
    for (name, arg) in &args.derived_sources {
        if overrides.insert(name.clone(), source(*arg)).is_some() {
            anyhow::bail!("--derived-source names `{name}` twice; give each claim one source");
        }
    }
    let rendered = match render_views(
        &validated,
        &args.schema,
        &hash,
        source(args.derived),
        &overrides,
        args.history,
    ) {
        Ok(rendered) => rendered,
        Err(refusals) => {
            for refusal in &refusals {
                eprintln!("error: {refusal}");
            }
            eprintln!(
                "generate views refused: {} finding(s); nothing was written",
                refusals.len()
            );
            return Err(AlreadyReported.into());
        }
    };

    let total =
        rendered.base_view_count + rendered.derived_view_count + rendered.history_view_count;
    let live = rendered
        .surface
        .views
        .iter()
        .filter(|v| v.source.as_deref() == Some("live"))
        .count();
    let mut summary = format!(
        "generated {total} view(s): {} base, {} derived",
        rendered.base_view_count, rendered.derived_view_count
    );
    if !overrides.is_empty() {
        summary.push_str(&format!(
            " ({live} live, {} cached)",
            rendered.derived_view_count - live
        ));
    }
    if args.history {
        let lookups: usize = rendered.surface.views.iter().map(|v| v.lookups.len()).sum();
        summary.push_str(&format!(
            ", {} history, {lookups} lookup(s); run `provision indexes --history` so they read through the audit log's index",
            rendered.history_view_count
        ));
    }
    let cached = rendered.derived_view_count - live;
    if cached > 0 {
        summary.push_str(&format!(
            "; {cached} read(s) a cache: run `morpholog refresh derived` now and after acts, or pass `--derived live`"
        ));
    }
    if let Some(path) = &args.describe {
        let mut json = serde_json::to_string_pretty(&rendered.surface)?;
        json.push('\n');
        write_whole(path, json.as_bytes())?;
        eprintln!("described {total} view(s) -> {}", path.display());
    }
    match &args.out {
        Some(path) => {
            write_whole(path, rendered.sql.as_bytes())?;
            eprintln!("{summary} -> {}", path.display());
        }
        None => {
            // Exactly the rendered script, for piping to psql. It has its
            // own trailing newline.
            let mut handle = super::out::stdout();
            handle.write_all(rendered.sql.as_bytes())?;
            handle.flush()?;
            eprintln!("{summary}");
        }
    }
    Ok(())
}

/// Write to a sibling named for this process and rename over `path`, so
/// a reader never sees a partial file and two generations into one
/// directory never share a sibling.
fn write_whole(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    let mut partial = path.as_os_str().to_owned();
    partial.push(format!(".partial.{}", std::process::id()));
    let partial = std::path::PathBuf::from(partial);
    std::fs::write(&partial, bytes)?;
    std::fs::rename(&partial, path)?;
    Ok(())
}
