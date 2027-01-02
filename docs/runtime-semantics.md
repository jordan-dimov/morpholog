# Morpholog: IR and Runtime Semantics

The IR and runtime are implemented in `crates/morpholog-core`; the `.morph` parser is implemented in `crates/morpholog-surface`. This document is the authoritative source for what the runtime *means*; the code is one realisation of them.

Companion to [`scope-and-ambition.md`](scope-and-ambition.md), which fixes what Morpholog is for, what it should grow into, and what it must never become - and to [`design-history.md`](design-history.md), which records retrospectively which worked example forced each design decision.

This doc uses IR names (`Stmt::BindOne`, `Stmt::Assert`, `Term::Actor`) because it describes the kernel. The `.morph` surface uses domain-flavoured verbs that map one-to-one: `bind`, `admit`, `actor` and so on - the full table is in the [Surface-to-IR mapping](#surface-to-ir-mapping) section below. When this doc says `bind_one`, the surface says `bind`.

## Conceptual core

Morpholog has exactly two first-class concepts:

1. **Invariant** - a predicate that defines admissible state.
2. **Transformation** - a named, parameterised proposal to change state.

Everything that follows is **implementation machinery**, present only because something has to execute. It is strictly subordinate. Nothing below is promoted to the public language surface unless we are forced to.

We are not designing a claim language, an intent language, an entity model, or a general-purpose programming language. We are designing the smallest runtime that can answer one question.

## What the runtime answers

> Given a set of invariants `I`, a transformation `T(args)`, and the current admitted state `S`, does `T` commit?

Nothing else.

## Claims

A Morpholog `Claim` is an **admitted assertion** - not objective reality:

> A statement admitted into governed state under a specific authority, epoch, and transformation.

`Quantity(trade123, 10)` does not mean "the trade has quantity 10." It means: *within this system, under this invariant epoch, by transition T, the claim `Quantity(trade123, 10)` has been admitted and may be relied upon.*

The same underlying event can have many legitimate views: trader-confirmed, risk-included, settlement-deliverable, regulator-reportable, counterparty-disputed. Conventional systems collapse these into a single mutable status (often a lie). Morpholog preserves them as separate admitted claims and lets invariants govern which claims may be used for which decisions. Example from energy revenue verification:

```
OptimiserReportedRevenue(asset, £100k)
BankRecognisedRevenue(asset, £92k)
OwnerExpectedRevenue(asset, £110k)
IndependentlyVerifiedRevenue(asset, £91.7k)
```

These are not contradictions. They are four admitted claims from four authorities. An invariant such as `DebtServiceCoverage(asset, r)` may require `r` to be computed using `IndependentlyVerifiedRevenue` only.

**v0 implications:** claims carry only `(predicate_name, arguments)`. Authority, epoch, validity windows, and exception status are deliberately deferred until a real example demands them. The minimalism rule stands: do not add fields without forcing pressure from a worked example. When a property wants to be metadata, first try to re-express it as a separate claim (a "claim about a claim").

**Programme vocabulary contract.** A [`Program`] declares two vocabularies: admissible claim shapes via `Program::predicates: Vec<PredicateDecl>` and outbox intent shapes via `Program::intents: Vec<IntentDecl>`, each a name plus a positional list of named, kinded arguments (the shared `ArgDecl`). Predicates and intents are separate namespaces. `Program::validate()` enforces the vocabulary strictly; the full contract is the "Authoring-time checks" section below.

## Claim semantics

Claims are **set-valued** in v0.

- Asserting an already-present claim is idempotent (no-op).
- Emitting the same intent twice in one act, the same name and arguments, refuses the act at the second. A claim is held or it is not, but an intent is something to do, and one act asks for it once.
- Every value admitted into a claim, or emitted into an intent, is of the kind its declaration names for that field: a quantity in the declared unit, and anything at all under `Any`. A collection fits a `Collection` field whatever its elements, since no declaration names an element kind. A value of another kind is a kernel error, `ClaimKindMismatch` or `IntentKindMismatch`, naming the field, the declared kind and the kind found; the act stages nothing, and a decision of several acts commits none. It is never a refusal: a refusal weighs a well-formed proposal under a rule, and this one cannot be weighed. The named codec and the generated client refuse such a value before it is sent; the kernel checks it whatever codec carried it, the tagged `--args` included.
- That check is on what a proposal introduces, never on what it reads. A claim stored with another kind (admitted before semantics version 6, or written around the runtime) is still matched by gates and patterns, and still retractable. Whether the stored claims fit a programme is `check --database-url`'s question, which stays the deploy gate. And `rehearse` answers a third: what the recorded proposals would decide under a candidate. It reports a row that admits a misfitting value again as `would_error`, but cannot vouch for a stored claim no row admits again.
- Retraction takes a pattern (`retract Pred(a, b, c)`, `retract Pred(a, b, _)`, or `retract Pred(key: k, ..)`) and retracts every claim it matches. Zero matches changes nothing, even when the pattern names every field. A transformation that must refuse when the claim is missing says so with a `require` (or a `bind`) before the `retract`. A `bind` that matches a claim only so the retract can name every field is unnecessary where the fields kept cover a uniqueness key grounded before the bind, and `check` hints the pattern form there; the `bind`'s refusal when no claim matches is kept by a `require`. Where no such key pins one claim the hint stays silent, because a `bind` over several matches is an error and a pattern retract removes them all.
- Reads observe only the pre-transformation snapshot.
- Invariants evaluate against the candidate state (`Candidate`), not the snapshot.

A claim's identity is its `(predicate_name, arguments)` tuple. The PG schema enforces uniqueness with a constraint, not via runtime de-duplication.

### Value kinds

What each kind of value is, in one place. The kernel asks the same questions of `PredicateArgKind` (`is_declarable`, `is_ordered`, `is_signed`, `sum_seed`), each an exhaustive match, so a new kind does not compile until each is answered.

| Kind | Declarable | Ordered, by | Signed (`abs` keeps it) | Summable | On the wire |
|---|---|---|---|---|---|
| `Subject` | yes | no | no | no | a string |
| `Decimal` | yes | `<`, `<=`, ... | yes | yes | a string matching the decimal pattern |
| `Decimal[U]` (a quantity) | yes | `<`, `<=`, ..., within one unit | yes | yes | an amount string and a unit |
| `Date` | yes | `before`, `on_or_before`, ... | no | no | `YYYY-MM-DD` |
| `Timestamp` | yes | `strictly_before`, `at_or_before`, ... | no | no | RFC 3339 |
| `Duration` | yes | `shorter_than`, `no_longer_than`, ... | yes | yes | ISO 8601 exact time units, the duration pattern |
| `Bool` | yes | no | no | no | `true` or `false` |
| `Collection` | yes | no | no | no | a list of tagged values |
| `Any` | yes | no | no | no | any tagged value |
| calendar span (`span(P3M)`) | no | no | no | no | never: refused at every storage and wire boundary |
| a number no decimal holds (`1 / 3`) | no | as a decimal, or a quantity of its unit | yes | yes | never: keeping one is refused, naming `round` |

An ordered kind is what comparators, `min`/`max` and the extremum `max(x | body)` / `min(x | body)` take; a summable kind is what `sum` totals.

## Implementation machinery (subordinate)

```
Claim
  predicate_name
  arguments

Prop                             -- a proposition: searches a state, yields binding
                                    witnesses (zero, one, or many) - relational, not
                                    boolean. Evaluated by find_matches.
  Claim(predicate, args)         -- match a claim
  Defined(name, args)            -- call a named Definition (see below); claim-shaped,
                                    resolved by name against Program.definitions
  And | Or | Not | Implies       -- boolean composition
  Xor(Prop, Prop)                -- exactly-one; lowers to (a or b) and not (a and b)
  Exists | Forall                -- bounded quantification
  Pre(Prop)                      -- evaluate the subtree against pre-state
  Eq | Neq | Compare             -- value (in)equality and ordered comparison;
                                    operands are ValueExprs (== / != are kind-strict,
                                    <= requires Decimal, on_or_before requires Date)
  In(Term, Term)                 -- membership

ValueExpr                        -- a value expression: computes exactly one value.
                                    Evaluated by eval_value.
  Term                           -- a leaf (Var, Wildcard, Literal, Actor)
  Arith { op: ArithOp, left, right }  -- decimal arithmetic; op is one of
                                    Add | Sub | Mul | Div | Mod (infix + - * / %)
  Call { builtin, args }         -- a strict builtin: min, max, abs, round, ...
  Sum { value, body: Prop, seed } -- sum a value over a proposition's matches; seed is
                                    the typed zero an empty sum returns, stamped by lowering
                                    from the target's kind and left out of the hash
  ValueOf { predicate, args, extract, default }  -- unique-lookup value extraction
                                    (the two sorts are mutually recursive: a Compare
                                    operand is a ValueExpr, a Sum body is a Prop)

Definition
  name
  parameters                     -- named bindings, kinds inferred from the body
  body                           -- a Prop over the parameters only (context-free)

Invariant
  name
  version                        -- always present; v0 is always 1
  body                           -- a Prop over candidate state

Transformation
  name
  parameters                     -- named bindings; the kinds validation observes
                                    them used as form the input contract
  body                           -- list of Statements

Transition                       -- the value object proposed against a Transformation
  transformation_name            -- must match the Transformation's name
  args                           -- per-call positional arguments
  actor                          -- EvalValue::Subject identifying who proposed this
                                    transition; persisted to audit.actor on commit;
                                    reachable from anywhere inside the transformation body
                                    (require/let/assert/retract/for/emit) via Term::Actor;
                                    not reachable from invariant or derived-claim bodies

Term                             -- a node inside a claim's args, a comprehension binding, etc.
  Var(name)                      -- bound by surrounding context
  Wildcard                       -- matches anything
  Literal(Value)                 -- IR literal, already a value: subject, bool, decimal
                                    (scale kept), quantity, date, timestamp, duration
                                    or calendar span; read once by the source frontend
                                    or the builder, never parsed downstream
  Actor                          -- resolves to the proposing transition's actor;
                                    in invariant bodies it raises EvalError::UnboundActor
                                    (authority checks live in `require`, not in invariants)

Statement
  require Prop                   -- yes/no gate; does not export bindings
  bind_one Prop                  -- unique lookup; replaces bindings with match
  let name = ValueExpr           -- value-producing binding
  let name = new Subject()       -- draws a fresh subject from the caller's source;
                                    `admit P(new Subject(), ..)` and `emit I(new Subject())`
                                    are parsed as this let, of a generated name, then the statement;
                                    a computed argument of either, `admit P(a + 1)`, likewise as
                                    the `let` above
  assert Claim                   -- IR name; the surface verb is `admit`
  retract Pred(args...)          -- pattern-based; idempotent on zero matches
  for binding in collection: list of Statements  -- iteration; body is scoped
  if Prop: list of Statements [else: list of Statements]
                                 -- a yes/no test with `require`'s rule chooses the
                                    branch; only it runs, and its bindings are scoped
  emit Intent

Intent
  name
  arguments
  idempotency_key                -- hash(transition_id, name, args) by default;
                                    explicit override allowed

Candidate
  Snapshot - retracted claims + asserted claims, read without copying the snapshot

AuditRecord
  transition_id                  -- UUIDv7
  transformation_name
  arguments
  actor                          -- the EvalValue::Subject from the proposed Transition
  invariant_epoch                -- which version-set governed this commit
  invariants_checked             -- list of (name, version)
  asserted_claims
  retracted_claims
  emitted_intents
  committed_at                   -- the writer's transaction START instant, not the
                                    commit instant
  attestation                    -- how the actor identity was established
  parameters                     -- the transformation's parameter names, one per argument
  model_hash                     -- the canonical hash of the whole programme that
                                    admitted the row (`morpholog hash`)
  semantics_version              -- the kernel semantics that decided it
  drawn_subjects                 -- the subjects `new Subject()` drew, in order
  audit_order, act_ordinal       -- the transaction's place in the one order, and the
                                    act's within it; with committed_at and transition_id,
                                    the total replay order every audit read (verify,
                                    coverage, as-of, the inspect-audit tail) orders by
  ordered_at                     -- the instant the transaction was placed in the order,
                                    which an as-of timestamp selects by
  operations                     -- what the commit did to the claims table, in order
```

Rows from before the canonical order carry none of the last four. Replay reads them from the claims they proposed, which can differ from what their commit did when two writers overlapped. The activation that ends them, baseline chunks then the record, all at order 1, replaces the replayed state with the claims the table held, and every row after it applies its recorded operations. The order is taken when a transaction writes its first audit row, after it has read and written its claims, so it is the order of effects. It need not be the order in which serializable isolation placed the decisions: a transaction that read a claim before another removed it can commit after the removal and sort after it.

An as-of timestamp selects by each row's instant: `ordered_at`, or `committed_at` for a row from before the order. "As of t" is the state after every transition whose instant is at or before t. Instants never decrease along the order and every act of one transaction shares its instant, so that is a prefix of the order and never splits a transaction; the verifiers hold both properties, and the migration places the activation at or after the last legacy row. The instant is when the transaction took its place, not when its effects became visible: a transaction placed at 10:00:00 that committed at 10:00:05 is in the state as of 10:00:02. The reads answer a timestamp only once the answer is final: no open transaction can be placed at or before it, and the instant has passed. Until then they refuse rather than answer one way now and another later. Deciding that moves the ordering clock up to the server clock under the ordering lock, so a later transaction cannot be placed before an answer already given even if the clock steps back; it is a write, so a timestamp read needs the primary. `evaluate --train-until <timestamp>` splits by the same instants as its snapshot holds them, settled or not.

## Surface-to-IR mapping

The `.morph` surface verbs map one-to-one onto the IR constructs above. The renames are domain-flavour and layout only: the surface is more business-native than the IR but never more expressive than it. This table is the exact correspondence, with the reason each surface form is spelled the way it is; how each form is written, with a parsed example of every construct, is in [`surface-syntax.md`](surface-syntax.md).

| Surface verb | IR construct | Reason |
|---|---|---|
| `admit X(args)` | `Stmt::Assert` | Matches the runtime doctrine of "admitted claims". `assert` belongs to test frameworks; `admit` belongs to governed state. |
| `bind X(args)` | `Stmt::BindOne` | The `_one` suffix is redundant - there is no `bind_many`. `bind` reads as the binding-statement it is. |
| `if expr:` ... `else:` ... (statement blocks) | `Stmt::If { when, then, otherwise }` | A gate that chooses instead of refusing. The condition is tested as a `require` is and exports nothing, so a branch reads only what the act already had; the branch taken runs and the other does not, which is what makes a `new Subject()` inside a branch draw only when that branch runs. Branch bindings are scoped like a `for` body's, so the statements after the `if` see the same names whichever branch ran. `if` and `else` are contextual, as `if(...)` the value is: a statement starts with a verb, so `if` at statement start can mean nothing else, and no keyword is spent. The `else` is optional and an absent one is an empty block. Forced by a shipment that splits a stock item only when the allocation takes less than the whole (`examples/25_stock_allocation/`): one act where the host had chosen between two. |
| `for Predicate(args):` ... (statement block) | `Stmt::ForEach { predicate, args, body }` | A `for` whose source is the record. Told from `for x in xs` by the `(` after the name; the pattern is what `retract` takes, named fields and wildcards included. One pass per matching claim, in the canonical order of the claims' arguments, each pass binding what the pattern leaves unbound and scoped to itself. The trace nests the passes under one entry with the claim each ran for. |
| `transformation cancel_order(order, force: Bool):` (a parameter as `name: Kind`) | `Transformation.declared_kinds`, by position, `None` where inferred | A parameter may declare its kind; one that does not is inferred from the body. The declaration is the contract the schema, the named codec and the client see, and the kernel holds the argument to it before the body runs. A flag read only by `force = true` reaches no claim, so nothing else would type it. |
| `transformation see(rows: Collection(day: Date, cost: Decimal)):` (a parameter that declares its rows) | `DeclaredKind::Rows` in `Transformation.declared_kinds` | One act may take a document of many rows. The declaration names each field and its kind, in order, and is what a caller sends: an object per row, by name. Inside, a row is a list in declared order; the kernel holds every row to the declaration before the body runs, and refuses one that does not fit by its place. The shape is a parameter's alone: no claim field, `let` or definition can have it, so it is not a record type, and rows can only be looped over. Forced by a market's prices for a day, published together (`examples/28_published_prices/`). |
| `for (day, cost) in rows:` / `for (cost: c, ..) in rows:` ... (statement block) | `Stmt::For` with `LoopBinding::Row` | A row taken apart, by place or by field name, as a claim pattern is. Each place takes a new name or `_`. A place given another field's name is refused, since two swapped figures of one kind would pass every other check. The names are the act's own: renaming them changes no contract. |
| `require name: expr` / `bind name: X(args)` | `name` on `Stmt::{Require, BindOne}` | An optional stable identifier for a refusing statement. A refusal otherwise quotes the rendered expression, which reads well and identifies nothing - reword the rule and anything holding that text breaks. Optional because a transformation with one gate is already unambiguous, and most gates are one self-evident line; the name earns its place where several rules could each be the one that said no. Unique per transformation, not per programme: two acts legitimately carry the same gate verbatim. The name is contextual, not reserved - `ident :` cannot open a proposition, so no keyword is spent. |
| `unique by (fields)`, `append only`, `current pointer by (fields)`, `superseded via L`, `effective by (keys) on (date) [partial]` (clauses on a `predicate` declaration) | `Discipline::{UniqueBy, AppendOnly, CurrentPointerBy, SupersededVia, EffectiveBy}` on `PredicateDecl.disciplines` | Claim disciplines (see "Claim disciplines" below). Every clause word is contextual, not reserved - the `before`/`duration` precedent - so all stay usable as variable names. Clauses sit inline after the argument list or on indented continuation lines. |
| `define name(params): body` / `name(args)` at call sites | `Definition` / `Prop::Defined` | A named, parameterised proposition (see "Definitions: named propositions" below). The call is spelled exactly like a claim reference - a condition should read no differently from the evidence it checks - and resolves by name against the declared definitions, which is why definition and predicate names share one namespace and may not collide. Definition names are snake_case by convention (they name rules, like invariants), predicates CamelCase (they name claim shapes); the convention aids the reader, not the resolver. |
| `define name(params) = (value)` / `name(args)` in value position | `Definition` with a `DefinitionBody::Value` / `ValueExpr::Defined { name, args }` | A named, parameterised figure, beside the named condition. The `=` is the `let`'s and the `const`'s: a name for a value, where `:` names a condition. The arguments are values, evaluated where the call stands and bound to the parameters in a fresh frame; the body evaluates under that frame alone, with no `actor`, no `decided_at` and no `pre`. Called wherever a value stands, never in a pattern or an `admit`. |
| `actor` (no parens) | `Term::Actor` | A special variable bound by transition context, not a function. Parens would suggest function-call semantics it does not have. |
| `decided_at` (no parens) | `Term::DecidedAt` | The instant the decision is made at, given by the runtime like the actor. Not `now()`: the value is fixed for the whole decision and recorded, and parens would suggest a clock read it is not. Not `committed_on`: it is neither the commit nor a day. |
| `<=` `<` `>=` `>` (infix) | `Prop::Compare { op, domain: Decimal }` | Business mathematics reads with infix comparators. The operator is first-class - `amount > limit` renders and round-trips as written, never as `not (amount <= limit)` - while the ordered domain is a field, not a per-operator variant. The decimal domain admits two flavours: bare decimals, and unit-tagged quantities of the SAME unit (a `Decimal[U]` IS a decimal, under a contract label the comparison must respect - `Decimal[USD]` against `Decimal[t]` is refused by name). The domain is carried explicitly, so there is no operator overloading by operand kind. |
| `on_or_before` `before` `on_or_after` `after` (infix) | `Prop::Compare { op, domain: Date }` | Distinct keywords (not overloaded `<=`) for civil-date comparison; `on_or_*` are inclusive, `before`/`after` strict. Reads as business prose and aligns with the `[from, to]` inclusive-window doctrine. `before`/`after` are matched contextually (comparator position only), so they remain usable as variable names. Operands are enforced against the domain twice: refused by name at authoring (a decimal under `on_or_before` suggests `<=`, a date under `<=` suggests `on_or_before`), and as a runtime `TypeMismatch` for hand-built IR that skips validation. |
| `at_or_before` `strictly_before` `at_or_after` `strictly_after` (infix) | `Prop::Compare { op, domain: Timestamp }` | Instant comparison: "at" is the natural preposition for a point on the timeline, and the `strictly_*` forms keep the boundary explicit where a dispute would turn on it (laytime is settled to the minute). All four are contextual identifiers (comparator position only), extending the `before`/`after` precedent rather than reserving new words. |
| `no_longer_than` `shorter_than` `no_shorter_than` `longer_than` (infix) | `Prop::Compare { op, domain: Duration }` | Span comparison, read as length: `counted no_longer_than allowed` is the laytime sentence verbatim. Contextual identifiers, like the instant forms. |
| `a <= x <= b` (chained ordered comparators, any length) | `Prop::And` of pairwise `Prop::Compare` | A range reads as spoken: `0 <= rate <= 1` is the borrowing-base advance-rate band the way its README already says it. Pure surface - the chain lowers to exactly the And of two-operand comparisons the spelled-out `and` form produces, so it adds no expressive power and every downstream consumer (evaluation, explain, coverage) sees the shape it already knows. Only the ordered comparators chain (all domains; each link carries its own), every link must point the same way (`<=`/`<` or `>=`/`>` - a mixed-direction chain is refused, not guessed at), and `=`/`!=`/`in` do not chain. The formatter's canonical output stays the expanded form; the chain is accepted on the way in, never re-sugared on the way out - a chain is an abbreviation the reader reconstructs at a glance, unlike a wildcard wall, which is why the named claim pattern below is the one construct the formatter DOES re-sugar. |
| `let name = (value)` lines opening an indented `define` or `invariant` body | none - substituted away before the IR exists | An algebraic abbreviation, not a runtime binding: every use of `name` is replaced by the value at parse time, so the kernel, the formatter, and `canonical_hash` all see the desugared rule - naming an intermediate value cannot change what rule the programme is. Within one evaluation (a gate statement, an invariant's judgement, a derived claim's rows), a repeated `sum` or `max`/`min` read under the same values over the same state is computed once; any other repeated expression, and the same figure in a separate evaluation, is computed again. Variables inside the value are ordinary Morpholog variables and take exactly the meaning they have after substitution at the use site (a value mentioning `kwh` used under `forall ... Reading(m, kwh)` reads the claim-bound `kwh` - deliberate, and pinned by test). The parens around the value are required grammar: parens already mean "layout off", so the value can span lines freely, and a value ending in a bare decimal can never absorb the next line's identifier as a quantity unit. Lets are sequential - a value may use earlier lets only, and a self- or forward-reference is refused by name, never resolved by substitution order - and refused rather than half-supported at every other edge too: duplicate names, parameter collisions, quantifier-binder collisions (shadowing is refused, not implemented; the sum target is not a binder - it is consumed against the sum body's bindings, so a let substitutes into it like any term slot), `actor` as a name, a computed value in a term-only position (claim/call arguments, membership, sum targets, `value` lookups take plain terms), dead bindings (transitively), and expansion past a node budget. Distinct from the statement `let` in transformation bodies, which IS a runtime binding (`Stmt::Let`). |
| `const name = (value)` (top-level declaration) | none - substituted away before the IR exists | The programme-wide sibling of the body `let`: one figure the whole rulebook shares (a rounding quantum, a conversion divisor), named once and written out in place before the rules take effect - so `canonical_hash` is identical to the hand-inlined spelling and naming a shared figure provably cannot change the rules. Where a body `let` is body-local, a `const` REACHES every body sort: invariant and define bodies, derived `over`/`value` clauses, and transformation statements (values freely; claim/call/pattern arguments as term slots, where a computed const is refused by name). Two properties keep it honest. A const initialiser is CLOSED: literals and earlier consts only - a free variable would capture a different local at every use site, `actor` varies per proposal, and `sum`/`value` read state; all refused. And a const name may NOT stand in a pattern position (claim patterns, defined calls, `bind`): substituting there would silently turn a relational binding into a literal filter, shrinking a rule's universe from far away - refused, with the fix in the message (match a variable, compare explicitly). Constructive and resolved slots (`admit`/`emit`/`retract` arguments, `value` lookup keys, sum targets) stay ordinary uses. Consts are sequential among themselves (earlier-only; self- and forward-references refused) and refused rather than half-supported at every other edge: duplicates, `actor` as a name, dead consts (transitively), computed values in constructive term slots, and a const name colliding with any parameter, quantifier binder, statement binding, derived key, or body `let` anywhere in the programme (a programme-wide name must be programme-wide unambiguous; shadowing is refused, not implemented). |
| `Pred(field: x, ..)` (named-field claim pattern; `..` = unmentioned fields are wildcards, omitted `..` = every field named) | none - lowered to the positional `Term`s at parse time | Positional patterns at arity are miscount hazards: adjacent same-kind fields let one lost underscore bind the WRONG figure silently, and kind-checking cannot catch it. Entries resolve by declared field name in any order, so a pattern survives field reordering and growth; all-named or all-positional, never mixed; `emit` resolves against the intent vocabulary, every claim-shaped site against predicates and then definitions, whose parameters play the part of fields: `terms_in_force_on(trade: t, as_of: d, qty: q, ..)` names the slots of a generated selector by the signature the lowering gives it (the parser predicts that signature from the declaration through the same function, and a test holds the two equal over the gallery); `admit`, `retract` and `value` still refuse a definition. The formatter's canonical output uses the named form whenever a pattern or a definition call carries a run of two or more consecutive wildcards (one wildcard is legible where it stands; `Pred(..)` is the existence check) - and `..` is an authoring-time evolution assertion, not IR metadata: formatting may erase whether a named pattern was written total or rest-open, because both lower to the same IR. Rules identity is untouched: `canonical_hash` renders positionally, so a named source and its positional twin share one hash. |
| `=`, `!=` (infix) | `Prop::Eq` (ValueExpr, ValueExpr), `Prop::Neq` (ValueExpr, ValueExpr) | Both operate on full expressions and are symmetric: `a + 1 != b` is as legal as `a + 1 = b`. Not tied to one domain like the ordered comparators, but the two operands must share a kind - `=`/`!=` are kind-strict, with no silent coercion. |
| `+`, `-`, `*`, `/`, `%` (infix) | `ValueExpr::Arith { op, .. }` with `op: ArithOp::Add` / `Sub` / `Mul` / `Div` / `Mod` | Standard arithmetic, exact. `+`/`-` also carry the time matrix (instant + exact span = instant, instant - instant = exact span, exact spans add and subtract, and cap via the `min`/`max` builtins; date + calendar span = date with month-end clamping, date - date = signed actual days as a decimal) and the unit algebra (same-unit quantities add, subtract, and compare (capping is `min`/`max`); a bare decimal scales a quantity via `*`/`/`; the ratio of two same-unit quantities - and of two durations - is a bare decimal, exact for terminating ratios: `excess / duration(PT24H)` gives exactly 5.5 for a 132-hour excess, while a repeating ratio carries decimal precision rather than a hidden float). Nothing produces a unit that was not already written down: no compound units, no unit-producing multiplication, and `%` stays decimal-only. The matrix is enforced twice - `NoArithRule` at authoring time, `TypeMismatch` at evaluation - and a pair with no rule (adding two instants) is refused by name, not coerced; `*`/`/`/`%` bind tighter than `+`/`-`. The operator is a field, not a per-operator variant - the value-sort analogue of `Prop::Compare` carrying a `CompareOp`. Admission gates express ratio rules in multiplied form (`a <= c*b`, not `a/b <= c`) to stay exact; `/` is reserved for read-side projections, where a rounded figure is wanted, and is the one operator that rounds (to 28 significant digits, half to even; every other operator is exact or refused); `%` is remainder, for parity and cyclic rules (`(file + rank) % 2`). A zero divisor on `/` or `%` surfaces `EvalError::DivisionByZero`, and a result outside the exact decimal range surfaces `EvalError::ArithOutOfRange` - exactness or a named refusal, never an approximation, never a panic. Both are KERNEL evaluation errors (the adapter's `PgError::Kernel`, the CLI's error envelope), operational and without audit standing - never business rejections; a domain where extremes or zero divisors are business-possible guards them in its own rules. `sum` totals are accumulated wider than the value type, so only the final total decides representability - the answer depends on the SET of matched claims, never their iteration order. Unary minus is sugar: `-x` is `0 - x` in the IR (the literal `0`, so `0.0 - x` is a different expression), binds tighter than `*`, and so is lawful exactly where the subtraction is, decimals only; `-100` is that subtraction over the literal `100`, never a signed literal, and a term position still takes no sign. The formatter prints the subtraction back as `-x`; the canonical encoding does not, so the sugar moves no hash. |
| `min(a, b)`, `max(a, b)` | `ValueExpr::Call { builtin: Builtin::Min` / `Max, args }` | Floor and cap as self-delimiting functions, not infix - no extra precedence tier. Express layered limits, e.g. `min(limit, max(0, x))`. Defined over the kinds the language ORDERS ([Value kinds](#value-kinds)): decimals, same-unit quantities, durations, dates, and timestamps. Taking the smaller of two asks the comparator's question and keeps the answer rather than the verdict, so wherever `on_or_before` is lawful `min` is too. Calendar spans are out - months and days have no common measure until a date lands them, so `span(P1M)` against `span(P30D)` has no truth to order by, and they compare for equality only. Subjects and bools are out for the same reason: nothing to minimise over. Same-kind only, enforced twice - refused by name at authoring, `TypeMismatch` at evaluation. |
| `abs(x)` | `ValueExpr::Call { builtin: Builtin::Abs, args }` | Distance from zero, for the rules that bound a signed figure both ways at once - a net position long minus short, against a limit that does not care which side it is on. A real node rather than a desugaring to `max(x, 0 - x)`: that spelling evaluates the operand twice, and a `sum` operand evaluated twice is a bug waiting for a reader who does not notice. Function-shaped, like `min`/`max` and `round`, so it is self-delimiting and adds no precedence tier. |
| `round(x, quantum)` | `ValueExpr::Call { builtin: Builtin::Round, args }` | The multiple of `quantum` nearest to `x`, exact halves AWAY FROM ZERO (`round(0.125, 0.01)` is `0.13`; `round(-0.125, 0.01)` is `-0.13` - the symmetry that keeps credit notes fair). Judged on the multiple it selects: refused by name when that multiple is not a decimal, never a figure that is not a multiple of `quantum`. One mode only, measured against a real billing convention; a second policy joins as a parameter when a real bill forces it, never speculatively. Decimal-only in v0: money rounds as a bare decimal under the currency-in-field-names convention, and a quantity mode waits for its example. A non-positive quantum is refused by name - at authoring time when literal, at evaluation otherwise. A dedicated node for the `abs` reasons: the operand evaluates once, the form round-trips as written, and it can never be mistaken for the sign-branched shift-and-remainder spelling it replaces. Function-shaped like `min`/`max`: self-delimiting, no new precedence tier. |
| `if(<prop>, <value>, <value>)` | `ValueExpr::Cond { when, then, otherwise }` | The value selected by whether a proposition holds. The test is exists-style: at least one witness selects the first value, none selects the second, and the witnesses' bindings are DISCARDED - `require`'s non-export rule, so nothing bound inside the condition reaches the branches or the surrounding expression. An error in the condition propagates (an undecidable condition never silently selects the fallback), and ONLY the selected branch evaluates - a division by zero or a defaultless `value` lookup in the untaken branch cannot surface, which is what lets one act serve every source (`if(source = #meter, value MeterReading(meter, _), proposed_qty)`: the caller-sourced case needs no reading at all). Branch kinds unify with no ordering requirement - selection is not ordering, so subject tags and booleans are lawful branch kinds. Function-shaped like `round`: self-delimiting, no precedence tier, no dangling else; `if` is contextual (constructor only before `(`), so it remains a legal variable name. Two boundaries to know: the durable adapter's read footprint is the conservative union of the condition and BOTH branches (branch evaluation is lazy; loading is not), and the condition contributes its whole reference set - present, absent, or under `not` - to the gate-vs-invariant dependency walk, because a retractable pointer read only as a condition still decides what permanent history must satisfy. A kernel node, not sugar: an `or` of tests can only CHECK an already-bound value, never produce one. |
| `not`, `and`, `or`, `xor`, `implies` (keywords) | `Prop::Not`, `Prop::And`, `Prop::Or`, `Prop::Xor`, `Prop::Implies` | Boolean composition reads as keywords in business rules, not symbols. `and` flattens into `Prop::And(Vec<Prop>)` and `or` into `Prop::Or(Vec<Prop>)`; `implies` is right-associative. `xor` is exactly-one: it adds no expressiveness (it is `(a or b) and not (a and b)`, evaluated by lowering to exactly that), but reads far better than that hand-written form where the operands are long claim patterns. Binary, not flattened (n-ary xor is ambiguous); it sits between `and` and `or` in precedence. Neither side may bind a name. Inside a `sum` it is one match for each match of the side that holds, as an `or` is: `sum(1 | Paid(_) xor Shipped(_))` is 3 with three paid claims and none shipped, and 1 with each side under `exists`. |
| `forall x in coll: body`, `forall x in periods(from, until, step): body`, `exists x: body` | `Prop::Forall`, `Prop::Exists` | The source of a `forall` is a claim pattern, a collection variable, or a grid built by `periods`. Bounded quantification is mathematical convention. The `in` clause on `forall` makes unbounded quantification syntactically impossible. `exists` carries no source clause because the IR's `Prop::Exists` doesn't model one - the bound variable is whatever the body matches. It names one variable; the claim patterns in its body bind every other free variable, so `exists r: Report(r, t, o) and ...` binds `t` and `o` too, and a comma-separated list is not a form. A quantifier takes a name of its own: `check` refuses one that already has a value, such as a parameter's, since it would be matched instead of ranging, and `forall person in others` would pass whenever `others` does not hold that one person. To ask whether a value is in a collection, write `person in others`. |
| `sum(target | body)` | `ValueExpr::Sum` | Set-builder notation. The target is any value expression consuming the body's bindings, evaluated exactly once per witness: a variable (`sum(amount | body)`), a decimal literal counting matches (`sum(1 | body)` - the chess material census forced this), or a computed quantity (`sum(probability * loss | body)` - the expected-loss recompute forced the generalisation). The target binds nothing and never changes which witnesses exist; an error evaluating it for one witness fails the whole sum. A bare `actor` target is refused by name, and a wildcard anywhere a value must be produced - the whole target, an arithmetic operand, a conditional branch - is refused at authoring time (`WildcardAsValue`). Type-driven: a sum of decimals is a decimal, a sum of durations is a duration (counted laytime forced this), a sum of same-unit quantities is a quantity of that unit (the cargo book forced this); mixing kinds - or units - is an error. The empty sum is the typed zero of the target's declared kinds (`0 t` over a `Decimal[t]` position, `duration(PT0S)` over a duration, decimal zero otherwise), resolved statically: the checker infers the target's kind as it walks (a variable from the position that binds it, a literal from its own kind, a `value` lookup from the declared kind of the extracted position, a conditional from its branches, arithmetic through the rule matrix, a builtin or an outer-bound variable from what the checker knows of them), and the `lower_sum_seeds` pass stamps that typed zero on the node. The pass infers nothing itself. A seed the checker would not give is refused at authoring time (`SumSeedNotFaithful`, naming both), so a hand-built programme cannot change what an empty sum returns without changing its hash. **A sum counts a witness once per holding branch of an `or` in its body**: a disjunction's matches are concatenated, never collapsed, so `sum(q | Amount(x, q) and (q > 0 or q < 10))` counts an amount of 5 twice. Branches that cannot hold together, one variable against distinct literals (the `in (a, b)` form), count each witness once; a sum over branches that can overlap is counting branches, which is seldom what the author meant. |
| `count(body)`, `avg(target | body)` | `sum(1 | body)`; `sum(target | body) / sum(1 | body)` | Spellings, rewritten before the IR exists, so either way of writing a rule has one hash. An average states its condition once, where the quotient states it twice and the two can drift apart. Nothing is rounded, and an average over nothing is the division by zero it was. Contextual, like `digest`: `count` and `avg` are these forms only before an open bracket in a value, and a `define` of either name is refused. The formatter prints the short form where it reparses to the same IR: a sum of exactly `1`, and a quotient whose two bodies are the same, name for name. Text for the record, such as a rejection's reason, keeps the long form. |
| `max(target \| body)` / `min(target \| body)` | `ValueExpr::Extremum` | The largest or smallest target over the bindings the body admits. The target is any value expression, evaluated once per witness as a `sum`'s is, so `max(a + b * k \| Line(run, _, a, b))` is the worst line's own figure; a target that raises on a matched binding raises, and a binding the body excludes is never evaluated. It is the selection a governing-claim rule needs on the commit path ("the version in force on this date" is the greatest `effective_from` not after it). Shaped like `sum` without a seed, because that is the whole difference: an empty sum has a typed zero to give, an empty extremum has no answer at all and raises `EmptyExtremum` rather than inventing one - guard it with a `require` when "none in force" should be a lawful rejection instead of an error. Ordered kinds only - decimals, dates, timestamps, durations and same-unit quantities. Subjects are opaque identifiers, booleans are not a scale, and a collection is not a point on one, so none has a largest member; the check asks `is_ordered`, an exhaustive match ([Value kinds](#value-kinds)), so a kind added later is decided before it compiles. Distinct from the binary `min(a, b)` / `max(a, b)` that caps one value against another; the `\|` tells them apart. **Why both this and the negated-exists idiom exist:** an invariant asking "is this the version in force?" only needs a truth, and `not (exists later: ...)` gives one; a transformation needs the value to look the claim up by, and `require` does not export bindings while `bind` needs a determined key. The aggregate turns that truth test into a key. |
| `value Pred(args)` (with optional `default expr`) | `ValueExpr::ValueOf` | Claim-pattern form, two spellings for one IR. Positional: the FIRST `_` in `args` is the extraction and every later `_` is an ordinary match-anything filter. Named: exactly one field written `field: _` is the extraction hole and `..` elides the unconstrained coordinates - `value EligibleCollateral(asset: asset, collateral_value: _, ..)` reads the figure without stating the facility, a shape no positional spelling reaches (the first `_` would land on the elided coordinate, not the figure). That is why the kernel's `ValueOf { predicate, args, extract, default }` carries the extraction index explicitly: `args[extract]` must be a wildcard (refused at validation and again at evaluation otherwise), the positional parser computes it as the first wildcard, and the formatter renders positionally EXCEPT when the hole is not the first wildcard, where the named spelling is the only one that reparses to the same IR - forced in every rendering mode, including the canonical-hash rendering. Zero or several `field: _` entries refuse by name. A `value(target \| body)` shape would imply a general query and be more expressive than the IR, so neither spelling grows one. |
| `derived Name(keys):` with an indented `over domain` clause and any number of `value name = expr` clauses | `DerivedClaim { predicate, keys, values, domain }` | A governed read-side view, recomputed from admitted claims on demand - never stored, never admitted, so it cannot drift from the claims it reads. The head lists the KEY fields; enumeration yields one row per distinct key-tuple the `over` domain binds, and each `value` clause computes one output field against that row's bindings. The row is positional: keys, then values, in declaration order. Each `value` clause names the column its place fills, and a clause written out of the predicate's order is refused, so a swapped pair cannot fill each other's columns while every check passes (#871). The head is also the projection: it may keep FEWER variables than the domain binds, and enumeration collapses to one row per distinct projected key tuple - a view is keyed by what identifies it, not by every coordinate it joins through. A derived with no `value` clause is the relation itself: its rows are the head keys the domain binds, the claims that meet a condition, so a host need not compute a value only to filter on it in its own SQL (#787, #313). The rules this shape enforces: every non-computed field the row carries must be a key the domain binds; and value expressions see the head-key bindings ONLY - never one another (no `let`-style chaining between clauses), and never a domain variable the head dropped, because values run after witnesses collapse, where a non-key variable has no single value. A domain-bound non-key variable in a value expression is refused at authoring with both remedies named: add it to the head if the value depends on it, or - when it appears only to position a lookup - drop it and name the extracted field, eliding the unused coordinates with `..`. |
| `x in xs` (membership) | `Prop::In(Term, ValueExpr)` | The right side is a collection variable or a `periods(...)` grid; validation refuses any other value there, since every walker takes the source as something that reads nothing but its own terms. Infix at comparator precedence. Distinct from the structural `in` in `forall x in xs: body`; disambiguated positionally (the structural `in` comes immediately after the binder in `forall`). |
| `x in (a, b, c)` (a list written out) | `Prop::Or([Eq(x, a), Eq(x, b), Eq(x, c)])` | Rewritten before the IR exists, so a rule says `status in (#open, #held)` and keeps the identity of the chain it replaces. The comma makes the list: `x in (xs)` is membership in a collection, and a list needs two values. |
| `@2026-05-22` | `Value::Date("2026-05-22")` | `@` sigil avoids the lexer ambiguity between bare ISO-8601 dates and arithmetic (e.g. `2026 - 05 - 22`). |
| `@2026-10-24T14:00:00Z` | `Value::Timestamp("2026-10-24T14:00:00Z")` | The same `@` sigil extended to a full RFC 3339 instant; the `T` time part distinguishes the token. Zone-less UTC by design: civil-time interpretation (port-local days, DST boundaries) is domain knowledge admitted as claims, never a hidden runtime tzdb assumption. Offsets are accepted and normalised to the instant they name. |
| `duration(PT6H)` | `Value::Duration("PT6H")` | An explicit constructor, deliberately boring: no bare-literal DSL, no quotes (the payload is identifier-shaped - ISO durations always start with `P` - and the surface has no string literals). Exact time units only; calendar units (months, years) are rejected by the type itself. `duration` is contextual (constructor only when followed by `(`), so it remains a legal variable name. |
| `span(P3M)` | `Value::CalendarSpan("P3M")` | The calendar-side twin of `duration(...)`: whole months and whole days, the units whose length depends on the date they land on. The grammar is Morpholog's own, not jiff's - uppercase `P[nY][nM][nD]` or a standalone `PnW`, unsigned whole numbers, at least one component, no time part even zero-valued (`span(PT6H)` is refused with `duration(...)` named as the fix); years normalise to twelve months and weeks to seven days at parse time, and days never normalise into months (`P1M` and `P30D` are different shifts). A span is EXPRESSION-ONLY: it shifts a `Date` inside arithmetic (`ends_on + span(P45D)`; months walk first, the day clamping to the destination month's last day, then days step - so `@2026-11-30 + span(P3M)` is `@2027-02-28`, the walk is neither reversible nor associative around clamped month ends, and repeated `span(P3M)` hops are NOT one `span(P6M)` shift), while date subtraction (`days_late = as_of - deadline`) counts the signed actual days between two dates as an integer-valued decimal - the ACT numerator, so ACT/360-style fractions are plain division. Everything else refuses, at check time and again at every runtime boundary: no span in a claim, intent, collection, or transition argument - even through an `Any`-kinded slot - no declaration carries the kind, no derived value resolves to one, a transformation parameter inferred as a span is refused (no lawful argument could ever fill it), no ordered comparison, sum, or extremum accepts one, spans do not combine with each other, and `Timestamp +/- span` stays a type error (a calendar shift of an instant needs a time zone the kernel refuses to guess). Equality alone is lawful, over the normalised value: `span(P1Y) = span(P12M)` holds, `span(P1M) = span(P30D)` does not. `span` is contextual, like `duration`. |
| `period_index(<anchor>, <span>, <at>)` | `ValueExpr::Call { builtin: Builtin::PeriodIndex, args }` | The integer-valued decimal coordinate of `at` in the anniversary partition defined by `anchor` and a positive calendar span. Boundary n is computed ONCE from the original anchor by shifting it by n-times-months then n-times-days (the standard clamped walk) - boundaries are never produced by repeated hops, whose drift the calendar's non-associativity would compound (a 31 January anchor under monthly spans keeps its 31-March boundary; a leap-day anchor clamps each anniversary from the anchor and RETURNS to 29 February in leap years). Representable boundaries form half-open periods `[B(n), B(n+1))`; a boundary shifted below or above the representable calendar acts as an infinity, so the outermost periods are CLIPPED to the calendar and the extractor is total - exact anniversaries enter the new period, dates before the anchor take negative indexes. Kinds `(Date, CalendarSpan, Date) -> Decimal`; a zero span is refused by name at validation when literal and at evaluation otherwise (the round-quantum two-tier pattern). The operator adds no dependencies beyond its three value children's own (no selection semantics - contrast `if`), and a fully-literal use is lawful in a `const`. It subsumes the comparator spelling (same-period is index equality), annual indexing (`span(P1Y)`), and same-calendar-month membership (a first-of-month anchor under `span(P1M)`); the index is a plain decimal, so a record may carry its period coordinate, kept honest by a recompute invariant. |
| `period_start_of(<anchor>, <span>, <index>)` | `ValueExpr::Call { builtin: Builtin::PeriodStartOf, args }` | The boundary date back from the coordinate: period `index`'s first day, boundary n computed exactly as `period_index` defines it (span components multiplied by n ONCE, one clamped walk from the anchor), so the two forms are inverse spellings of one boundary - `period_index(a, s, period_start_of(a, s, n)) = n` wherever the boundary is representable, and a date is an anniversary exactly when the round trip returns it, under the same proviso: in the clipped lowermost period, whose own starting boundary is unrepresentable, the composed test refuses rather than answering. Deliberately NOT span arithmetic: spans still do not combine and `anchor + n * span` stays inexpressible - only the boundary computation `period_index` already owns is exposed. Kinds `(Date, CalendarSpan, Decimal) -> Date`. The refusal story differs from `period_index`'s clipping ON PURPOSE: a DATE outside every representable boundary still belongs to an outermost period, but an INDEX whose boundary leaves the calendar has no honest date to return, so it raises the same out-of-range refusal a calendar-escaping `date + span` earns. A zero span is refused two-tier as in `period_index`; a fractional index likewise (literal at validation by name, computed at evaluation) - period coordinates are integers, there is no period between periods. Negative indexes name the periods before the anchor. No selection semantics, and a fully-literal use is lawful in a `const`. Forced by the schedule-to-coordinate split: a rate sheet keyed by the day its year begins and a record carrying the year's number are two spellings of one period only if a rule can compute the date back. |
| `periods(<from>, <until>, <step>)` | `ValueExpr::Call { builtin: Builtin::Periods, args }` | The start of every `step`-wide period that meets the half-open window `[from, until)`, as a collection of timestamps, for the rules that must hold in every period of an interval: a position cap per delivery hour, an SLA per hour, usage billed per period. Periods are anchored at the Unix epoch, so period n is `[epoch + n*step, epoch + (n+1)*step)` and two windows agree on where a period begins without saying so; the first element is the start of the period holding `from`, and an aligned window yields one start per step. A window off the grid meets one period more than its length holds, which is how a rule tests alignment: `(until - from) / step = sum(1 | p in grid)`. An empty window is the empty collection; a non-positive step is refused by name, at validation when literal and at evaluation otherwise; a start off the timeline is refused, never clamped. Kinds `(Timestamp, Timestamp, Duration) -> Collection` of timestamps, and the checker types a binder over the grid as a timestamp before its first use. Exact nanosecond arithmetic on UTC: no zone, no calendar, so replay is untouched and a 23-hour local day whose bounds are claims gives 92 quarter-hours. **The window must be bounded first.** Bounded quantification is doctrine, and this is the one collection the kernel manufactures from two instants a proposer controls, so a `periods` call is lawful only with a literal step and after `require until - from no_longer_than duration(...)` (or strictly shorter, or the same comparison the other way round) on the same two names, with a literal bound, earlier in the same transformation body; validation refuses it otherwise (`PeriodsUnbounded`), and the bound is matched through the checker's cells so a `let` alias still counts. The grid's size is then a property of the programme, at most the bound over the step plus one, never of the proposal; no kernel constant caps it. Where the bound still allows a very large grid the lint tier hints (`LargeGrid`, above ten thousand periods), since each rule over the grid runs once per period. `check -v` lists each grid whose points reach a sum, a `min` or a `max`, such as `up to 745 points x 1 sum over Trade`. The points are a bound, the largest the window bounds naming the grid allow, or unknown where a `let` aliases the window or two `let`s bind the grid's name; grids ranged over together multiply. The sums are a count of distinct expressions, identical copies once, since one evaluation computes them once. How many times they are computed is not bounded: fewer where one reads nothing the point binds, more where a point ranges over claims. A grid stands in a transformation body, by `let` for `forall` and `sum` and directly as a `for` source, and in a rule, a derived claim or a definition as the source of a `forall`, where the bound is a conjunct before it in the same conjunction, of the `require`'s shape: `ends_at - starts_at no_longer_than duration(PT25H) and (forall h in periods(starts_at, ends_at, duration(PT1H)): ...)`. In a rule the bound belongs in the consequent, so a window beyond it is refused rather than skipped; a bound in the antecedent does not authorise a grid in the consequent, since a window beyond it would make the rule vacuous. Bounded is not non-empty: a window whose end is at or before its start is an empty grid, which a `forall` over it passes; a rule that needs a positive window says so, `starts_at strictly_before ends_at` before the grid, or leans on a rule over the claim that declares the window, as example 23's civil-day rule does. A rule over a grid is bounded to its case: the binder is the scope's own name and the grid reads nothing but the case's fields, so a change to one case checks that case; a binder that takes a case variable's name widens the rule to a whole check. A grid rule runs interpreted on the compiled route. |
| `digest(a, b, ...)` | `ValueExpr::Call { builtin: Builtin::Digest, args }` | sha256 over its arguments in order, as the Subject `sha256:<hex>`, for a reveal held to a commitment made before it: a sealed bid, a blind review, a forecast that must not change once the outcome is known. `Bid(lot, bidder, amount, salt) and Sealed(lot, bidder, commitment) implies digest(#sealed_bid_v1, lot, bidder, amount, salt) = commitment` says the record holds no bid that does not hash to its envelope, whoever admits it. **The bytes are the contract.** The preimage is the array of each argument's stored value key (`morpholog.value_key_v1`: the kind tag, then the value with a decimal's scale trimmed), printed as PostgreSQL prints a `jsonb`: `[["subject", "r1"], ["decimal", "30"], ["bool", true]]`, hashed as UTF-8. So two spellings of one stored value digest alike (`30.0` and `30`; one instant at two offsets), two values of one text and different kinds do not (a decimal `1`, a subject `1`, a bool), and order counts. The kernel's golden pins the bytes case by case, the generated Python client's `digest()` is held to the same golden, and the adapter's differential holds the kernel's port to the schema's function; a new encoding is a new builtin name, never a change to this one, since a commitment computed outside the kernel must stay revealable. Takes at least one argument of any kind a claim can carry, or a list of them: a list is its key `["collection", [...]]`, its items in order, so rows given whole are hashed as sent. A calendar span is refused at any depth, by name when it is an argument (`DigestArgumentKind`). Reads no state, so a literal digest is lawful in a `const`. The salt is an argument like any other and comes from the committer: a commitment over a low-entropy value (a price to the penny, a yes with a confidence) is recovered by trying every candidate, and the kernel makes no randomness. A literal first argument names the protocol, so a later programme that changes what goes into the commitment, or its order, names a new one; the name alone keeps nothing revealable, so the old rule stands beside the new for as long as an old commitment is outstanding. That change is a protocol migration, rehearsed like any model change. The wire refuses a decimal the kernel cannot hold as written, past 28 fractional digits or an unscaled coefficient of 2^96, on every route, and the generated client's codec refuses the same before sending, so no commitment is made over a value the record could not hold as written. The result is a subject, so it is compared by `=` and `!=` and never ordered. A rule over a digest runs interpreted on the compiled route. |
| `digest_set(list)` | `ValueExpr::Call { builtin: Builtin::DigestSet, args }` | sha256 over the distinct items of one list, whatever their order, as the Subject `sha256:<hex>`: an identity for content that is a set, such as a delivery's windows. `delivery = digest(#delivery_v1, org, market, digest_set(windows))` says a delivery is named by its windows, sent in any order, a repeat counted once. The preimage is `["set", [...]]`, each item's value key once, ordered by the UTF-8 bytes of its `jsonb` text; the tag keeps a set apart from any list committed in order. Only the outer list is a set: a row and a nested list keep their order. Its result is an ordinary subject, so it is an argument of `digest` like any other. The same golden, client and differential hold its bytes. The digest names the content; it does not say the content is lawful, so rules such as at least one window and no overlaps stay the programme's own. |
| `qty: Decimal[t]` (declaration) | `PredicateArgKind::Quantity(Unit)` | The unit annotation rides the kind keyword: a `Decimal[U]` is an exact decimal under a contractual label, so the declaration syntax says exactly that. Units are opaque, case-sensitive symbols - no registry, no aliases, no compound symbols (`USD/day` is a field name and a formula, never a unit). Only `Decimal` takes the brackets; a unit on any other kind is a parse error. |
| `25000 USD`, `0 t` | `Value::Quantity { amount, unit }` | Amount-then-unit juxtaposition, the way a charterparty or an invoice writes it. The syntax claim: a numeric literal followed by an identifier in term position is a quantity literal. No signed amounts: the surface has no signed literals, and `-100 USD` in value position is the subtraction `0 - 100 USD`, which the unit algebra has no rule for. |
| `#NAME` | `Value::Subject("NAME")` | `#` sigil makes subject literals visibly distinct from variables and reflects that subjects are opaque symbolic identifiers, not strings. |
| `true`, `false` | `Value::Bool` | Reserved, so neither can name a variable. A Bool compares for equality only, and a bare one is not a proposition: a gate says `allow = true`, which keeps every condition a comparison or a claim. |

## Execution semantics

```
1. Begin database transaction.
2. Snapshot the current set of claims. All reads in the transformation
   body see this snapshot only. No read-your-writes.
3. Execute T(args) against the snapshot, staging:
     (an argument of another kind than its parameter declares is refused
     here, before any statement runs)
     - asserted claims
     - retracted claims
     - emitted intents
4. Read the candidate state as Snapshot - Retracted + Asserted.
5. Revalidate each active invariant over the cases the change could
   affect (see "Admission: case-local revalidation").
6. If any revalidation fails: rollback. Nothing commits. No business audit record.
   No intents. After the rollback, the refusal is recorded in the
   operational rejection log (see below).
7. If all pass: commit claims + audit record + outbox rows in one
   database transaction.
```

External side effects fire only after commit, delivered by workers reading the outbox.

**The rejection log is operational evidence, not part of the governed
claim state.** A refusal's transaction rolls back, so its record cannot
live inside the transaction that refused: the PG adapter writes one row
to `morpholog.rejections` in a separate autocommit insert AFTER the
rollback. That ordering fixes the record's epistemics - at-most-once (a
crash between rollback and insert loses it), never tamper-grade, never
consulted by any gate or invariant. The audit log remains the only
legitimacy-grade record. Each row carries who proposed what and which
rule refused (kind `invariant`/`require`/`bind`/`emit` plus the rule name or
rendered gate expression, taken from the structured rejection reason,
never parsed back out of the display string), with the refusal's witness
and the comparison it blamed, as the envelope carries them; the row's
shape is in the embedder guide. Recording is default-on
with no flag; a failed insert surfaces as an operational error, not a
rejected envelope. In-memory `propose()` records nothing (the pure
kernel does no I/O), and `morpholog explain` records nothing - a
dry-run diagnosis is not a refused proposal. A refused compensation
proposal records like any other, under the system actor. Consumers:
`inspect rejections` lists the rows; `inspect coverage` counts them
into the `constrained` verdict.

**A stored decimal carries a scale, and the scale is representation, not
value.** `round(x, 0.01)` fixes the VALUE to the penny; it does not
promise the figure is written with two decimal places. A runtime-computed
total may store as `378.3` where a supplied one stores as `378.30`, and
both satisfy the same recompute invariant because they are the same
number. Two consequences worth knowing: comparisons and arithmetic are
unaffected (they are numeric, not textual), but the audit leaf is derived
from bytes, so two numerically equal figures with different scales are
different leaves. Format money at the presentation edge rather than
echoing the wire string.

**A refusal names the offending values.** "invariant `x` violated" tells a
reader which rule stopped them and nothing about why, so a refusal, an
invariant's or a gate's, also carries a *witness*: the variables and values
that were live where the rule failed, sorted by variable so one failure
always reads the same way; and, where the part it blames is a comparison,
`compared`: the operator and the two values that failed it, so a reader
prints the figures and never reproduces the rule's arithmetic. Where it
blames an `or` whose branches are each a comparison, no one branch is to
blame, so `compared` is absent and `compared_branches` holds every
branch's figures in branch order: `before <= cap or after < before`
refused at a cap of 10 names `20 <= 10` and `30 < 20`. An `or` with a
branch that is not a comparison names none. It is diagnosed only after the refusal is decided - the
accepting path never pays for it - and it is structured rather than
rendered into the reason, because the reason string is a pinned wire
format and an embedder should read a value, not parse prose. The `Display`
string is unchanged by its presence.

A witness names exactly what the rule binds. `ChargeLine(_, _, rate,
volume, net, _, _)` wildcards the line id, so its refusal reports the
figures but cannot say which row carried them; bind the subject and the
refusal can name it. The variables a rule binds but never uses are not
noise; they are what its refusals can say.

A gate inside `for x in list` names the item it was at, with its place in
the list as `index`, counted from 0. Over declared rows, each name the loop
gives the row carries that index. Where an inner loop takes the outer
loop's name, the inner item is the one named. Where the act gives the name
a new value before the gate, the witness has the value the gate failed on.
Where a named condition has a parameter of the same name and it holds
another value, both are there, and only the row's has an `index`. The list itself is left out:
it is in the refused proposal's arguments, or in the claim the act read it
from, which the refusal's own record does not repeat. A rule judges the result of the
whole act and not an item, so its refusal carries no index.

When several subjects violate the same rule, the witness reports one
violation, not every one - sorting the bindings fixes how one assignment
reads, not which assignment is chosen. Checked whole, it is the first in
state order. Checked over the touched cases, as admission checks, it is
the first failing match of the earliest touched case, in state order
within that case; the cases are ordered as the plan lists them, from the
effective delta's claims (admitted then retracted, each in statement
order) meeting the rule's claim patterns in body order (a condition's own
patterns stand where its call does), each case once,
and a match that several overlapping partial cases share belongs to the
earliest. Both evaluators follow that order: the compiled route ranks a
row by the first case it matches before it orders by key, so the SQL
diagnosis names the row the kernel would. The order is part of the
semantics, not of the plan: a change to how the plan lists cases that
moved a witness would move the version. The PostgreSQL path loads claims
in primary-key order, so the same database explains a refusal the same
way twice; a hand-built `State` gets whatever order it was built in. The key order rather than the causal one
because any total order gives determinism and this one the index already
provides - ordering by admission time would force a sort every accepted
proposal paid so that refusals reproduce. Naming every violator, and
attributing an aggregate discrepancy (a sealed total disagreeing with its
lines cannot blame one line from its bindings alone), are separate
problems.

A witness is empty when the failure has no binding assignment to report,
which depends on what was bound where the drill-down stopped rather than
on which operator failed. A comparison failing under a quantifier or an
implication witnesses the variables its antecedent bound - that is the
metered-billing case above. The same comparison as an entire invariant
body witnesses nothing, because nothing was ever bound, though it still
carries its `compared`; a prohibition like `not Flag(acct_1)` is the same.
In that case the field is absent rather than empty. A gate's witness is
the bindings in scope at the part of the gate the walk blames, the actor
never among them.

**A derived claim is a read model, and no rule may name one.** Derived
claims are computed from admitted claims when they are read; the
kernel evaluates rules against admitted claims, and nothing admits a
derived. So `bind`, `require`, `for`, an invariant body, and another
derived's domain are all refused at check time when they name one - and
so are `admit` and `retract`, which would give a single name two sources,
the view the runtime computes and the rows a transformation wrote - the
alternative is a design that passes `check --strict` and fails only
against a live database.

The refusal is a modelling rule, not a claim that the reference could
never match. State outlives a source file, so rows admitted under that
name by an older shape of the programme may well exist - and that is the
problem rather than the exception: the name would have two sources, the
view the runtime computes and the rows left behind. Read the claims the
view is computed from, or make the figure a claim of its own.

A derived output cannot carry a claim discipline either. Disciplines
promise how governed state behaves - what may be retracted, which claims
agree, which pointer is current - and a read model, computed afresh on
every read, honours none of them. The refusal lands on the declaration, where
the clause was written: `unique by` lowers to a generated invariant, so
refusing it there would name a rule nobody typed, and `append only`
lowers to nothing at all and would pass unnoticed.

## Statements: the require / bind_one / let / for quartet, and `if`

Four statement classes serve different binding purposes; conflating them is the most common modelling mistake when authoring a transformation. The conditional statement is a fifth, built from the first: a gate that chooses a branch instead of refusing. A `for` over a claim pattern is the fourth's second form, built from the second: a lookup that runs its body once per match instead of insisting on one.

- **`require Prop`** is a **yes/no gate**. It evaluates the `Prop` against the pre-state snapshot; if it admits any match the statement succeeds, otherwise the proposal is rejected. The matches' bindings are **not** propagated back into the active scope: a `require Claim(x, y)` that uses fresh variable names `x` and `y` does not bind them for later statements. The require's only job is admission control.

  So a name matched by a `require` and used again later is matched afresh, and the second match need not agree with the first. `check` prints a hint naming both statements: use `bind` if they must agree, or rename one if they are independent. A variable local to a `sum`, `max` or `min` body does not count.

  And a name a gate uses that stands nowhere else in the transformation matches anything, as `_` does. `require Expense(expense: expnse, ..)` asks for any expense at all. `check` prints a hint for it, here and in a `bind`, an `if`, a `let` and a `for`: correct the spelling, or write `_` if anything will do.

- **`bind_one Prop`** is a **deterministic unique lookup**. It evaluates the `Prop` against the pre-state, current bindings, and transition actor; the surviving binding set is treated as the next binding context.
  - Zero matches: the transformation is rejected (lawful business outcome: the expected governed record is not present).
  - One match: the returned binding set **replaces** the current binding context. Statements after a successful `bind_one` see the newly-bound variables.
  - Multiple matches: kernel error (`EvalError::TypeMismatch`). Multi-match means the programme thought something was unique but the admitted state did not make it unique - typically a missing structural-uniqueness invariant.
  
  `bind_one` is not iteration and does not branch. Use `for` for iteration. Use `require` for gates that should not export bindings. Use `let` for value-producing expressions.

- **`let name = ValueExpr`** is the **value-producing binding** primitive. It evaluates the `ValueExpr` to a single value and binds `name` in the active scope for every subsequent statement. Use `let` for `Sum`, `Arith` (arithmetic), `ValueOf` inside value position, and any other expression that computes rather than looks up.

- **`if prop: then else: otherwise`** is the **conditional statement**. The condition is a yes/no test with `require`'s rule: any match holds, and nothing it matched is exported. The branch chosen runs in order; the other does not run at all, so only the branch taken draws subjects, admits, retracts or emits. Both branches read the state as the act began. A name a branch binds (`let`, `bind`, `new Subject()`) is scoped to the branch, as a `for` body's are: the outer bindings come back after it, and `check` refuses a later read of such a name as unbound. The `else` block is optional. It is the statement twin of `if(...)` the value: a gate that chooses instead of refusing.

- **`for binding in collection: body`** is **controlled iteration**. Variables bound inside the body are **scoped to the iteration**: they do not leak across iterations and do not survive the loop. Without this scoping, a residual `bind_one` binding from iteration N would constrain the lookup in iteration N+1; with it, each iteration sees only the outer bindings plus the iteration variable. The collection's order is kept in the arguments, the log and the statements the act makes. It decides which of several items at fault is reported. It does not decide whether the act is admitted or which claims it leaves, beyond which fresh subject goes to which item, because every iteration reads the state as the act began: an item cannot see what an earlier item of its own act did. So one act over many rows is not many acts. Two rows that give one key two values are refused where two acts would make two revisions. Two rows that give it the same value are not refused, because equal claims are one claim: if two rows each take 4 from an item of 15, both leave 11, and one of the two changes is lost. Where rows may share a key and each works from what the record holds, send one act a row through `transact`; every act there sees the ones before it.

- **`for Predicate(args): body`** is **iteration over the record**: the body runs once per pre-state claim the pattern matches. The pattern is a `bind`'s: a bound variable is a key, an unbound one binds per claim, a wildcard matches anything. Two claims differing only in a wildcarded field are two passes. The passes run in the canonical order of the claims' arguments, under the kernel's one order on values, so a subject drawn in the second pass goes to the same claim on every platform and under every load order. Bindings are scoped per pass. Every pass reads the state as the act began. No match is no pass, not a refusal. A gate inside holds for every match; `inspect controls` does not list it. The read is keyed by the pattern's known positions, and what the pattern binds keys the body's reads, as a `bind` does.

  To copy a prior record's claims, in one act, the pattern form ranges over them and nothing is passed in:

  ```
  transformation correct(id, prior):
      admit Corrects(id, prior)
      for Mark(prior, m):
          admit Mark(id, m)
  ```

  A prior with no marks commits with nothing copied. The collection form stays for the case where the caller states the set and the record checks it: `for m in marks` after a gate that `marks` is exactly the prior's, so a short or padded list is refused.

The idiomatic pattern for "this claim exists and I need values from it" - lifted from `examples/05_insurance_claim_settlement/insurance_claim_settlement.morph`:

```
bind_one ClaimReported(claim_id, policy_id, _)              -- existence + extraction in one step
bind_one Policy(policy_id, aggregate_limit)                 -- bound policy_id narrows; binds aggregate_limit
... statements that reference policy_id and aggregate_limit ...
```

A pattern's first lookup in state is narrowed by one of its known positions: a literal, or a variable bound before it (a parameter, a `let`, an earlier `bind` or conjunct). The kernel takes the known position that selects the fewest claims and filters the rest; positions do not combine. A test written after the pattern filters the rows that lookup found; it does not narrow the lookup. So on a book of one contract, `Resting(r, c, rt, rside, p, s, q) and rside != side` reads both sides. With the side the walk takes from in the pattern, it reads one: a parameter the transformation computes (`let other = if(side = #buy, #sell, #buy)`), or a literal in each branch of a disjunction. Either says the same as `rside != side` only when every side is `#buy` or `#sell`: the incoming side, which a gate can require (`side in (#buy, #sell)`), and every resting side, which an invariant can state. A programme that relies on the rewrite states both. Re-deciding a one-contract order book's 4,600-act history in memory took 26.5 s with the test after the pattern, 21.2 s with the side as a parameter, and 18.5 s with a literal in each branch. The decisions were the same in all three. With many contracts of similar size the contract selects fewer claims than the side, and the side narrows nothing, however it is written. In a definition's body, `x in (#a, #b)` does not bind `x`, so it cannot supply the value there.

The structural guarantee that each `bind_one` is single-valued comes from a programme-level invariant: the one a `unique by` or `current pointer by` declaration generates, named `{predicate}_unique_by_{fields}` (`verified_revenue::current_verification_unique_by_asset_period` and `insurance_claim_settlement::policy_unique_by_policy_id` are two). Without that invariant, a duplicate admission would surface as `bind_one matched 2 candidates` (kernel error) rather than a lawful rejection.

The `require + let + value_of` chain remains expressible (`ValueExpr::ValueOf` is not deleted), and is the right tool when a value-producing position needs a lookup that does not fit a statement-level binding extension - inside arithmetic, inside `Sum`, or inside a derived-claim value expression.

Inside a `require` body, multiple sub-expressions composed with `And` *do* propagate bindings forward within that single require: the matcher's binding extensions are threaded through the conjuncts. So a require like

```
require And(
    Claim(P, x, limit),                             -- binds limit
    Le(amount, limit)                               -- consumes limit
)
```

is admissible: `limit` is bound by the `Claim` match and consumed by the `Le` comparison within the same require evaluation. What does *not* work is sequencing two separate `require` statements and expecting the second to see bindings from the first.

`Term::Actor` is reachable from inside any transformation-body statement that evaluates a `Term` (`require`, `let`, `assert`, `retract`, `emit`, `for`). It is **not** reachable from inside an invariant body or a derived claim's domain - both raise `EvalError::UnboundActor` at evaluation, because invariants evaluate against admitted state without a proposing transition in scope. This is the require-vs-invariant distinction made enforceable: authority checks belong in `require`, not in invariants.

`Term::DecidedAt` is reachable exactly where `Term::Actor` is, and nowhere else: an invariant, a derived claim or a definition that read it would change its truth with no change of state. Time enters the state only through a body that admits it (`admit Lapsed(f, decided_at)`); invariants then read the claim. Its value is the deciding transaction's start, `transaction_timestamp()`, which the audit row records as `committed_at`. That is the logical time of the decision, not the moment the kernel evaluates and not the moment the commit becomes durable. Nor is it the moment the SERIALIZABLE snapshot is taken: the timestamp is fixed at `BEGIN`, the snapshot at the first statement after it, so a transaction that waits between the two is decided as of its start against a later state. Every act of one transaction is decided at one instant. A retry is a new transaction and a new decision, at a later instant, so a gate can pass on one attempt and refuse on the next. Replay gives each row its recorded `committed_at`, so a rehearsal next year decides as the row was decided. `explain` against a database binds the start of its own read transaction, the one its state is read in, and names that instant in its answer; a later proposal starts its own transaction and may decide differently. A tool that runs a body with no instant to give it (an offline what-if) raises `EvalError::UnboundDecisionTime` there, as with an unbound actor. No caller can supply the value: `Proposal` has no field for it, and the adapter stamps the transaction's own.

Decision times are not in log order. Two concurrent transactions can commit in the opposite order to their starts, so a later row in the log can carry an earlier `decided_at`. And a time gate is not a seal: `require decided_at strictly_before closes` passes for a bid whose transaction began a moment before the close, however late it commits. A rule that must hold across that race admits the close as a claim and gates the bid on its absence; SERIALIZABLE then orders the two. That order is logical, not wall-clock: the outcome equals some serial order in which the bid comes before the close, but a bid that read the state before the close can still become durable after the close's commit. A close claim guarantees that no bid is ordered after the close, not that none physically commits after the close instant.

**The actor is asserted, not authenticated.** A `Transition` carries the actor as an `EvalValue::Subject`, and the runtime gates that asserted actor against whatever authority claims a `require` consults. It does **not** verify that the caller *is* that subject - authentication is the deployment's job, performed before `propose` is reached (the boundary that mints a `Transition` is where a session, token, or signature is checked). A `require` is the wrong place to reintroduce that: it has no host functions and no I/O, so cryptographic verification cannot and should not live inside one. Morpholog answers "is this actor permitted to do this, given admitted state?"; it trusts that the actor identity handed to it has already been established.

## Definitions: named conditions and named figures

A `Definition` names a condition or a figure. A condition is a
parameterised `Prop`: `define name(params): body`. It is called from
invariant bodies, `require`/`bind` gates, derived-claim domains, `Sum`
bodies and other definitions. A figure is a parameterised `ValueExpr`:
`define name(params) = (body)`. It is called wherever a value stands:
a `let`, a comparison, a sum target, a derived `value` clause, another
definition's body. Neither is a third first-class construct. A
definition changes no state and has no standing of its own. It gives a
recurring condition or quantity the name the business uses, so a
validity window or an allocated total is written once and read by name.
A condition's call is spelled like a claim reference and resolved once
the whole programme is read, which is why a definition may not share a
predicate's name. A figure's call is spelled like a builtin's, and a
definition may not take a builtin's bare-word name.

**Evaluation is relational substitution with projection.** A call
builds a frame carrying only the parameters: a ground argument (a
literal, `actor`, or a bound variable) pre-binds its parameter; an
unbound variable or wildcard leaves it free, so the body acts as a
generator for that position. The body evaluates under that frame alone
- it cannot see the caller's other bindings, and the caller never sees
the body's internal names. Each body match projects its parameter
values back onto the call's arguments, extending the caller's bindings
exactly as a claim match would. Projection deduplicates: a call yields
each distinct argument-binding witness once, so internal multiplicity
(two different internal witnesses for the same projected arguments) is
not observable and cannot double-count inside a `sum`. A call binds
its argument variables; binding flow at the call site follows the
claim-match rules.

**Parameters divide by what the body does with them.** A parameter the
body binds (it appears in a claim-match position) is generator-capable:
a call may pass an unbound variable there and receive the value. A
parameter the body only *uses* (a window date consumed by a comparator)
must arrive bound at every call; the static check enforces it with the
same unbound-name error the runtime would raise. A parameter the body
never references is refused outright - it could never be given a value
by the body, so it is either dead weight or a guaranteed runtime error.
Parameter names are duplicate-free: each is one binding slot in the
call frame.

**A condition answers with its matches; a figure answers with one
value.** A condition's call asks "does this hold?" and hands values out
only by binding its arguments: the trade lifecycle's
`trade_terms_in_force_on(trade: trade, as_of: d, quantity: qty, ..)`
returns the governing quantity through `qty`, and a `bind` of such a
call exports it to the statements after. A figure's call is evaluated.
The arguments are evaluated where the call stands and bound to the
parameters in a fresh frame; the body is evaluated under that frame
alone. So `allocated(item)` is the same figure in a gate, a rule, a
derived read, both routes and a live view. A figure's parameters are
inputs: every call supplies each one. A figure's kind is its body's,
read once at the declaration; a body whose kind cannot be read, such as
a bare parameter, is refused. A figure called where a condition is
required, or a condition where a figure is, is refused by name. A
`const` may not call a figure, since the body may read the record.
`value Pred(args)` reads claims, never definitions, and a definition is
never an `admit` / `retract` / `emit` target; each is its own error. A
rule over a figure is bounded as the inlined body would be: with term
arguments the plan follows the call into the body, so a sum keyed on
the case variable keeps the rule bound; an expression argument widens
the rule to a whole check, which `check -v` names.

**Bodies are context-free.** `actor` and `pre(...)` inside a definition
body are validation errors, so a definition means the same thing in a
gate as in an invariant. The actor is passed as an ordinary call
argument where a gate needs it (`investigator_delegated_on(actor, ...)`),
resolving against the proposing transition at the call site; a call
*wrapped* in `pre(...)` works, because the context swap applies to the
body's evaluation. Definitions may call definitions; a cycle through
another definition is a validation error, and the nesting-depth guard
charges each call its callee's expanded depth, so a chain of shallow
definitions cannot smuggle an over-deep body past the budget.

**A condition may call itself.** It then means the least set of
argument tuples that satisfies its body over one state: a call matches
that set as any call does, each distinct projection once, in the
canonical value order. `descends_from(part, ancestor)`, defined as a
parent claim or a parent that descends from the ancestor, follows a
tree any number of steps. The shape is held at validation, and each
breach is refused by name:

- only a direct call to itself, and only in a condition, never a
  figure;
- the call is one of the conditions joined by `and` in a branch of the
  body's `or`, once per branch, so a larger set of answers never means
  fewer matches;
- every branch takes every parameter from a claim pattern or from the
  call to itself;
- every argument of the call to itself is a parameter, or a variable a
  claim pattern earlier in the same branch binds.

The last two keep every answer, and every question asked on the way to
it, inside the values admitted claims already hold: nothing in the body
can make a new one. The kernel answers the call it was asked, not the
whole relation. A gate with both arguments bound walks from the one
part towards the other and reads one claim per step; a call with an
argument free costs the size of its answer. A cycle in the claims needs
no rule and no depth limit: the walk meets a question it has already
asked and reads the answers found so far.

A rule that reads such a condition is checked whole on any change to a
claim the condition reads, and is left alone by a change to anything
else (`check` names the call under `cases`). The compiled route does
not render it, so the kernel checks that rule.

An act's load follows one shape through the database: a condition that
walks a single link, `Edge(x, y) or (Edge(x, next) and reaches(next,
y))`, called with `x` known. The load seeks the rows of `Edge` whose
`x` side is that value or a value reached from it, one index seek per
step, so a gate on a tree reads the chain above one part, not the
tree. A condition written to walk down from a known part reads the
whole subtree below it, which can be as large as the tree. Any other shape, and a call whose `x` is not known before the
act runs, loads the predicates it reads whole, and `check -v` lists
those reads. In a batch, a walk is read whole after an earlier act
admits a step of the link or anything the walk's starting value was
read from, since the snapshot holds neither.

**Diagnostics keep both levels.** A failing call renders as the named
condition first and the responsible body conjunct second (`inside
two_distinct_prior_verifications(...): MatchVerified(...)`), and the
same walk names a missing claim from inside the body, under the call's
frame - a gate factored into named conditions reports
the same directly-missing claims its inline form would. When the body
holds and no match fits the call's own arguments, as `linked(x, x)` over
one `Link(ann, bob)`, the call is what failed: it is named as written,
and no claim is missing.

**Audit honesty.** Editing a definition changes the meaning of every
invariant that calls it without changing the invariant's own text, so
the audit row's `invariants_checked` list under-describes by itself.
The programme hash (`morpholog hash`) is what names the full rules in
force, definitions included; a definition edit is a rules change. Every
row therefore also records `model_hash`, the hash of the whole programme
that admitted it: the join key from a historical commit back to the
exact rulebook, which `invariants_checked` alone cannot be.

## Claim disciplines: declared properties of claim shapes

A discipline is a modelling commitment a predicate declaration carries
on its face, written as clauses after the argument list. Disciplines
are deliberately boring, deterministic, generated, visible, and few -
properties of claim shapes, never a back door for arbitrary rule
templates. The discipline clauses:

- **`unique by (fields)`** - the named fields determine the whole
  claim: any two claims agreeing on the keys agree on every field
  (full agreement, the SQL-UNIQUE reading; partial agreement is
  deliberately not offered). Several clauses may coexist on one
  predicate. Lowered to a generated invariant per clause.

  **It constrains the tuple you name, not the identities that tuple
  references.** `ReversalLine unique by (invoice_id, line_id)` reads like
  "one reversal per line" and means "one reversal per reversal": it says
  nothing about how many reversals point AT a given line. An embedder
  shipped that reading and credited a customer twice, permanently, under
  append-only. What bounds a claim's references to another claim is an
  invariant over both, and where it bites is a modelling decision: at
  admission, or - if corrections must stay retryable while a document is
  still a draft - only once the document is sealed.

  **An identical repeat is absorbed, not refused.** Admitting a claim
  already present changes nothing, so the same act proposed twice
  commits twice and leaves one claim. `unique by` refuses only a
  *different* claim under the same key. To tell a redelivered message
  from a second business action, give the action its own id field (the
  host's document or message id) and key `unique by` on the business
  key: with `Adjustment(adj, c, p, amt) unique by (c, p)`, the same
  `adj` again is absorbed, and a second adjustment for `(c, p)` under
  another `adj` is refused by `adjustment_unique_by_c_p`, its witness
  naming both ids. No `require not` gate is needed.
- **`effective by (keys) on (date_field)`** - this predicate is
  effective-dated: one version per key per date, and the version governing
  a moment is the latest whose date is not after it. Lowers to a generated
  **definition**, `{snake(P)}_in_force_on`, taking the keys, an as-of
  date, then every payload field - so the selector every temporal
  programme was hand-rolling is written once by the runtime. Callers
  wildcard the payload fields they do not want.

  It also generates the uniqueness invariant it promises - keys plus the
  date determine the row. Without that, two versions can tie for "latest"
  and the selector returns both, so two contradictory figures each satisfy
  "the one in force". A predicate carries at most **one** `effective by`
  clause, because there is one selector per predicate; unlike `unique by`,
  a second clause cannot coexist and would be silently ignored.

  The date field must be a `Date` or `Timestamp`, and it may not also be a
  key: grouping versions by the date that orders them leaves nothing able
  to supersede anything. An authored definition of the generated name is
  refused rather than silently winning - caught in the surface, the only
  place that still knows which definitions the author wrote.

  This is the only discipline that generates a definition rather than an
  invariant, which is why the lowering runs in two parts: definitions
  before call resolution (a call is spelled exactly like a claim
  reference, so a selector that does not exist yet resolves as an
  undeclared predicate), invariants after.

  **Its companion:** an invariant may declare `total over P`, saying "I am
  what guarantees a version of `P` exists where one is needed". An
  effective-dated predicate with no such declaration earns a hint, because
  where no version is in force the selector matches nothing and every rule
  reading it passes vacuously - silently not applying at the edges. A hint
  rather than an error, because a partial effective-dated predicate can be
  a correct model; `--strict` promotes it for an author who wants the
  pairing guaranteed rather than remembered.

  **A companion is a different rule.** A selecting invariant cannot settle
  its own demand, matching the shape-recognised path, which has always
  required another rule. And a rule that reads `P`'s selector is no one's
  companion, not merely not its own: it applies only where a version is
  already in force, so it cannot be the reason one exists. That declaration
  is dropped outright (following definition calls, so the reference cannot
  hide one level down).

  **When the gaps are intended**, say so on the declaration:
  `effective by (keys) on (date) partial`. That is what an author reaches for
  when a rule genuinely should not apply before the first version exists -
  under `--strict` the hint is a refusal.
  Declaring both `partial` and a `total over` for the same predicate is a
  validation error: they say opposite things, and resolving it by precedence
  would leave an author having written something they did not mean.

  `total over P` for an undeclared `P` is a validation error, not inert
  metadata: the declaration is what tells the lints which rule is the
  backstop, so a typo silently withdraws the guarantee it appears to make.
  `P` need not carry `effective by` - the governing-selection lint fires on
  hand-rolled dated selections too, and declaring the backstop is how an
  author settles it.

  The declaration also settles the governing-selection lint. Declared, the
  pairing is checked: an unusual-but-intended backstop counts, and a shape
  that matched by accident does not.

  `current pointer by` governs corrections *within* a version; this
  governs time *across* versions, and the two compose on one predicate.
  What it does **not** do is make a stale-version reference unstateable:
  the selector is proposition-valued, so a transformation still pairs
  `max(...)` with a `bind` to name the governing version.
- **`append only`** - no transformation may `retract` this predicate.
  Enforced statically: retraction only happens through a `retract`
  statement, so the authoring-time ban is complete and costs nothing
  at runtime. Ordinary programmes correct append-only claims by
  supersession (a newer figure, and a pointer that moves to it) or by
  an erratum (an append-only claim naming the recorded line by its own
  identity as not to stand, with rules reading the line through a
  definition of standing; `examples/24_order_blotter/`), never
  retraction; there is no escape hatch.
  This holds for imported history too: an imported line that should
  not stand gets an erratum, not a reset. To allow corrections only
  until the import is sealed, gate the act that admits the erratum with
  `require not Sealed(...)`.
- **`current pointer by (fields)`** - this predicate is a retractable
  current-pointer (the doctrine's middle class, beside append-only
  content and append-only lineage). Lowers exactly a `unique by`
  invariant - the pointer singleton - and records the class as
  metadata. A pointer cannot also be `append only` (it must retract to
  move); the contradiction is refused.
- **`superseded via L`** - names the lineage predicate carrying this
  pointer's supersession history; only meaningful with, and required
  to accompany, `current pointer by`. `L` must have exactly two
  arguments in the `(successor, prior)` convention. The lowering
  generates **no-fork only** - `unique by` the prior (second) field,
  so one prior has at most one direct successor - and marks `L`
  append-only. It does NOT claim well-formed lineage: joins (two
  priors sharing a successor) and cycles are not prevented; a model
  needing those guarantees writes its own invariants.

**Lowering is materialised and runs at parse** (beside definition-call
resolution; hand-built IR runs `lower_disciplines` explicitly, and
validation fails loudly if a declared discipline's generated invariant
is absent). Generated invariants are ordinary [`Invariant`]s with
`origin: Discipline`, placed **before** the authored invariants - a
discipline is a precondition of sense for the other rules, so a
proposal violating both is refused with the root cause named. They are
enforced, scoped, audited, and rendered exactly like authored rules;
`guarantees` carries a `from` provenance ("predicate
CurrentOfficialPrice, current pointer by (trade)") so a generated name
in a rejection or audit row traces to its declaration in one hop. The
formatter renders the clauses and omits the generated invariants
(reparsing regenerates them deterministically, so round-trip holds);
the programme hash therefore covers the declarations and the
invariants they imply. Generated names are stable and boring -
`{snake(Predicate)}_unique_by_{fields}` - because they appear in
rejection reasons and `invariants_checked`.

A keyless global singleton ("exactly one MoveCount claim") is not
expressible as a discipline - `unique by` with every field as a key is
refused as vacuous (claims are a set; two identical claims are already
one claim), and no worked example has forced the keyless form.

## Invariants: state vs transition, and `pre(...)`

An invariant is by default a predicate over the candidate (post) state - the world after the proposed transformation has staged its assertions and retractions. That covers structural rules like "balanced posted entry" or "at most one piece per square." `Prop::Pre(inner)` opts a wrapped subtree into pre-transition evaluation, so a single invariant can relate pre and post values:

```
invariant move_count_strictly_increases:
  MoveCount(n) and pre(MoveCount(m)) implies n = m + 1
```

Invariants that contain `Pre` are *transition invariants*; the distinction is descriptive (derivable by walking the body) rather than an IR kind. Both run through the same evaluator.

`pre(...)` is only legal in evaluation contexts that have a pre-state in scope - invariant evaluation during a proposal does, since the kernel passes both pre and candidate states to the invariant check. It surfaces `EvalError::PreStateUnavailable` inside a transformation `require` (pre-state is already the only state), inside a derived-claim body, inside the inner subtree of nested `pre`, and in any `find_matches` call whose `EvalContext` was constructed with `pre_state: None`. The error is phrased about evaluation context rather than AST position, so any context that carries both states can share the primitive without IR change.

Genesis falls out of `implies` vacuity: when a predicate has never been admitted, `pre(P(...))` matches nothing and any rule predicated on it is vacuously true. Initialisation against an empty database satisfies `move_count_strictly_increases` for free; once `MoveCount(0)` is admitted the rule kicks in. Authors who need a different genesis story write the cases as disjuncts.

An implication or `forall` answers false only after every binding has evaluated: an evaluation error at any binding (a sum whose exact total no decimal can hold, say) is the result, whichever binding the state happens to present first. Error over false only; which of several errors is reported is not decided. The rule keeps a verdict from depending on claim order, and it is what lets a compiled check, which evaluates every row, report the same thing as the interpreter.

Quantifier composition is non-commutative by design. `pre(forall x in S: body)` reads pre-state for both the iteration domain and the body; `forall x in S: pre(body)` iterates the post-state domain and only flips the body. The two coincide when the iteration set is fixed (a chess board always has 64 squares); they diverge for domains that grow or shrink between states (accounts, policies, claims). Choosing the right order is what makes a transition invariant honest about whether it is asking a question of the old world or the new.

## Programme, preparation, execution

A programme passes through three levels on its way to a decision, and only the first has identity.

- **The programme** (`Program`) is the semantic object: the rules as parsed and lowered. It is what the canonical hash covers; formatting, comments and equivalent sugar do not move that hash.
- **The prepared programme** (`PreparedProgram`) is the programme validated, with the preparation worth keeping across proposals: lookups by name, each invariant's impact plan, and the input contracts validation observed. Light borrowed views, such as the definition table, are built on demand. It is a cache. It can be thrown away and recomputed, and a better analysis may replace any part of it without moving the hash, the audit record or any decision.
- **The execution plan** chooses machinery for one backend: which invariants run as SQL and which in the kernel, in programme order. On PostgreSQL, `PgProgram` binds a prepared programme to its plan, and derives read plans and index requirements from it when asked. Every proposal then goes the same way: load, run the body, write the change, check each invariant with its own evaluator, record, commit.

The hash is `sha256:` over the canonical encoding (`CANONICAL_ENCODING`, now 3), a positional rendering of the programme in which every literal has one spelling: `span(P1Y)` and `span(P12M)` are one literal, as are two timestamps naming one instant, while `1.50` and `1.5` are two, because a figure computed from a literal keeps its scale. **Anything the encoding leaves out is either irrelevant to meaning or fixed by validation**: generated discipline invariants and definitions must be exactly what lowering gives, so must each sum's empty-case seed, and an invariant's version must be 1. So the identity is a promise about validated programmes; an invalid one may share a valid one's hash. It keeps two promises:

- **Surface spellings that lower to the same programme keep one identity.** Formatting, comments, named patterns, `let`, `const` and the spelling of a literal do not move it. Rules that are only logically equivalent, such as `a and b` and `b and a`, may hash differently.
- **An unchanged rulebook is not reinterpreted by an upgrade.** The same source hashes the same under every later release that keeps the canonical encoding, so a committed `model_hash` keeps naming its programme. Moving `CANONICAL_ENCODING` is the one deliberate exception, below: it gives a programme a new identity without changing a decision, and the rows admitted under the old identity keep it.

The encoding is pinned. A new construct may add rendering for itself; nothing else may change how an existing programme renders without moving `CANONICAL_ENCODING`, which retires every committed hash of a programme the change re-renders and is done knowingly, with a release note. Encoding 1 rendered a literal as the author spelled it; encoding 2 renders the value, so only programmes with a non-canonical spelling changed identity at that move. Encoding 3 brackets the arithmetic in and around a lookup's `default`. `(value Fee(o, _) default 10) - 2` and `value Fee(o, _) default (10 - 2)` decide differently, and everywhere but as a side of a comparison they had one rendering and so one hash. Each has a new hash, and neither keeps the old one, so an old pin cannot select either. Only a programme with such a `default` changed identity: one that is itself arithmetic (`default -5` is: it means `0 - 5`), or one whose lookup stands on the left of an operator. The encoding is pinned byte for byte over a carrier programme built directly as IR (`crates/morpholog-core/src/kernel_tests/canonical.rs`), and every gallery source's hash is pinned beside its source digest and the encoding that produced it (`crates/morpholog-examples/tests/canonical_identity.rs`): an unchanged source whose hash moved under the same encoding fails even when the golden is regenerated.

The law between them: **preparation and execution may change cost, never meaning.** For the same programme, admitted state and proposal, every lawful preparation and execution plan produces the same semantic outcome: the same admitted change and emitted intents, or the same rejection, naming the same rule, version and witness, or the same error.

The differentials hold instances of the law; none proves it in general. The compiled differential holds the SQL checks to the kernel's verdict, first failing rule and version, and on the case-bound route its witness. The mixed-route harness holds a programme split between the two evaluators to the kernel. The scope differential holds a proposal against a scoped or keyed load to the same staged change, intents, rejection or error as against the whole state, and the load differential holds the loader to the read plan. A new kind of preparation or plan joins the law the same way, with a differential against the path it replaces. An execution layer that takes part of the check on itself hands the rest back to the kernel only through `morpholog_core::execution`, whose operations each state what the caller owes. An operation belongs there only when the execution layer supplies a derived fact or partition that claims to preserve semantics established elsewhere, the kernel cannot verify it from its own inputs, and a false but well-formed value can change the semantic outcome.

Arithmetic is exact. `+`, `-`, `*`, `/` and `%` compute the mathematical value, so a quotient is not rounded mid-expression (`(1 / 3) * 3` is `1`, and naming the intermediate changes nothing) and a step past the decimal range is not an error when a later step brings the value back (`(79228162514264337593543950335 + 1) - 1`). `round(v, q)` is the exact multiple of `q` nearest `v`, halves away from zero, for any positive `q`, a fraction such as `1 / 3` too, so `round(1.234 * 1.234, 0.01)` is 1.52 however wide the product. A value no decimal holds (more than 28 places, or 96 bits of significant digits once trailing zeros go) is still a value: it compares, orders, sums and rounds. It cannot be kept: admitting it, emitting it, a derived value or `digest` refuses it (no input can carry one), naming the fix ("1/3 is not a decimal, so it cannot be admitted into claim `Share`: round it"). Wherever a decimal holds a result it is held as one: as written when supplied, with the digits ordinary decimal arithmetic gives when an operation on two decimals gives the exact value (`10.00 / 4` is `2.50`), as before, and otherwise, a step through a fraction, with the fewest digits that hold it (`(10.00 / 3) * 3` is `10`); a sum of decimals is the fewest digits, as before. The one limit is size: a value whose reduced numerator or denominator passes 4096 bits is an error, and so is a sum whose terms' reduced denominators have a least common multiple past 4096 bits, whatever the total and in every order of its terms.

Compiled arithmetic computes the kernel's values, or hands the case to the kernel. In the compiled checks `+`, `-`, `*` and `%` keep their result where a decimal holds it (`morpholog.decimal_exact_v1`), and so does `/` (`rat_decimal_v1` of the exact quotient, migration 034); `round` selects its multiple over exact steps (`decimal_round_v2`); `min` and `max` are strict (`decimal_min_v1`, `decimal_max_v1`). Where a step's value is no decimal, SQL cannot hold it, and the kernel decides the rule over the bindings SQL pins. A live derived view has no kernel to hand to, so it computes with exact fractions wherever a value leaves the decimals (`rat_*_v1`, a number as its numerator and denominator), holds every value to the 4096-bit limit (`dec_budget_v1`), and holds a sum of computed terms with more than 600 places to the least common multiple of their denominators; a kept value no decimal holds is that row's `_morpholog_error`. `decimal_div_v1`, which rounded a quotient to 28 places, is retired: a view generated before version 9 that divides fails, naming the fix. Every comparison of decimals and quantities, computed or stored, orders the amount and the unit each value carries, so a value stored under another flavour than its declaration compares as the kernel compares it. An expression whose SQL would grow past a fixed budget stays interpreted (`arithmetic too large to compile`). Where the kernel errs, SQL knows only that it does; the kernel names the error, evaluating the expression over the bindings and sum totals SQL pins, and computes the values a refusal reports the same way. Arithmetic over dates, instants and durations, and the period builtins, stay interpreted (`check` names them `time arithmetic`).

## Fresh subjects: an input, not a side effect

`new Subject()` asks the execution environment for an opaque fresh subject. The kernel neither makes nor interprets identifiers: every execution entry point takes a subject source, and the PostgreSQL and CLI runtimes supply UUIDv7 from the clock and randomness they own. So **for a fixed programme, admitted state, proposal, and sequence of subjects, execution has one result**: the same admitted change and intents, or the same rejection (rule, version, witness) or error, and the same trace.

The order is part of that law. One subject is drawn each time execution reaches `new Subject()`: in statement order, a `for` body once per element in collection order, nested bodies depth-first, and nothing after execution stops. A source with no subject left is the typed error `SubjectSourceExhausted`, never a panic. Tracing changes what observation costs, never the outcome or which subjects are drawn; an accepted traced proposal against the database describes the execution that committed, so the subjects its trace shows are the ones the record holds. A refusal explained on request (`--explain-on-reject`) replays the subjects the refusing execution drew, so the explanation describes that execution, not another run with other subjects.

The claim is semantic: ambient clock or randomness never supplies a governed value or affects a decision. The kernel's hash maps still seed themselves from host randomness, as Rust's do, for resistance to adversarial keys; executions whose maps are seeded differently are compared exactly by the trace and scope differentials, which is the evidence that the seeding reaches no result.

Freshness belongs to transformation-body execution only: admission checking draws nothing.

Every committed act records the subjects it drew, in draw order, in its audit row and so in its Merkle leaf. The list includes a draw whose value appears in no admitted claim (one used only in an emitted intent, or never used), since re-running the act must consume exactly what it consumed. An act that drew nothing records an empty list; rows from before draws were recorded carry none. Draws by a refused proposal are not recorded. A drawn UUIDv7 carries the millisecond it was minted, so a draw that appears nowhere else shows slightly finer timing within the transaction than `committed_at`, which is the transaction's start.

## Semantics versions

The programme hash names the rules. `SEMANTICS_VERSION`, a constant in the kernel, names what the kernel makes of them. It moves when the result of any public semantic evaluation can change for the same programme, state and inputs: a proposal's admitted change, emitted intents, rejection (rule, version, witness) or error; an invariant's truth or error; a derived claim's rows or error. Cost, plans, the compiled route, diagnostics, explanation wording and wire formats are not semantics and never move it.

A test holds the version to its meaning. It asks a fixed corpus of questions (every gallery transformation, invariant and derived claim over generated states, plus fixtures for what the gallery does not reach) and keeps, per version, a golden of each question's fingerprint and its answer's. The same question with a different answer fails until the version moves; a question added, removed or asked differently fails until the golden is regenerated, so lost coverage shows in review. Every input a decision reads is part of its question, the subjects `new Subject()` draws included. Answers are encoded by meaning: a refusal by its kind and stable identity (an invariant's name, version and witness; a gate's kind and rule name, when it has one), never by how the refusing expression renders; an error by its typed kind and structured payload (a predicate, a value), never by free-form diagnostic text. The corpus catches a change it can see; a change it cannot see still moves the version, by the author's hand.

| Version | What changed |
|---|---|
| 1 | The first semantics recorded. It is not a claim about anything decided before it was named. |
| 2 | Admission bounds more and dismisses more. Arithmetic, an extremum or a builtin over terms a rule's pattern bound no longer makes the rule checked whole, so one such rule's historical violation no longer refuses every later act; and a change that touches no predicate a state rule reads no longer checks that rule at all, whatever its shape. A rule over `pre` is still checked on every change. Fewer refusals on a history that already violates a rule; no change on a clean one. |
| 3 | A consequent `or` no longer makes a rule checked whole: a change to one case of `A(x) implies (B(x) or C(x))` is judged over that case, so a history violating the rule at another case no longer refuses it. An `or` in an antecedent still widens. |
| 4 | `+`, `-` and `*` over decimals and quantities are exact or refused. Before, a result that did not fit was rounded half to even to the digits that did, so `1e-28 * 0.5` was `0` and the largest decimal plus `0.4` was unchanged; now each is a kernel error, as a `sum` that does not fit already was. `round(v, q)` is judged on the multiple it selects: it refuses when that multiple is not a decimal, and no longer returns a figure that is not a multiple of `q`. Division keeps its rounding rule. A result that fits is unchanged, digits included, so a rule over ordinary figures decides as before. |
| 5 | A bounded obligation evaluates nothing outside its cases. The interpreter used to find every match of a rule's antecedent over the whole state and then keep the touched cases, so an antecedent that errors on a case the change did not reach (an exact product too wide for a decimal, a comparison across kinds) errored the proposal; now each case's bindings are in place before the antecedent is matched, the matcher seeks through the state's index, and an untouched case can raise nothing, which is what admission always said and what the compiled route always did. A refusal's witness follows one stated order on both routes: the touched cases in the order the plan lists them (the effective delta's claims, admitted then retracted, each in statement order, meeting the rule's claim patterns in body order, each case once), the first failing match of the earliest case, state order within it, and a match in several overlapping cases belonging to the earliest. Fewer errors, the same admissions and refusals, and a witness that may name another case where several fail at once: a `unique by` rule's refusal now binds the claim being admitted to its first pattern's variables (`amount_a`) and the claim already held to the second's, where version 4 gave whichever the state held first. One more rule is checked whole: an antecedent whose closed scope (`exists`, `forall`, `not`, a nested rule, a sum) reads a case variable's name before the conjunction has bound it, as in `(exists y: Tag(x, y)) and Row(x) implies Ok(x)`. Inside the scope the name is the scope's own binding, not the rule's case, and version 4 bounded such a rule to a case the scope never read, so one new `Tag` could leave an untagged row's broken obligation unchecked. Fewer admissions on such a rule, none of which the rule itself allowed. |
| 6 | A value admitted into a claim, or emitted into an intent, must be of the kind its field declares. Before, the tagged codec and a hand-built transition could admit a subject into a `Date` field, a bare decimal into a `Decimal[USD]` one or a quantity in another unit, and the claim was stored contradicting its own programme. Now each is a kernel error naming the field, and nothing is staged. Fewer admissions, none of which the declarations allowed. Claims already stored that way are untouched, and still read, matched and retracted. |
| 7 | `%` is exact. Before, a remainder came from rust_decimal, which gets it wrong for a divisor more than 64 bits wide at a scale 19 or more above the dividend's: `79228162514264337593543950335 % 1.00000000000000000000` was `0.764...`, not `0`, with no error. Such a divisor is what a non-terminating division leaves (28 digits). Now the remainder is the integer one at the larger scale, which always fits; where rust_decimal's was already right it is kept as written. So a rule or gate over such a remainder can decide differently, and a case-bounded check no longer depends on whether the case came with `1` or `1.0000000000000000000000000000`. |
| 8 | A scope inside an `or` arm is read before a case is seeded. Under a top-level `not` an antecedent `or` does not widen the plan, and version 5's rule that a closed scope reading a case variable before the rule binds it makes the rule whole did not look inside the `or`'s arms. So `not ((((not X(x)) and A(x)) or B(x)) and K(x))` was bounded to a case its scope never read, and retracting the last `X` was admitted though it broke the rule at another case. Such a rule is now checked whole; a variable counts as bound after an `or` only when every arm binds it. The same seeding also refused lawful changes: admitting `K(1)` beside `X(2)` and `A(1)` read `not X(1)` and was refused, though the whole rule holds. So decisions move both ways: a change that broke such a rule is refused, and a lawful one that versions 5 to 7 refused is admitted. |
| 9 | Arithmetic is exact. A quotient is no longer rounded to 28 digits mid-expression, a step past the decimal range is no longer an error when a later step brings the value back, a total past the range that an adjustment brings back is no longer an error, and `round` is the exact nearest multiple of any positive quantum with no range rule of its own. A value no decimal holds can be computed and compared but not kept: admitting, emitting, a derived value or `digest` refuses it, where before a quotient was kept rounded. Values are held to 4096 bits, a sum to the least common multiple of its terms' denominators. So decisions move both ways: a proposal that erred past the range is decided, and one that kept a non-terminating quotient errs; a derived claim with such a value errs whole. The kernel error kind `round_out_of_range` is gone. |
| 10 | A scope inside a definition is read before a case is seeded, whatever the definition's parameter is called. Version 5 checks a rule whole when a closed scope reads a case variable before the rule binds it, and follows the rule's calls to look for one. Inside a definition it found the read only when the parameter had the same name as the rule's variable. So with `define busy(p): 10 < sum(q \| Open(_, p, q)) and Firm(p)`, the rule `busy(f) and Order(o, f) implies Flag(o)` was checked over one firm's positions where the rule sums every firm's, and an unflagged order was admitted. Such a rule is now checked whole, as it always was with the parameter named `f`. As with version 8, decisions move both ways: a change that broke such a rule is refused, and a lawful one that versions 5 to 9 refused is admitted. The same version refuses an act that emits one intent twice, where before the kernel accepted it and the database answered with the error `duplicate_intent`. Two intents are one when their values are equal, so `Told(5)` and `Told(5.0)` in one act are refused too. Earlier versions committed those as two, and a rehearsal of such an act now says `would_reject`. |
| 11 | One claim is stored once, however its figures are written. The kernel always said `1` and `1.0` are equal, but the claims table was keyed by the text of a claim, so one act writing `1` and a later one writing `1.0` stored two rows, and a rule checked in SQL counted the claim twice. Now the key is `claim_key_v1`, the digest of the same `value_key_v1` the SQL checks already compare by. A stored claim keeps the digits it was first given. So decisions move both ways: a total that counted a claim twice is right again, and a change it wrongly admitted or refused is decided as the kernel decides it. The kernel's own decisions do not change, so `v11.ndjson` decides every case as `v10.ndjson` does. A row from before this version is replayed as its table kept it, and the first row at 11 or later ends that for the whole log. |
| 12 | `digest` takes a list. A list reached `digest` before only through an argument whose kind the checker could not see, such as one declared `Any`, and the act that gave it one failed with a type error; now the list is hashed with its items in order, so that act can be admitted. A list of a known kind was refused when the programme was checked, and now passes. A calendar span is still refused, at any depth. Every commitment that could be made before keeps its bytes. |
| 13 | A rule takes its cases through a named condition. `gone_out(order) implies Paid(order)`, with `define gone_out(o): Shipped(o)`, had no claim of its own on the left, so every change to `Shipped` or `Paid` checked the whole record. Now a call gives a case where the condition's own conjunction binds that parameter, and the rule is bounded as it would be written out. `not (exists x: P)` is bounded as `not P` is, where before the `exists` hid its cases. A rule nested in a rule is bounded as the two written as one: `Shipped(order) implies (Line(order, line) implies Priced(line))` checks the line that changed, where before a price checked the whole record and a line checked its whole order. The nested rule stays as it was where writing it out would widen it, as an `or` on its left side would. So one order's old violation no longer refuses a change to another, and a refusal names the order the change touched, where before it could name the old one. Fewer refusals on a history that already violates such a rule. On a clean one the same changes are admitted; a refused change that breaks a rule at several cases names the first it touched, as version 5 says, where before it named the first in state order. The patterns inside a condition are now met where its call stands, not after the rest of the rule, so naming part of a rule does not change which case a refusal names. |
| 14 | A rule takes its cases through an `or` on its left side. `Shipped(order) or Collected(order) implies Paid(order)` checked the whole record on every change to any of the three. Now the case is what every branch binds, here the order, and a changed order is checked by the whole rule: a collection at an order shipped unpaid is refused, though the collection's own branch is not what broke it. The rule is still one rule, with its name, its version and its hash. It is still checked whole where the branches bind no name in common, where the left side holds two `or`s, or where the `or` is inside a condition the rule calls, which changes what is admitted on a record already broken ([an example](#admission-case-local-revalidation)). Two answers change. One order's old violation no longer refuses a change to another, as with versions 3 and 13. And a refused change that breaks the rule at several cases names the first it touched, where before it named the first in state order, on a clean history too. On a clean history the same changes are admitted. Asking whether the whole record is lawful gives the answer it gave. |

`evaluate` reports two other names, and neither is this version. `score_format_version` is the shape of its report. `semantics`, such as `case_bound_admission_v8`, names the rule `evaluate` counts refusals by. That rule follows admission, so a semantics move usually moves it too: v5 arrived with version 3, v6 with version 5, v7 with version 13, v8 with version 14. It can also move on its own, when the counting or the report changes and no decision does.

The layers are judged in order, so a receipt from before a semantics move meets the evidence layer first: a pack in a format this verifier does not read is `unsupported_pack` there, and the receipt is `not_checked` and `not_evaluated` before any version is compared. Export the pack again with a current release, at the receipt's own checkpoint, and the verifier then reaches the semantics line and says `not_re_evaluated`. A receipt written under the older semantics is re-evaluated only by a release that implements it.

Every commit records the version that decided it, beside the programme hash, inside its Merkle leaf: these rules, under this contract, admitted this transition. Rows from before the version was recorded carry none, and none is ever backfilled; an absent version means it was not recorded, not version 1. The recorded version is evidence of which contract made the decision, not a compatibility requirement for integrity: a verifier that cannot execute that contract may still prove the record authentic. It may not confirm or contradict the recorded decision by re-execution, and anything that re-executes says so ("not re-evaluated: decided under Morpholog semantics N; this verifier implements M") instead of reporting a mismatch, because no comparison was lawfully made.

## Evaluation receipts

A receipt says: under this programme and semantics version, over the history this checkpoint commits to, this derived read gives this answer. `audit receipt` writes one from a complete-prefix evidence pack. `audit verify-receipt` checks it offline: it rebuilds the state from the pack and evaluates the read again. The answer is never trusted for being written down.

A question with nothing to compute is received the same way: may this document go out for this purpose; which orders did the venue report that nobody here authorised. The route is a derived predicate whose domain is that proposition, carrying beside its key whatever figure a reader of the finding wants, and the receipt is over it. `actor` cannot appear in a derived domain, so a receipt over a gate that consults the actor names the actor as a field of the read instead. The closed-loop execution example's `Unauthorised` is the worked case.

Verification keeps its layers apart and reports each one:

- **Evidence**: the pack's own verdict, exactly as `audit verify-pack` gives it, under the same trust (an anchor, a signature policy, witnesses). A witness judged invalid fails the receipt, as it fails `verify-pack`, but never subtracts from the tree's own verdict, so the layers after it are still judged.
- **Completeness**: whether that evidence is the whole history up to its checkpoint. Only an intact complete prefix is. A window or selective pack proves its rows genuine, not that none are missing.
- **Checkpoint** and **programme**: whether the pack covers exactly the history the receipt names, and whether the supplied programme means what the receipt names. Its source may differ in comments, formatting or surface spelling.
- **Evaluation**: whether the answer recomputes. It runs when the receipt is well formed, the evidence is an intact complete prefix, and the checkpoint and programme match. A trust finding such as an invalid witness fails the verification without suppressing it. A receipt computed under a semantics version this binary does not implement is `not_re_evaluated`, never a mismatch.

Two identities stay separate. The receipt's programme hash and semantics version name what computed the answer; each audit row's own name what admitted that row. A reporting programme may read history another programme admitted, and a later semantics may read rows an earlier one decided, without either pretending otherwise.

A receipt proves its statement, not its origin. It is unsigned, so a receipt rewritten into another statement that is also true over the same history still verifies. What verification catches is any disagreement between what a receipt states and what recomputes. Nor does a receipt say the history holds every claim the outside world does: that is outside what Morpholog can witness.

## Admission: case-local revalidation

An invariant says what lawful state means, and the verifiers ask exactly that of a whole state. Admitting a transition asks less, on purpose, and `explain` and `evaluate` ask the same as admission. All three look at the affected cases where the impact can be bounded, and at the whole invariant where it cannot, so `evaluate` charges a candidate invariant exactly where the commit gate would have refused. The runtime computes the transition's effective delta - what the candidate holds that the pre-state did not, and the reverse, so a duplicate admit, a retract of what is absent, or a retract followed by a re-admit change nothing - and revalidates each invariant over the cases that delta could affect: untouched cases may remain as history left them; every touched case must satisfy the invariant afterwards; where the impact cannot be bounded safely (`pre`, an `or` in the antecedent that gives the rule no cases, `xor`, membership, a value lookup, a conditional value, a sum over an expression, a defined call the plan could not follow, a condition that calls itself, a closed scope in the antecedent that reads a case variable before the conjunction binds it, or a change to a claim pattern that binds no case variable), the whole invariant is checked. An `or` anywhere else is a truth test over the case's claims, so it bounds as a conjunction does. `check` reports this per rule as `cases`, bound or whole with the construct responsible, from the plans admission applies. Arithmetic, an extremum or a builtin over terms the pattern bound reads nothing and bounds nothing wider. A transition that changes nothing is admitted whatever the history holds, and so is one that changes no predicate the invariant reads, whatever its shape, unless the rule reads `pre(...)`, which judges the change itself and is checked on every one. Where a rule is checked by cases, inherited dirt therefore blocks only the transitions that touch it, which is what adopting a stricter rule version on a live ledger and admitting exception claims both need, and touching a dirty case without fully repairing it still refuses. Where a change has the rule checked whole, an old violation anywhere in the record refuses the act, unless the act mends it.

So when `check -v` says that a rule may be checked whole, that is about more than speed. It decides which acts are admitted on a record that already breaks the rule, and which case a refusal names. An `or` shows it. Written in the rule, it is checked by cases. Written in a condition that the rule calls, it is checked whole:

```morph
define gone_out(o): Shipped(o) or Collected(o)

invariant written_out:
    (Shipped(order) or Collected(order)) implies Paid(order)

invariant named:
    gone_out(order) implies Paid(order)
```

Both rules allow the same complete records, and on a record that breaks neither they admit the same acts. Now suppose that order 7 was collected and never paid, before there was a rule against it, and an act ships order 8 and records its payment. `written_out` looks at order 8 and admits the act. `named` looks at every order, finds order 7, and refuses an act that did nothing wrong. To keep the check to the orders an act touches, write the `or` in the rule itself.

The same rule runs on both evaluators: one impact plan per invariant, built once beside the programme, tells the interpreter which bindings to evaluate and the compiled checker which cases to bound its SQL to. A case is traced through defined calls: an argument carries a case variable into the claims the definition reads, while the definition's own variables carry none, so a change reached only through them checks the whole invariant. A call on the rule's left side gives a case variable too, when a claim pattern in the condition's own conjunction binds the parameter, however many calls deep; a parameter the condition only tests gives none. Where the left side holds one `or`, a case is the names every branch binds, and it is checked by the whole rule, every branch, whichever one the change touched. A rule that is a `not` takes its cases from what it forbids, inside any leading `exists`. Where a rule is checked by cases, the case a refusal names is one the act touched, and an untouched case can raise no evaluation error. Where it is checked whole, the refusal may name an older violation that the act did not touch, and a case the act did not touch can raise an error. The trace records only the obligations actually evaluated, and an evaluation error anywhere in an evaluated obligation dominates a violation in it. The audit row's `invariants_checked` names every active invariant the transition was admitted under, each discharged because the delta could not affect it, because every affected case satisfied it, or because the whole invariant was evaluated and held.

A case is as narrow as the rule's own pattern makes it. An invariant over one claim pattern that leaves a uniqueness key unconstrained, `BillingRun(_, starts_on, ends_on, _, _) implies starts_on on_or_before ends_on`, is checked over every run sharing those dates, so `check` hints that naming the key (`BillingRun(run, ...)`) narrows the case to the one claim a proposal identifies. Binding the key to a fresh variable keeps the rule's meaning and moves the programme's hash, which the hint says; a variable the rule already uses, or a literal, narrows the rule. The keys are the ones the disciplines enforce, the eligibility is the invariant's own impact plan, and the hint stays silent where admission checks the whole invariant anyway, since naming a field would narrow nothing there.

## Concurrency: when two proposals conflict

Every proposal runs in its own `SERIALIZABLE` transaction. When two concurrent proposals could not have run one after the other, PostgreSQL aborts one of them with SQLSTATE 40001. Morpholog reports it as `serialization_failure`: nothing was recorded, and the same proposal is safe to submit again. When two transactions each wait for a lock the other holds, PostgreSQL aborts one of them with SQLSTATE 40P01, and Morpholog reports that as `deadlock_detected`: the same standing, nothing recorded and safe to submit again, under its own name because the cause is lock order rather than overlapping reads and writes. The runtime never retries on its own; how often and for how long is the caller's policy.

Whether two proposals conflict depends on what they read, not on what they mean. A proposal reads:

- of every predicate its transformation body consults, the rows its patterns can match with what is known when the pattern runs: a literal, `actor`, or a parameter no statement rebinds fixes a position, and so does a variable an earlier `bind` in the same block found, as the values the rows that bind can match hold there; a pattern with such positions reads only the rows equal there, all of them at once, so a chain of binds is keyed as far as each link is keyed by the one before it; inside a rule, a keyed pattern among a conjunction's leading patterns and membership tests keys the same way the patterns after it and, when only patterns stand between, the patterns before it, as in `sum(q | Alloc(a, item, q) and Live(a))`, never across a membership test, which can raise; a condition's call among those leading conjuncts keys the conjuncts after it, never before, by the names its body's patterns key, and so does a `bind` of a call for the statements after it; a `forall`'s source keys its body; a condition whose body is an `or` keys nothing, since either branch may bind; a variable ranging over a collection parameter, through a `for`, a `forall ... in`, or a membership test beside a pattern in one conjunction, fixes its position to that collection's elements, unless a `let` in the loop replaces it or a conjunct that can raise stands between the pattern and the test; a pattern that fixes nothing, a key a `let` produces, or a key nesting more than 64 lookups, which calls that each call the next several times can build, reads the predicate whole. In an atomic batch, which loads once for every act, a key read through a predicate an earlier act admits is dropped, since the row that act admits may name a dependant the load would otherwise miss; the pattern's other keys stay;
- for each invariant the interpreter keeps, where the transformation admits or retracts a predicate that invariant reads, also every claim of every predicate it mentions. An act that writes nothing the invariant reads cannot change its answer, so it loads nothing for it; an invariant over `pre` is loaded for every act that writes;
- for each invariant that compiled, its cases, through queries bounded to the cases the change touches.

Both the keyed reads and the compiled checks seek through the indexes `provision indexes` builds, whatever a programme's plan. Without them a keyed read falls back to scanning its predicate, and a compiled check scans the claims table, so concurrent proposals can conflict however disjoint their records are. A deployment that skips the step is correct and slow, and its concurrent writers retry as though they shared records.

A claim whose whole unique key is known is sought by the key alone: the digests of its fields, joined into one value, through one index. The key may come from a `unique by`, a `current pointer by`, an `effective by` or a `superseded via`. The claim's other fields are compared once it is found. Offered an index on each field, the planner chooses by its statistics, and in a long batch it chose a field every row shares.

A key is known where a case or an act's parameters give it, where a rule's consequent takes it from what the antecedent matched, or where another claim's whole key gives it. One row of a list gives one key, so the rows of a list are sought each by its own. Everything else is sought field by field: a key given in part, one read through another claim, one whose fields come from two lists, and one of more than 32 fields.

All predicates live in one `claims` table. PostgreSQL remembers reads row by row, then page by page, and past a threshold as the whole table; a sequential scan, which it chooses for a tiny or empty table or for a predicate that is most of the table, remembers the whole table at once. So:

- Two proposals that touch disjoint cases of the same predicates - two desks, two tenants, two periods - no longer conflict on what their bodies read, when those reads are keyed and the indexes are provisioned: a keyed read remembers only the index range it searched, which is also how the absence of a row is protected. They still conflict wherever either reads a predicate whole: an unkeyed pattern, a key a `let` produces, or a predicate mentioned by an invariant that the interpreter keeps and the act can touch.
- Proposals whose reads and writes fall in different predicates conflict less often still.
- On a new, nearly empty ledger proposals conflict more often, because a tiny table tends to be read whole however it is asked.
- On an empty or sparsely populated predicate, an index lookup can leave a broad lock footprint, so a read and an otherwise independent write may form a dependency and cost a retry. How often depends on the plan and on the index's physical layout. It falls on a new deployment and on a predicate a programme change adds. The classroom burst on #396 attributed about 70 percent of its retry rate to predicates that started empty.

Where the act does touch an invariant the interpreter keeps, reading only the cases it touches, and cold predicate indexes, are tracked in #706; each waits for a workload that forces it. The measured numbers are in the bench's README.

## Tracing proposals

`propose_with_trace` is `propose`'s diagnostic twin. It returns a `TracedProposal` that carries a structured `Vec<TraceEntry>` on **both** the success path (`Completed { outcome, trace }`) and the kernel-error path (`Errored { error, trace }`). The error path matters most: a multi-match `bind_one`, a type-mismatch `DateLe`, an unbound `Term::Actor` - each surfaces as an `EvalError`, and `propose`'s `Result<Outcome, EvalError>` shape would discard the run-up that led to the failure. `propose_with_trace` does not.

One trace entry per transformation statement and per invariant check. `For` is nested - its `iterations` carry a sub-trace plus the iteration item per element; `ForEach` likewise, each iteration carrying the claim it ran for. `Retract` records the actual retracted claims, not just a count. `BindOne` on a unique match records the full new binding context (sorted by variable name). `Require` records `match_count` on success, `reason` on rejection. Every proposition-bearing entry renders its proposition via `format_prop_inline`, so callers can assert on the failing predicate name instead of pattern-matching on reason strings.

**Scope: statement-level plus failure-walk on rejection paths.** Every statement that runs produces one trace entry. When a `require` or `bind_one` rejects, the trace's `failing_sub_expression` field carries the most specific responsible sub-expression - a failing conjunct of an `And`, an `Implies`'s consequent, a `Forall`'s body - recursing into compound ones; `Not`, `Exists`, and leaves return `None` (no single responsible sub-expression, or already maximally specific). The walk runs **only on rejection paths**, so success-path performance is unchanged, and the field is omitted from JSON when `None`. The same descent yields the refusal's witness, the bindings live where it stopped, and its `compared`, the two operands of the comparison it stopped at, evaluated once more under those bindings and kept only when they fail it; so the trace's failing part, the witness and the comparison on every `RejectionReason` variant always blame one context: under a conjunction, the first context that survived the conjuncts before the failing one. A comparison that is the whole gate carries its operands with no more specific part to name. `explain` carries the same witness and comparison on its gate and invariant verdicts, read off the same reason, and renders them under the rule. The compiled evaluator reads the same two operands off the rows its diagnosis chose, a sum computed once more under them, and the compiled differential holds them to the kernel's by value. A fuller structural trace (success-path drill-downs, binding substitution) is deferred until an example forces it.

`propose` and `propose_with_trace` share a single execution path via an internal `TraceSink` enum, so there is no separate traced evaluator that could drift; a successful proposal pays no diagnostic cost on either path, and a refusal pays the one descent.

## Authoring-time checks (`Program::validate`)

`Program::validate` runs before any state is touched and surfaces problems that would otherwise appear as `EvalError`s during a `propose`. It collects *every* error rather than failing on the first; a programme migration that adds predicate declarations should see the full work list at once.

The check is one traversal of every invariant, transformation, and derived-claim body. It surfaces several classes of problem in a single pass:

1. **Structural**: every claim reference must name a declared predicate, every `emit` reference must name a declared intent, every reference must match the declared arity, and no two declarations in the same vocabulary share a name. A derived claim's output arity must equal `keys.len() + values.len()`. Predicates and intents live in separate namespaces.

2. **Kind/type compatibility**: every value flowing into a slot must have a compatible kind. Declarations carry per-argument kinds, the declarable ones in [Value kinds](#value-kinds). Comparators have fixed expected kinds per domain: `<=` Decimal, `on_or_before` Date, `at_or_before` Timestamp, `no_longer_than` Duration. `+` and `-` follow the time-arithmetic rule matrix, instants with durations, dates with calendar spans and with each other; a pair of known kinds with no rule is `NoArithRule` at authoring time. `*`, `/` and `%` stay Decimal-only. `sum` produces the kind it sums: a decimal, a same-unit quantity or a duration, never mixed. Equality (`=` / `!=`) is strict: `Subject == Decimal` is a kind error, not a silent coercion. A variable's kind is inferred and refined as it flows through claim slots, intent emits, comparators and let-bindings.

3. **Binding flow**: a variable consumed where a bound value is required (an `admit`/`retract`/`emit` argument, a comparator or arithmetic operand, a `value` lookup key, a `sum` target) must have been bound first. The static walk follows the runtime exactly. Parameters, `bind`, `let`, `for`, and claim matches in predicate position bind names. A `require` match does **not** export to later statements. Nor do `not`, `implies`, `exists` and `forall`, which answer yes or no, so a name bound only inside one is unbound after it. A quantifier's name is bound only where its body, or `forall`'s source, binds it, never by being declared. A disjunction exports only the names bound in *every* branch. The runtime carries forward the witness of whichever branch matched, so a name bound in some branches and not others cannot be matched again after the `or`, nor inside a later closed scope: it would filter after one branch and bind afresh after another. That is `BoundInSomeBranches`. No side of a `xor` may bind a name at all (`XorBindsName`): the sides are asked a second time together, and a name the first asking bound would make them other questions, so the `xor` could hold with both sides, or fail with one. That covers a name only some branches of a side bind, and a call that leaves free a parameter a `xor` in the body binds, with a name or with `_`. Names bound before the `xor`, or closed off inside a side, are fine. `in` binds its element when it is otherwise unbound. A call binds the arguments the definition's body binds. A parameter the body uses before it binds it must arrive bound, as one it only uses must, so a call that leaves it free is refused. A use of an unbound name is flagged as `UnboundVariable`, the same the kernel would raise.

4. **Shape**: enforced by the type system, not the checker. The two-sort IR (`Prop` searches state; `ValueExpr` computes a value) makes a value expression at a predicate position - or the reverse - unrepresentable, so neither the parser nor `ir_builder` can construct it.

5. **Actor context**: `Term::Actor` referenced in an invariant or derived-claim body - where no proposing transition is in scope - is flagged (the kernel would raise `UnboundActor`). Authority checks belong in a `require`, not an invariant. `Term::DecidedAt` is flagged the same way, and in a definition body too. It is also refused as any name a programme binds (a parameter, a `let`, a `for` or a quantifier binder) and in a pattern matched against stored claims, so a programme that once used `decided_at` as its own variable fails here rather than silently reading the decision time.

6. **Disciplines**: clause fields must exist on the predicate; a key set covering every field (or none) is vacuous; duplicate clauses are refused; `append only` + `current pointer by` is a contradiction; a `superseded via` lineage must be a declared two-argument non-pointer predicate and must accompany `current pointer by`; no transformation may `retract` an append-only predicate (declared, or lineage of a `superseded via`) - checked through nested `for` bodies; and every discipline that lowers must find its generated invariant present (hand-built IR that skipped `lower_disciplines` fails loudly).

7. **Definitions**: the reference graph must be acyclic apart from a condition's call to itself, whose shape is held instead (both checked before anything walks through calls); a definition may not share a name with a predicate; `actor` and `pre(...)` inside a body are refused (bodies are context-free); every parameter must be referenced by the body; call arity must match; a call argument for a use-only parameter must arrive bound, and so must one for a parameter the body binds in some branches of an `or` only and then matches again; and the depth guard charges each call its callee's expanded depth, computed callees-first. Parameter kinds are inferred from the body (callees-first) and call arguments check against them, so a kind mistake at a call site reports like any claim-argument mismatch.

The kind and binding-flow walks share the require/bind_one/let/for quartet's export rules over one scoped environment, so a `require` body's refinements and bindings stay local while `bind_one` and `let` flow forward; `Sum`'s body is walked under a scoped env so iteration-variable refinements stay local, and the target must resolve to a kind a sum can add; `ValueOf`'s extraction slot determines its result kind and its optional default must agree. `Any` is treated as *unconstrained*, not as "compatible with everything forever once attached to a variable": a variable seen first in an `Any` slot stays open, and a later specific use refines it. `Any` is an escape hatch for declarations, not a kind-eraser for inference.

The same walk produces two things validation keeps. Every position a transformation parameter reaches records the kind it was used as, and the parameter's kind set is its input contract, carried on the `ValidatedProgram` that successful validation returns and read from there by `schema`, the named codec and the generated client, never by a second walk. Every `sum` node's target kind gives the typed zero its empty case returns, which `lower_sum_seeds` stamps onto the node from the same walk; a hand-built programme whose seed differs from what lowering would give is refused (`SumSeedNotFaithful`), so the canonical hash can leave seeds out.

The kernel IR carries no source spans - a `Program` can be hand-built or deserialised, and the kernel stays source-agnostic. Spans live on the surface side: the parser keeps every declaration's span (and every top-level transformation-body statement's span) in a `SourceMap` returned by `parse_program_with_sources`, and the map resolves a `ValidationError` or `Lint` back to source - context-carrying errors through their context, declaration-naming errors by name, anything unresolvable (a generated discipline invariant) to no span and a plain-text rendering. The one position the kernel does carry is an index, not a span: `ValidationContext::Transformation` records which top-level body statement a finding was made in (a finding inside a `for` keeps the `for`'s index), and the rendered message appends `, statement N`. Granularity is declaration + top-level statement; sub-expression spans are a later tier. Each error still names the predicate / operator / variable involved and its context, so a finding over hand-built IR remains locatable from grep alone.

`Program::validate` also bounds nesting depth: a body whose expressions or `for`-statements nest past a fixed limit is rejected (`NestingTooDeep`) before any uncapped walk runs on it. The measure itself stops as soon as a body passes the limit, and it runs first: every body is measured on its own, calls unexpanded, before the search for definition cycles or anything reported beside a cycle walks it, so a body too deep on its own is refused even when the programme also has a cycle. The evaluator and the check itself descend one stack frame per level, so an unbounded body could exhaust the stack during a proposal. This is why **IR cannot be proposed unvalidated**: every public way to evaluate takes a `ValidatedProgram` or a `PreparedProgram`, which only validation produces, so IR accepted from outside is validated on its way in.

`PreparedProgram::new` validates once and builds the plans every proposal reuses; `PreparedProgram::propose` does not validate again. Validation belongs to preparation, not to the proposal path. The statement-level executor beneath it is internal to the kernel, where the kernel's own tests exercise behaviour below validation. The `morpholog check` CLI subcommand validates without preparing anything to run.

## Atomicity boundary

Steps 1-7 are atomic. After commit, workers running outside the transaction attempt delivery of outbox intents. Transient failures are retried, so an external delivery may occur more than once, and a delivery the deliverer judges permanently impossible is recorded as failed. External effects are never rolled back - only retried or compensated.

## Explicit non-goals for v0

The doctrinal floors - no entities/classes/services, no workflow engine, no arbitrary computation inside transformations, no BI engine, no bypass flags - hold here; the limits on the decision engine are in [`scope-and-ambition.md`](scope-and-ambition.md#what-we-will-not-build). The IR- and runtime-specific ones:

- No invariant lifecycle. v0 has one canonical epoch; all invariants are `version: 1`, status `enforced`.
- No generated *storage* schema from claim shapes. v0 uses a small hand-written PG schema at `crates/morpholog-core/sql/schema.sql` for the runtime tables (claims, audit, outbox). Read-side typed *views* over predicates are generated (`generate views`); the storage DDL is not.
- No model checker; the decidable-core spec is a later artefact.
- No unit conversions, registries, aliases, or compound units. Units themselves are contractual labels on exact decimals (`Decimal[USD]`); everything relating one unit to another is domain knowledge that enters as admitted claims when an example forces it. No floating-point arithmetic; decimal only.

## Success criterion

For every worked example, both in memory (via `PreparedProgram::propose` and the kernel test suite) and durably (via `propose_against_pg`):

1. Valid transformations commit, writing one audit row and one outbox row per emitted intent in a single SERIALIZABLE transaction.
2. Invariant-violating attempts roll back atomically - no claims changed, no audit row written, no outbox row enqueued.
3. Outbox intents stage at commit but do not fire inside the database transaction; an external worker (the polling `OutboxWorker` in `morpholog-outbox`, with `StdoutDeliverer` as the canonical concrete deliverer) is the only path that delivers them.

These hold for every worked example under [`examples/`](../examples/). In-memory proofs live in [`crates/morpholog-examples/tests/`](../crates/morpholog-examples/tests/); the durable, PostgreSQL-backed proofs live in [`crates/morpholog-postgres/tests/`](../crates/morpholog-postgres/tests/).
