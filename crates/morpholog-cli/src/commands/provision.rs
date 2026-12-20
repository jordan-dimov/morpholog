//! What an operator gives a database for the programmes it serves.
//!
//! `morpholog provision indexes` reconciles the indexes the programmes'
//! loads and compiled invariants can use. The compiler says what is needed
//! and the adapter reconciles; this reports the plan it acted on and exits
//! non-zero when a conflict needs an operator, or, with `--check`, when
//! anything is outstanding.
//!
//! `morpholog provision baseline` has the rules in force say what the
//! fields of the stored claims are.

use std::io::Write;

use anyhow::bail;
use morpholog_postgres::{
    Baseline, HistoryIndexEntry, IndexAction, PgError, PgProgram, ProvisionReport,
    StatisticsAction, check_named_programs, establish_baseline, plan_history_index, plan_indexes,
    provision_history_index, provision_indexes,
};

use crate::commands::{
    AlreadyReported, connect, connect_or_report, out, parse_or_report, prepare_or_report,
    print_json,
};
use crate::{ProvisionBaselineArgs, ProvisionIndexesArgs};
use morpholog_cli::envelopes;

pub(crate) async fn indexes(args: ProvisionIndexesArgs) -> anyhow::Result<()> {
    let mut programs = Vec::with_capacity(args.files.len());
    for file in &args.files {
        let parsed = parse_or_report(file)?;
        programs.push(PgProgram::new(prepare_or_report(&parsed)?));
    }
    let programs: Vec<&PgProgram> = programs.iter().collect();
    // A usage error should not need a database to be reported.
    check_named_programs(&programs)?;
    let pool = connect_or_report(&args.db.database_url, args.json).await?;
    let planning = args.dry_run || args.check;
    // A conflict anywhere applies nothing anywhere, the audit index's too.
    let history_plan = if args.history {
        Some(plan_history_index(&pool).await?)
    } else {
        None
    };
    let history_conflict = history_plan
        .as_ref()
        .is_some_and(|h| h.action == IndexAction::Conflict);
    let mut report = if planning || history_conflict {
        plan_indexes(&pool, &programs, args.prune).await?
    } else {
        provision_indexes(&pool, &programs, args.prune).await?
    };
    report.dry_run = planning;
    let history = match history_plan {
        Some(_) if report.applied => Some(provision_history_index(&pool).await?),
        other => other,
    };
    if args.json {
        print_json(&envelopes::ProvisionReport::new(&report, history.as_ref()))?;
    } else {
        print_plan(&report, history.as_ref(), planning)?;
    }
    if report.has_conflict() || history_conflict {
        let names: Vec<&str> = report
            .entries
            .iter()
            .filter(|e| e.action == IndexAction::Conflict)
            .map(|e| e.index_name.as_str())
            .chain(
                report
                    .statistics
                    .iter()
                    .filter(|s| s.action == StatisticsAction::Conflict)
                    .map(|s| s.statistics_name.as_str()),
            )
            .chain(
                history
                    .iter()
                    .filter(|h| h.action == IndexAction::Conflict)
                    .map(|h| h.index_name.as_str()),
            )
            .collect();
        bail!(
            "an index or statistics object under Morpholog's name has another definition and was left alone: {}",
            names.join(", ")
        );
    }
    if args.check
        && !(report.is_current() && history.as_ref().is_none_or(HistoryIndexEntry::is_current))
    {
        // The plan is already on stdout, so the caller sees what is
        // outstanding.
        eprintln!("error: the indexes are not provisioned for these programmes");
        return Err(AlreadyReported.into());
    }
    Ok(())
}

