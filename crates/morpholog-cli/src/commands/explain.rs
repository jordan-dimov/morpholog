//! `morpholog explain` - a deterministic, structured account of why a
//! proposed transition would be admitted or rejected against live state.
//!
//! The read-only counterpart of `propose`: same parsing and argument
//! codec, but it loads the relevant state, runs `morpholog_core::explain`
//! in memory, and prints the `Explanation` as prose or JSON. With
//! `--acts`, the read-only counterpart of `transact`: the same acts,
//! explained as one decision.
//!
//! It never writes, and it exits 0 whether the verdict is admit or reject:
//! it answers a question rather than acting. Only operational failures
//! (bad programme or `--args`, unknown transformation, database error) exit
//! non-zero. Scripts that want the gate use `propose`.

use std::io::Write;

use anyhow::Context;
use morpholog_core::{Subject, Transition};
use morpholog_postgres::{PgProgram, explain_acts_against_pg, load_explanation_state};

use crate::ExplainArgs;
use crate::commands::args::{CliArgs, decode_args, with_schema_hint};
use crate::commands::transact::{parse_acts, read_acts};
use crate::commands::{
    connect, lookup_transformation, parse_or_report, prepare_or_report, print_json,
};

pub(crate) async fn run(args: ExplainArgs) -> anyhow::Result<()> {
    // Same front-end as `propose`: a malformed programme stops here.
    let parsed = parse_or_report(&args.file)?;
    let prepared = prepare_or_report(&parsed)?;
    if let Some(acts) = &args.acts {
        return run_acts(&args, prepared, acts).await;
    }
    let (Some(name), Some(actor)) = (&args.transformation, &args.actor) else {
        unreachable!("clap requires a transformation and an actor without `--acts`")
    };

    let transformation = lookup_transformation(&prepared, name)?;

    // The same codec as `propose`, so both accept the same input.
    let codec_input = match (&args.args, &args.args_named) {
        (Some(tagged), None) => CliArgs::Tagged(tagged.as_str()),
        (None, Some(named)) => CliArgs::Named(named.as_str()),
        _ => unreachable!("clap enforces exactly-one-of `--args` and `--args-named`"),
    };
    let eval_args = decode_args(&prepared.validated(), transformation, codec_input)
        .map_err(|e| with_schema_hint(e, &args.file))?;

    let pool = connect(&args.db.database_url).await?;
    let (state, decided_at) = load_explanation_state(&pool, &prepared, &transformation.name)
        .await
        .context("failed to load scoped pre-state")?
        .context("the transformation was looked up in this programme")?;

    let transition = Transition {
        transformation_name: transformation.name.clone(),
        args: eval_args,
        actor: Subject::from(actor.clone()),
        decided_at: Some(decided_at),
    };

    let explanation = prepared.explain(
        &transition,
        &state,
        &mut morpholog_postgres::runtime_subjects(),
    );
    if args.json {
        print_json(&explanation)
    } else {
        writeln!(super::out::stdout(), "{}", explanation.render())?;
        Ok(())
    }
}

/// `explain --acts`: the acts `transact` would read, decoded as it
/// decodes them, explained as one decision.
async fn run_acts(
    args: &ExplainArgs,
    prepared: morpholog_core::PreparedProgram,
    acts: &std::path::Path,
) -> anyhow::Result<()> {
    let input = read_acts(acts)?;
    let proposals = parse_acts(&prepared, &input, &args.file).map_err(|e| e.reason)?;
    let program = PgProgram::new(prepared);
    let pool = connect(&args.db.database_url).await?;
    let explanations = explain_acts_against_pg(&pool, &program, &proposals)
        .await
        .context("failed to explain the acts")?;
    if args.json {
        print_json(&serde_json::json!({ "acts": explanations }))
    } else {
        let mut out = super::out::stdout();
        for (index, explanation) in explanations.iter().enumerate() {
            writeln!(out, "act {}: {}", index + 1, explanation.render())?;
        }
        Ok(())
    }
}
