# Contributing to Morpholog

Notes for developers working on the codebase. For the project's framing and worked-example tour, see [`README.md`](README.md); for the doctrine and roadmap, see [`docs/scope-and-ambition.md`](docs/scope-and-ambition.md) and [`docs/roadmap.md`](docs/roadmap.md).

## Prerequisites

Using Morpholog rather than developing it? The prebuilt-binary path is
[`docs/install.md`](docs/install.md); everything below is for working on
the source.

- **Rust 1.100+** (edition 2024). Stable toolchain; `rustup default stable` suffices.
- **PostgreSQL 18+**, system-wide on Ubuntu or equivalent. PG-only; portability is not a goal. The adapter uses SSI, JSONB, and generated columns.
- **`cargo-audit`** for the dependency-vulnerability check: `cargo install cargo-audit`.
- **A pinned nightly and `cargo-public-api`** for the public-API check, which precommit never skips. The exact pins live in [`scripts/public_api.sh`](scripts/public_api.sh), and the script prints both install commands if either is missing. Nightly is used only to render rustdoc JSON; the compiler contract stays stable and the declared floor.
- **`sqlx-cli`** (only when adding or changing a SQL query): the adapter's queries are compile-time-checked against the schema via a committed offline cache, and regenerating it uses the version-matched CLI: `cargo install sqlx-cli --version 0.9.1 --no-default-features --features postgres,rustls`. A normal build needs neither the CLI nor a database (see below).
- **Python 3** (optional): the precommit script runs the generated-client template tests, and (with `DATABASE_URL`) the worked embedder end to end; both are skipped with a note when `python3` is absent. CI pins the generated client's declared floor; any local Python 3 is a smoke test.

No Docker. No additional system dependencies.

## Local setup

The PostgreSQL-backed suites need a **disposable cluster**, not just a disposable database: they truncate whatever `DATABASE_URL` names on entry; several create and drop roles, which are cluster-global; some need the connecting role to be a superuser; and the checkpoint writer census asserts that nothing else in the cluster can write `morpholog.audit` - so a role a *neighbouring* Morpholog deployment granted membership in the cluster-global `morpholog_writer` reddens the census test, correctly, because it is a real privilege relationship. That happened here: a second project on the same machine, with its own database and its own roles, failed this repo's census test twice, and deleting its roles was the wrong remedy.

So development gets a cluster of its own on a second port, and that is the only local setup this guide describes. On Ubuntu:

```bash
git clone https://github.com/jordan-dimov/morpholog.git
cd morpholog
sudo pg_createcluster -p 55432 --start 18 morpholog_test
sudo -u postgres createuser -p 55432 --superuser "$USER"
createdb -p 55432 morpholog_dev
psql -p 55432 morpholog_dev -v ON_ERROR_STOP=1 -1 -f crates/morpholog-core/sql/schema.sql
export DATABASE_URL='postgres:///morpholog_dev?port=55432'
```

The socket form keeps peer authentication, so no password is involved; `postgres://localhost:55432/...` would ask for one under the default `pg_hba.conf`. Real Morpholog deployments stay on `:5432`, untouched by any test. To dispose of the cluster: `sudo pg_dropcluster --stop 18 morpholog_test`.

The schema applies the head state from `crates/morpholog-core/sql/schema.sql`, in one transaction (`-1`) that stops at the first error, since the file records at its end that the database is at the head and must not say so over a half-applied schema. An existing database comes forward with `morpholog migrate` (`--check` to ask first), which carries the numbered migrations under `crates/morpholog-postgres/sql/migrations/` inside the binary; the baseline is the schema v0.0.17 provisioned, and a database from an older release is upgraded with an older binary first, which the refusal names. (An installed `morpholog` binary provisions the same schema with `morpholog init`; the `psql` path is right for a source checkout, where the binary you last installed may trail the schema at head.)

Optional but recommended:

```bash
cargo install --path crates/morpholog-cli
```