pub(crate) async fn baseline(args: ProvisionBaselineArgs) -> anyhow::Result<()> {
    let mut waiting = Vec::with_capacity(args.files.len());
    for file in &args.files {
        waiting.push((file, prepare_or_report(&parse_or_report(file)?)?));
    }
    let pool = connect(&args.db.database_url).await?;
    let baseline = match &args.declare {
        Some(reason) => Baseline::Declared(reason),
        None => Baseline::Recorded,
    };
    let mut out = out::stdout();
    // The programme of the last commit goes first, wherever it was named,
    // so one refused is asked again for as long as another is taken.
    loop {
        let mut refused = Vec::new();
        let before = waiting.len();
        for (file, prepared) in waiting {
            match establish_baseline(&pool, &prepared, baseline).await {
                Ok(unproven) => {
                    writeln!(
                        out,
                        "baseline: {} ({})",
                        prepared.program().name,
                        prepared.model_hash()
                    )?;
                    for (predicate, by) in unproven {
                        let by: Vec<&str> = by
                            .iter()
                            .map(|h| h.as_deref().unwrap_or("rules not recorded"))
                            .collect();
                        writeln!(
                            out,
                            "  `{predicate}` also holds claims admitted under {}; what its \
                             fields meant to them is not known",
                            by.join(", ")
                        )?;
                    }
                }
                Err(err @ PgError::ProgramDoesNotFit { .. }) => {
                    refused.push((file, prepared, err));
                }
                Err(err) => return Err(err.into()),
            }
        }
        if refused.is_empty() {
            return Ok(());
        }
        if refused.len() == before {
            for (file, _, err) in &refused {
                eprintln!("error: {}: {err}", file.display());
            }
            return Err(AlreadyReported.into());
        }
        waiting = refused.into_iter().map(|(f, p, _)| (f, p)).collect();
    }
}

/// The plan for a person. Not a machine surface: `--json` is. A check or
/// a dry run lists only what is not already kept and counts the rest, so
/// the line that matters in a failing gate is not buried.
fn print_plan(
    report: &ProvisionReport,
    history: Option<&HistoryIndexEntry>,
    quiet: bool,
) -> anyhow::Result<()> {
    let mut out = out::stdout();
    for program in &report.programs {
        writeln!(out, "program: {} ({})", program.identity, program.hash)?;
    }
    if report.entries.is_empty() {
        writeln!(out, "no compiled invariants: nothing to provision")?;
    }
    let detail = |detail: &str| {
        if detail.is_empty() {
            String::new()
        } else {
            format!("  - {detail}")
        }
    };
    let kept = report
        .entries
        .iter()
        .filter(|e| e.action == IndexAction::Keep)
        .count()
        + report
            .statistics
            .iter()
            .filter(|s| s.action == StatisticsAction::Keep)
            .count();
    for entry in &report.entries {
        if quiet && entry.action == IndexAction::Keep {
            continue;
        }
        let needed_by = if entry.needed_by.is_empty() {
            String::new()
        } else {
            let needs: Vec<String> = entry
                .needed_by
                .iter()
                .map(|n| format!("{}/{} {}", n.program, n.kind, n.name))
                .collect();
            format!("  - needed by {}", needs.join(", "))
        };
        writeln!(
            out,
            "{:<20} {}  {}[{}] {}{}{}",
            entry.action.to_string(),
            entry.index_name,
            entry.predicate,
            entry
                .positions
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(","),
            entry.representation,
            detail(&entry.detail),
            needed_by
        )?;
    }
    for entry in &report.required_elsewhere {
        writeln!(
            out,
            "{:<20} {}  - required by {}",
            "REQUIRED ELSEWHERE",
            entry.index_name,
            entry.required_by.join(", ")
        )?;
    }
    for entry in &report.statistics {
        if quiet && entry.action == StatisticsAction::Keep {
            continue;
        }
        writeln!(
            out,
            "{:<20} {}  statistics[{}]{}{}",
            entry.action.to_string(),
            entry.statistics_name,
            entry.position,
            detail(&entry.detail),
            if entry.required_by.is_empty() {
                String::new()
            } else {
                format!("  - required by {}", entry.required_by.join(", "))
            }
        )?;
    }
    if let Some(entry) = history
        && !(quiet && entry.action == IndexAction::Keep)
    {
        writeln!(
            out,
            "{:<20} {}  morpholog.audit operations{}",
            entry.action.to_string(),
            entry.index_name,
            detail(&entry.detail)
        )?;
    }
    if !report.positions_unknown_for.is_empty() {
        writeln!(
            out,
            "positions unknown for: {}  - provision these programmes again; no statistics object is stale until then",
            report.positions_unknown_for.join(", ")
        )?;
    }
    if quiet {
        if report.is_current() && history.is_none_or(HistoryIndexEntry::is_current) {
            writeln!(out, "{kept} kept; current")?;
            return Ok(());
        }
        writeln!(out, "{kept} kept")?;
    }
    writeln!(
        out,
        "{}",
        match (report.applied, report.dry_run, report.has_conflict()) {
            (true, _, _) => "applied; morpholog.claims analyzed",
            (false, true, _) => "dry run: nothing changed",
            (false, false, true) => "not applied: a conflict needs an operator first",
            (false, false, false) => "not applied",
        }
    )?;
    Ok(())
}
