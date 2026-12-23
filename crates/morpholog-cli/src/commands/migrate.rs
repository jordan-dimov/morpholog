//! `morpholog migrate` - bring an existing database up to the schema this
//! binary expects.
//!
//! The migrations ship inside the binary, since a release carries no SQL
//! files. `--check` answers, before any workload runs: is this database
//! ready for this binary?

use anyhow::Context;
use morpholog_postgres::{
    LockPolicy, MigrateMode, MigrationReport, PgError, PgPool, activation_preflight,
    apply_migrations_with, claims_held_twice, deployment_roles, migration_status, other_sessions,
    single_connection_pool, views_over_the_derived_cache,
};

use crate::MigrateArgs;
use crate::commands::{
    AlreadyReported, connect_failed, connection_url, preflight_code, preflight_failed, print_json,
    warn_if_roles_shared, warn_on_identity,
};
use morpholog_cli::envelopes::PreflightCode;

/// The migration that prepares in steps before its own transaction.
const STAGED_VERSION: i32 = 27;

/// The migration that merges claims held in two spellings.
const CLAIM_KEY_VERSION: i32 = 38;

/// The migration that drops the copies of derived claims.
const CACHE_REMOVAL_VERSION: i32 = 43;

pub(crate) async fn run(args: MigrateArgs) -> anyhow::Result<()> {
    // One connection, so the sessions census never counts this command's
    // own second one.
    let url = connection_url(&args.db.database_url).map_err(|err| preflight_failed(true, err))?;
    let pool = single_connection_pool(&url)
        .await
        .map_err(|err| preflight_failed(true, connect_failed(err)))?;

    let mut before = match migration_status(&pool).await {
        // Only `--check` reports this state; `migrate` has nothing to apply.
        Err(PgError::SchemaBelowBaseline { recorded, .. }) if args.check => {
            MigrationReport::below_baseline(recorded)
        }
        status => status
            .context("reading the database's migration state failed")
            .map_err(|err| preflight_failed(true, err))?,
    };
    // The staged migration's cost and refusals, asked only when it is
    // pending: the preflight scans the claims table.
    if args.check && before.pending.iter().any(|p| p.version == STAGED_VERSION) {
        before.activation_preflight = Some(activation_preflight(&pool).await?);
    }
    // Read through the columns the staged migration adds, so not before it.
    let pending = |version| before.pending.iter().any(|p| p.version == version);
    if args.check && pending(CLAIM_KEY_VERSION) && !pending(STAGED_VERSION) {
        before.respelt = claims_held_twice(&pool).await?;
    }
    if args.check && pending(CACHE_REMOVAL_VERSION) {
        let statements = views_over_the_derived_cache(&pool).await?;
        if !statements.is_empty() {
            eprintln!(
                "warning: these views read tables this release removes, and `migrate` applies \
                 nothing until they are dropped. Save the definition and the grants of each view \
                 that is your own, then run: {}",
                statements.join(" ")
            );
        }
        before.drop_first = statements;
    }
    if !before.pending.is_empty() {
        warn_about_other_sessions(&pool).await?;
    }
    if args.check {
        // Ask the whole report, not just `pending`. A database ahead of
        // this binary has nothing pending but is not ready: an older binary
        // cannot know whether a newer migration still fits it.
        let ready = before.is_current()
            && before
                .activation_preflight
                .as_ref()
                .is_none_or(|p| p.refusals.is_empty());
        print_json(&before)?;
        if !ready {
            // The report is already on stdout, so the caller sees what is
            // outstanding.
            return Err(AlreadyReported.into());
        }
        return Ok(());
    }

    let mode = if args.prepare {
        MigrateMode::Prepare
    } else {
        MigrateMode::Complete
    };
    let report = apply_migrations_with(&pool, mode, &LockPolicy::default())
        .await
        .context("applying migrations failed")
        .map_err(|err| match preflight_code(&err) {
            // Every coded failure here is met before the first step, except a
            // query finding the schema behind, which can follow a committed one.
            Some(PreflightCode::SchemaBehind) | None => err,
            Some(_) => preflight_failed(true, err),
        })?;
    // Also with nothing to apply: a restore can land a current database
    // whose recorded roles already serve another.
    if let Some(roles) = deployment_roles(&pool).await? {
        warn_if_roles_shared(&pool, &roles).await?;
    }
    // `--prepare` stops below the head, before the identity row exists.
    if report.is_current() {
        warn_on_identity(&pool).await?;
    }
    print_json(&report)?;
    if !report.respelt.is_empty() {
        eprintln!(
            "warning: {} claim(s) were held twice, under two spellings of one figure, and are \
             now held once. A rule may have counted them twice, so before work goes on run \
             `morpholog rehearse <programme>`: it names the past acts the rules would now \
             refuse, and the rules the record breaks now. Nothing else was changed",
            report.respelt.len()
        );
    }
    // Also with nothing to apply: the index requirements come from the
    // binary and the programmes, so an upgrade can change them with no
    // migration at all, and this command cannot see the programmes.
    eprintln!(
        "hint: this command cannot see your programmes, and this binary may need different \
         indexes for them; run `morpholog provision indexes --check <programmes>` before the \
         first write"
    );
    Ok(())
}

/// Other logins on the database while an upgrade is outstanding. A
/// warning, never a refusal: an idle client is not a hazard, and the
/// census cannot prove every process has stopped.
async fn warn_about_other_sessions(pool: &PgPool) -> anyhow::Result<()> {
    let sessions = other_sessions(pool).await?;
    if sessions.is_empty() {
        return Ok(());
    }
    let listed = sessions
        .iter()
        .map(|s| format!("`{}` ({})", s.role, s.sessions))
        .collect::<Vec<_>>()
        .join(", ");
    eprintln!(
        "warning: other sessions are connected to this database while migrations are \
         pending: {listed}. Stop every process first; one on the old binary keeps writing \
         until it is restarted"
    );
    Ok(())
}
