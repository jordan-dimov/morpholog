# The computational model

Status: design doctrine, the precise companion to [`scope-and-ambition.md`](scope-and-ambition.md).

**The algebra.** A decision is a deterministic function of a validated programme, an admitted pre-state, a proposal and the fresh subjects it draws. It accepts a change, refuses it, or reports an error. Only a commit gives a new state and a record. Every change to Morpholog is reviewed against this statement ([reviewing a change](#reviewing-a-change)).

Morpholog gives up general computation on purpose. A decision about what may become true should be finite, inspectable and reproducible, and a language that can loop, call out or consult the clock cannot promise any of the three. So the language has no `while`, no host functions and no ambient clock, and the one recursion it allows, a condition that calls itself, only finds what the admitted claims already imply. Applications decide what they want to do; Morpholog decides what they are allowed to make true.

The intended headline is **validated Morpholog is computationally total for governed state transitions**. The word *validated* is load-bearing, and the types enforce it: nothing outside the kernel can evaluate a programme that has not passed validation. The [termination section](#termination) states the theorem and the one condition the implementation still adds.

This document states nine guarantees. For each it names what makes it true today, what checks it, and where the statement is stronger than the code. A guarantee is not made true by prose: where nothing checks it, it says so and points at the issue that would.

## The nine guarantees

### 1. Termination

A decision over a validated programme, finite admitted state and a finite proposal takes finitely many steps.

- **Holds by:** definitions call each other acyclically, and a condition that calls itself is held to a shape whose answers are finite; nesting is bounded; everything evaluation ranges over is finite; a transformation body reads the state before it, never its own writes. The argument is [below](#termination).
- **Checked by:** `crates/morpholog-examples/tests/definitions.rs` (cycles refused), `crates/morpholog-examples/tests/recursive_definitions.rs` (a recursion that could make a new value refused by name) and `crates/morpholog-core/src/kernel_tests/recursion.rs` (the answers are the least fixpoint's, on graphs with cycles; a chain deeper than any nesting limit is walked), `crates/morpholog-core/src/kernel_tests/definitions_adversarial.rs` and `crates/morpholog-core/tests/check_properties.rs` (depth refused, not overflowed), `crates/morpholog-core/src/check/tests.rs` (no rule or derived claim reads a derived claim), `crates/morpholog-examples/tests/computational_model.rs` (every construct names what it ranges over; a body never reads what it admits).
- **Gap:** a deeply nested value can exhaust the host stack before the steps finish (see [the implementation](#the-statement)).

### 2. Deterministic decisions

The same programme, admitted state, proposal and subject input give the same decision: the same admitted change and intents, or the same rejection (rule, version, witness), or the same error, and the same trace and explanation.

- **Holds by:** the kernel takes fresh subjects as an input ([runtime semantics](runtime-semantics.md#fresh-subjects-an-input-not-a-side-effect)), in a fixed draw order; evaluation visits claims in the order of the state it is given, and the proposal loader orders claims by content, so a refusal names the same first violating match between runs.
- **Checked by:** `crates/morpholog-examples/tests/subject_source.rs` (draw order), `crates/morpholog-examples/tests/trace_differential.rs` and `crates/morpholog-postgres/src/scope_differential.rs` (executions compared exactly, with differently seeded hash maps; the trace differential also holds each explanation equal across runs and to the decision it explains), and the refusal-replay test in `crates/morpholog-postgres/tests/integration.rs` (an explanation after a refusal is the explanation of that execution's own state and draws).

### 3. Pure decisions

A decision's meaning has no ambient inputs. The kernel reads no file, standard input, network, process, environment or clock, runs no SQL of its own and calls no host function a rule can choose. External computation produces proposals and claims; it never runs inside a decision.

Fresh subjects are the one input taken during execution, through one explicit boundary, the subject source. A runtime may produce that input from the clock and randomness, as the shipped one does (UUIDv7): the subject sequence is the semantic input, never the way it was generated.

- **Holds by:** `morpholog-core` has no I/O dependency; `new Subject()` draws from a source the caller supplies.
- **Checked by:**
  - `scripts/kernel_purity.sh`, in precommit and CI: no randomness crate among the kernel's dependencies, and no file, standard I/O, network, process, environment or thread module named in its source.
  - Clippy, through the kernel's `clippy.toml` and lints at its crate root: no clock read, environment read, file, stream, thread or process call or type, and no printing. Clippy resolves each call to its definition, so a renamed import, a re-export or a fully qualified path is refused as well.
  - Both are tripwires over the listed names, not a proof: a dependency could read the clock inside a function the lists do not name.
- **Gap:** a subject source is caller code, so termination assumes it answers (see premise T6).

### 4. Explicit state

A rule's truth depends only on the programme, the proposal, the state and the subject input it is given. A transformation reads one fixed snapshot of the state before it; its admissions are staged and become visible only to the invariant check that follows, never to the body itself.

- **Holds by:** every body statement evaluates against the pre-state; a subject drawn by `new Subject()` is an input like the proposal's arguments, and running out of subjects is a typed error; `pre(...)` in a body is an error, because the body already reads only the pre-state; a `for` collection is evaluated once, before its body runs.
- **Checked by:** `crates/morpholog-examples/tests/computational_model.rs` (`a_transformation_never_reads_what_it_admits`).

### 5. Replay

A committed decision's effects replay exactly from the record, and a decision is reproduced from its inputs under its recorded rules. Its meaning never depends on today's clock, mutable host code or a remote service. The record does not always hold the state a decision saw: under concurrency, its order is the order of effects.

- **Holds by:** each row records its effect, the proposal's arguments, the attested actor and the subjects its act drew, and names the programme that admitted it and the semantics version that decided it, all inside the tamper-evident tree. Folding the effects in the record's order rebuilds the claims exactly. A decision is a function of its inputs (guarantee 2), so given the state it read, it is reproduced.
- **Checked by:**
  - `crates/morpholog-postgres/tests/drawn_subjects.rs` re-runs every commit of a history, committed one act at a time through every durable path, in the ordinary kernel from the authenticated history and the row's recorded inputs, under a programme matching its hash that implements its recorded semantics. It requires the same change and intents, with every recorded subject consumed.
  - `crates/morpholog-postgres/tests/canonical_order.rs` (`the_order_is_of_effects_not_of_what_each_decision_saw`): with two commits overlapping, the effects still rebuild the table exactly.
- **Gap:** under concurrency, the history before a row in the record's order need not be the snapshot its decision read. SERIALIZABLE may place a transaction before one that took the earlier place in the record. In rows written since migration 027, a decision read nothing from after its own row, but may have missed rows before it. Re-deciding such a row against that prefix can refuse a commit that was rightly admitted, and `rehearse` reports it so. The record does not hold the decision-time snapshot, and it cannot be worked out: two histories in which an act read different states can leave the same record (`crates/morpholog-postgres/tests/decision_context.rs`).
- **Boundary:** re-running a commit also needs a programme whose canonical hash matches the row, and an implementation of the semantics version it names. The record names both; it does not contain them. Recording the draws removed the last missing input; it did not create a programme or semantics archive.

### 6. Semantic identity

The programme hash names what the rules mean, not how they run: plans, indexes, compilation and deployment never become part of it.

- **Holds by:** the canonical hash covers the programme; a prepared programme and its execution plan are caches ([runtime semantics](runtime-semantics.md#programme-preparation-execution)); anything left out of the hash is irrelevant to meaning or fixed by validation (generated machinery and sum seeds derive from what the hash covers; an invariant's version must be 1).
- **Checked by:** `crates/morpholog-core/src/kernel_tests/canonical.rs` freezes the encoding the hash covers over a carrier of every construct, and `crates/morpholog-examples/tests/canonical_identity.rs` refuses a moved hash for an unchanged gallery source ([runtime semantics](runtime-semantics.md#programme-preparation-execution)); `crates/morpholog-examples/tests/semantics_fingerprint.rs`: `SEMANTICS_VERSION` names the interpreter contract, and a change of answer over a fixed corpus fails until it moves ([runtime semantics](runtime-semantics.md#semantics-versions)).
- **Recorded:** each commit carries both identities, the programme hash and the semantics version, in its Merkle leaf ([runtime semantics](runtime-semantics.md#semantics-versions)).

### 7. One reference semantics

The kernel is the meaning. The compiled SQL route, mixed execution and any later backend must decide what the kernel decides over the fragment they claim, or refuse the fragment.

- **Holds by:** the compiler refuses what it cannot render faithfully, by a typed reason; an execution layer that takes part of a check on itself hands the rest back through `morpholog_core::execution`, whose operations state what the caller owes.
- **Checked by:** `crates/morpholog-postgres/src/compiled_differential.rs`, `crates/morpholog-postgres/src/scope_differential.rs`, `crates/morpholog-postgres/src/load_differential.rs`.
- **Gap:** the differentials check a corpus, not every programme. They are evidence, not a proof.

### 8. Bounded authority

What a transformation can write and emit is visible in its text: every `admit`, `retract` and `emit` names a declared predicate or intent literally. No rule can gain authority to change arbitrary state or perform an effect.

- **Holds by:** the statement forms carry their target's name, never a computed one; validation refuses an undeclared name and a write to a derived claim; effects leave only as intents, delivered after commit by workers outside the kernel.
- **Checked by:** `crates/morpholog-examples/tests/computational_model.rs` (the construct census), the validation suites.

### 9. Admission soundness

Under one validated programme, a transition admitted from a lawful state leaves a lawful state. From a state history left unlawful, an admitted transition leaves every case it touched lawful, and the cases it did not touch as they were ([case-local revalidation](runtime-semantics.md#admission-case-local-revalidation)). A rule over `pre(...)` judges the change itself, so it is checked on every change. A refused proposal commits no claim and no intent.

So a history that starts lawful stays lawful however long it runs: each commit keeps it lawful, and induction does the rest. The induction needs one programme and one semantics version throughout: an unchanged programme hash does not mean unchanged evaluation. A new programme or a new semantics version starts from whatever the record holds, and from there the case-local contract applies.

- **Holds by:** admission judges the effective delta, what changed rather than what was staged; one impact plan per invariant names the cases that delta could affect, and widens to the whole rule wherever it cannot bound them; the check evaluates the rule over those cases in the candidate state. Each proposal is decided and committed in one SERIALIZABLE transaction, so each decision reads one snapshot and the commits are equivalent to some serial order. That order is the one the induction runs along; it need not be the record's order (guarantee 5).
- **Checked by:**
  - `crates/morpholog-core/src/kernel_tests/impact.rs` (`assert_never_narrower`): every state of a small claim universe and every change of one or two claims, against the whole rule. A change that breaks it is caught, none after which it holds is refused, and every case whose truth moves is in the plan's answer. This is bounded evidence about truth, with the same evaluator on both sides; it does not compare whole decisions, errors included.
  - `crates/morpholog-core/src/kernel_tests/admission.rs`: the case-local contract on a history that is not lawful.
  - `crates/morpholog-postgres/src/scope_differential.rs` and `crates/morpholog-postgres/src/load_differential.rs` (loading drops nothing a check reads) and `crates/morpholog-postgres/src/compiled_differential.rs` (the compiled route decides as the kernel does).
  - `crates/morpholog-postgres/tests/integration.rs` (`invariant_violation_on_candidate_state_writes_nothing`, `rejected_transformation_leaves_audit_and_outbox_empty`) and `crates/morpholog-postgres/tests/commit_boundary.rs`: every error but a lost answer to COMMIT is a known non-commit, and what a lost answer may have committed was admitted.
- **Gap:**
  - A preliminary argument in [#936](https://github.com/jordan-dimov/morpholog/issues/936) shows the narrowing sound under stated conditions. Whether the implementation meets those conditions, and over which fragment, is open. The evidence for them is exhaustive over small universes, not a proof.
  - Both routes use one impact plan, so the differential between them cannot see a defect in the plan. Only the comparisons with the whole rule can.
  - The compiled-route differential runs a corpus that misses rule shapes ([#844](https://github.com/jordan-dimov/morpholog/issues/844)). Nothing yet compares PostgreSQL's state with repeated kernel execution over generated sequences ([#358](https://github.com/jordan-dimov/morpholog/issues/358)).

## Termination

### The statement

**Semantic theorem.** For a validated programme, finite admitted state and finite materialised inputs, with a subject input that answers each request, evaluation takes finitely many steps.

"Total" here means no divergence. A step may end the evaluation with a typed kernel error, which is a terminating outcome; which errors are reachable is a separate question, held by `crates/morpholog-examples/tests/eval_totality.rs`.

**The implementation.** The Rust evaluator carries those steps out and ends in a decision or a typed kernel error, on one condition the language does not yet enforce: the values it is given must fit within the host's stack. Validation caps how deep a programme nests (T2), but nothing caps a value a proposal carries. A collection nested inside collections is copied, compared and ordered recursively, so one nested deep enough could exhaust the stack, which is neither a decision nor a typed error. No typed refusal guards against that yet.

**Establishing the premise.** The theorem starts from a validated programme, so reaching one must itself be safe. Raw rule IR can be built, parsed, formatted and analysed; semantic execution begins only after validation, and the public API carries that fact in its types. Every public operation that evaluates a rule, or builds the inputs an evaluation runs on (the state it loads, the admission it finishes with), takes its rules from a `ValidatedProgram` or a `PreparedProgram`, looking a transformation up by name rather than accepting one beside them, or from an `Admission` that only a `PreparedProgram` hands out and whose rules a caller can read but not replace. Neither programme type can be built without passing validation. The functions that evaluate raw IR are internal to the kernel, where its own tests use them to check behaviour below validation. Validation's own recursive walks are depth-bounded: before any uncapped structural walk of a programme body, validation measures that body with the capped depth measure and refuses it once the limit is exceeded. (That bounds validation's walks, not every host cost: a large enough programme can still exhaust memory, or the stack while Rust drops it.)

### The rank

Give every node of a validated programme an evaluation rank:

- a node with nothing beneath it has rank 1;
- a node's rank is one more than the highest rank of the nodes its evaluation recurses into;
- a definition call ranks one above its definition's body;
- an `xor` ranks one above its lowering, `(a or b) and not (a and b)`.

The rank is finite. Definitions call each other acyclically, so ranking them in call order (callees first) never waits on itself, and validation refuses a cycle. A condition's call to itself is the one exception, and it is not a step into the body: inside the body it reads a table of answers, and ranks as a leaf. The `xor` lowering is larger than the `xor`, because it copies both operands, but its rank is fixed by those operands, which rank lower. Copying changes cost, not termination.

Every recursive step of the evaluator goes to a node of strictly lower rank: proposition to sub-proposition, value to sub-value, call to body, `xor` to its lowering, `for` to its body. Evaluating the same node against another state (`pre(...)`), another definition frame or other bindings recurses into the same lower-ranked nodes.

### Finite work at each node

At each node, any repeated work ranges over something finite and already materialised:

- a claim pattern, a lookup or a `retract` matches against the admitted state, which is finite; the candidate state is the pre-state with finitely many admissions and retractions applied;
- `for` and `in` range over a collection value, which is a finite list;
- `sum`, `min`/`max` over a body, `forall` and `exists` range over a finite set of matches;
- a transformation body is a finite list of statements, and a decision checks a finite list of invariants.

So, by induction on rank, every evaluation is finite. A transformation reaches `new Subject()` finitely often, so it consumes a finite prefix of the subject input.

The argument works at the level of the language's own operations. Library operations over finite scalar values, such as parsing a decimal or a date literal or multiplying two decimals, are assumed to terminate. A few loops the kernel writes itself iterate no finite container, and each carries its own ranking argument:

- `period_index` searches by halving: its bounds start a fixed distance apart (twice the number of days in the calendar, plus four) and the gap halves each step;
- `periods` walks from the period holding `from` towards `until` one positive step at a time, so the distance left strictly falls; how far it could have been is fixed by the window gate validation requires ahead of every grid, a literal duration in the rule, never a figure from the proposal;
- an exact result being fitted to a decimal, a sum's total or a `+`, `-` or `*`, sheds one trailing zero per step, and its scale strictly falls;
- a call to a condition that calls itself keeps a table of answers for each question it meets, a question being the call with its known arguments. It evaluates a question's body, which is finite work by the argument above since the call to itself only reads a table, and evaluates it again only after a table it read has grown. Each evaluation is paid for by a question met for the first time or an answer added to a table, and both are bounded: by T7 every coordinate of a question or an answer is one of the outer call's arguments or a value in an admitted claim, so there are finitely many of either, and a table never loses an answer;
- a calendar span's text is consumed as it is parsed.

### The premises

| | Premise | Pinned by |
|---|---|---|
| T1 | Definitions call each other acyclically, except that a condition may call itself under T7. | `DefinitionCycle`; `crates/morpholog-examples/tests/definitions.rs` |
| T2 | Nesting, counting a definition call at its body's depth, stays within a fixed limit. This bounds the evaluator's call stack. | `NestingTooDeep`; `crates/morpholog-core/tests/check_properties.rs`, `crates/morpholog-core/src/kernel_tests/definitions_adversarial.rs` |
| T3 | No construct ranges over anything but the finite state, a finite collection, its own children, a definition's body or the subject input, apart from the self-bounded loops above. | the construct census, `crates/morpholog-examples/tests/computational_model.rs` |
| T4 | Derived claims form one layer: a derived claim is computed from admitted claims only, and no rule reads one. There are no recursive views. | `crates/morpholog-core/src/check/tests.rs` |
| T5 | A body never reads its own staged writes, so nothing feeds back into the state it reads. | `a_transformation_never_reads_what_it_admits` |
| T6 | The subject input answers each request, with a subject or with nothing left, in finite time. A subject source is caller code. | the `SubjectSource` contract |
| T7 | A condition that calls itself does so once per branch, as a conjunct of the branch; every branch takes every parameter from a claim pattern or from that call; and every argument of that call is a parameter or a variable an earlier claim pattern in the branch binds. So no answer and no question holds a value that is not in an admitted claim or the outer call. | `RecursionNotBounded`; `crates/morpholog-examples/tests/recursive_definitions.rs`, `crates/morpholog-core/src/kernel_tests/recursion.rs` |

The compiled route runs SQL the compiler writes, which is never recursive, over finite tables. That it decides what the kernel decides is guarantee 7.

### What this does not claim

- **Cost.** Termination is not speed. A join over several claim patterns can cost the size of the state raised to the number of patterns. Case-local admission and the compiled route exist for cost, and change it without changing meaning.
- **Parsing.** Parsing a `.morph` file precedes validation and is not a decision. The parser has no depth guard, and its time grows faster than linearly with deeply nested parentheses (see the roadmap).

## Reviewing a change

Every change answers the algebra's question first (the statement at the top of this document): does it introduce a new semantic concept, or another way of preparing, proposing, deciding, reading or proving?

**A strategy change** (a planner, an index, a compiled route, transport, caching, packaging of evidence) answers one question: are the nine guarantees and the observable outcome unchanged? If so, it proves that at the seam it replaces, with a differential or a parity test, and earns no new concept. A change that narrows what a check reads or evaluates (an impact plan, a scoped load, a compiled route) proves it against the whole rule over the whole state, never only against another route: two routes that share the narrowing agree even when it is wrong.

**A semantic change** (a new construct, a new builtin, a change to what a construct means) carries a short computational doctrine note in its issue or design note, answering each of the nine guarantees with one of:

- **preserved:** why the change stays inside the guarantee;
- **strengthened:** the change removes a gap or makes the guarantee more mechanical;
- **changed:** the guarantee itself would move, which needs a separate amendment to this document first;
- **unknown:** stop at design until it is known.

It also names the proof it relies on, in the cheapest honest form: a static refusal, a structural argument, the construct census, a differential, or a break-checked test. A new construct joins the census in the same change, naming what it ranges over.

The forcing-example rule still holds: a new construct needs a worked case. A forcing example can justify a feature. It cannot quietly weaken a guarantee.

The questions this is for: a `while`, a wider recursion than T7 allows, a host function, a clock, a random value, an external lookup, a new optimiser or execution route. Each of them moves at least one guarantee, and the review should say which before code lands.
