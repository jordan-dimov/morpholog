//! A runtime does not start on claims its programme would misread.

use anyhow::Context;

use morpholog_core::PreparedProgram;
use morpholog_postgres::{PgError, PgPool, require_program_fits};

use crate::commands::AlreadyReported;

/// The most misfits a refusal to start lists. The generated client keeps
/// only the last lines of a session's stderr, and the first must be among
/// them.
const LISTED: usize = 20;

/// Refuse to serve a programme that does not fit the stored claims. A
/// question that fails is its own error, because then nobody knows whether
/// the programme fits. A misfit is an answer, so it is printed here and
/// carries no backtrace.
pub(crate) async fn require_fit(prepared: &PreparedProgram, pool: &PgPool) -> anyhow::Result<()> {
    let (program, misfits) = match require_program_fits(pool, prepared).await {
        Ok(()) => return Ok(()),
        Err(PgError::ProgramDoesNotFit { program, misfits }) => (program, misfits),
        Err(other) => {
            return Err(other).context(
                "could not compare the programme with the stored claims, so whether it fits \
                 them is not known; nothing was started",
            );
        }
    };
    let mut lines: Vec<String> = misfits
        .iter()
        .take(LISTED)
        .map(|m| format!("  {m}"))
        .collect();
    if misfits.len() > LISTED {
        lines.push(format!("  and {} more", misfits.len() - LISTED));
    }
    eprintln!(
        "Error: programme `{program}` does not fit the claims this database holds, so its rules \
         would miss or misread them; nothing was started\n{}\n`morpholog check --database-url` \
         reports each one against the source",
        lines.join("\n")
    );
    Err(AlreadyReported.into())
}
