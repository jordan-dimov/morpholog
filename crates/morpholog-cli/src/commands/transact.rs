//! `morpholog transact` - several proposals as one decision. The act
//! decoding here is shared with the session's `transact` op.

use anyhow::Context;
use morpholog_postgres::{
    PgAtomicOutcome, PgError, PgPool, PgProgram, Proposal, propose_all_against_pg,
    propose_all_against_pg_explaining,
};

use crate::TransactArgs;
use crate::commands::propose::{
    BatchRow, RowError, classify_pg_error, decode_row, load, not_committed, report_request_failure,
};
use crate::commands::{AlreadyReported, connect, print_json};
use morpholog_cli::envelopes;

/// One act: the batch row shape, but strict. A misspelt field refuses the
/// whole batch rather than being ignored.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Act {
    transformation: String,
    actor: String,
    #[serde(default)]
    args: Option<serde_json::Value>,
    #[serde(default)]
    args_named: Option<serde_json::Value>,
}

impl From<Act> for BatchRow {
    fn from(act: Act) -> Self {
        BatchRow {
            transformation: act.transformation,
            actor: act.actor,
            args: act.args,
            args_named: act.args_named,
        }
    }
}

/// Decode every act, or name the first that fails by its 1-based position
/// (the numbering refusals use). A malformed act makes the whole request
/// invalid; it never reaches the database.
pub(crate) fn decode_acts(
    prepared: &morpholog_core::PreparedProgram,
    acts: Vec<Act>,
) -> Result<Vec<Proposal>, RowError> {
    if acts.is_empty() {
        return Err(RowError::coded(
            envelopes::ProposeCode::InvalidRequest,
            anyhow::anyhow!("an atomic batch needs at least one act"),
        ));
    }
    acts.into_iter()
        .enumerate()
        .map(|(index, act)| {
            decode_row(prepared, act.into())
                .map(|t| Proposal::gateway(&t))
                .map_err(|e| RowError {
                    code: e.code,
                    reason: e.reason.context(format!("act {}", index + 1)),
                })
        })
        .collect()
}

/// The acts' text, from a file or from stdin for `-`.
pub(crate) fn read_acts(path: &std::path::Path) -> anyhow::Result<String> {
    if path == std::path::Path::new("-") {
        let mut buf = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
            .context("failed to read acts from stdin")
            .map(|_| buf)
    } else {
        std::fs::read_to_string(path)
            .with_context(|| format!("failed to read acts from {}", path.display()))
    }
}

/// Every act of NDJSON text decoded, or the first that fails. Blank lines
/// are skipped, as in a batch. An act is numbered by its position among
/// the acts, as refusals are; the file line is kept too.
pub(crate) fn parse_acts(
    prepared: &morpholog_core::PreparedProgram,
    input: &str,
    file: &std::path::Path,
) -> Result<Vec<Proposal>, RowError> {
    let rows: Vec<Act> = input
        .lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .enumerate()
        .map(|(position, (line_index, line))| {
            serde_json::from_str(line)
                .with_context(|| {
                    format!("malformed act {} (line {})", position + 1, line_index + 1)
                })
                .map_err(|e| RowError::coded(envelopes::ProposeCode::InvalidRequest, e))
        })
        .collect::<Result<_, _>>()?;
    decode_acts(prepared, rows).map_err(|e| e.hinted(file))
}

/// The batch proposed as one decision. Shared with the session.
pub(crate) async fn decide(
    explain_on_reject: bool,
    pool: &PgPool,
    program: &PgProgram,
    proposals: &[Proposal],
) -> Result<PgAtomicOutcome, PgError> {
    if explain_on_reject {
        propose_all_against_pg_explaining(pool, program, proposals).await
    } else {
        propose_all_against_pg(pool, program, proposals).await
    }
}

/// Run `transact`: decode every act, propose them as one decision, and
/// print one outcome object. Exit codes follow `propose`: 0 committed,
/// 1 refused or a known error, 3 when the commit outcome is unknown.
pub(crate) async fn run(args: TransactArgs) -> anyhow::Result<()> {
    let program = match load(&args.file) {
        Ok((_, program)) => program,
        Err(failure) => return report_request_failure(failure),
    };
    let input = match read_acts(&args.acts) {
        Ok(input) => input,
        Err(e) => return report_request_failure(not_committed(&args.file, e)),
    };
    let proposals = match parse_acts(program.prepared(), &input, &args.file) {
        Ok(proposals) => proposals,
        Err(failure) => return report_request_failure(failure),
    };

    let pool = match connect(&args.db.database_url).await {
        Ok(pool) => pool,
        Err(e) => return report_request_failure(not_committed(&args.file, e)),
    };
    match decide(args.explain_on_reject, &pool, &program, &proposals).await {
        Ok(outcome) => {
            let acts: Vec<_> = proposals.iter().map(|p| &p.transformation_name).collect();
            print_json(&morpholog_cli::envelopes::with_related_parameters(
                serde_json::to_value(&outcome)?,
                program.prepared(),
                &acts,
                outcome.refused_gate(),
            ))?;
            match outcome {
                PgAtomicOutcome::Committed { .. } => Ok(()),
                PgAtomicOutcome::Rejected { .. } => Err(AlreadyReported.into()),
            }
        }
        Err(err) => report_request_failure(classify_pg_error(err)),
    }
}