That puts the `morpholog` binary on `~/.cargo/bin/`. Refresh it after pulling changes by re-running the same command (cargo no-ops when there's nothing to rebuild).

## Build and test

Run [`./scripts/precommit.sh`](scripts/precommit.sh) before pushing. It runs the suites and checks CI gates on, plus `morpholog check` over every `.morph`; CI additionally runs a coverage job for visibility only, and verifies the declared Rust floor (precommit does the same when that toolchain is installed, and says so when it is not). If it passes locally, CI passes.

```bash
./scripts/precommit.sh --smoke               # seconds: dashes, formatting, kernel purity; compiles nothing
env -u DATABASE_URL ./scripts/precommit.sh   # the fast pass: everything but the PG-backed suites
./scripts/precommit.sh                       # the full run, with DATABASE_URL exported as above
```

The smoke pass is for before every commit: it catches the slips that most often restart a longer run, and compiles nothing. The fast pass is the ordinary pre-push check; it catches most of what fails CI (clippy, rustdoc, the sync suites) in a fraction of the full run's time. The full run is for when it is warranted: a migration, an envelope change, a release, or a CI failure to reproduce. Required CI is the authoritative full gate on every pull request either way.

CI runs the test suites as three jobs in parallel: the sync crates, the CLI suite, and the persistence adapter with the outbox and the bench smoke. The two database-backed jobs stay serial within themselves (each test truncates the shared schema) and each has its own PostgreSQL service; one aggregate job, the required check, is green only when all three are. The coverage job runs on pushes to `main` and on request, not on pull requests.

The script bails on the first failure. Without `DATABASE_URL` it skips the PG-backed test suites with a note; with it set, it runs them against whatever the URL names, which is why the URL above points at the disposable cluster.

Locally the steps that do not depend on each other run at once, and [`scripts/test_lanes.sh`](scripts/test_lanes.sh) runs the test binaries side by side, each PG-backed one on a copy of the `DATABASE_URL` database; the two longest binaries are split into several such lanes. Nothing else may be connected to that database while it is copied. Roles belong to the whole cluster, so a test that makes roles names them for its own file (`morpholog_ci_<token>_...` or `mtest_<token>_...`), and the script refuses two files that share a token; a binary is split only once read for roles, since its lanes run at once. That is a convention the script checks in the source, not an isolation the database enforces: a role made through a helper the script does not know escapes it. The steps on other toolchains build into target directories of their own, about 5 GB beside the main one.

The script is the list of what runs, and `.github/workflows/ci.yml` runs the same checks; read either rather than a copy here. The PG-backed test suites share one schema and truncate it between tests, so they run serially: `.cargo/config.toml` sets `RUST_TEST_THREADS=1` for every `cargo test`. The `morpholog-bench` suite is its N=1 compatibility smoke test, not a scale run.

### The two-user acceptance test for `serve`

`morpholog serve` keeps an untrusted caller from the record only when the caller is a different OS user from the service. The suites run as one user, so they cannot show that. `scripts/serve_acceptance.sh` does: it creates three OS users and a throwaway PostgreSQL 18 cluster on :55433, bootstraps the closed-loop execution example, and has the agent attack the real binary. It needs root, removes everything it made on exit, and is not in CI. Run it after a change to `serve`, its socket handling, or the actor-assertion path:

```bash
cli=$(scripts/shared/built_cli.sh)
sudo bash scripts/serve_acceptance.sh "$cli"
```

### Public Rust API

The public surface of each library crate an embedder can depend on, `#[doc(hidden)]` items included (they are unsupported, but another crate can still call them), is committed as text under [`api/`](api/), one file per crate, rendered by `cargo public-api`. `./scripts/public_api.sh` regenerates each snapshot and fails on any difference, in precommit and in CI. When you change a public item on purpose (a signature, a field, a variant, a new `pub`), run `./scripts/public_api.sh --update` and commit the snapshot with the change: the diff of `api/` is how the PR says it changed the API, and a reviewer reads it. The crate list in the script is explicit, so an internal crate never joins the contract by accident.

### Compile-time-checked SQL

The persistence adapter's queries are `sqlx::query!` / `query_as!` macros, verified against the real schema **at build time**. A query that drifts from the schema is a compile error, not a runtime surprise. Every cargo command in this workspace defaults to `SQLX_OFFLINE=true` (via [`.cargo/config.toml`](.cargo/config.toml)), so a plain `cargo build` - and precommit, and CI - reads the committed cache in `.sqlx/` and needs no database.

When you add or change a query, regenerate the cache with `DATABASE_URL` exported as above and commit the result:

```bash
./scripts/sqlx-prepare.sh   # against the same disposable database; it drops and recreates the schemas
git add .sqlx
```

**Never hand-edit `.sqlx/`.** Those files are a generated contract between the queries and the schema; the only correct way to change them is to regenerate via the script above. A hand-edit that disagrees with the schema is exactly the drift the cache exists to catch.

The checked contract is **PostgreSQL 18**, the stated floor: regenerate against a clean PG 18 database when you have one, and CI's PG 18 `cargo sqlx prepare --workspace --check` is the source of truth for floor compatibility. CI runs the database suites, and that check, on PostgreSQL 19 as well. Precommit and CI run that check against the live schema to fail when the cache and the schema have drifted apart - so a forgotten regen is caught before merge.

## Workspace layout

```
crates/
  morpholog-cli/           # binary `morpholog`; file-path-driven CLI (see `morpholog --help`)
  morpholog-core/          # synchronous semantic kernel - no I/O
  morpholog-examples/      # worked examples parsed from .morph + typed test fixtures (depends on core)
  morpholog-postgres/      # async PostgreSQL persistence adapter
  morpholog-outbox/        # polling outbox worker
  morpholog-witness/       # external timestamp witnesses for audit checkpoints (RFC 3161)
  morpholog-surface/       # .morph parser arc: lexer, layout pass, parser
  morpholog-test-support/  # shared sync test helpers (dev-deps only)
  morpholog-bench/         # scale-pressure benchmark (destructive)
```

`morpholog-core` and `morpholog-examples` are sync and pure. `morpholog-postgres` and `morpholog-outbox` are async (sqlx/tokio). Async at the adapter boundary is fine; **async must not infect the core evaluator or `propose()` API.**

## Conventions

These are project rules, not style preferences:

- **`#[forbid(unsafe_code)]`** at the workspace level. No exceptions.
- **Decimal-first** for business values. Never `f64`/`f32` in financial arithmetic. The codebase uses `rust_decimal` and maps it to PostgreSQL `numeric`.
- **UUIDs are always v7** and opaque to the surface language.
- **ASCII-only dashes** in `.md`, `.rs`, and `.morph` files. Never em-dash (U+2014) or en-dash (U+2013). Both the precommit script and CI enforce this, over every tracked `.md`, `.rs`, and `.morph` file. Em-dashes render unreliably across terminals and clutter `grep` / `diff`.
- **No bypass flags ever.** Anything resembling `skip_validation`, `force_commit`, or `--no-verify`-style escape hatches is rejected at review. Exceptions are first-class typed claims with full audit standing.

## Comments and prose

Comments and docs earn their place by the same subtraction test as code. This is a review pass, not a gate: "chatty" and "self-documenting" are judgment calls, not lints, which is why they live here and not in `precommit.sh` - a comment-density check would only punish the thorough rustdoc the next point asks for.

- **A comment explains WHY; the code already says WHAT.** Before writing one, reach for a better name, a smaller function, or a type that makes it unnecessary. If deleting the comment would not confuse a future reader, delete it.
- **rustdoc is the exception** - precise and complete on every public item, since it is the API contract. The WHY-not-WHAT bar is for inline `//` comments, not `///` docs.
- **One concept, one home.** Each doc has a single role (see [Reference](#reference)); explain a thing where it belongs and link to it rather than restating it - duplicated prose drifts out of sync.
- **Documentation gives the reason in plain words** (README, `docs/`, example READMEs). Lead with the reader's problem or task, not the constructs Morpholog offers.
- **Write for an engineer who found the repository ten minutes ago.** They know SQL and one programming language, and have never met "claim" used our way. They should understand each sentence the first time. Reference pages may assume the developer introduction, and no more.
- **Plain sentences, about one idea in each.** Keep a reason or a limit in the sentence it belongs to. Name who acts: "`propose` refuses the change", "you run `migrate`". Explain a term where the reader first needs it, then keep using the same one; the [glossary](docs/README.md#glossary) has ours. Leave out the project's private shorthand, slogans, and praise of the design.
- **Start with what the page lets the reader do.** Headings use the words someone would search for. The common case comes first, and exceptions and history after it.
- **Show one small example with real figures:** the rule, what was proposed, and what was refused.
- **Plain must stay true.** If a simpler sentence would promise more than the code does, keep the limit and say it in simple words, once, where it applies.
- **Design history holds reasons, not a log.** [`design-history.md`](docs/design-history.md) is arranged by subject. A change adds a few sentences under its subject - what forced it, the decision, and any alternative a reader might propose again - or edits what it overturns. How it works belongs in the page that documents it; measurements belong with the benchmark or on the issue.

## Adding code

- **Smallest possible increment that produces a working artefact.** Three lines compiling beat a sketch of the whole subsystem.
- **Kernel primitives land alongside the worked example that forces them.** Speculative IR primitives are explicitly discouraged - see [`docs/design-history.md`](docs/design-history.md) for the pattern.
- **A change to what the language can express answers the computational model first.** A new construct or builtin, or a change to what one means, says how it keeps each guarantee in [`docs/computational-model.md`](docs/computational-model.md) (termination, determinism, purity and the rest) and joins the construct census in `crates/morpholog-examples/tests/computational_model.rs`, which will not compile until it does. Before the code, write at most one page: what must be refused and what must still be allowed, each with its smallest example, and a plausible wrong version that would pass the obvious tests, with the case that tells it apart. Those cases become the tests, and the page goes in the pull request under "Plan review". A bug fix, a hint or a refactoring needs none.
- **A change to what a programme means moves `SEMANTICS_VERSION`.** If `semantics_fingerprint` reports a different answer to an unchanged question, the change is semantic: move the version, add its row to the table in [`docs/runtime-semantics.md`](docs/runtime-semantics.md#semantics-versions), and generate the new version's golden with `UPDATE_GOLDENS=1`. A deliberate semantic change the corpus does not see still moves it.
- **A change to what an evidence pack carries moves `PACK_FORMAT`.** A field a verifier of the current format would drop or misread, on the manifest or on a row, is a new format: move the one number in `crates/morpholog-postgres/src/pack/mod.rs`, and the goldens and Python client with it. There is no mechanism that moves it for you.
- **A CLI option on a command the generated client wraps is decided for the client in the same PR.** The client method takes it, or the PR says why not. A missing one leaves an embedder with a refusal from the binary that the client gives no way to act on.
- **A release says when the indexes a programme needs have changed.** The requirements come from the compiler and the read planner, so a release can change them with no migration. Before the version bump, plan every gallery programme's indexes with the previous release's binary and with this one, each on a fresh database (`provision indexes --dry-run --json`), and list any difference in the release notes, with the merges known to change what compiles or what a load reads. A programme the previous binary cannot parse is not comparable; say so rather than count it unchanged.
- **Higher-level functional tests over low-level unit tests.** A test that exercises `propose`, `propose_against_pg`, or the `morpholog` CLI catches more real regressions than a test of an individual private function.
- **Structural questions use the shared walk; semantic ones match the IR directly.** "Does this subtree contain X", "which names does it bind", "how many nodes" go through `morpholog_core::fold` in the kernel and `parser::walk` in the surface, never a fresh recursion - copied descents have drifted before. An evaluator, checker, formatter, or compiler matches the IR itself, because there the match is the rule: each arm means something different and hiding it behind a generic visitor would hide the semantics. The test of which you are writing: if every arm does the same thing but at the leaves, it is structural.
- **`bind` / `admit` / `retract` / `emit` accept claim patterns at the surface.** The IR is more permissive for some of these; the parser refuses to produce IR the kernel will refuse to evaluate. See `crates/morpholog-surface/src/parser/stmt.rs` for the doctrine.

## Adding a worked example

A worked example is **its `.morph`**. Put the canonical `.morph` source and the business framing (`README.md`) in `examples/NN_<name>/`, add one line - `example_module!(<name>);` - to `crates/morpholog-examples/src/lib.rs`, a row to the capability index and an entry to the domain list, both in [`examples/README.md`](examples/README.md).

None of those can be silently forgotten. The generated `all_programs()` registry references the module, so a missing `example_module!` line is a **compile error**, not a quietly skipped example (the failure mode the old hand-maintained list had). The `capability_index` test refuses an example missing from either list, and checks that each index row's construct actually appears in the example it points at - an embedder once spent a week designing around a limitation that did not exist because the example demonstrating it was named after a different business. `crates/morpholog-examples/build.rs` reads the `.morph`, extracts its `transformation` / `invariant` / `derived` declarations, and generates the accessor module (`program`, `all_invariants`, one getter per declaration) that the tests use as fixtures; the cross-example property tests pick the example up through that registry. There is no hand-written accessor module and no IR by hand. If a test needs a domain-symbol constant the `.morph` cannot yield (a role name, a list name) or an accessor for a *generated* discipline invariant, add it as a small supplement in that `example_module!` call's `{ ... }` body.

The `.morph` file is the **single source of truth**, not an illustration: the runnable program *is* the parsed teaching source, so the two cannot drift - there is no separate hand-built IR to keep in sync. A pedagogical simplification belongs in the `README` or in `.morph` comments, never in a divergent model. (The round-trip test in `morpholog-surface` checks `format(IR) -> parse == IR` over generated source, and the CLI integration test verifies every example parses and validates.)

The `.morph` comments are a **learner's guide**, not implementation notes. Their reader is someone learning Morpholog who is *not* an expert in the example's industry. Open each `.morph` with a header that teaches the domain from scratch in plain, engaging language - the real business problem and why the example is realistic - and weaves in the philosophy: an invariant is a rule the runtime will not let any change break; a `require` is a gate on a single action, checked only at the moment you act; the system stores admitted *claims*, not bare "facts". Annotate each section and non-obvious construct in business terms. Keep language and runtime internals out of `.morph` comments entirely - no type or variant names, no talk of the IR or the kernel; a learner does not care how it is implemented - and never open with a fictional scene; ground it in how the industry actually works. The gold standard is [`examples/10_trade_lifecycle/trade_lifecycle.morph`](examples/10_trade_lifecycle/trade_lifecycle.morph): it teaches an unfamiliar domain from scratch and weaves in the most philosophy - the gate-versus-invariant distinction, lifecycle phase as accumulated claims rather than a status field, and two standings on one figure. [`examples/03_double_entry_ledger/ledger.morph`](examples/03_double_entry_ledger/ledger.morph) is the concise exemplar, for when brevity matters more than breadth of coverage. This is a different audience, and a different job, from the example's `README.md` and from rustdoc (the implementer).

The `README.md` is the example's **browsable face** - what renders when someone lands on the directory. Its job is deliberately *not* the `.morph`'s, and the two must not duplicate. The README gives a **concise** business framing (enough to evaluate what the example governs and why it is interesting), a **program-at-a-glance** (the claims, invariants, and transformations, as a table or short list), **how to run it**, and **what it deliberately does not cover**. The deep teaching - the domain from scratch, and the philosophy at each construct - lives in the `.morph`, so the README does **not** re-teach it: it frames and orients, and a reader who wants the depth opens the `.morph`. The clearest models are [`examples/09_carbon_credit_provenance/README.md`](examples/09_carbon_credit_provenance/README.md), which explicitly delegates the guided domain tour to its `.morph`, and [`examples/13_biometric_identification_oversight/README.md`](examples/13_biometric_identification_oversight/README.md), whose statute-to-rule table *is* the program-at-a-glance. The smell to avoid is a standalone "design notes" section that re-teaches a kernel concept (require-vs-invariant, `pre(...)`, bitemporal time) the `.morph` already owns inline - that is the one place the domain gets taught, not two.

## Reference

The documentation map is [`docs/README.md`](docs/README.md): every page, by what you want to know. Read [`docs/scope-and-ambition.md`](docs/scope-and-ambition.md) first when reasoning about whether a direction fits the project.

## License

By contributing you agree that your contributions will be licensed under the [Apache License, Version 2.0](LICENSE).
