# Embedding Morpholog

A Morpholog programme is a `.morph` file. The kernel reads it, validates it, runs transformations against it, and explains its rejections. Everything stable an external system needs to drive that loop - input contract, request shape, response envelope - is reachable through the `morpholog` CLI. No Rust toolchain, no FFI, no generated client required. A subprocess and JSON; a generated Python client when you want one.

This document is the public contract. What it pins is what an embedder can rely on; what it deliberately leaves open is reserved for later, when a worked example forces the shape.

## The integration arc

`.morph` is the truth. The schema, the request, and the response are projections of it.

```
                .morph file
                    |
                    v
        +-----------+-----------+
        |                       |
        v                       v
   morpholog schema       morpholog propose / explain
   (input contract)       (commit / rehearse)
        |                       |
        v                       v
  embedder validates       embedder parses
  / generates forms        the JSON envelope
```

The embedder asks `morpholog schema <file> <transformation>` for the JSON Schema of the transformation's argument object. For the transformations whose parameters all resolve to unambiguous scalar kinds (`Subject`, `Decimal`, `Decimal[U]`, `Date`, `Timestamp`, `Duration`, `Bool`) or collections of them, it sends that shape to `morpholog propose --args-named` to commit (or to `morpholog explain --args-named --json` to dry-run and diagnose). For the corner cases the named codec cannot decode unambiguously - `Polymorphic`, `Unconstrained`, `Ambiguous`, and opaque `Collection` parameters - it falls back to `--args` with the tagged `EvalValue` codec. The named codec's refusals are documented below alongside each pointer to `--args`. Between transitions, `morpholog inspect claims --predicate` reads governed state back - decoded by declared field name under `--named` - so the next transition can be built from claims the embedder did not itself mint. On day zero, `morpholog init` provisions the schema from the binary itself. The embedder parses the JSON envelope on stdout. None of that requires Rust. The `.morph` source is the single source of truth; everything else is derivable from it.

## The argument codecs

`propose` and `explain` accept arguments in one of two codecs. Exactly one of `--args` or `--args-named` must be supplied; Clap enforces this at parse time.

### `--args-named` (embedder-facing)

A JSON object keyed by parameter name with **bare** values matching the schema:

```bash
morpholog propose trade_lifecycle.morph capture_trade \
    --actor 018f-... \
    --args-named '{
        "trade":"018f-...","commodity":"oil",
        "direction":"buy","version_id":"v1",
        "quantity":"100.5","delivery_period":"2026Q3",
        "captured_on":"2026-05-29","price":"45.20"
    }'
```

Accepts the subset of transformations whose every parameter resolves to one of `Subject`, `Decimal`, `Decimal[U]`, `Date`, `Timestamp`, `Duration`, or `Bool`. Where the schema cannot give an unambiguous scalar kind, the codec refuses with an error pointing at `--args`. Per-kind behaviour:

- **`Subject`** - any JSON string. `Subject` is Morpholog's only primitive noun and carries both minted entity identifiers and domain symbols (commodity codes, period names, account codes, direction enums); the codec mirrors the kernel's opaque-subject model and does not enforce a format. The `#` of a rule's `#buy` is how a rule writes a subject, not part of it: send `buy`. `"#buy"` is another subject, which no such rule matches; `propose` and `explain` say so on stderr for a single act, and decide it as sent. `new Subject()` receives an opaque fresh subject from the execution environment: the shipped runtime supplies UUIDv7, and the kernel imposes no representation. Externally supplied Subjects can be anything. Embedders that want UUID validation for a specific parameter layer their own constraint on top in their pre-flight schema.
- **`Decimal`** - JSON string validated against `^-?(0|[1-9]\d*)(\.\d+)?$` (the same pattern the schema emits). Leading `+`, leading zeros, trailing dot, scientific notation: rejected. The CLI matches the schema exactly, on the tagged `--args` codec too, and holds a decimal as written: at most 28 fractional digits, with an unsigned, unscaled coefficient smaller than 2^96. A text past that is refused on every route, never rounded. A supplied decimal keeps the scale it was written with: `30.0` is stored, audited and hashed as `"30.0"`. Kernel equality ignores scale, so `30.0 = 30` holds and a retract written `30` removes a stored `30.0`, with `audit verify` replaying consistent. A figure the kernel computes keeps the scale decimal arithmetic gives it, which need not be the text supplied (`30.0 * 1` and `30.0 + 0` read `30.0`; `round(x, 1)` is the one normalising form and reads `30`). An embedder that needs a scale-independent payload hash defines one canonical decimal encoding and applies it when producing and when verifying the payload; Morpholog's own audit hashes keep the recorded text.
- **`Decimal[U]` (unit-tagged)** - the SAME bare decimal string as `Decimal`. The declaration fixes the unit, so the wire never carries it (sending it would create a second source of truth); the schema property adds `x-morpholog-unit` and names the unit in the description. The tagged `--args` codec is the self-describing exception: `{"type":"quantity","value":{"amount":"25000","unit":"USD"}}`.
- **`Date`** - JSON string parsed as an ISO-8601 civil date (`YYYY-MM-DD`).
- **`Timestamp`** - JSON string parsed as an RFC 3339 instant (`2026-10-24T14:00:00Z`). Zone-less UTC by design: local-time interpretation is admitted as claims, never assumed by the runtime.
- **`Duration`** - JSON string in ISO-8601 exact time units, as the schema's pattern states: an optional `-`, `PT`, then hours, minutes and seconds in that order, in capitals, with a fraction of at most nine digits on seconds only (`PT6H`, `PT1H30M`, `-PT0.5S`). Calendar units (months, years), lowercase designators, fractional hours or minutes and a friendly form like `1h 30m` are refused, on every route. It is written back in one spelling (`PT90M` reads back `PT1H30M`).
- **`Bool`** - JSON boolean.
- **`Collection`** - a JSON array, decoded item by item against the element kind inferred from how the parameter is iterated (`for` / `forall`): a collection of subjects accepts `["acct_a", "acct_b"]`, a collection of amounts accepts an array of decimal strings, and so on. A collection whose element kind the model never observes (iterated with a binding used at no kind-bearing position, or passed only to a `Collection`-declared predicate argument) stays opaque and is refused here - send it via `--args` with the tagged `EvalValue` codec.
- **`Collection(slot: Decimal, price: Decimal[GBP])`** - declared rows: a JSON array of objects, one per row, with exactly the declared fields, each in its own kind's encoding above: `[{"slot": "1", "price": "60.00"}, {"slot": "2", "price": "55.10"}]`. A row that is not an object, a field missing or unknown, and a value of the wrong kind are each refused, naming the parameter, the row (counted from 0) and the field. The whole list is one act: every row is admitted or none is. A thousand or so rows is an ordinary act, unless a rule compares the rows with each other: its cost grows with the pairs (#965). On `--args` a row is the tagged collection of its values in declared order. `examples/28_published_prices` is the worked example.

  **Do not use a list where two rows may change one figure.** Every row reads the record as it was when the act began, so no row sees what another did. Take a stock item of 15 and a list that splits off 4 to one shelf and 4 to another. Each row works out 15 - 4 and writes 11. The two results are equal, so nothing refuses them, and the record now holds 11 + 4 + 4 = 19. Had the rows taken 4 and 5, a `unique by` on the item would have refused the act. Send one act a row through `transact` instead: each act sees the ones before it, and all are kept or none. `morpholog check` gives a hint (`rows_change_one_figure`) where a loop works out a claim's new figure from the stored one and from the row, and it names what two rows must agree on for one change to be lost. It cannot know that your caller never sends two such rows, or that an invariant of yours would refuse the result. A list is still right where the caller never names one item twice: have the loop `emit` an intent naming only the item, and the act is refused at a second row for it.
- **`Polymorphic`** / **`Unconstrained`** / **`Ambiguous`** - refused. The schema does not give a single unambiguous kind, so the named codec cannot choose one safely. Declare the parameter's kind (`flag: Bool`) where the body gives it none, or use `--args` with the tagged `EvalValue` codec for these parameters.

Strict beyond the kind check. Missing required keys, unknown keys, wrong JSON types (`true` where a Decimal is expected, etc.), and `null` values are all rejected before any database work. Each error names the parameter, the expected kind and the actual shape. On the one-shot commands it ends with a pointer at the schema subcommand, for the person who typed the path. A session or a service never adds that: its caller cannot run the command, and the file is the server's.

### `--args` (implementer-facing)

A JSON array of adjacently-tagged `EvalValue`s, exactly the wire shape the kernel uses internally:

```bash
morpholog propose trade_lifecycle.morph capture_trade \
    --actor 018f-... \
    --args '[
        {"type":"subject","value":"018f-..."},
        {"type":"decimal","value":"100.5"}
    ]'
```

The full codec, faithful and unambiguous. Use this when the schema cannot narrow a parameter's kind (the `--args-named` refusals above), when sending an opaque collection (one whose element kind the model does not observe), or when the embedder genuinely wants the lower-level codec.

Both codecs decode through one shared function so the `propose` and `explain` paths cannot drift on what counts as a valid input.

## The output envelopes

### `morpholog schema`

Output is a JSON Schema (Draft 2020-12) for the transformation's argument object. No `--json` flag - the output is JSON by definition. The schema is what the embedder validates request bodies against, generates form fields from, or derives typed client models off.

`morpholog schema <file> --intent <IntentType>` emits the same shape for an emitted intent's **payload** instead of a transformation's arguments - the contract a deliverer uses to decode an outbox row (or a `propose` outcome's `emitted_intents`) by name rather than by hand-coded position. Intent arguments are declared with explicit kinds, so the payload schema is a direct projection of the declaration. Exactly one of a transformation name or `--intent <Type>` is supplied. Unknown intent exits non-zero with the empty-stdout / `error:` on stderr contract.

**Positional order: `x-morpholog-arg-order`.** Both the transformation-argument and intent-payload schemas carry an `x-morpholog-arg-order` extension: a JSON array of the parameter / field names in declaration order. This is the contract for anything positional - decoding a tagged intent payload array, or building the tagged `--args` codec. `required` happens to list the same names, but it is the JSON Schema validation keyword (semantically a set), so a consumer that needs the order reads `x-morpholog-arg-order`, never the incidental array order of `required`.

Shape:

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "title": "capture_trade",
  "type": "object",
  "additionalProperties": false,
  "required": ["trade", "commodity", ...],
  "x-morpholog-arg-order": ["trade", "commodity", ...],
  "properties": {
    "trade": { "type": "string", "description": "..." },
    ...
  }
}
```

Per-kind property fragments are documented in `morpholog-core::schema`'s rustdoc; the same fragments are reused as `anyOf` alternatives for `Ambiguous` parameters.

**Where the contract comes from.** A parameter may declare its kind: `cancel_order(order, force: Bool)`. The declaration is the contract. It is the least the contract says; the body may say more (`Any` declared and used as a subject is `Subject`; `Collection` declared keeps the element kind a loop infers). A collection may also declare its rows, `prices: Collection(slot: Decimal, price: Decimal[GBP])`, and then the fields' names and kinds are the contract; the names a loop gives them are its own. The kernel holds the argument to a declared kind before the body runs. Another kind is `kernel_error` with the kind `argument_kind_mismatch`, a row of another shape is `argument_row_mismatch`, and nothing is written. A parameter with no declaration is inferred. Validation observes every position it reaches in the body (a claim slot, a comparator, an arithmetic operand, an emitted intent, a loop, a definition call), and the kinds it was used as are its contract: one concrete kind, or `Polymorphic`, `Unconstrained`, `Ambiguous` or `Collection`. A flag tested only by `require allow = true` reaches no such position, so it is `Unconstrained` unless declared. A declaration supplies a missing kind. The generated client carries subjects, decimals, dates, timestamps, durations, booleans and quantities, and a collection whose items are one of those: its request model types it as a list (`called_accounts: list[str]`) and encodes it item by item. Declared rows become a frozen dataclass of their own, named for the act and the parameter (`prices: list[PublishPricesItem]`), so a type checker sees every field. Any other parameter kind is refused by the generator, declared or not. `values.encode_named` is the scalar codec, so an `args_named` built by hand for `propose` encodes a list one item at a time, as the request models do. The schema, the named codec and the generated client are three projections of that one contract, read off the validated programme, never re-inferred. The tagged `--args` codec is decoded as written; it does not check the values against the contract. The kernel does, on whatever it admits: a value of another kind than its claim or intent field declares is `kernel_error` with the kind `claim_kind_mismatch` or `intent_kind_mismatch`, and nothing is written.

A note on `Subject`: the schema describes `Subject` as `{"type": "string"}` with no `format`; why is under the named codec above.

Exits zero on success; non-zero on parse, validation, or unknown-transformation. The schema output stream is empty on any error path.

### `morpholog propose`

Without `--trace`, stdout is the `PgProposalOutcome` JSON directly:

```json
{
  "status": "committed",
  "transition_id": "0192-...",
  "actor": {"type":"subject","value":"..."},
  "asserted_claims": [...],
  "new_claims": 3,
  "retracted_claims": [...],
  "emitted_intents": [...],
  "drawn_subjects": ["0192-...", "..."]
}
```

`drawn_subjects` is the subjects the act drew from `new Subject()`, in draw order, as its audit row records them, and an empty list when it drew none. A caller that needs the id of what it just created reads it here, without a second read. It is a list of draws and nothing more: a draw that reached no admitted claim is still listed, and the first entry is not "the record created" by any rule. To know which claim holds a drawn subject, read `asserted_claims`. A rejected outcome carries none.

`new_claims` is how many claims the record holds that it did not hold before the act. `asserted_claims` lists every claim the act admitted, and some may change nothing: one already held, one given twice, one retracted and admitted again in the same act. `new_claims` leaves those out, so a caller who sends a whole day's figures again learns whether anything in them was new. It does not count what was removed: an act that only retracts has `new_claims` 0 and its removals in `retracted_claims`.

or:

```json
{
  "status": "rejected",
  "reason": "...",
  "rule": "<the refused rule>",
  "witness": [{ "var": "...", "index": 0, "value": { "type": "...", "value": "..." } }],
  "compared": { "op": "<=", "left": { "type": "decimal", "value": "..." }, "right": { "type": "decimal", "value": "..." } }
}
```

A refusal at an `or` of comparisons, such as `before <= cap or after < before`, has no single comparison to blame. It carries `compared_branches` instead: a list of the same `{op, left, right}` objects, one per branch, in branch order. A refusal never carries both; the schema, the generated client and the rejection log each refuse one that does. A rule written as an `or` keeps its figures, and there is no need to rewrite it as one comparison to get them back.

`rule`, `witness` and `compared` are each present when the refusal has one: an unnamed gate has no `rule`; a witness is absent when no bindings were captured; `index` is there only for the variable of a loop over a list, and is the item's place in it, from 0 (when a named condition's own parameter has that name and another value, the name is there twice, and only the loop's has an `index`); `compared` is absent when the part of the rule the diagnosis blames is not a comparison, or its evaluation did not complete; `compared_branches` is present only for an `or` whose every branch is a comparison that evaluated. What each holds is under `inspect rejections` below, where the same fields sit on the row. Keep witnesses as a list. If you index them, use both `var` and `index`; a name alone can identify two different bindings.

A refusal by a named gate also carries `related_parameters`: the act's parameters the gate's expression reads, directly or through the `let`, `bind` and `for` statements before it, in parameter order. `require within_limit: ApprovalLimit(doc, limit) and amount <= limit` names `doc` and `amount`, not a `memo` the gate never reads. A form can show the refusal beside those inputs without a table from rule to field that goes stale when a rule is renamed. It is a static dependency, not a verdict on which input is wrong: the gate may refuse because the state changed, and the test of an `if` that leads to the gate does not count. It can be empty, for a gate over the state alone, and it is absent for an invariant and an unnamed gate. Every route that prints a refusal carries it: `propose`, with `--trace` and `--explain-on-reject`, a `--batch` row, `transact`, and the session's and `serve`'s answers. An explanation's gate verdict carries it too, from the same walk, so a preview through `explain` names the same parameters a proposal would: mark them as read by the refusing rule, not as wrong. An invariant's verdict never carries it, even when the invariant shares the gate's name. `inspect rejections` does not.

With `--trace`, the envelope wraps the outcome and adds the per-statement trace:

```json
{ "result": <PgProposalOutcome>, "trace": [...] }
```

A kernel error under `--trace` (a transformation that raised `EvalError` mid-execution) carries an `errored` shape inside `result`:

```json
{
  "result": { "status": "errored", "error": "..." },
  "trace": [...]
}
```

The traced and untraced envelopes are intentionally asymmetric; the embedder should decide at request time which it wants, not auto-discriminate.

**What settles a proposal is what the binary prints on stdout, not its exit code.** It prints one of three things:
- a committed or rejected envelope (exit `0` or `1`);
- an error object, `{"status": "error", "code": ..., "error": ...}` (`request_error` in the schema), for every failure it knows did not commit: a programme that does not parse or validate, an unknown transformation, arguments that do not decode, a failed connection, a database error before anything was recorded, a rejection that could not be recorded. The code is one of the proposal-row codes below; `not_committed` means no proposal commit became durable. Exit `1`;
- the same object with `commit_outcome_unknown` when COMMIT failed without a server verdict. Exit `3`: read the record before re-submitting.

Anything else - nothing on stdout, output that does not parse, a crash, a signal, a usage error (exit `2`) - means the binary could not say what happened, so treat the outcome as unknown. The process may have died after COMMIT was sent. A reader that closed stdout ends the binary with `141`, as a pipe's writer ends; that too leaves the outcome unknown, since the commit may have landed before the receipt failed to write. The prose on stderr is for a person; never parse it. The generated client applies exactly this rule: `MorphologRequestError` only for a published code other than `commit_outcome_unknown`, and `MorphologOutcomeUnknown` for everything else, a client-side timeout included.

**Exit `1` covers answers that need opposite responses.** Either the rules refused the act, and sending it again changes nothing; or another transaction got in the way, nothing was decided, and the same act should be sent again. A wrapper that reads only the exit code reports a lawful act as forbidden, and only when two requests overlap, so tests that send one at a time never show it. Read stdout first:

```bash
reply=$(morpholog propose rules.morph "$act" --args-named "$args" --actor "$actor" --database-url "$DATABASE_URL")
case "$(jq -r '.code // .status' <<<"$reply")" in
    committed) echo "done" ;;
    rejected) echo "refused by $(jq -r .rule <<<"$reply")" ;;
    serialization_failure|deadlock_detected) echo "send the same act again" ;;
    *) echo "no decision: see the table below" ;;
esac
```

The proposal-row codes, which `propose`, `propose --batch`, `transact` and the session share (`propose_error_code` in `schema --result` is the source):

| Code | What happened | Re-submit |
|---|---|---|
| `invalid_request` | The request is incomplete or unreadable: no transformation or actor, a malformed batch row, an empty `transact`. | After fixing it. |
| `unknown_transformation` | The programme declares no transformation of that name. | After fixing it. |
| `invalid_arguments` | The arguments do not decode against the transformation's parameters. `parameter` names the one request key at fault when there is one: the parameter whose value was refused (a collection element or a row names its parameter), a missing one, or a single unknown key. It is absent for a tagged `args` body, for several unknown keys at once, and for a refusal outside the argument codec, and no other code carries it. It says where decoding failed, never why a rule refused a valid value: that is a rejection, with its `rule`. | After fixing them. |
| `actor_assertion_unauthorised` | The actor is restricted and this login holds no authority to assert it. | Once the authority is granted. |
| `kernel_error` | The proposal could not be decided on its data, for example arithmetic out of range. `kind` names which (`arith_out_of_range`, `claim_kind_mismatch`, `division_by_zero` and the rest of `kernel_error_kind` in `schema --result`), and no other code carries a `kind`; match on it, never on the message. | After fixing the data. |
| `duplicate_intent` | The outbox already holds an intent with this idempotency key. Not expected: an act that emits one intent twice is refused, with kind `emit`. | Not as is. |
| `serialization_failure` | A concurrent transaction conflicted (SQLSTATE 40001). | As is. If it recurs, look at contention, transaction length and read footprints. |
| `deadlock_detected` | PostgreSQL broke a lock cycle by aborting this transaction (SQLSTATE 40P01). | As is. If it recurs, look at the order in which transactions take their locks: two acts whose rows name the same things in different orders can meet here, and sending rows in one fixed order avoids it. |
| `not_committed` | Nothing became durable: the programme did not load, the connection failed, the database refused, or a rejection could not be recorded. | Once the cause is fixed. |
| `commit_outcome_unknown` | COMMIT failed without a verdict from the server (exit `3`). | Only after reading the record. |

Every code but `commit_outcome_unknown` means nothing was recorded.

Choose the binary your application runs: set `MORPHOLOG_BIN` per project, and keep versioned binaries side by side (see `docs/install.md`). The generated `open_client()` and `open_session()` check it once, immediately before the first call: a binary of a version the package does not work with, or a programme file whose rules are not the ones it was generated from, is refused by name, so version skew shows up at the start and not as contract drift in the middle of an error. The check reads the version and the rules hash the binary reports (`hash_report` for the one-shot client, the ready line for a session). A 0.0 client works only with the version that generated it. From 0.1.0 a client names the first release of its minor series and works with every patch of it, so a patch needs no new client, and going back a patch needs none either. To rule out an earlier patch, because of a defect say, set `MORPHOLOG_MIN_VERSION=0.1.2` for the deployment: an older binary is then refused. It can only ask for more than the client does, and a client constructed without a version does not read it. A one-shot binary from before `hash` reported a version is refused as older than the client, without a version to name. It detects deployment skew at first use; it does not protect against a binary or file replaced under a client already checked. The check keeps the report it read, and the first `hash()` on the client returns it without a second spawn. `MORPHOLOG_BIN` selects which binary runs; a deliberately mismatched pair is run by constructing `Morpholog` or `Session` directly without either pin, which checks nothing. A client that subclasses either passes the same pins by name: the constructor parameters `expected_version` and `expected_model_hash` are part of the pinned client surface, held by a test in the template suite. A binary that cannot start at all (a mis-set `MORPHOLOG_BIN`) raises `MorphologError` from every method, never a bare `OSError`.

A rejected envelope carries `rule`: the refused rule's stable identifier - an invariant's name, or a named gate's. Hold that, not `reason`. The reason string is prose for a human and includes rendered expression text, so anything asserting on it breaks the moment a rule is reworded; `rule` is the author's own name and does not move. The key is **absent** for a gate with no name, never filled with the expression, so a value read from `rule` is always safe to compare.

On a single-proposal rejection whose reason names an invariant declared in the source, stderr carries a courtesy line locating the rule (`rule at <file>:<line>:<col> (<name>)`). It is for the human at the terminal, not the integration: parse stdout only. Batch mode never prints it - receipts are the whole contract there.

### `morpholog inspect rejections`

Refused proposals, newest first, as `rejection_row` objects: the transformation and its arguments, the actor, the refusing rule (`kind` + `rule` + `invariant_version`), the reason string, and `witness` - the values the refused rule was reading.

`witness` is **absent** rather than empty when no bindings were captured (an invariant the kernel could not pin to one case; a gate refusal recorded before migration 024), and for rows written before the column existed; absence means "not captured", never "captured nothing". `invariant_version` is absent for the gate kinds. A gate's witness, on the row as on the `rejected` envelope and on `explain`'s gate verdict, is the bindings in scope at the part of the gate the failure walk blames: the transformation's parameters, what earlier `bind` and `let` statements bound, and what the conjuncts before the failing one bound, under the first context that survived them. It is the context the diagnosis was made in, not every way the gate could have held, and a gate that fails on its first claim carries the bindings it started from. The actor is never among them; every envelope and row carries it apart. What the rule compared is `compared`, beside the witness on the same envelope, row and verdict, for a gate and for an invariant alike: `{"op": "<=", "left": <value>, "right": <value>}`, the operator as the source spells it and the two operands evaluated under the bindings the diagnosis stopped at, in the value codec. It is present when the part of the rule the diagnosis blames is a comparison or an equality and the two values fail it; absent otherwise. Absence is not evidence that nothing was compared: it says the diagnosis supplied no comparison, because it blamed a missing claim or a negation, because the comparison sits where the walk does not descend (under a `sum`), or because its evaluation in the diagnosis did not complete, which a test treats as an inconsistency and a reader should too. Rows written before migration 024 carry no gate witness, and rows before 025 no `compared`. The embedder that wants "risk 152,000 exceeds 97,911" prints `left`, `op` and `right`; it does not reproduce the rule's arithmetic.

**This is an operational floor, not a ledger.** Writes happen after the rollback, on the pool, at-most-once - a storm or a failed insert can leave a refusal unrecorded, and nothing repairs it. Audit remains the only legitimacy-grade record. Read a row as a lead to follow, never as proof of what did or did not happen; a persisted witness inherits exactly the same standing as the row carrying it.

Sizing, measured on a five-argument claim: a witness is roughly 700 bytes and about two thirds of a row's variable payload, so a hundred thousand refusals carry on the order of 70 MB of witness data. Default-on, with no flag - the whole value is being able to review a refusal after the process that saw it has gone.

### `morpholog inspect coverage --json`

Which rules have done work over the recorded history, as a `coverage_report`. Each transformation's `refusals` says what refused its proposals: one entry per `kind` (`require`, `bind`, `emit` or `invariant`) and `rule`, counted from the rejection log, summing to `proposals_refused`. For a gate, `rule` is its name, or its rendered expression if it had none; the log does not record which, so name a gate (`require in_force: ...`) to give it a stable identity in this report. A transformation never refused has neither field.

The report reads the whole database's history by name. On a database several programmes write to, a transformation another programme shares a name with counts that programme's transitions and refusals too, and a name the supplied programme does not declare is flagged `not_in_programme`, which says only that: not that another programme owns it, nor that it was renamed. Likewise an invariant refusal counts for today's invariant of the recorded name, which does not prove today's declaration did the refusing. The prose report lists the undeclared names in a section of their own.

`refusals` is new in this release. A client generated before it refuses a report that carries the field, by design, so regenerate the client; it still reads a report in which nothing was refused.

### `morpholog inspect guarantees --json`

What the programme makes impossible, one entry per invariant, generated ones included, in the programme's order: `invariant`, `rule` (the body as this binary renders it), `forbids` for a `not(...)` rule, and `from` for a rule generated from a declaration clause. A clause that does not apply is absent, never empty. It is a bare array, `guarantee_array` in `schema --result`, and the generated client's `guarantees()` returns it typed, with `from` as `from_clause`. It covers invariants only, so a gate on one transformation is not in it. The rule text is the formatter's, so a page generated from it and committed byte-exact can change when the binary does, with the programme unchanged.

### `morpholog explain --json`

Stdout is the `Explanation` JSON: the verdict (admissible or rejected), the gate that failed, the directly-missing claims, or the violated invariant. Without `--json` the same structure renders as claim-shaped prose.

Read-only. Exit code is always zero on a parsed-and-validated programme, whether the verdict is admissible or rejected; explaining is answering a question, not taking an action. Only operational failures exit non-zero. So exit zero means the explanation completed, never that the act was admissible: read `verdict`, which is the string `admissible` or an object under `rejected` carrying the kind, the rule and the diagnostics.

`explain` is the second verb after `propose`, not a debugging aid. It evaluates the same rules against the current state and commits nothing; a rejection names the failing rule, the bindings it was judged under (`witness`) and the two values it compared (`compared`), from the same walk the refusal makes, so a dry run and a refusal name the same case. An agent, a risk engine or an operator's tool asks it "would you permit this, and if not, why" before acting; a property test submits hypothetical acts against one live database without resetting it between cases, because nothing it asks changes the state. Two things it is not. It does not authorise the login, below. And it is a rehearsal, not a reservation: it reads a snapshot, and a later `propose` is its own transaction against whatever the state is then, so an admissible answer is not a promise that the commit will succeed.

**Every gate that fails, not only the first.** An act is refused by the first gate that fails. When that is a `require`, or a `bind` that found nothing, the explanation carries `also_refused`: the act's other gates that fail on the same state and arguments, in the order the act meets them, each with its own witness and compared values. A gate that fails for two rows of a list is there twice, and `index` in the witness says which row. So a form can show every problem at once.

- After a `require` that fails, the act is read on. After a `bind` that finds nothing, the rest of its block is not, because it may use the names the `bind` would have given; the next row of a loop is. A block that ends this way inside an `if` ends the block around it too.
- A statement that raises an error, such as a division by zero, ends its block in the same way.
- A `require` on the length of a time window also limits how many `periods(...)` the act may lay out. When it fails, its block is read only as far as the next statement that lays them out.
- Two entries may have one cause, and mending all of them may not be enough: a rule on the record is checked only once every gate holds. A refusal by such a rule has a list of its own, below. A repeated `emit` has none.
- The list holds at most 100 entries. When it is full, or an error or a refused time window left part of the act unread, `also_refused_cut` is `true`. It says that something was not looked at, not that there is more to find.
- With `--acts`, the refused act has the list. The acts after it are not judged.
- Only an explanation has it. `rejected`, the rejection record and evidence packs name the deciding gate alone, as before.

The `explain` grant permits inspection of later gates even when an earlier gate refuses. Additional witnesses and compared values may therefore be revealed. An ordinary `require`, including an authority check, does not hide later diagnostics from a caller with this grant.

A client generated by v0.0.25 or earlier refuses an explanation with the list as unknown, so regenerate it.

**Every case that breaks a rule, not only the first.** A run of margin calls is refused because ten accounts are short. When a rule on the record refuses an act, the explanation carries `broken_cases`: the cases that rule fails for, each with what failed in it, and `broken_in_all`, how many there are.

```json
"broken_cases": [
  { "case": [{ "var": "account", "value": { "type": "subject", "value": "acct_1" } }], "compared": { ... } },
  { "case": [{ "var": "account", "value": { "type": "subject", "value": "acct_2" } }], "compared": { ... } }
],
"broken_in_all": 2
```

- The first case is the one the refusal names. Its `witness` and `compared` are the ones outside the list.
- `case` says which case it is: every name the left side of the rule binds. Use it, and not `witness`, to tell two apart. A rule that calls a named condition has that condition's names in its witness, so two accounts that hold the same amount have the same one.
- The list holds the cases this act was checked for. A case that was broken before, and that the act does not touch, is not there. A rule that `check -v` says is checked whole lists every case that breaks it, old ones too.
- It is about the rule that refused. Another rule may be broken as well, and is not looked at.
- At most 100 are listed, and `broken_in_all` counts them all.
- Only a rule written with `implies` or `forall` has cases. Any other has no list.
- With `--explain-on-reject`, a refused act costs one more read, and one that commits costs nothing. `rejected`, the rejection record and evidence packs name the one case, as before.

A client generated by v0.0.26 or earlier refuses an explanation with this list as unknown, so regenerate it.

The `--actor` you give takes part in the rules as `actor`, but `explain` does not check that the login running it may assert that actor (see "Restricting who may assert an actor"). `propose`, `transact` and the session's `propose` do. So an admissible verdict from `explain` does not mean this login's proposal would be accepted.

A rule that reads `decided_at` is judged at the start of `explain`'s own read transaction, the one its state is read in, as a proposal is judged at its transaction's start; `transition.decided_at` says which instant that was, and the prose prints it. It is an input to that answer, not a promise: a proposal sent after it starts its own transaction, later, and a deadline between the two decides it differently. No caller supplies the instant.

Stated once, for a loop that acts on the answer: an admissible `explain` is permission to attempt the governed act, not an authorisation. It does not check the actor-assertion policy, it holds no snapshot or lock past its one read, and it does not guarantee that a later `propose` of the same act commits, because that proposal is its own transaction against whatever the state is by then. The same holds through the session (`{"op": "explain"}`, below), which runs the same read and the same kernel.

**Several acts as one decision.** `explain FILE --acts PATH` (`-` for stdin) takes the acts `transact --acts` takes, decoded and checked the same way, and answers `{"acts": [explanation, ...]}`: each act judged against the state the admissible acts before it would leave, ending with the first that is not admissible. It is a dry run of a declaration followed by the act that relies on it. One read-only snapshot and one decision time serve every act, so every `decided_at` in the answer is the same instant. Nothing is written: no claim, audit row, rejection row or outbox row, and a subject an act draws exists only in the answer. An empty or malformed batch is the error `transact` gives it. The answer is the kernel's verdict over the sequence, nothing more: like `explain`, it checks no actor policy, and a later `transact` has its own transaction, time and state, so it can decide differently. The session's `{"op": "explain_acts", "acts": [...]}` and the client's `explain_acts(acts)` give the same answer.

### `morpholog check --json`

The authoring gate's machine-readable shape, for an embedder (or its authoring AI) that wants findings as data rather than rendered carets. Stdout is one object:

```json
{
  "file": "model.morph",
  "diagnostics": [
    {
      "severity": "error",
      "code": "undeclared",
      "subject": { "kind": "invariant", "name": "cap" },
      "message": "undeclared predicate `Ghost` referenced in invariant `cap`",
      "file": "model.morph",
      "start": 412, "end": 447,
      "line": 19, "column": 1
    }
  ]
}
```

One entry per finding - parse errors, validation errors, and lints uniformly - with `severity` either `"error"` or `"hint"`. A finding with a source anchor names the `file` it points into, with `start`/`end` as byte offsets into that file and `line`/`column` 1-based. A finding with no source anchor has none of these. For a programme in parts, the top-level `file` is the manifest, `parts` lists its files in programme order, and each finding names its part. A clean programme emits an empty `diagnostics` array. Exit semantics match the plain form: `0` when nothing failed, `1` on any error, and `--strict` promotes hints to errors (in the JSON too). Without `--json`, the same findings render as ariadne caret blocks on stderr and stdout stays script-silent.

Match on `code`, never on the wording of `message`. A code keeps its spelling and its meaning across releases. New codes appear, so treat one you do not know by its `severity`. Everything refused while reading the source is `syntax_error`.

`subject` is the declaration the finding concerns, left out when there is none. `code` and `subject` together name a category of finding within a declaration, not one occurrence. A check that tolerates `bind_only_to_retract` in `drop_row` also tolerates the next one written there, so count them if that matters.

When parsing and validation leave a programme, the report also carries `invariants`: one entry per invariant in programme order, with the route this binary plans for it and the cases admission checks. `compiled` means SQL checks it inside the proposal's transaction; `interpreted` means the kernel does, and the entry carries the refusal that kept it out of SQL, a `kind` from a closed list and the `message` that `check -v` prints. `cases` is `bound` when the impact plan can bound every change the rule sees to the cases that change touches, and `whole` when some change checks the rule over the whole state, with `because` naming the one construct responsible as `check -v` prints it:

```json
"invariants": [
  { "name": "cap", "route": "compiled", "cases": { "kind": "bound" } },
  { "name": "fuel_is_known", "route": "interpreted",
    "cases": { "kind": "whole", "because": "`or`" },
    "refusal": { "kind": "construct", "message": "`or` is outside the compiled fragment" } }
]
```

Route and cases are independent dimensions:

| `route` | `cases` | What a touching change may pay |
|---|---|---|
| `compiled` | `bound` | SQL checks the touched cases |
| `compiled` | `whole` | SQL checks the rule over the whole state |
| `interpreted` | `bound` | the kernel checks the touched cases |
| `interpreted` | `whole` | the kernel checks the rule over the whole state |

`cases` is a property of the plan, not a promise about execution: a route may widen a bounded check on its own (a case the SQL cannot seek on, say), never the reverse. `whole` means some change may re-evaluate the entire rule, not that every change does: a change to the rule's other patterns may still get a bounded check, and one outside its reads leaves it untouched. What it means for a deployment is history: where the record already violates a whole rule, the changes that re-evaluate it are refused even when they introduce no new violation, where a bound rule refuses only the acts that touch the violating case. That is a cost and a consequence to know before promotion, not a mistake. Some rules are whole by nature, a count over the whole board or a limit over all positions, and rewriting one to earn `bound` would change what it says. The constructs that make a rule whole are `pre`, an `or` that decides the cases (two on the left side, one inside a condition the left side calls, or one whose branches bind no name in common), `xor`, membership, a value lookup, a conditional value, a sum over an expression, a defined call the plan could not follow, and a claim pattern that binds no case variable; `check -v` lists the whole rules under `invariant cases`. `bound` says a change is checked over the cases it touches, not that a case is one claim: the case-width hint fires only on a bound rule, when its case is every claim sharing one field and the predicate's uniqueness key also names another. The two answer different questions.

The field is present even when the run fails on a promoted lint or an `--against` finding, since there was still a programme to plan; it is absent only when parsing or validation left none, and an empty array is a programme with no invariants. There is no summary field: compiled, interpreted or mixed follows from the entries, and the generated client's `CheckReport.route` says which (`None` when there is no plan). The route belongs to the programme and the binary together, so a deployment that must stay compiled pins both the client's version and `route == "compiled"`; the programme's hash does not change when the route does.

### `morpholog check --against`

Two programmes deployed against one database share rows for any same-named predicate, and each escapes the other's gates: a guarded `register` in one file and an ungated registration in another are two write authorities over one persisted predicate. `check a.morph --against b.morph` (repeatable, one flag per deployed programme) reports every predicate `a.morph` admits or retracts that the other also admits or retracts, as a hint anchored on `a.morph`'s writing transformation, naming the other file, its writing transformations, and whether each carries a top-level admission gate (a gate inside a `for` is an iteration condition, not protection). Reads are never findings. A predicate both files declare with different fields is an error, anchored on `a.morph`'s declaration: claims are stored by name and position, so each programme would miss the claims the other admits. The number of fields, and the name, kind and unit at each position, must agree, and `Any` matches only `Any`. Names count because nothing can tell a renamed field from two that were exchanged. Each `--against` file must itself parse and validate (its own lints are not judged here; that is its own `check`); a failure there is an error naming that path, placed in that programme's file, which the finding's `file` names. The CI shape is `--strict` against every other programme in the deployment, which turns the hint into a failing exit. These checks are static and need no database, so they catch a conflict before any claim exists. The database, not the files, is the shared thing, and a census of which programme hashes have actually written a predicate waits on a deployment whose historic programme files are no longer all to hand.

### `morpholog check --database-url`

`check a.morph --database-url "$DATABASE_URL"` also checks the programme against the claims the database holds now. For each predicate the file declares, a stored claim with another number of fields, or with a field of another kind (a `Decimal[USD]` where `Decimal` is declared, or another unit), is an error anchored on the declaration, with the number of claims. No rule of the file could match such a claim. It reports as well whatever a proposal would be refused for: other fields than the database knows for the predicate, or claims whose fields nobody has named ([a programme must fit to commit](#a-programme-must-fit-to-commit)). A collection's elements are not looked at. A stored predicate that neither the file nor an `--against` file declares is a hint, and an error under `--strict`, so a strict run names every programme the database serves.

It judges the claims, not the indexes. The read plan `check -v` prints is the programme's, and with a database it says that provisioning was not checked: `provision indexes --check` is the gate for that. The provisioning check takes the reconciliation lock and needs a permission the writer role does not have. Keeping it separate keeps `check` fast, and runnable by either role.

It is a deployment preflight: it says before a deploy what every proposal would be told after it. It judges the claims current when it runs; a claim retracted earlier is not judged. The URL is never read from `DATABASE_URL`, so a plain `check` stays offline, and a `check` that passes with the variable set says on stderr that it compared nothing. The cost is one scan of the claims table, grouped in the database, with one row back per distinct shape. Findings are ordinary `check --json` diagnostics, and the generated client's `check(with_database=True)` passes the client's own URL.

When the check cannot reach the database, or this binary cannot serve it, `check --json` prints a `preflight_error` on stdout instead of its report, and exits 1. `provision indexes --json` and `migrate` do the same. Its `code` says why:

- `connect_failed`: no connection;
- `not_initialised`: no `morpholog` schema, so run `init`;
- `schema_behind`: migrations pending, so run `migrate`;
- `schema_ahead`: a newer binary migrated it, so run that binary;
- `schema_below_baseline`: a release before the baseline made it, so migrate it with that release first;
- `schema_record_altered`: the migration record holds a later version without one that comes before it, which no release writes, so investigate it rather than migrate.

The prose stays in `error` and on stderr. Nothing durable happened. `migrate` never prints `schema_behind`, since pending migrations are what it applies, and `migrate --check` reports a database behind, ahead or below the baseline in its own report. A failure after this first step has no code. The generated client raises `MorphologRequestError` with the code.

### `morpholog init`

Provisions the `morpholog` schema (claims, audit, outbox) in an existing database, from the canonical schema **embedded in the binary** - a binary-only deployment provisions exactly the schema its build expects, with nothing to vendor and nothing to drift. Day-zero only: if the schema already exists it refuses (exit non-zero, the remedy named), or reports `{"status": "already-initialised"}` and exits zero under `--skip-if-exists` - the flag for deployment entrypoints that may re-run. It never drops and never migrates; schema evolution is deliberately out of this command's scope.

### `propose --explain-on-reject`

With the flag, a business rejection's envelope carries an `explanation` field: the same structured account `explain --json` emits, computed against **the exact pre-state the gates evaluated** - one snapshot, not a propose-then-explain pair whose second read can describe different state than the one that refused. Committed envelopes are unchanged (no `explanation` field), exit codes are unchanged, and only business rejections are explained - kernel errors and serialization failures have no admissibility story to tell. Mutually exclusive with `--trace`.

### `morpholog hash`

A stable content hash of the programme's rules: SHA-256 over a *stable positional canonicalisation* of the parsed programme (deliberately separate from the formatter's evolving human-facing form, so equivalent surface sugar - a named claim pattern and its positional twin - shares one hash) - emitted as `{"hash": "sha256:<hex>", "morpholog_version": "<version>", "program": "<name>"}`. Because the formatter/parser round-trip makes that rendering canonical, formatting-only edits do not change the hash; and because comments do not survive canonicalisation, this is **rules-identity, not file-identity** - editing teaching prose leaves the hash alone, editing a rule does not. Record it as a `ruleset_version` in deployment metadata, generated-code headers, and evidence packs ("built against model hash X"). Only a valid programme hashes; parse or validation failures exit non-zero.

`morpholog_version` is what the generated client's pin check reads. A pin is the `hash` field alone, `morpholog hash f.morph | jq -r .hash` (or `hash().hash` on the client, whose `hash()` returns the whole report), never the whole output, which changes with every binary. The hashed encoding is frozen from v0.0.14, so the same rules hash the same under every later binary. Formatting and equivalent sugar keep the hash; replacing a wildcard with a fresh variable keeps the rule's meaning and still moves it, because the canonical programme changed. The pins then follow (check, hash, regenerate the client, update the pins, deploy), and history stays attributable because every commit records the hash of the programme that admitted it. A hint under `--strict` that asks for a respelling is therefore a decision about the deployed programme, not a lint to acknowledge: `--strict` is the CI choice to treat every hint as an error, and plain `check` still passes.

### A programme in parts

A programme too large to read as one file may be split into files that a `.parts` manifest lists, one path per line, in programme order; blank lines and `--` comment lines are allowed. Every command that takes a `.morph` takes the manifest in its place. The runtime reads the files as one text, so the programme hashes as their concatenation would, and splitting a deployed file into parts keeps its pins. Only the first file holds `program`; each file ends with a newline, closes every parenthesis it opens, and starts with a declaration at column 1, so nothing runs from one file into the next. Paths are relative to the manifest and stay beside or below it: an absolute path, a `..`, a symlink out of the directory, a file listed twice and a manifest inside a manifest are each refused. The hash names the programme, not its files: the record of which files were deployed is the deployment's own.

Two programmes may list the same part. That suits programmes with separate write ownership over one database that read the same records: with one file of shared declarations, each declares those predicates exactly as the other does, which `check --against` would otherwise have to catch. Each programme keeps its own hash and its own audit, and `check --against` still reports the predicates both write. The shared part must sit beside or below both manifests, so keep them in one directory. A part from another tree is copied in, so the files an auditor reads are the files that apply.

A variant of a programme is written the same way: a manifest that lists the base file unchanged, then a file of what the variant adds. An experiment with one more rule, or a stricter rulebook for one tenant, is then its difference and nothing else:

```text
shop.morph          the base: program shop, its predicates, rules and actions
small.morph         invariant deliveries_are_small: Stock(_, q) implies q <= 100
counted.morph       predicate Counted(item: Subject) and transformation count(item)

strict.parts        shop.morph
                    small.morph

audited.parts       shop.morph
                    counted.morph
```

Nothing is copied, so nothing drifts: a change to `shop.morph` is a change to every variant, and each variant's hash moves with it. Each is still one complete rulebook, hashed as the single file it stands for, and checked, deployed and pinned like any other. A variant can only add. To change a rule of the base, change the base, or stop sharing it; a variant that edited a copy would be a different programme, reviewed as one. A variant keeps the base's `program` name, so two variants in one database share their predicates as the paragraph above describes. And adding is not harmless by construction: a new invariant can refuse an act the base admits, and a new transformation is a new way to change the record.

### `morpholog schema --all`

The whole contract in one artefact, with top-level keys `program`, `hash`, `predicates`, `transformation_order`, `transformations`, `intent_order`, and `intents`: every transformation's argument schema and every intent's payload schema keyed by name for lookup, the declared predicate vocabulary (the same shape `inspect predicates` emits, for decoding claim args by field name), and the canonical model hash from `morpholog hash`. Declaration order is carried by the explicit `transformation_order` / `intent_order` arrays - the manifest-level analogue of `x-morpholog-arg-order` - because JSON object key order is never a contract; the keyed objects themselves serialise with sorted keys, so the whole artefact is byte-stable for CI drift-checking. One build-step call replaces N subprocess invocations and N artefacts. The single-shot forms (`schema <transformation>`, `schema --intent <Type>`) are unchanged and mutually exclusive with `--all`.

### `morpholog inspect claims --predicate`

The targeted read of governed state, for building a transition's arguments from claims the embedder did not itself mint (the in-force pointer after a correction, say). `--predicate <Name>` repeats; the result is only claims of the named predicates. Composes with `--as-of` for the historical equivalent - a `transition_id`, or an RFC 3339 timestamp resolved to the last transition placed in the audit order at or before it (`ordered_at`: when the transaction took its place, before it committed) - where it scopes the replay itself rather than filtering afterwards. The transition must be settled, as for the tail's `--after` below: while a transaction ordered before it is still open, the read is refused rather than answering one way now and another once that transaction commits. A timestamp is answered once no open transaction can be placed at or before it and the instant has passed; until then it is refused as `InstantNotSettled`. Deciding that moves the ordering clock, which is a write. Both forms run against the primary: settlement is read off the orders held open on the connected server, and a standby does not see the primary's, so it cannot tell a final prefix from one still being written.

`--as-of` is the record's own time: what the log held by then, in its order. A contract's effective dates are not that clock. They are ordinary fields on the claims: `effective by (keys) on (date)` gives the version in force on a date, and what had happened by a business date is the claims whose date field is on or before it, for example a `WHERE` on that column in the generated views. Together the two answer what was known by a commit about what was in force on a date.

Stdout is a JSON array of claim objects, each `{"predicate": "<Name>", "args": [<tagged values>], "asserted_in": "<transition_id>"}` - the same tagged-value encoding as the `--args` codec and intent payloads. An unknown predicate name yields an empty array, not an error: the claims table is the authority, not any one programme's vocabulary, so a typo is indistinguishable from a true zero by design.

**`asserted_in`** names the transition whose commit made the claim present. Admitting a claim that is already present leaves it alone; a retraction ends the claim's presence, and a later admission, even in the same act, begins a new one with that act's transition. Read now, it is the claims table's own column, recorded by the database: no audit leaf covers it, and `audit verify` does not check it, so someone able to write the claims table can change it without the audit log showing anything. Read `--as-of` a transition, it comes from replaying the audit history instead. What can be checked is that replay: find, in the ordered audit history, the transition that took the claim from absent to present. One audit row listing the claim is not enough, because an admission of a claim already present is recorded too. A client generated before this field refuses a claims read that carries it, so regenerate the client; the generated `open_client()` and `open_session()` already refuse a binary of another version.

**`--named <file.morph>`** decodes each claim's positional args into a bare named object - `{"predicate": "<Name>", "args": {field: bare_value, ...}, "asserted_in": "<transition_id>"}`, the read-side mirror of `--args-named` (same exactness rules: decimals, dates, timestamps, and durations stay strings; booleans are booleans; collections recurse). With `--named` the programme becomes the authority, in both directions: a *requested* `--predicate` the file does not declare is a hard error raised before any database read (the typo the bare read tolerates), and a *returned* claim whose predicate is undeclared, whose arity disagrees with its declaration, or whose field holds another kind than the one declared (a Subject `"2026-04-01"` where the file declares a Date), is a **hard error naming both sides** (programme/database skew) - never a silent skip, a conversion or an empty result. The kind is checked before it is dropped, so a client decoding the bare form never sees the mismatch. `check --database-url` reports the same skews for the whole database. Composes with `--predicate` and `--as-of`. Without `--named`, decoding by hand stays possible via `inspect predicates` and the tagged output above.

Selection stops at predicate granularity. Picking one subject's claims out of the result is the embedder's own filtering, and a predicate read returns zero or more claims - multiplicity is the caller's to handle, except where the programme's own invariants pin it (a singleton in-force pointer, say), which is exactly what licenses a simple lookup. Argument-level selection is `--where`, pinned below.

### A predicate's shape, once there is history

Do not add fields to a predicate that already has admitted claims. A claim keeps the arguments it was admitted with, and changing the declaration rewrites none of them. Rules of the new shape would not see the old claims: no pattern of the new shape matches a claim with another number of fields, so a gate looking for one finds none where the ledger holds one. So a programme that declares other fields [commits nothing](#a-programme-must-fit-to-commit). Exchanging two fields of one kind is refused too, though every pattern would still match: the rules would read the one who asked as the one who approved. A renamed field looks just like two that were exchanged, so a rename is refused until the schema's owner says it is one. Any change of the rules is fine. When an `Entry(order, qty, price)` later needs a bid and an ask, declare a sibling `Quote(order, bid, ask)` keyed by the same order and join the two in the rule that needs both. Existing entries stay valid; an entry without a quote is refused only where a rule says one is required. The [syntax sheet](surface-syntax.md) shows the shape as a parsed programme. Optional fields with a default for old rows, and a migration of claims to a new shape, are not supported, and each would need its own language and runtime support before the guide could describe it.

A predicate with no claims now may be given other fields, whatever the log holds. Close the old claims through a transformation first, have the owner declare the new fields with `provision baseline`, then deploy every programme that declares the predicate.

Adding or dropping a discipline is not a reshape. `unique by` and its siblings change the rules, not the stored claims, so `check --database-url`, which holds each stored claim to its predicate's fields, accepts the programme. Drop a `unique by` and the rule it generated goes with it: duplicates are admissible from then on. An index only that rule needed is reported `stale`, which fails `provision indexes --check` until `provision indexes --prune` drops it. The predicate does not have to be closed and declared again; that is for a change of fields.

### A programme must fit to commit

Claims carry no field names, and rules read them by position. A programme that declares a predicate with other fields than its claims have would miss them or misread them, and say nothing. So the database keeps the fields of each predicate (`morpholog.claim_fields`), and the programmes that declare exactly those (`morpholog.program_fit`). A commit is refused unless its programme is in the second.

The check runs by itself. The first proposal of a programme is compared inside its own transaction, after the actor is authorised, and the programme is recorded when that proposal commits. A proposal that is refused leaves no trace of the check. Later proposals read one row. Every route is held to it: a proposal, a batch, a traced one, a compensation, and a process of an older release that is still running, because the last word is a trigger on the audit log. A refusal is `not_committed`: no claim, no audit row and no intent was written. `explain` is refused the same way, since its answer would be about claims the rules cannot see.

| The new programme | Outcome |
|---|---|
| changes a rule, an act or a derived claim | commits |
| adds a predicate | commits, and the database learns its fields |
| renames a field or exchanges two | refused until the schema's owner declares it |
| changes the number, kind or unit of the fields of a predicate without claims | refused until the schema's owner declares it |
| does so for a predicate with claims | refused |

**A proposal never changes the fields that are known. The schema's owner does:**

```bash
morpholog provision baseline a.morph b.morph --database-url "$DATABASE_URL"
```

The files are read for the fields they declare. They are not approved to run. They must agree on every predicate they share, and either all of it is recorded or none. A claim that holds other kinds is always refused. Where claims exist and nothing proves they were written this way, as with a rename, it takes `--declare <reason>`. The reason, the login, the time and what was replaced stay in `claim_fields`. After a change every programme is checked again at its next proposal, so one with the old fields is refused from then on.

What holds is that no claim is committed in fields other than the ones the database knows. A proposal under way during a change aborts as a serialization failure if it wrote in the old fields. One that touched none of the changed predicates may still commit, as if before the change.

**After an upgrade from v0.0.24 or before.** Nothing recorded the fields until now, and the migration does not guess. Each claim's audit row names the programme that admitted it. If that is the programme that proposes, for every claim of the predicates it declares, its fields are taken as known and nothing needs doing. Otherwise the proposal is refused, whoever committed last, and the refusal names the hashes. Run `provision baseline` with every file that admitted the claims, old versions from your repository included. A programme whose own hash the release moved is in the same place, even if it is the only one the database ever had: no file gives the old hash, so it takes `--declare`. If some are lost, or two do not agree, find out which is right, then name that one with `--declare` and leave the other out. That holds too where they differ only on a predicate that has no claims now. Claims admitted before the record kept the hash of the rules always take `--declare`, since no file can be shown to have admitted them: name every version you have beside it. The hashes nobody showed are recorded too, and printed as a warning. It settles how the claims are read from then on, not what they meant before.

Proposals that conflict on a first check are tried again by the caller, like any other serialization failure. Where many new programmes share a database, start them one after another.

What this does not say:

- It is not authorisation. A programme that fits may still be the wrong one: one without its gates fits as well as one with them. Hold a process to the rules you chose with `--expect-hash`.
- It does not say that the record meets the new rules. `evaluate` and `rehearse` answer that.
- It protects against a mistake, not against a hostile login. The database believes what a process says its programme declares, and Morpholog says it truly. A login with the writer's role that sends its own SQL can record a programme that does not fit, whether or not the fields are known, as it can write a false claim. It cannot write either table, change known fields or remove the trigger. So give the writer's role only to Morpholog processes. The owner of the schema can do anything.

### `morpholog inspect audit` - the projector's tail

The blessed read for downstream projectors (forced by the first real one: an ETRM read side folding transitions into blotters and positions). Stdout is NDJSON - one committed transition per line, in the log's one order (below), each line an `audit_row` exactly as pinned in the `$defs` (transition id, transformation name, tagged arguments and actor, the invariants checked with their versions, asserted/retracted claims, emitted intents, `committed_at`, and - on every row the runtime writes - the `attestation` and the ordering fields). An empty tail is empty stdout, exit 0 - the poll loop's steady state. There is no `--limit` and no `--follow`: the poll loop is the projector's own.

**`--after <transition_id>`** resumes strictly after a previously seen transition - one opaque token, since every commit envelope, batch receipt, and audit line already carries one. An unknown id is a hard error naming it, never a silent restart from zero. A transition is refused as not settled while a transaction ordered before it is still open, which can happen just after its own commit envelope arrives: rows could still appear before it, so resuming after it would skip them for good. Retry once that writer finishes; a cursor that is accepted names a prefix that can no longer change.

**`--mentions <subject>`** keeps only the transitions that name the subject, as a tagged subject value at any depth, in their arguments, asserted or retracted claims, or emitted intents; a collection inside any of them counts, the actor column does not, and a subject is matched whole, never as a substring. The tail keeps its watermark and `--after` boundaries exactly: within them, only the matching transitions are returned, in audit order, so a filtered tail withholds and resumes as the whole one does, and `--after` may name any seen transition, matching or not. The row shape is unchanged. The cost is a walk: the filter runs in PostgreSQL before the page limit, with no index on the subject, so a sparse subject means scanning the eligible history to find it, (the index `provision indexes --history` builds does not serve it: for one entity's claim history at scale, read [its lookup](#history-views---history)), and an empty result hands back no new cursor, so a loop polling for a rare subject rescans what it already examined. It is an evidence-discovery filter for an investigation, not an incremental consumer and not a causal account: it finds the rows that carry an identifier, and says nothing about why. `inspect rejections` takes the same flag for the refusals, so the two commands together collect what the record admitted about a subject and what it refused:

```bash
morpholog inspect audit --mentions order_123 --database-url "$DATABASE_URL"
morpholog inspect rejections --mentions order_123 --limit 50 --database-url "$DATABASE_URL"
```

The first lists the committed transitions naming the order. The second lists the recorded refusals naming it, in their arguments, witness or compared values, with the rejection log's own caveat: an operational floor, recorded at most once after rollback, never a complete record of every refusal. The generated client carries both as `mentions=` on `audit`, `audit_named` and `rejections`; an empty subject is refused on every path.

**The resume is lossless, and the guarantee has a mechanism.** Every transaction that commits audit rows takes one place in a single order when it writes its first row: an `audit_order` drawn from a sequence, and an `act_ordinal` for each act within it, so a batch's acts keep their act order. The tail reads in `(audit_order, act_ordinal, committed_at, transition_id)` order. Order numbers are drawn in sequence but commits land in any order, so a writer still in flight can hold an order below rows a reader has already emitted. It holds that order under a transaction-scoped advisory lock, and the tail first reads the lowest order still held (`morpholog.audit_watermark()`), then takes its snapshot, and emits nothing at or above it. A row is withheld while an earlier order may still commit, never lost: the next invocation surfaces it. The watermark reads only the lock table, so it needs no view of other sessions and works the same on a managed host. It has limits an operator should know. A stuck writer, or a prepared transaction left unresolved, stalls the tail and checkpoints without losing rows; never roll a prepared transaction back just to free them. Any role that can connect can take an advisory lock in the same space, which can stall writers or the tail but never make it skip a row. And a backend whose client vanished holds its lock until PostgreSQL notices, so configure TCP keepalives.

**The ordering fields.** `audit_order`, `act_ordinal`, `ordered_at` and `operations` appear together on every row written since migration 027, and are inside the Merkle leaf (a seventh encoding, chosen by presence). `ordered_at` is the server clock when the order was taken, never earlier than the previous order's. `operations` is what the commit did to the claims table, in the order it ran: `del` for a claim it removed, `ins` for one it added, `noop` for an admission that found the claim already present. Replay applies these, so it rebuilds the table as it was, even when two writers overlapped. The order is the order of these effects, not of what each decision saw: a proposal that read a claim, then committed after another that removed it, sorts after the removal, though PostgreSQL ordered it first. Replay is exact either way; re-deciding that proposal against the prefix before it, as `rehearse` does, can find the claim gone. Rows written before the migration carry none of the four, are read from the claims they proposed, and hash as they always did.

**The activation.** Migration 027 writes control records as the first order: `morpholog.baseline` rows at ordinals 0 to k-1, each holding a chunk of the baseline (at most ten thousand claims or four mebibytes of `operations`, every one an `ins` naming the transition that admitted the claim, in the order of `morpholog.claim_digest` over their arguments, which was the table's key), then `morpholog.activate` at ordinal k. The record's arguments fix the legacy prefix by its row count and Merkle root, and the chunks by their count and a digest over their leaf hashes; its `operations` are empty. Every one of them carries the attestation `{"mode": "migration", ...}`, naming the login that migrated. They are not transitions of any programme: coverage, `evaluate` and `rehearse` skip them, replay treats order 1 as one event, and `--as-of` a chunk's id is refused, naming the record's id to use instead. A projector that dispatches on transformation names sees k + 1 such rows once. The table and the tree grow by those k + 1 rows at the migration with no transition: `tree_size` counts them; `transitions` in `audit verify` and `transitions_replayed` in `evaluate` and `rehearse` do not, so the three agree and `tree_size` exceeds them by k + 1. A currency check that counts the table sees its count move once. A database `init` creates has no legacy prefix, so it has none of them, and its first transition is an ordinary row at order 1.

A reader may skip the control rows by name and rely on it. A row is a control row exactly when its `transformation_name` is `morpholog.baseline` or `morpholog.activate`: a CHECK constraint on `morpholog.audit` ties those two names to the attestation mode `migration` and refuses either without the other, and no programme can declare such a name, since a `.morph` identifier has no dot in it. The row carries no `control` key, because the audit row is also the pack row and a new key would be a pack format change for every verifier.

**`--named <file.morph>`** decodes each line's asserted/retracted claims into the `named_claim` shape under the programme's authority, with the same hard-error skew contract as the claims read. `arguments` and `emitted_intents` deliberately stay tagged: they belong to the transformation and intent vocabularies (parameter kinds), not predicate declarations, and the asymmetry is stated rather than papered over with a second decoder.

`--as-of` does not apply: the audit table IS the chronological record, and the tail's coordinate is `--after`.

**`attestation`** records how the actor identity was established. Gateway mode - `{"mode":"gateway","authenticated_by":"<role>","authenticated_by_oid":<oid>}` - means the PostgreSQL-authenticated login role of the proposing connection asserted the actor; it proves who asserted, never that the named actor authorised anything. `authenticated_by_oid` is that role's OID, which tells one incarnation of a name from another: a role dropped and created again under the same name gets a new OID, and inherits every grant made to the name. It is local to the cluster, not a permanent identity, and rows written before it was recorded carry none. A session whose role was dropped or recreated under it cannot propose at all. The value is resolved by the runtime from the connection itself, never supplied by the caller, and it is covered by the Merkle leaf: rewriting or stripping it after the fact breaks `verify`. Rows written before attestation existed carry none and keep their original leaf encoding, so existing checkpoints and packs stay valid. A generated client from before the field existed refuses the first attested row by design: the drift tripwire, so regenerate the client.

**`parameters`** names the row's own signature: the transformation's parameter names in declaration order, one per argument, stamped by the runtime at commit. A row is therefore readable with no client-side vocabulary at all, and stays so after the act that wrote it is retired from the programme - zip `parameters` with `arguments` and the call reads as it was made, including what it did *not* contain, which is the claim an audit product most needs to keep honest. The names are inside the Merkle leaf (the self-describing encoding, content-derived like the original and the attested ones), so a renamed parameter in an exported pack is tamper, not a display quirk. Rows written before names were stamped - before migration 014, which arrived in v0.0.11 - carry no `parameters` and hash as they always did; the migration never backfills them, and the same one-way boundary as attestation refuses any new unstamped row. To read such a row, a reader may take names from a candidate programme: in its `schema --all` manifest, the transformation's own `x-morpholog-arg-order` lists its parameters in order. Those names are that programme's interpretation, not something recovered from the row. These rows also carry no `model_hash`, which arrived with migration 020, so the record does not say which programme wrote them, and a matching transformation name and argument count cannot show that the parameters kept their order or meaning. Keep any such names apart from the row, and never present them as its `parameters`. `--named` does not touch `arguments`: the names are historical row data, not something the programme supplied, so the bare row is already self-describing and no second keyed representation is emitted.

**`model_hash`** names the programme that admitted the row: the canonical hash of the whole programme, exactly as `morpholog hash` prints it for the file. Every commit path stamps it, compensations included, from the programme the runtime actually checked the proposal against, so it is the join key from a historical commit back to its exact rulebook - `invariants_checked` says which rules a commit was checked under by name and version, the hash says which programme those names meant. It covers the whole programme, not only the rules the commit touched: an edit to an unused definition changes it. It is inside the Merkle leaf (a fourth encoding, chosen by the field's presence, and only on a row that also carries `attestation` and `parameters`). Rows from before migration 020 carry none; the migration never backfills them, since nothing records which programme admitted them, and refuses any new row without one.

**`semantics_version`** names the contract the programme ran under: the kernel's `SEMANTICS_VERSION` when the row committed, an integer from 1. With `model_hash` it says which rules, under which meaning, admitted the row. It is inside the Merkle leaf (a fifth encoding, chosen by presence, and only on a row that also names its programme). It is evidence, not a compatibility check: verification proves a row with any version authentic, and only something that re-executes the decision needs to implement that version. Rows from before migration 021 carry none; the migration never backfills them (an absent version means it was not recorded, not version 1), and refuses any new row without one.

**`drawn_subjects`** lists the subjects the act drew from `new Subject()`, in draw order, as plain strings. They are the last of a decision's inputs besides the state it read: given that state, and a programme and semantics implementation matching the row, the commit can be re-run exactly. The state is the rows before it in the log only for a commit that overlapped no other: see [what the record says about a decision](#what-the-record-says-about-a-decision). It is an empty list when the act drew nothing, and includes draws whose value appears in no admitted claim. It is inside the Merkle leaf (a sixth encoding, chosen by presence, and only on a row that also names its semantics). Rows from before migration 022 carry none, and the migration never backfills them; an absent list means the draws were not recorded, and it refuses any new row without one.

### `morpholog inspect outbox`

The operator's read of delivery state: the intents awaiting delivery (`--status pending`, the default), or `in-progress`, `delivered`, `failed` or `all`, narrowed by `--intent-type`, in enqueue order, as an array of `outbox_row` objects, the same shape `outbox claim` returns inside `row`. Read the outbox this way; do not claim rows to see them, since a claim leases the row and holds it from the deliverer. The lease protocol itself is `outbox claim` / `complete` / `release`, for an external deliverer that is not a Rust `Deliverer`. `--as-of` does not apply: the outbox is delivery state, not claim state.

`attempt_count` counts the outcomes a worker recorded: delivered, failed for now, or failed for good. `lease_count` counts the times a worker leased the row for delivery, from migration 040 on, so a row enqueued earlier counts from 0. The two say different things. A lease does not show that the worker reached the receiver, and a lease given back at shutdown or one still held records no outcome, so no figure follows from their difference. A row with more leases than it needed had a lease run out or given back; delivery is at least once, and the receiver's deduplication on `idempotency_key` is what makes that harmless. Leases taken to compensate are not counted.

### Restricting who may assert an actor

Gateway attestation records which login role vouched for an actor. It does not restrict which actors a role may name, and by default any role may name any actor - which is fine until a rule depends on two actors being different people, at which point one application holding one connection can satisfy it alone.

Two reserved claims change that for a chosen actor. Both are ordinary claims you declare and govern through your own transformations, under your own authority gates; the runtime only recognises their name and shape, exactly as it does `AuditSigningKey`:

```morph
predicate ActorAssertionRestricted(actor: Subject)
predicate ActorAssertionAuthority(actor: Subject, login_role: Subject)
```

`ActorAssertionRestricted(a)` **arms** the actor when the claim is ADMITTED - not when the predicate is declared. An actor with no such claim behaves exactly as before, so adopting this costs no migration: arm the actors that matter, when they matter, and leave the rest alone. Once armed, a proposal naming `a` needs a matching `ActorAssertionAuthority(a, <session_user>)`, and without one the adapter refuses it before evaluating anything - no audit row, no rejection-log row, nothing recorded. An unauthorised assertion is not "that actor proposed and was refused", it is someone claiming to be them, and attribution before authorisation would let a caller manufacture a history of apparent attempts.

**Restrict the actors that hand out authority, first.** Whatever actor your enrolment transformations gate on is the trust root: if it is unrestricted, any application can assert it and grant itself every name underneath. Arm it in the same transition that establishes it - arming first and granting second would leave a gap in which nobody can act as it, including to issue the grant. The rule generalises: every actor permitted to create, withdraw or alter grants must itself be restricted, or the restrictions below it are decoration.

Keep the two apart. If the grants did the arming, retracting the last grant would return the actor to unrestricted at exactly the moment you are revoking access. Here it **locks the actor out**; returning it to unrestricted means retracting the arming claim, which is its own governed act.

Refusal surfaces as the `actor_assertion_unauthorised` code everywhere: in `propose`'s error object (exit 1), in a per-row error receipt in `--batch`, and in a session receipt, so the session stays healthy. `explain` does not apply the restriction, so it is no check of it.

An admitted policy claim whose shape the runtime cannot read stops every durable proposal with an error, rather than being ignored. That is deliberate and it is where the fail-closed guarantee actually lives: `check` and the library facades refuse a misshapen DECLARATION early, but compensation reaches the kernel with a decomposed transformation and no programme, so only a check keyed off the claims themselves covers every path.

**The boundary, stated plainly.** This binds callers reaching the record through Morpholog. The runtime's writer role holds `INSERT`/`DELETE` on `morpholog.claims` and `INSERT` on `morpholog.audit`, so anything holding those credentials can write claims and attestation-shaped audit rows directly without passing this check. Two identities are genuinely distinct only when the two applications and their credentials are genuinely separate. `morpholog serve` (below) is how a caller proposes without holding those credentials at all. This is adapter-enforced assertion policy, not proof of authorship. `session_user` is also immune to `SET ROLE` but not to a superuser's `SET SESSION AUTHORIZATION` - the same accepted residue as a superuser writing audit rows.

**For direct SQL readers** (a projector that prefers the table): the `(audit_order, act_ordinal, committed_at, transition_id)` total order is stable - it is load-bearing in `verify`, coverage replay, and the as-of reconstructions, so it cannot drift; the claim JSONB inside `asserted_claims`/`retracted_claims` is the pinned `claim_instance` shape; the column set may grow additively. Name columns, in reads and writes alike: their order depends on the database's history, since a migration adds a column at the end where a fresh `init` may place it elsewhere, so `SELECT *` positions and positional `INSERT`s differ between databases. An upgraded database also keeps the audit log's required-field checks unvalidated, so its old rows stay lawful. Apart from those two, a test holds a database provisioned by the baseline release, v0.0.14, migrated to the current version, to the same schema as a fresh one, grants and policies included. A direct tail wanting lossless resume must follow the same recipe as `--after` above: read `morpholog.audit_watermark()`, take the snapshot, then page strictly below it. A direct read as of a timestamp selects rows whose `coalesce(ordered_at, committed_at)` is at or before it, and is final only as `morpholog.audit_horizon()` says, read first: with an order still held, for instants up to the last row below that order; with none, for instants up to the `quiet_at` it returns, which it has fenced the ordering clock at. The reader and writer roles `provision` creates may call both functions.

### Closing a deployment

Restricting actors one at a time leaves every new name open until someone arms it. A closed deployment turns that around: every actor needs a grant, from the first proposal.

```
morpholog init --database-url "$URL" --root-actor admin --root-login deployer
```

From the generated client it is `client.init(root_actor="admin", root_login="deployer")`, with `skip_if_exists` and `confirm` for an existing deployment.

`--root-actor` names the one actor nothing needs to grant. Its root login, `--root-login`, alone may assert it, and no claim can grant it to another login. The root's own acts admit the first `ActorAssertionAuthority` claims, as an enrolment act would; from then on each login asserts only the actors granted to it. The login must exist and be able to log in. The deployment holds it by OID as well as by name, so a role dropped and made again under the same name is not the root. A new deployment is created closed in one transaction: if the root is refused, nothing is created. Only the owner changes the root, in SQL; a restore onto another cluster needs it (`docs/install.md`, "Restoring onto another cluster"). On a closed deployment `ActorAssertionRestricted` changes nothing, since every actor is restricted, and existing claims can stay.

A plain `init` leaves the deployment open, as before, and `init`, `migrate` and `check --database-url` say so on every run. An existing deployment closes the same way, with `--skip-if-exists`. Closing first lists the actors the audit log records that no grant names, since they are refused from then on, and stops: admit their grants, or pass `--confirm`. The list holds the actors seen so far, not every actor to come, and it does not check that a granted login exists or can connect. Stop the deployment's writers while you close it; a proposal that read the deployment as open and commits after the close is not covered.

Open or closed is one row, `morpholog.deployment_identity`, which only the owner writes; the writer may only read it. A deployment without the row refuses every proposal, rather than treating itself as open. The session's ready line and `check --database-url --json` report `identity`, `closed` or `open`. A host that promises its users act only as themselves should refuse to start on `open`. An ungranted actor on a closed deployment is refused with `actor_assertion_unauthorised`, as an armed one is. The boundary above still holds: this binds callers that go through Morpholog.

**Kinds of actor.** A host that proposes for many users would need one grant per user. Instead, give its login a kind. `ActorKindAuthority(kind, login_role)` lets that login assert any actor that `ActorKind(actor, kind)` gives that kind. An actor has at most one kind: no act on a closed deployment may give it a second, and closing refuses a deployment where one already has two. Kinds count on a closed deployment only. They are names you choose, nothing is built in, and no kind reaches the root. A kind says which login may speak as which actor. Whether that actor may seal a bill stays a rule of the programme. A proposal reads the deployment's kind grants and looks everything else up by the claims table's key, so its cost grows with the number of kind grants, not with the number of users.

On a closed deployment only the root changes identity policy: any claim under `ActorAssertionRestricted`, `ActorAssertionAuthority`, `ActorKind`, `ActorKindAuthority` or `ActorKindEnrolment`, admitted or retracted. One exception lets a host enrol its users at sign-up. `ActorKindEnrolment(kind, registrar)` lets the registrar admit `ActorKind(x, kind)` for an `x` the same act mints, and nothing else:

```morph
transformation sign_up(email):
    let user = new Subject()
    admit Account(user, email)
    admit ActorKind(user, #user)
```

So a registrar never classifies an existing actor, such as a service, into a kind its login may assert. The runtime checks what the act would write, before writing it, whatever the transformation is called and in every act of a `transact`. A refusal is `actor_assertion_unauthorised`, and nothing is recorded. An open deployment leaves policy writes to your programme's gates, as before.

## What to move under Morpholog, and what to leave

When you put Morpholog beside an existing application, ask this of each value the application stores:

> **If this value were wrong or stale, could it change whether an act is allowed, what gets recorded, or what someone is owed?**
>
> What else must change atomically with it?

Ask all of the first question, not only whether a bad act could get through. A stale price or a wrong account may break no rule: the act is accepted, and the books are wrong. A stale limit can just as well refuse an act that should pass.

If the answer is yes, the value belongs in the record, and so does whatever must change atomically with it. Morpholog commits in a transaction of its own, so it cannot change a claim together with a row in the application's tables.

If the answer is no, leave it where it is. Four kinds of value usually need no place in the shared change:

- **History.** Do not write a second log. The audit log already holds every change made through Morpholog, who made it and when.
- **Effects after the commit.** An email, a webhook, a message to another system. `emit` an intent and let a worker deliver it. A delivery may be repeated, so the receiver should ignore an idempotency key it has seen.
- **Figures worked out from the record.** Compute them in the rule that needs them, or declare a derived claim and read it from a view. A page may show a stored copy.
- **The application's own fields.** A note, a label, a preference: anything no rule reads and no amount or obligation rests on.

Two things look safe to leave outside and are not.

**A stored copy that decides something.** The application keeps a total, a flag or a tree index, and refreshes it elsewhere. Showing it on a page is harmless. Using it to decide whether an act is allowed is not: the copy can be out of date, and then two authorities disagree. Let the act work the value out from claims, inside its own decision.

**A hook that can say no.** Many applications let a plugin or a validation hook refuse a change. Such a hook is a business rule, wherever it lives. Calling it just before the proposal does not settle the matter, because its answer can go stale before the commit. Write it as a rule, or admit what it depends on as a claim that the act checks. If you do neither, the rule is gone and nothing says so.

The cost of moving a value is the company it keeps. A rule that reads one value usually reads others, and those belong in the record too. To govern the quantity of an item in stock, you also govern the parts of purchasing, building and returns that change it. Follow the rules from the first value before you decide how much to move.

All this protects the record only from code that cannot write around Morpholog. Give the application the least-privilege roles from `morpholog init --least-privilege`, and use [`serve`](#serving-callers-you-do-not-trust-morpholog-serve) for callers you do not trust.

## Personal data outside the record

The record keeps every admitted claim, and an audit row cannot change without breaking verification. So keep personal data out of it.

Give each person an opaque subject, such as a UUID or an id like `p_7f3a91`, and admit claims about that subject only: `Entrant(p_7f3a91, contest_12)`, never a name or an email address. Keep the table that maps the subject to the person in your application's own database, where rows can be deleted. Deleting a person's row removes the application's direct link between the subject and the person. Nothing admitted changes, so the audit log still verifies. One embedder already runs this way: its participants are `p_<hex>` ids, and it deletes one row in its own table.

This is pseudonymisation by design. It does not by itself make the record anonymous, or answer a request to erase someone's data: the application still has to consider other identifying values, copies and exports it holds, and any other reasonable way the subject could be identified again.

What this does not cover:

- **Identifying values in other claims.** A postcode, an account number or a free-text note admitted as a claim stays in the record, and in every evidence pack exported from it. Admit only what the rules need, and keep the rest beside the mapping.
- **What a proposal carried.** Audit rows keep a committed proposal's arguments, and a refusal's witness and compared values come from them. A name passed as an argument may be kept in the rejection log even when the proposal is refused.
- **Correlation.** One opaque id still links everything admitted about one person, and a pattern of activity can identify someone without a name. Use a separate subject for each context where linking them is not needed.

Erasing a value from inside the history is not offered.

## Stability and what is not pinned

What this document promises:

- The argument codecs (`--args`, `--args-named`).
- The `morpholog schema` output shape, for both transformation arguments and (`--intent`) intent payloads.
- The `morpholog propose` outcome shape, traced and untraced (the `$defs` key keeps its historical `run_outcome` name).
- The `morpholog explain --json` Explanation shape.
- The `morpholog inspect claims --predicate` claim-object shape (predicate name, tagged positional args, and `asserted_in`), pinned as `claim_read_array`.
- `--where field=value` on `inspect claims` and `inspect derived`: repeatable, conjunctive, equality only. Field names resolve against the programme, so the claims form needs `--named <FILE>` and exactly one `--predicate`, and an undeclared field is a hard error naming the ones that exist - never an empty result that reads like "no such rows". The generated client takes it as `where={"invoice_id": "inv_1"}` on `claims_named` and `derived_named`.

  Three properties worth knowing before relying on it. **The claims filter uses the indexes you have** (#257). The comparison runs in the database, so rows that cannot match are never sent, decoded, or held in client memory. Where `provision indexes` made an index on the field, its rows are found through it; any other field is compared row by row. One part still reads every row of the predicate: the count of its fields, so a row the file no longer describes is refused rather than left out. Among 250,000 claims, finding five took 190 milliseconds and now takes 35, most of it that count. **`inspect derived --where` on a key evaluates that key, and is not the whole read filtered** (#985). It loads the claims that key's row rests on and nothing else, so one order's total costs about the same however many orders there are, given the indexes `provision indexes` makes. Where the whole read succeeds, the rows are the same. Where another key's row cannot be computed, the whole read fails and this one may still answer. So an answer here says nothing about the other keys. A failure in the asked key's own row, or in something every key rests on, still fails it. Three reads still load everything, and compute figures only for the keys asked: one by a decimal key alone, one with `--as-of`, and one where the `over` line asks something of every key, such as a `not` written before the claim that names the key. A filter on a figure computes every row. `inspect claims --as-of` filters after replay. **Decimals compare as numbers, not as text**: `--where net_gbp=13.5` finds a stored `13.50`, because they are the same number and comparing the stored strings would report no such row for a row that exists. Fields whose values have more than one spelling - quantities and collections - are refused rather than silently mismatched.
- The `morpholog init` provisioning contract (embedded schema, day-zero only, refuse-or-skip on an existing schema, never drop or migrate).
- The `propose --explain-on-reject` envelope (rejections gain `explanation` in the `explain --json` shape, computed against the rejecting snapshot; commits unchanged).
- The `inspect claims --named` decoded-claim shape (`named_claim_read_array`) and its hard-error skew contract.
- The `inspect derived` row shapes: the claim objects of the claims read without `asserted_in`, since a derived claim is computed, not admitted (tagged by default; `--named` decodes by declared field name under the same programme's authority, with the same skew contract), composing with `--as-of`. The whole-stdout arrays are pinned as the `claim_instance_array` / `named_claim_array` `$defs`.
- The audit row's `invariants_checked`: every active invariant the transition was admitted under, each discharged because the transition's effective delta could not affect it, because every affected case satisfied it, or because the whole invariant was evaluated and held (admission is case-local; see `docs/runtime-semantics.md`).
- The `refresh snapshots` typed report (`refresh_snapshots_report`) on stdout: the interval, and how many snapshots were built, kept and removed, with the latest kept when there is one. The summary with its timing stays on stderr.
- The `inspect audit` NDJSON tail (the `audit_row` / `audit_row_named` line shapes, the `(audit_order, act_ordinal, committed_at, transition_id)` order, `--after`'s lossless-resume semantics and its preconditions).
- The `morpholog hash` output shape and its rules-identity semantics (canonical-source SHA-256; formatting and comments excluded).
- The `morpholog schema --all` manifest shape (program, hash, predicates, transformations, intents; the keyed objects serialise with sorted keys, and declaration order travels in the explicit `transformation_order` / `intent_order` arrays).
- The `morpholog schema --result` outcome-envelope contract (one `$defs` entry per machine-readable envelope).
- The tamper-evidence envelopes: `verify` (`verify_report`: a replay verdict beside a tree verdict, plus the optional views and witnesses axes; the replay verdict is `consistent`, `respelt`, `indeterminate` or `divergent`, below), `checkpoint` (`checkpoint_outcome`), and evidence-pack `export` / `verify-pack` (`pack_verification_report` around a `tree_verification`, including the `malformed_pack` and `unsupported_pack` verdicts).
- Anchor evidence: a passing verdict checked against `--anchor-file` names the anchor it matched, as `anchor: {tree_size, checkpoint_hash}` on `intact`. On a prefix tree, the verified history contains that checkpoint; on a window, the window extends it; on a selective pack, the disclosed rows are included under it. The field says what was compared, not that the anchor is authentic, and it adds nothing to what each verdict already proves (a window still judges no signer authority; a selective pack is still not complete). Without an anchor the field is absent. A report from v0.0.21 or earlier never carries it, even where an anchor was checked, so its absence means no evidence, not no check. A generated client older than the field refuses an anchored report as an unknown key; regenerate it.
- Windowed evidence packs: `audit export --from-anchor <prior.json>` (or the weaker `--from-tree-size`) exports the interval between an earlier checkpoint and the covering one as a `window_evidence_pack`, and `audit verify-pack` checks it as a `window_verification` verdict. A window pack is **not a smaller prefix pack**: a prefix pack recomputes its root from every row, while a window pack proves two separate things and needs both - an RFC 6962 **consistency proof** (the later checkpoint is an append-only extension of the earlier one, so the prior period was not rewritten) and a per-row **inclusion proof** (each exported row is the genuine suffix at its position). Consistency alone verifies between two roots regardless of any rows; inclusion alone says nothing about append-only continuity. Verdicts: `inconsistent_extension`, `row_not_included`, `anchor_mismatch`, `signature_invalid`, `signature_required`, `malformed`. **The honest boundary**: a window carries only its `[from, to)` rows, so it checks the to-checkpoint's signatures cryptographically but cannot establish governed signing-key *authority* (that needs the `[0, from)` rows that fold `AuditSigningKey` claims) - and it proves log integrity for the interval, never *business* completeness: a reportable event never proposed to Morpholog is invisible to any Merkle proof, which is a modelling and ingestion obligation upstream. The `--from-anchor` prior is the operator's **trust object**: a 32-byte tree head held out-of-band - an auditor's saved copy, a counterparty's receipt, a timestamping service - so the verify runs against an anchor the database writer could not have reached. Distributing that head on a cadence is operational discipline the runtime cannot enforce; a self-held anchor on the same box proves nothing.
- Selective evidence packs: `audit export --transition <id>` (repeatable) discloses only the named transitions as a `selective_evidence_pack`, each row carrying an inclusion proof under the covering checkpoint; `audit verify-pack` checks it as a `selective_verification` verdict, offline. Undisclosed rows are absent from the pack entirely - the reveal-nothing property is pinned byte-level in the e2e suite. **The honest boundary**: a selective pack proves each disclosed row genuine at its claimed position (the position is proven by the row's Merkle path, never by pack order) - it does NOT prove the selection is *complete* (all rows relevant to a party or obligation; that needs the deferred subject-indexed commitment or an honestly narrower claim), it checks the covering checkpoint's signatures cryptographically only (authority stays a full-prefix property), and the disclosed leaf indices necessarily reveal positions and count. Finding the relevant transition ids (by counterparty, by obligation) is the discloser's read - `inspect claims` / `inspect audit` - which is where the relevance judgment lives.
- Signed tree heads: `checkpoint --signing-key <pkcs8.pem> --key-id <id>` (key pairs from `keygen`) signs the new tree head, so a checkpoint / pack checkpoint carries an optional `signatures` array (`tree_head_signature`: `key_id`, `purpose`, `public_key`, `signature`). A signature that does not verify over its tree head is the `signature_invalid` verdict.
- Keys as claims: a signing key is authorised by an admitted `AuditSigningKey(key_id, purpose, public_key)` claim - the operator declares the predicate (recognised by that name and its exact `Subject` triple) and admits/retracts it through its own transformation under its own authority gate (key rotation is supersession, revocation is retraction; both land in the audit log and travel in evidence packs). `checkpoint --signing-key` refuses to sign with a key not authorised as of the prefix, so an unauthorised or misshapen-declaration key fails at signing time rather than passing then failing verify. Verification resolves the authorised key **as of the checkpoint's own prefix**, live and offline alike, so revocation is non-retroactive: a key valid when a checkpoint was signed stays valid for that checkpoint. A genuine signature by a key the ledger did not authorise as of that prefix is the `unauthorized_key` verdict; a supplied signed anchor's own signatures are verified the same way. The root of trust stays honest: the first authorisation is trusted the way the schema is - signing makes key authority governed, auditable, and revocable, it does not conjure trust from nothing.
- Compliance mode: `audit verify --require-signatures` / `audit verify-pack --require-signatures` fails an otherwise-intact tree that carries any unsigned checkpoint (`signature_required`). Signing is opt-in by default; this is the verifier's policy, applied over the intrinsic verdict. Two refinements of that policy: `--require-signatures-from <tree_size>` asks only of checkpoints at or after that size, so honest history from before signing began passes; and `--require-signing-key <file>` (the `ed25519-pub:<hex>` file `audit keygen` wrote) fails a covered checkpoint that carries no signature by that key (`signing_key_required`). The pin is an intersection with the log's own key authority, never a substitute - an intact tree has already proven every signature genuine and authorised, and the pin only narrows which authorised signer you accept. It therefore needs the whole prefix: a window or selective pack cannot establish authority, and `verify-pack` refuses the pin on an intact one rather than weakening it to a cryptographic match (a broken pack reports as broken first, whatever the policy). A signature on the anchor you hold counts for its checkpoint, exactly as it does intrinsically. Sizes, not times, are the coordinate throughout.
- `audit verify` replays the log in its one order and compares the result with the claims table. `consistent` means the replay rebuilds the table exactly: the same claims, digit for digit, each admitted by the transition the table names. `1` and `1.0` are one claim to a rule, but a table that says one where the log says the other has been edited, and the verdict is `divergent`. `respelt` means the same, and that the history held a claim twice on the way. Before semantics version 11 a figure written `1` in one act and `1.0` in another was stored as two claims, and a rule checked in SQL counted both, so a decision made in that time may be wrong. `respelt` lists each such claim, its two spellings and the transitions that admitted them, even one retracted since. It does not pass, and it is not evidence of an edit. Run `rehearse` to see what the rules make of those decisions and of the record now. `divergent` means the two records disagree or the log contradicts itself, and lists the claims found in only one of them and the `conflicts`: rows whose record the history before them cannot explain, such as a delete of a claim that was not there, or an activation record that does not match the legacy rows before it. `indeterminate` means everything else holds, but the legacy history, replayed from the claims it proposed, does not reach the baseline the activation record names: a claim on one side only, or held by both but admitted by different transitions. Each listed claim carries the transition that side names, so the second kind appears in both lists. Two legacy writers that overlapped could do that lawfully, so it is uncertainty about that history, not evidence of an edit. It does not pass, and later transitions never settle it. Both `indeterminate` and `divergent` carry a `respelt` list too, when there is one.
- `audit verify-pack` prints a `pack_verification_report`: `{passes, verdict, role_rebindings}`, plus `witnesses` when asked for. A complete-prefix pack is also held to the activation's shape: `activation_faulty` means the tree is intact but order 1 is not baseline chunks in sequence and then a record naming the legacy prefix before them and the chunks, or the pack ends inside it. A window or selective pack proves the inclusion of the rows it discloses, chunks among them; it never establishes that a baseline is complete, and a passing inclusion proof is not a passing activation check.
- Where a predicate is split by one of its fields, `audit verify` also reports `lists`. The database keeps lists that say where each claim of such a predicate is, and verification works out from the claims what they should hold. `exact` gives the `rows` it checked, in all lists. `differ` names each predicate whose lists do not match its claims, with the rows `missing` and the rows `extra`, and it fails the verification. A row that gives a claim the wrong place counts as both. Both counts are 0 where a list is gone and the predicate has no claims. Possible causes include direct modification, disabled maintenance, or a defect in maintenance or restoration; the report cannot say which, or which earlier decisions were affected. To make the lists anew, bring the predicate back to the shared part, split it again, and verify again. A record with nothing split has no `lists`.
- Every verification report says whether it passed: `verify_report`, `pack_verification_report` and `receipt_verification_report` each lead with `passes`, and the command's exit code is the same answer, from the same predicate. It means this invocation passed under the checks it was asked for, not that every check one could run would pass: witnesses not asked for were not judged and cannot fail it. Only an `invalid` witness fails; `verified`, `untrusted`, `unverified` and `unsupported` say what could and could not be established. `audit verify` also fails on divergent replay, a tampered tree, lists that differ, or a tampered view surface (`not_sealed` passes); a receipt fails unless every layer holds. Read `passes` rather than re-deriving the rule.
- A long `audit verify` says it is working: each time the replay or the tree pass crosses another ten thousand transitions, it prints a line such as `audit verify: replayed 20480 of 137384 transitions` to stderr. A shorter record prints nothing there, and stdout is only ever the report.
- Evaluation receipts: `audit receipt <file.morph> --pack <pack> --derived <Predicate>` evaluates a derived read over a complete-prefix pack, offline, and prints an `evaluation_receipt`: the programme's hash, the semantics version, the pack's checkpoint (`receipt_checkpoint`: tree size, root and checkpoint hash, which signatures and witnesses do not change), the query and the answer, in canonical order with each row once. It refuses a pack that is not intact or not a complete prefix, and a read the programme does not derive. A receipt is over the pack's head, and `audit export` covers the latest checkpoint, so a commit nobody has checkpointed is outside every receipt: run `audit checkpoint` (`--covering` the transition that matters) before an export a read depends on. `audit verify-receipt <file.morph> --receipt <file> --pack <pack>` takes `verify-pack`'s trust flags and prints a `receipt_verification_report`: `verdict_kind` and `evidence` (the pack's own report, and which kind of verdict it carries), then `completeness`, `checkpoint`, `program` and `evaluation`, each a `status`, and `passes`, which is false unless every layer holds and no witness was judged invalid, as the exit code is. A receipt's `semantics_version` is 1 or more. The pack must cover exactly the receipt's checkpoint; a longer history is another checkpoint. A receipt that does not parse, or is not in its canonical form, is a `malformed` verdict, not an operational error. A read over base claims with nothing to compute (may this go out for this purpose; which venue orders nobody authorised) is received the same way, through a derived predicate whose domain is that proposition; `actor` cannot appear in a derived domain, so a gate that consults the actor becomes a read with the actor as a field. The closed-loop execution example's `Unauthorised` is the worked case, issued and verified in `crates/morpholog-cli/tests/receipt_e2e.rs`. What each layer means, and what a receipt does not prove, is in `docs/runtime-semantics.md` ("Evaluation receipts"). The generated client has `audit_receipt(derived, pack_file, path)`, which writes the binary's output to `path` byte for byte, and `audit_verify_receipt(receipt_file, pack_file, ...)`.
- Every pack announces one `pack_format_version`, 19, its `pack_kind` (`prefix`, `window` or `selective`) and the `morpholog_version` that wrote it, whatever rows it discloses. A verifier reads that format, and format 17, which v0.0.15 and v0.0.16 wrote, for a pack whose rows are all from before the canonical order; an ordered row in a format 17 pack is `malformed_pack`. A pack of any other format is the `unsupported_pack` verdict, `passes` false and exit one, naming the format it reads and the writer the manifest claims (a claim of the manifest, not something verified); format 18, which only development builds between two releases wrote, is among them. Older than the format: export the pack again with a current release. Newer: verify it with the release that wrote it. Nothing about an unsupported pack is established or held against it; a malformed pack is one of the format that breaks its rules. A verifier from before the one-format rule refuses every pack written under it, and a pack from before it is unsupported here: export it again.
- Complete-prefix packs are written one line at a time. Line 1 is a `prefix_pack_manifest`; the next `checkpoint_count` lines are `checkpoint`s; then exactly `tree_size` lines, each an `audit_row`, in log order, and nothing after. Every line ends in a newline. `audit export` streams it and `audit verify-pack` reads it the same way, so neither holds the history in memory: the verifier keeps one row, the Merkle frontier, the checkpoints, the authorised signing keys and the role names it has met. The pack repeats each value in `arguments` and `asserted_claims`, because the leaf hashes both as written; gzip removes that repetition, and `verify-pack` and `evaluate --pack` read a gzip-compressed pack as it is (`morpholog audit export | gzip > pack.ndjson.gz`). `evaluate --packs` reads every form. The generated client's `audit_export(path)` writes the pack beside `path` and moves it into place only once the export has succeeded, returning the manifest, never the pack itself.
- A complete-prefix pack from `audit export` or `audit_export()` is NDJSON whatever its file is called; name such files `.ndjson` by convention. `verify-pack`, `evaluate --pack` and `audit receipt` tell the forms apart by their contents, never by the name. Window and selective packs are single JSON documents.
- Role rebindings: `audit verify` and `audit verify-pack` report, as `role_rebindings`, each login-role name seen under a new OID in the rows they checked - a role dropped and created again. It is a finding, never a failure, and never changes the verdict. It is `evaluated` only over rows an intact verdict established (for `audit verify`, the rows up to the latest checkpoint), and `not_evaluated` otherwise. `scope` says what those rows are: a complete prefix, a window, or a selective pack, which shows only the rows it discloses, so a change is reported between the last and first transitions *observed*, not necessarily the last and first in the log. `rows_without_oid` counts rows that could not show a change. With `rows_with_oid` at 0, `changes: []` means no role identity could be compared, not that no role was rebound.
- Witnessed checkpoints: `audit checkpoint --witness rfc3161:<url>` (repeatable; or `audit witness --tree-size N --witness ...` for a head recorded earlier) has a public RFC 3161 timestamp authority countersign the new tree head, and stores the authority's exact response on the checkpoint as a `witness` (`scheme`, `proof` base64, `submitted_to`) - nothing derived from it is stored, so what a witness proves is always read from the proof itself. The bytes witnessed are the head's own typed, length-delimited **witness payload** (its own frozen type, distinct from the signing payload). A signature says the operator's key vouched for a head; a witness says the head **existed no later than the authority's time, give or take the accuracy the token states** - it never says anything about business completeness, and never subtracts from the tree's own verdict. Submission happens after the commit, outside any transaction: every authority named is attempted and each response stored as it arrives, the checkpoint is recorded and printed whatever they do, and any failed submission exits one naming each failed authority and the one command that retries exactly those. A response that is not over this head is refused before storage. Verification is the verifier's, with its own trust: `audit verify --trusted-tsa-file <cas.pem>` judges every stored witness in the chain (the `witnesses` field of `verify_report`, present whenever any checkpoint carries one) and `audit verify-pack --witnesses` (or `--trusted-tsa-file`, which implies it) adds `witnesses` to the `pack_verification_report`. Each `witness_verdict` is `verified` (a certification path from the token's signer to an anchor you supplied validates **at the attested time** - names chain, signatures verify, every certificate was valid then, each issuer is an authority whose constraints admit the path; the signature names its certificate, is the token's only one, and that certificate carries the critical timestamping usage alone; revocation and policies are not checked, so choose anchors accordingly), `untrusted` (sound, but every candidate path to an anchor you named was judged and none validates; `detail` says where it failed), `unverified` (sound, no anchors supplied), `unsupported` (this build cannot check a signature the verdict depends on: the token's own, or one on a certification path that might otherwise have validated, which outranks any judged failure on another path - never reported verified, never a failure; ECDSA with SHA-512 is checked on P-256 and P-384, as freetsa.org signs, and P-521 is unsupported), or `invalid` (it does not vouch for this head); `earliest_attested_at` rests on verified witnesses only. `attested_at` is the time the token states. `no_later_than` is that time plus the accuracy the token states, the latest it can have been made (RFC 3161, section 2.4.2); it is absent where the token states none, as DigiCert's do, and the accuracy is then a matter of the authority's policy. Only `invalid` fails the command. Packs of every kind carry the witnesses of the checkpoints they already carry.
- Reading the checkpoints without replaying: `inspect checkpoints [--trusted-tsa-file <cas.pem>]` (the client's `inspect_checkpoints()`) prints a `checkpoints_read`: every checkpoint as stored, its witnesses judged exactly as `audit verify` judges them (the same `witnesses_report`, absent when no checkpoint has one), and the `head`. `head.tree_size` is the stable prefix a checkpoint taken now would cover; `head.beyond_prefix` counts committed rows beyond the watermark observed during this read: they may be waiting for an earlier writer to finish, or may have committed since the watermark was read. The head is counted, not hashed, so the read costs a count of the log, not a replay; nothing is written. A status page can show how far the log runs past its last witnessed checkpoint, and that some rows are not yet checkpointable at all. What it does not establish: a `verified` witness says its checkpoint existed by the attested time, not that the log still agrees with that checkpoint, and equal tree sizes do not mean equal contents. Nothing here proves the tree or the signatures; `audit verify` does.
- Two shapes for one checkpoint, on purpose. `audit checkpoint` prints a `checkpoint_outcome`, because it reports whether it created a checkpoint or found the head unchanged (`status` is `created` or `no_new_rows`, beside the checkpoint's fields). `audit witness` prints a bare `checkpoint`, because it adds witnesses to one that already exists and reports its current state. The fields are the same; the generated client's `audit_checkpoint()` result carries them as `.checkpoint`, and `audit_witness()` returns the `Checkpoint` itself.
- Sealing a deadline with a witness. Some records must show that an act happened before a time the operator does not control: a round closed before the real auction clears, entries admitted before the close. Commit order already makes an entry after the close uncommittable, when the entry act requires the open round that the close retracts. What it cannot show a stranger is when the close happened. The recipe:
  1. The close emits an intent, and delivering it runs `audit checkpoint --covering <the close's transition_id>`, which succeeds only with a head that contains the close. A close outside the stable prefix is refused with a coded `checkpoint_refusal` on stdout (`transition_not_covered`, with the id and the prefix size) and nothing recorded, so the deliverer retries after the prefix advances; an id the log does not hold is an ordinary error, to investigate rather than retry. The client's `audit_checkpoint(covering=...)` raises `MorphologNotCovered`, retriable, for the first and `MorphologError` for the second. `--wait <duration>` (`wait=` seconds in the client) does that retry itself: it asks again while the close is withheld, up to that long, then records the checkpoint or gives the same refusal.
     The id to cover is the close's own `transition_id`, from the committed envelope `propose` returned, so no tail read is needed. A plain `audit checkpoint`, without `--covering`, covers everything settled at that moment.
  2. Then `audit witness --tree-size <the returned tree_size> --witness rfc3161:<url>`, whether or not the first step created a new head, since `--witness` on `audit checkpoint` submits nothing when there are no new rows. When an authority fails, the checkpoint is recorded and printed and the binary exits one; the client raises `MorphologWitnessFailed` carrying the head as stored, retriable. Repeat until every witness the record needs is present: a head short of one is not a witnessed close.
  3. To read it, verify a complete-prefix pack with `audit verify-pack --trusted-tsa-file <cas.pem>`, naming authorities you trust independently. Without anchors a sound witness is only `unverified`, and `passes` stays true for `unverified` and `untrusted`, so that alone is not evidence of a trusted time. The pack's own verdict must be intact. Find the close's row in the pack; every checkpoint whose `tree_size` reaches it contains the close, so the earliest `no_later_than` among their `verified` witnesses is a time by which the close was on the record. Compare the deadline with that, not with `attested_at`, which may be early by the accuracy: a FreeTSA token accurate to half a second and stated 0.2 seconds before the deadline does not show the close was in time. Nor does it show the close was late: it is not enough evidence either way. Where a token has no `no_later_than`, take its `attested_at` and add the accuracy its authority's policy gives. Do not use `earliest_attested_at`, which spans the whole chain.

  What it does not prove: that the close was not early (the witness bounds it from above only); that it was prompt (delivery is retried and may repeat, so the witness can come well after the close); or that the record before the close is complete. A close held back to let a late entry in shows a witness time after the deadline; a close never witnessed is bounded by nothing.
- Compiled invariant checks: when `check -v` reports `invariant checks: compiled`, a proposal loads only the rows its transformation body can observe (the predicates it consults, keyed by what its arguments fix) and checks each invariant in the database over the cases the written change touches. When it reports `mixed`, the invariants that compile are checked that way and the interpreter checks the rest in memory, in the programme's order, over the same keyed loads plus, for each of those invariants the act writes something for, every claim it mentions; `interpreted` means none compiled. Same decisions, same envelopes, same audit record whichever way; only the cost differs, and only an invariant outside the fragment pays the interpreter's. A trace always runs the interpreter.
- Index provisioning: `provision indexes <file.morph>...` reconciles the partial expression indexes the named programmes' loads and compiled invariants seek on, including the columns that bound a check to a case, whichever route they run. A unique key of several fields is one index over their joined digests: a claim whose whole key is known is found by that one value. A key of more than 32 fields keeps an index per field, because PostgreSQL limits the size of an index entry. v0.0.25 and before indexed the fields apart; after an upgrade those indexes are stale, and `--prune` drops them ([when to prune](operating.md#upgrading-to-a-new-release)). An index of your own over a whole key satisfies the requirement only in the new form: one expression, `morpholog.claim_digest(morpholog.value_key_v1(arguments -> n))` for each field, in order of position, joined with `||`. `--json` prints the `provision_report` envelope (see "The deploy sequence"); the printed plan is for a person and is not a machine surface. Beside them it keeps one statistics object for each value those indexes seek on, a single position or a whole key, across the whole claims table, because the planner does not estimate a filter from a partial index's own statistics and without them walks a large predicate instead of seeking it. It analyzes the claims table on every run that applies, so the statistics hold from the first proposal (`--dry-run` prints the plan, `--check` prints it and exits non-zero unless nothing is outstanding, `--prune` drops managed indexes and statistics no programme requires; a conflict under Morpholog's own index or statistics name exits non-zero for an operator). Correctness never depends on it: the loads and the checks are right without any index, only slower, and concurrent proposals can then conflict even on disjoint records, because a load or check without its index reads its predicate whole, or the whole claims table, and locks accordingly.
- Exit-code semantics for `propose`, `explain`, `audit verify`, `audit verify-pack` and `audit verify-receipt` (a divergence, tamper, malformed pack or receipt, refused receipt, or invalid witness is a decided verdict on stdout at exit one, not an operational failure; `propose` exits 3, and only 3, when the commit outcome is unknown).
- A known non-commit is always stated: `propose`, `transact` and a batch refused before its first row print a `request_error` object with a published code, and a caller treats nothing else as "not committed".
- The proposal-row error codes `not_committed` and `commit_outcome_unknown` on the batch and session receipts, and the rule that the rows after either still run.
- `transact`: the `atomic_outcome` union (`atomic_committed` with one `atomic_act` per act, `atomic_rejected` naming the act, `request_error` with the proposal-row code), all-or-nothing semantics, act-order audit replay, and the rule that an unknown outcome is never retried blind.

What is deliberately left open, pending the worked example that forces the shape:

- **`inspect controls`.** Its output is for a person reading rules; it varies and earns a contract entry when an embedder leans on it. Every other `inspect` shape, the outbox rows and the lease wrappers included, is pinned.

## The outcome-envelope contract (`schema --result`)

`morpholog schema --result` emits one JSON Schema (Draft 2020-12) document with one `$defs` entry per machine-readable envelope this guide describes: the value and claim encodings, every outcome, receipt, report and verdict, and the evidence-pack family. The document is the list; this guide does not repeat it. It is programme-independent: the shapes vary only with the binary, so no `.morph` file is taken and the document is byte-stable for a given build.

This is the artefact client generation consumes: the generated Python client's envelope models derive from the same pinned document, and a contract-test suite in the binary's own repository holds the document, the binary's real serialization, and the generated models to one set of golden envelopes. The `trace` array's items are pinned too (`trace_entry`, a kind-discriminated union over every statement step and the invariant check, with `require_outcome` / `bind_one_outcome` / `for_iteration` beneath it); a `bind`'s bindings use the same `witness_binding` shape a refusal's witness does, because it is the same idea.

### Calling the binary without the client

The generated client is the usual way in. Without it, from any language, the
contract is a subprocess call and the envelope on stdout. In Python:

```python
import json
import subprocess

class OutcomeUnknown(Exception):
    """It may have committed: read the record before trying again."""

# The codes that mean nothing was recorded (the generated client ships
# this list as NOTHING_RECORDED_CODES). Any other code - a newer one
# included - says nothing, so it is unknown.
NOTHING_RECORDED = {
    "actor_assertion_unauthorised", "deadlock_detected", "duplicate_intent",
    "invalid_arguments", "invalid_request", "kernel_error", "not_committed",
    "serialization_failure", "unknown_transformation",
}

def propose(transformation: str, actor: str, args: dict) -> dict:
    result = subprocess.run(
        ["morpholog", "propose", "revenue.morph", transformation,
         "--actor", actor, "--args-named", json.dumps(args)],
        capture_output=True, text=True,
    )
    try:
        receipt = json.loads(result.stdout)
    except ValueError:
        raise OutcomeUnknown(result.stderr)       # no statement at all
    if receipt.get("status") in ("committed", "rejected"):
        return receipt                            # a decided outcome, either way
    if receipt.get("status") == "error" and receipt.get("code") in NOTHING_RECORDED:
        raise RuntimeError(receipt["error"])      # the binary says nothing was committed
    raise OutcomeUnknown(result.stderr)

receipt = propose("report_revenue", "verifier_anna", {
    "asset": "battery_07", "period": "q1_2026",
    "amount": "1000", "figure_id": "f1",
})
if receipt["status"] == "rejected":
    rule = receipt.get("rule")          # absent for an unnamed gate
    witness = receipt.get("witness")    # absent when nothing was bound
    compared = receipt.get("compared")  # absent unless a comparison failed
    ...  # receipt["reason"] is always there; with --explain-on-reject the
         # receipt carries the missing-evidence account too
```

A business refusal is data, not an exception, so the call does not pass
`check=True`: a refusal exits non-zero but still writes its receipt to stdout.
What counts as an answer is the rule that matters. A committed or rejected
receipt is one. So is an error whose `code` says nothing was committed; the
generated client ships that list as `NOTHING_RECORDED_CODES`, and a test holds
this copy to it. Anything else (nothing on stdout, output that does not parse, a
killed process) may have happened after the commit was sent, so it means "go and
look", never "nothing changed". [`../examples/etrm_embedder/`](../examples/etrm_embedder/)
drives a commodity-trade lifecycle end to end this way.

## A consumed surface is a pinned envelope (bridges are silent landmines)

The drift check is regenerate-and-diff: regenerate the client (and the SQL views), diff the bytes, and a changed envelope shows up as a changed file. That check is only as wide as the surfaces it covers. A surface an embedder reaches by hand-writing its own subprocess call and parsing the raw JSON - a *bridge* - sits outside it. The envelope can be restructured under a version bump and nothing reddens: not the embedder, not the generated client (its bytes never moved), not Morpholog's own golden set. The break surfaces as a parse failure in production, at the worst possible moment. "The client is byte-stable across the upgrade" then proves only the *generated* surface safe while a bridged one quietly broke.

So the contract is: **every operational surface an embedder consumes is a pinned envelope** - a `$defs` entry in `schema --result`, byte-pinned in the binary's golden set, and emitted as a typed method by `generate python-client`. The three pins move together: an envelope-touching change reddens all three or a test names the drift. A consumed surface that emits ad-hoc JSON has no such floor, so a shape change there is silent by construction. An envelope an embedder depends on therefore carries the same no-silent-change discipline as an invariant: the shape changes deliberately, under review, with a test going red here first - before any embedder feels it.

The read, commit, and tamper-evidence surfaces are all under this contract now: `audit verify` (the `views` verdict included), `audit checkpoint`, and `audit export` / `audit verify-pack` (prefix, window, and selective alike) are pinned in `schema --result`, byte-pinned in the golden set, and emitted as typed methods by `generate python-client` (`audit_verify`, `audit_checkpoint`, `audit_export`, `audit_export_window`, `audit_export_selective`, the offline `audit_verify_pack` / `audit_verify_pack_window` / `audit_verify_pack_selective`, and the receipts' `audit_receipt` / `audit_verify_receipt`) - no bridge between them and the embedder. The deploy step joined them when an embedder was found parsing its printed plan: `provision indexes --json` is the `provision_report` envelope, in the golden set, and the client's `provision_indexes()`. The `evaluate` score reports (single, batch, and train/test-split forms) are pinned in `schema --result` and the golden set too - they are what a discovery harness consumes - and the generated client's `evaluate()` returns them typed, as `rehearse()` does the rehearsal report. Their `semantics` names the rule, `case_bound_admission_v4`: a commit is charged to a candidate invariant iff the obligation admission would have raised for it fails, the same case-local rule the commit gate runs, so an inherited violation is never charged and a fresh one beside it is.

## The generated Python client (`generate python-client`)

```bash
morpholog generate python-client <file.morph> --out <dir>
```

emits a complete, self-contained `morpholog_client/` package:

- **Value codecs**, both directions: decimals as `decimal.Decimal` end to end, aware datetimes with naive ones refused on write, a tagged quantity as `values.Quantity` with its unit, and a duration as `values.Duration`, an exact count of nanoseconds in the binary's range. `Duration.from_iso` and `to_iso` read and write the wire's spelling, and `to_iso` writes the binary's own, so a digest over a duration matches the kernel's. `from_timedelta` and `to_timedelta` convert exactly or refuse, since a `timedelta` holds only microseconds. The client does no arithmetic on durations.
- **Envelope models**, strict on keys and values: a field this client does not know, or a value of the wrong type, constant, enum or range, raises `EnvelopeError` instead of dropping data or passing it through. String formats such as a UUID are not checked.
- **The subprocess adapter** over the whole surface this guide pins: `propose`, `propose_batch`, `transact`, `explain`, `explain_acts`, `check`; the reads `claims`, `derived` and their `_named` forms, with `as_of` as a transition id or an RFC 3339 timestamp; the audit tail as `audit()` / `audit_named()` with the `--after` cursor and no limit, since the poll loop is the caller's own (the session's `audit` read takes one, because a session answer is one message), and `rejections`, `coverage`, `guarantees`; the deploy steps `init`, `migrate()` with `check=True`, and `provision_indexes()`; `hash()`; the candidate questions `evaluate()` and `rehearse()`; the tamper-evidence surface (`audit_verify`, `audit_checkpoint`, `audit_witness`, the three exports and their offline `audit_verify_pack` forms, `audit_receipt` and `audit_verify_receipt`); and the outbox lease (`outbox_claim`, `outbox_complete`, `outbox_release`).
- **A model per declaration**: a frozen request dataclass per transformation with fields in declaration order and `to_args_named()`; a read model per predicate parsing the named read's values by declared kind; a payload per intent with the positional order baked in. Each refuses a value of another kind with `CodecError`; none calls `schema --intent` at runtime.
- **The stamps** in `__init__.py` (`PROGRAM`, `MODEL_HASH`, `MORPHOLOG_VERSION`), the Python floor (3.12) enforced at first import, and `open_client()` / `open_session()` / `connect_service()`, which check the binary or the service against the stamps at first use.

Decoded values keep their types, so `json.dumps` cannot print an envelope as it stands; `envelopes.to_json(envelope)` prints any of them, decimals as exact text. That output is not the wire shape, and nothing reads it back.

`--check` compares the would-be output against what is already at `--out` and writes nothing: it exits zero when the package holds exactly the generated files and every one agrees, and non-zero otherwise, naming every file that differs or is missing and every entry the generator would not write, `__pycache__` aside (an absent package is drift, not a pass). **The exit code is the contract**; the stderr lines naming what drifted are for a human reading a failed CI log, deliberately not a machine surface - there is nothing here to parse, so nothing to drift silently. It is the regenerate-into-a-tempdir-and-diff gate both consumer repos wrote by hand, as one subprocess:

```bash
morpholog generate python-client billing.morph --out . --check   # zero, or drift
```

Construct one client per process and database URL and keep it. `open_client` checks the binary and the programme against the package's stamps once, by running `hash` immediately before its first call, so a client built per request pays that extra spawn on every proposal. The same holds for a session, which is one resident process.

The properties that make it a contract rather than a convenience: **stdlib-only** (no dependency treadmill; richer types are the embedder's to build on top), **deterministic** (the same binary and programme produce byte-identical output, so the drift check is regenerate-and-diff), **type-true** (a parsed model holds the types its annotations declare, and the package type-checks under the mypy version CI pins), and **whole-run refusal** (a programme whose contract the client cannot carry - a Duration field, a parameter with no single concrete kind, a Python-keyword field name - fails generation with every finding listed and nothing written; no partial packages, no silent mangling). The worked embedder (`examples/etrm_embedder/`) runs on its committed output. `check` hints a field or parameter name the generator would refuse, a Python keyword or a reserved member, before anything is hashed or provisioned.

## When the programme changes and the ledger stays

A new programme does not need a new ledger. Each audit row records the hash of the programme that admitted it (`model_hash`), so one log can hold rows admitted under several. When the change reshapes no predicate, this still holds:

- `audit verify` passes. It replays the audit log against the claims table and checks the Merkle tree, and it reads no programme.
- `inspect claims`, with or without `--as-of`, reads stored claims, not rules. With `--named`, the programme you pass decodes the fields.
- A row admitted under the old programme keeps the old hash.
- A receipt names the programme that computed its answer, and verifies against that programme. Keep the old source beside the new one, at its commit, with the release that made the receipt.
- Claims admitted under the old rules are not checked again because the rules changed. A new or tightened rule judges each later change over the cases that change touches. Where history already breaks the rule in one case, that breach does not refuse a change the rule judges over another case; other rules and gates still judge it as usual. A change that touches the breaking case is refused. A rule checked whole (`cases: whole`) is judged whole, so there one old violation refuses every change that re-checks it.
- An intent already in the outbox is delivered as it was admitted. The worker asks no rule, and a pending intent cannot be withdrawn. Where a stale approval could do harm, [let a second act queue it](#when-an-approval-may-go-stale).

Before deploying, ask `evaluate`. `morpholog evaluate new.morph` replays the committed log under the new programme's invariants, which are not deployed, and names for each one the past commits it would have refused, where admission would have refused them. With `--pack` it runs offline against an exported pack, which suits CI. The generated client's `evaluate(pack)` returns the same report as a typed `ScoreReport`, and without a pack it reads the client's database. A programme it cannot score, one using `pre(...)` for instance, raises `MorphologError`: that means not evaluated, which is not the same as refused. It scores invariants only; a tightened `require` is a question for `rehearse`, below. A `require` added since the commit is the usual finding there, and `evaluate` does not see it: `evaluate` scores the candidate's invariants commit by commit, `rehearse` re-decides each whole act. It says what the new invariants would have refused in the history you have, not that the new programme is safe to deploy: a reshaped predicate, for one, is outside what it judges.

A zero is a check, not an absence of one. Over a history `audit verify` calls `consistent`, a state invariant reported with `initially_holds: true` and `would_refuse: 0` holds over the live table today, whether its plan checks it by case or whole: the commit that first broke it would have been charged. A rule using `pre(...)` is outside this, and `evaluate` refuses to score one. `initially_holds: false` means violated from the empty start, so no commit is ever charged with it; read it before the count. `crates/morpholog-examples/tests/score_soundness.rs` holds the scorer to this over generated histories of every gallery programme.

For the whole programme, ask `rehearse`. `morpholog rehearse new.morph` re-decides every committed proposal under the new programme through the ordinary kernel: its gates, bindings, claims and intents, not only its invariants. Each proposal is decided against the state the audit rows before it build in canonical order, and reported as `same` (the same effective change and the same intents), `different_delta` (admitted, with the recorded and candidate effects both shown), `would_reject` (the first rule that refused, its kind, the bindings it was judged under and what it compared), `would_error` (the kernel errored after accepting the arguments, with `kind` naming which kernel error) or `unreplayable` (`because` is `no_such_act`, `arity` or `draws`: an act the candidate lacks, arguments its parameters do not take, or more fresh subjects than the row recorded; the prose `reason` beside it, never a substitution). Rows decided the same way are counted in `totals` and not listed; `totals.unreplayable_because` splits the unreplayable rows by cause, so a rulebook that grew a field over its life reads its `arity` count without scanning rows; `refusals` counts each proposal once, under the first rule that refused it. Each listed row carries the `model_hash` of the programme that admitted it, beside its `semantics_version`, both absent on rows older than their recording. That is how to read a `would_reject` after a programme change: a rule the admitting programme did not have is a rule newer than the row, and a rule it did have is the same rule deciding differently. Keep the hashes of the programmes you have served, and a script can judge the rows admitted under the current one alone. A recorded fresh subject is fed back to the act, so `new Subject()` mints the recorded id. With `--pack` it runs offline against an exported pack. On a long record it says it is working: a line on stderr every ten thousand rows, as `audit verify` prints, and stdout is only ever the report. The generated client's `rehearse(pack)` returns the same report as a typed `RehearsalReport`. It re-decides the recorded arguments, so it cannot vouch that every stored claim fits the candidate's declarations: a stored claim that no recorded row admits again goes unseen. That is `check --database-url`'s question, and a deploy gate asks both.

The report ends with `final_record`: the rules the record breaks as it stands, each with one case. A proposal is checked over the cases it touches, so a case broken earlier can stand unnoticed, and this is the one command that judges the whole of it. A rule that reads `pre(...)` judges a change and not a record, so it is listed under `not_judged`.

**`same` for every row does not say the new rules are safe.** The log holds the acts that were admitted. A rule that only became looser admits them all again, and nothing shows what else it now lets in. Test that with acts the new programme must refuse.

`rehearse` exits zero whatever it finds. The report is the result, as a batch's receipts are, and `totals` is what a gate reads: `jq '.totals.would_error + .totals.different_delta'`, say, counts the rows the candidate errors on or admits with a different effect. Read each listed row before concluding anything from a count. On a long record, when a candidate changes one act, the log gives a fast first look: `inspect audit` lists the rows that act decided, the ones the change may matter for. It does not decide them again under the candidate, or follow what later rows did with their effects, so it narrows the question rather than answering it. When the change must be shown safe for the record, rehearse it. On one record of 137,398 rows, reading a respelled act's 59,377 recorded transitions took 0.3 s, where the full rehearsal had not finished in 36 minutes.

Rehearse when the pinned binary moves, not only when the programme does. The programme hash names the rules, not what a binary makes of them, so a new release can decide a committed proposal differently under the same hash. A CI that rehearses on change should key on the binary pin as well as the hash.

Two limits, which the report's `contract` line (`canonical_audit_prefix_v1`) names. The prefix state is each row's recorded operations applied in the one audit order, `(audit_order, act_ordinal)`. That is not always the state the decision read: see [what the record says about a decision](#what-the-record-says-about-a-decision). `evaluate` reconstructs state the same way and carries the same limit, and its `--train-until <timestamp>` splits by each row's instant as its snapshot holds the log, settled or not. And it compares whole programmes: a candidate built on a newer baseline carries that baseline's other changes, and a refusal by one of them is a true answer about the candidate, not about the amendment you meant to measure. To measure one rule, build the candidate from the programme that admitted the rows plus that rule alone. The log holds admitted history only: a rehearsal says what the candidate would have refused, never what demand there was, and nothing about proposals it has not seen. A row admitted under another semantics version is still rehearsed under this binary's, which the report states beside each row's; that is the question asked, not a reproduction of the original decision.

A reshape is refused: see [a predicate's shape, once there is history](#a-predicates-shape-once-there-is-history). `check --database-url` says so before the deploy, and every proposal after it.

Then run the deploy sequence below with the new programme. A new rule can need new indexes, and a generated client pinned to the old model hash refuses the new programme until it is regenerated.

`crates/morpholog-cli/tests/ledger_across_programmes.rs` runs each of these on one ledger; `rehearse_e2e.rs` runs every rehearsal class over another.

### What the record says about a decision

The audit log says exactly what each commit changed. It does not always say what the commit's decision read.

Two proposals can overlap. One halts a venue; the other, which began before that was committed, rests an order there. PostgreSQL accepts both, because there is an order in which they make sense: the order first, then the halt. But the log is in the order the effects were written, and it can put the halt first. Nothing in it says that the order's decision never saw the halt.

This section is about rows written since migration 027, which came with v0.0.17. A database made since then has no others. Older rows record what each act proposed, not what it changed, and their order is not certain, so none of the guarantees below reaches them. The claims as they stood at the migration are on record, and `audit verify` can answer `indeterminate` when the older rows do not lead to them.

What you can rely on:

- **The effects are exact.** Applying the rows in order rebuilds the claims, overlap or not. That is what `audit verify` checks.
- **A decision read nothing from after its own row.** Every commit it saw stands before it in the log. Some commits that stand before it, it may not have seen.
- **Its gates held in the state it read.** If an act must `require` a named claim, and the row's arguments name that claim, then the claim was there when the act was decided.

What you cannot conclude:

- **The rows before a commit are not proof of what it read.** They are, if it overlapped no other proposal, but the log does not record whether it did. Its times do not settle it either: a commit can begin after another took its place in the log and still not see it.
- **`rehearse` is not a re-enactment.** It decides each act again, gates and all, from the state the rows before it build. `would_reject` under the programme that admitted the row does not show it was wrongly admitted, and `same` does not show it read those rows.
- **`evaluate` does not decide the act again.** It applies the row's recorded changes to that same state, and asks which of the new invariants the result breaks. So `would_refuse` is about the record as the log orders it, not about what the act was decided on.
- **`--as-of` a transition is a place in the log.** It can count a commit that the transition's decision never saw.

If you will need to show what a decision rested on, make it part of the act: pass the claim's identifier as an argument, require the claim, and admit a claim that names it. The covenant test in [the developer introduction](developer-intro.md) does this with the figure it used.

`crates/morpholog-postgres/tests/decision_context.rs` builds two histories, one where the act saw the halt and one where it did not, whose logs are the same row for row.

## The deploy sequence

A deployment that forgets a step still answers correctly, only slowly, so nothing fails to tell you. Run the sequence every time the binary or a programme changes. Its steps, one line each, are the checklist in [`docs/operating.md`](operating.md): [upgrading to a new release](operating.md#upgrading-to-a-new-release) when the binary moves, [deploying a changed programme](operating.md#deploying-a-changed-programme) when a programme does. On day zero `morpholog init --skip-if-exists` comes first; afterwards it is a no-op. This section explains the steps.

`init` cannot provision indexes. It provisions Morpholog's own tables and knows no programme; which indexes are worth building depends on the rules you deploy. A database reset with `init --reset` has no indexes until `provision indexes` runs again.

The `check` step is the exception. A programme that does not fit the stored claims [commits nothing](#a-programme-must-fit-to-commit), so each programme must fit the claims stored now and agree with the others on every predicate they share.

Because a forgotten step fails nothing, gate on it where a step can be skipped: `migrate --check` exits non-zero while the schema is not current, and `provision indexes --check` (with the same programme files, and `--history` where history views are read) exits non-zero while anything is left to create or repair, anything is stale, or a conflict needs an operator. Both change nothing and print the same report as the step they check. `migrate --check` reports on any database a Morpholog release made, one below the baseline included. A non-zero exit with no report means the state could not be reported: the connection failed, say, the `morpholog` schema is absent, or the migration record is inconsistent.

Every command that opens a database, `init` and `migrate` apart, asks first whether it is one this binary serves, and refuses by name before its first query when it is behind or ahead; how an existing deployment upgrades is in `docs/install.md`.

Name every programme the database serves in one `provision indexes` call. The plan is their union. A conflict in one applies nothing for any. `--prune` acts once, after every named programme's requirements are recorded, so there is no order to remember: an index one programme stops requiring and another takes up is kept, never dropped and rebuilt. Two files that declare the same programme name are refused, because requirements are recorded per name.

A programme you do not name keeps what it recorded on its last run, and its indexes are safe from your prune. The report lists them under `required_elsewhere`, each with the programmes that protect it. That list is also where a retired programme shows: its requirements stay recorded until a run under its name replaces them.

Statistics objects are reconciled for every programme at once, named or not: one object for each value the recorded requirements seek on, a single position or a whole key. One another programme needs is created if missing and kept, and one no programme needs is `stale`, dropped under `--prune`. After an upgrade, name every programme before you prune: one left out keeps the indexes the old binary recorded for it, and loses the statistics they were chosen by. A requirement recorded before positions were, for an index an operator's own index satisfies, has no position on record; the report names its programme under `positions_unknown_for`, and no statistics object is stale until that programme is provisioned again.

### A predicate with a part of its own

Every predicate's claims start in one shared part of the claims table, and PostgreSQL plans each read by the averages of all of them. So a predicate can become slow because of claims that have nothing to do with it. Give it a part of its own, and its reads are planned by its own claims alone:

```bash
morpholog provision storage                     # where each predicate is, and how many claims it has
morpholog provision storage Price --dry-run     # what would move
morpholog provision storage Price               # move it
morpholog provision storage Price --shared      # bring it back
```

What is admitted and what is refused never depends on where a claim is kept. Nothing else has to change: programmes, views and queries go on reading `morpholog.claims`.

- **Everyone waits while it moves.** The move is one transaction that holds the claims table alone, so every act and every read of claims waits for it to end. It takes its indexes and statistics along. If it is cut off, nothing has changed. If it cannot get the table within ten short tries, because someone is reading, it gives up and says so.
- **It reads the claims that stay, too,** to be sure that none was left behind. `--dry-run` says how many of each there are.
- **Only the schema's owner can run it.** The writer and the reader need no new grant.
- **An index of your own goes with it when its condition is `WHERE predicate_name = 'Price'` and nothing more.** Any other that may hold `Price` stays behind, and the command names it. If such an index is unique, the move stops instead: left behind, it would no longer refuse what it refused before.
- **A move stops at whatever else you put on the part and it cannot take along**: a constraint, a trigger, a view or function over the part itself, a publication. When a predicate comes back its part is dropped, so then any other index on it stops the move too. The command names each and changes nothing.
- **Stop every process of a release before this migration first.** Such a process does not know that a predicate can move.

**A long report of your own needs one more line.** A transaction at `REPEATABLE READ` or `SERIALIZABLE` sees the database as it was at its first query. If a predicate moves between that and its first read of the claims, it looks in the new part, where its snapshot sees nothing. So take the lock that Morpholog's own transactions take, before any query:

```sql
BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;
LOCK TABLE ONLY morpholog.claims IN ACCESS SHARE MODE;
-- the report
COMMIT;
```

It blocks nobody but a move. A transaction that has already run a query has its snapshot, and has to start again. A single statement, or a transaction at the default level, needs none of this.

### `morpholog provision indexes --json`

```json
{
  "applied": true,
  "dry_run": false,
  "indexes": [
    { "action": "keep", "name": "morpholog_ci_journalentry_0_vk1_0123456789ab",
      "needed_by": [
        { "kind": "transformation", "name": "bill_entry", "program": "billing" },
        { "kind": "invariant", "name": "balanced", "program": "ledger" }
      ],
      "positions": [0], "predicate": "JournalEntry", "required_by": ["billing", "ledger"] },
    { "action": "stale", "detail": "required by no programme; dropped",
      "name": "morpholog_ci_journalline_1_vk1_456789abcdef", "needed_by": [],
      "positions": [1], "predicate": "JournalLine", "required_by": [] }
  ],
  "programs": [
    { "hash": "sha256:...", "program": "billing" },
    { "hash": "sha256:...", "program": "ledger" }
  ],
  "prune": true,
  "required_elsewhere": [
    { "name": "morpholog_ci_period_2_vk1_cdef01234567", "required_by": ["reporting"] }
  ],
  "statistics": [
    { "action": "keep", "name": "morpholog_cs_vk1_p0", "positions": [0],
      "required_by": ["billing", "ledger"] }
  ]
}
```

- `dry_run` and `prune` say what was asked, so a report read later from a log still says what it is. `applied` says whether anything changed: false for a dry run, and false when a conflict stopped the run.
- An index's `action` is one of `keep`, `create`, `repair_invalid`, `satisfied_externally`, `stale`, `conflict`; a statistics object's is `keep`, `create`, `stale` or `conflict`. A dry run reports the same actions the applying run takes.
- A run that applied under `prune` dropped every `stale` index and statistics object it lists.
- `required_by` names the programmes that require the index or the statistics object once every named programme's requirements are replaced: the named ones and any other the database has recorded.
- `positions` are the argument positions an index or a statistics object covers, in order: one, or the fields of a unique key.
- **A statistics object's `positions` was `position`, one number, in v0.0.25 and before.** Nothing is printed under the old name. A script that reads `.statistics[].position` gets null from this release, with no error, so change it with the binary: `.positions[0]` where there is one, and expect more than one. The generated client refuses a report of the other form, so regenerate it, and read a saved v0.0.25 report with the client generated then. An index's `positions` was a list already and still is. Tell indexes apart by `name`: until the prune that ends an upgrade, one report can hold two over the same predicate and positions, the old binary's `stale` and this one's.
- `needed_by` says why: each invariant whose compiled check seeks on the index, and each transformation whose reads, or check that an admit is new, seek on it, sorted by programme, kind and name. It covers the programmes named in this call only. The database records that another programme requires an index, not why, so such a programme is in `required_by` alone. An empty `needed_by` does not mean the index is unneeded. The printed plan ends each index line with the same list, as `program/kind name`.
- `positions_unknown_for` names programmes outside the call with a recorded requirement whose position is not known. While it is not empty no statistics object is stale.
- `detail` is a sentence for an operator, present when there is something to say. Decide on the typed fields.
- The order never depends on the order the files were named in: programmes by name, indexes by name, statistics by `positions`.

Exit codes: zero, or one on a conflict with the report already on stdout. Anything else that goes wrong - a file that does not parse, a database that cannot be reached - prints no report.

## Re-provisioning a development database (`init --reset`)

`init` provisions once and never drops or migrates. For a development database that wants a clean slate, `--reset` drops the `morpholog` schema and everything in it, then provisions fresh - the `DROP SCHEMA morpholog CASCADE` that two consumer repos were shelling out to `psql` for.

It is destructive, so the acknowledgement is part of the contract: `--reset` alone refuses (naming the target it would have destroyed, so a mistyped production URL is visible before anything happens), and `--i-know-this-deletes-data` alone refuses too, so a stray acknowledgement left in a script cannot lie in wait for a later `--reset`. The report distinguishes dropping a schema from finding none, rather than implying it removed something that was never there.

Up to v0.0.24 the stored copies of derived claims lived in a schema of their own, `morpholog_read`. While it is there, `init` refuses to drop a ledger or to make one, because a view over the copies would go on showing the old ledger's figures. The refusal prints the statements that remove them.

The test-fixture shape it is for, once per session:

```python
@pytest.fixture(scope="session")
def governed_db():
    subprocess.run(
        ["morpholog", "init", "--reset", "--i-know-this-deletes-data",
         "--database-url", DEV_URL],
        check=True,
    )
```

### A seeded ledger per test (`createdb -T`)

A suite that seeds the same world many times can seed it once and copy it per test. PostgreSQL copies a database whole: `createdb -T seeded test_1`. The copy is a complete ledger. It decides, verifies and exports on its own, and a closed source gives a closed copy. PostgreSQL refuses the copy while any session is connected to the source, so close the seeding client first.

A copy shares three things with its source:

- **The audit prefix**, with its transition ids and checkpoints. A copy is a fork of the record. That is fine for a test, and never a second live deployment.
- **The least-privilege roles.** Roles belong to the cluster, so `init` and `migrate` on a copy warn that its roles also reach the source, as they do for a rehearsal copy.
- **Pending outbox intents**, with the same idempotency keys. Do not deliver them for real from a test copy: use a fake deliverer, or no worker. Workers on several copies would repeat the same external actions.

Advisory locks are per database, so copies never wait on each other.

## Reading governed state as SQL (`generate views`)

The Python client is the *write* contract; this is the *read* contract for anything that speaks SQL - BI tools, dashboards, the embedder's own projector.

```bash
morpholog generate views <file.morph> [--schema morpholog_views] [--out views.sql]
morpholog generate views x.morph --out views.sql &&
  psql -v ON_ERROR_STOP=1 -f views.sql "$DATABASE_URL"
```

emits one **atomic** SQL script: `BEGIN;`, a `CREATE SCHEMA IF NOT EXISTS`, one `CREATE OR REPLACE VIEW` per declared **base** predicate over `morpholog.claims` and one per **derived** predicate computed from its definition (see "Derived views" below), a `_morpholog_catalog` view recording each view's `kind`, and `COMMIT;`. With `--out` it writes the file; otherwise it prints the same bytes to stdout. Like the Python client, it is **deterministic** (drift check = regenerate-and-diff, `morpholog generate views <file.morph> | diff - views.sql`, which exits non-zero on any difference; a committed golden lives at `examples/10_trade_lifecycle/trade_lifecycle_views.sql`) and **whole-run refusal** (an un-emittable identifier - a non-lowercase or over-63-byte field name, a `_morpholog_`-prefixed field, or two predicates colliding on one snake_case view name - fails with every finding on stderr and nothing written). A SQL reserved word like `limit` is **quoted, not refused** - every generated identifier is double-quoted, so a reserved-word column or view is valid DDL; consumers quote it in their own queries (`SELECT "limit" FROM ...`).

What an embedder needs to know to consume it:

- **Schema and naming.** Views land in `morpholog_views` (override with `--schema`), namespaced away from the governed `morpholog` schema. Predicate names become snake_case view names (`TradeSettled` → `trade_settled`), acronym-aware (`PPAContract` → `ppa_contract`); field names are preserved as declared.
- **Columns.** Provenance first - `_morpholog_asserted_in`, `_morpholog_asserted_at`, and the raw `_morpholog_arguments` (the exact governed JSONB) - then the business fields in declaration order, each cast to its natural PostgreSQL type (Subject→`text`, Decimal→`numeric`, Date→`date`, Timestamp→`timestamptz`, Duration→`interval`, Bool→`boolean`, unit-tagged Quantity→`numeric` over the amount with the unit in a `COMMENT ON COLUMN`). `Collection` and `Any` are exposed as `jsonb` (`Any` as the whole tagged object). `_morpholog_shape_matches` comes last.
- **A NULL field is not an empty one.** A field shows a value only where the stored one is of the declared kind and unit and PostgreSQL's type can hold it. An older record can hold another: a size in `kW` where the field is now `Decimal[MW]`. Such a field is NULL, never a number in the wrong unit, and `_morpholog_shape_matches` is false on that row; it is also false when the claim has another number of fields. `SUM`, `AVG` and `MAX` pass over a NULL, so **a total can be too small with no error**. Ask for the flag beside the figure, and use the figure only when it is true:

  ```sql
  SELECT sum(size) AS total, bool_and(_morpholog_shape_matches) AS complete FROM morpholog_views.lot;
  ```

  A collection is checked only for being a list. Its column is the stored JSON, in which each element still carries its own kind and unit, so read those. `_morpholog_arguments` holds what was stored, and `check --database-url` lists such claims. Two such rows can show the same key, so `identity` holds among the rows the flag marks true.
- **What a filter costs.** A filter on a base view's column reads every claim of the predicate, and so does a join: the indexes `provision indexes` builds serve the rules, not the typed columns (measured on 100,000 claims: about 20 ms to find one). If an application reads a large predicate by one column often, give that column an index of your own. Copy its expression from the generated script, up to the `AS`, and name the predicate:

  ```sql
  CREATE INDEX trade_by_id ON morpholog.claims ((
      CASE WHEN arguments -> 0 ->> 'type' = 'subject' AND jsonb_typeof(arguments -> 0 -> 'value') = 'string' THEN arguments -> 0 ->> 'value' END
  )) WHERE predicate_name = 'Trade';
  ```

  The same read then takes about 2 ms. Made on `morpholog.claims`, the index covers a predicate that is later stored apart too. To build one without stopping writers, name the part that holds the predicate: `CREATE INDEX CONCURRENTLY trade_by_id ON morpholog.claims_shared (...)`. PostgreSQL refuses `CONCURRENTLY` on `claims` itself, which is a table in parts. Do not make it `UNIQUE`: what must be unique is a rule, and an act that meets such an index fails with a database error. The index serves the view only while the two expressions are the same, so after an upgrade compare the script and check the plan with `EXPLAIN`. An index on the expression an earlier release generated no longer serves the view. A date, an instant or a duration cannot be indexed this way: PostgreSQL does not count reading one from text as fixed.
- **Read-only - an interface, not a boundary.** Each view wraps its source in a `WITH`, which makes it non-updatable: `INSERT`/`UPDATE`/`DELETE` through it fail. This stops accidental writes through the read surface; it is *not* a security control - a role with direct write on `morpholog.claims` still writes. Grant accordingly.
- **Precision.** `timestamptz`/`interval` are microsecond-resolution; a Morpholog timestamp/duration can carry nanoseconds. The typed columns truncate below a microsecond; `_morpholog_arguments` always holds the exact source, so read it when sub-microsecond exactness matters.
- **Applying and evolving.** Apply the whole script in one shot - it is transactional, so a failure rolls back rather than leaving a half-built surface. Write it to a file and apply the file: a run that is refused writes nothing and exits non-zero, but in a pipe the shell reports only `psql`, which succeeds on empty input. Apply it with `psql -v ON_ERROR_STOP=1`: without it `psql` continues past a failed statement and exits `0`, so the shell sees success even though the transaction rolled back; `ON_ERROR_STOP=1` makes the shell exit code match the SQL outcome. Across model versions, **adding, renaming, removing, reordering or retyping a field changes that one view's columns**, which `CREATE OR REPLACE VIEW` refuses, so the script fails whole. Drop that view first (`DROP VIEW ... CASCADE`, which takes the catalogue and anything of yours that reads the view), then apply the script and grant again. The other views keep their grants and the views you built on them.
- **The script is the whole surface.** `morpholog_views._morpholog_catalog` carries the programme name, the model hash (the *same* `MODEL_HASH` the Python client stamps - pin CI to it), and the predicate→view inventory. After the script is applied, the generated views in the schema are the ones it creates: a view for a predicate since removed or renamed is dropped, and so are the history views when the script was made without `--history`. Each is named in a notice. It never uses `CASCADE`: if a view of yours reads one, the script fails, PostgreSQL names your view, and nothing changes. What you made in the schema is never touched.
- **One programme to a schema.** Since the script drops what it does not create, it first refuses a schema that may hold another programme's views: one whose catalogue names another programme, or one with a generated view that neither the catalogue nor the script knows. The error says what to do. Give each programme its own schema with `--schema`. A view an earlier release left behind is refused the same way, once, with the statement that drops it.
- **The catalogue never lists a view that does not exist.** It depends on each view it lists, so PostgreSQL drops it with the first one that goes. `init --reset` takes it away with the views, and you drop a view it lists with `DROP VIEW ... CASCADE`. Either way, apply the script again.
- **The surface is sealed.** At apply time - inside the same transaction that creates the views - the script records each view's definition hash *as PostgreSQL stores it* (`pg_get_viewdef` read back, the catalogue included) into `_morpholog_view_defs`. `morpholog audit verify --views-schema morpholog_views` cross-checks the catalogue's intended inventory, that seal, and the live views: a view redefined in place under the same name - which the inventory and the model hash cannot see - reports `tampered` naming it, a dropped view or a deleted seal row reports it `missing`, and a surface applied before sealing existed reports `not_sealed` (visible, not a failure). A tampered surface exits one; put the verify in the same CI leg that pins `MODEL_HASH`.
- **Derived views compute, base views read claims.** A derived predicate's view is generated alongside the base ones, and works out its rows from the derived claim's definition when it is read. It leads with `_morpholog_model_hash` and `_morpholog_error`, then the typed business fields; it has no `_morpholog_arguments` or `_morpholog_shape_matches`. The catalogue's `kind` column marks each view `base` or `derived`. (The column kinds come straight from the derived claim's declared head predicate - validation already requires it - so no separate inference is involved.)

### The description of the views (`--describe`)

```bash
morpholog generate views x.morph --out views.sql --describe views.json
```

writes, beside the script, a JSON description of the surface the script creates, pinned as `view_surface` in `schema --result`: the programme and model hash, the schema, the catalogue and seal names, and every view with its columns in the view's order, each column's role (`metadata` or `field`), its Morpholog kind as `schema` spells kinds, the PostgreSQL type the view casts to and, for a field, its declared position; and `identity`, the column sets whose values identify a row of the view. For a base view these are the keys the programme guarantees (`unique by`, `current pointer by`, an `effective by` key with its date), or every field when it declares none, since two identical claims are one claim; for a derived view, its keys. A set holding a timestamp or a duration is left out: its column keeps microseconds where the claim keeps nanoseconds, so two claims can show the same value. A view then names its `_morpholog_arguments` column, the exact claim, instead; a live derived view has no such column and may name nothing. It is what a host builds its read models from instead of restating every column: the generated Python client reads it (`envelopes.read_view_surface`), and a model factory of a dozen lines turns it into ORM models, with `ViewDescription.single_key()` naming the one column a model may take as its identity and `None` when there is none, in which case the factory should refuse rather than invent one. Deterministic, like the script; `--describe` is explicit, and stdout stays the script.

Three things the description does not do. It does not prove the views are deployed: before trusting it, read `<schema>._morpholog_catalog` and check every row carries its model hash and the same views of the same kinds (`envelopes.catalogue_differences` does exactly that, given the rows), and let `audit verify --views-schema` prove the deployed definitions against their seal; the three checks are complementary, not interchangeable. It does not deploy a change: a field added to a predicate, renamed or changed in kind needs its view dropped and recreated first, the regenerated models then pick it up with no edit, and an application rebuilds its models on restart, not while running. And it carries its own `format`, apart from the model hash, which moves only with the programme.

### Derived views

```bash
morpholog generate views x.morph --allow-unsupported-derived Elapsed --out views.sql &&
  psql -v ON_ERROR_STOP=1 -f views.sql "$DATABASE_URL"
```

A derived predicate's view is computed from its definition at read time, over `morpholog.claims`: the rows are the kernel's, the distinct key tuples of the domain with each value computed under them, and a read straight after a commit shows the new figure. There is nothing to refresh.

**A claim SQL cannot compute refuses the whole run**, by name and with the reason, so a view never goes missing without the run saying so. To go without that one view, name the claim with `--allow-unsupported-derived <Derived>`, once per claim. The run then writes the other views and says on stderr what it left out and why, and `--describe` lists the same under `left_out`. A read of the missing view fails with "relation does not exist"; `morpholog inspect derived` answers for every claim, and at a past moment. The exception is for the claims named and no others: a programme change that puts another claim out of SQL's reach still refuses, rather than drop a view that worked. An exception for a claim that can be a view is refused too, so none is left behind to do that later.

The SQL is the compiled invariant checks' renderer applied to the definition, with the same exact decimal arithmetic, so it is held to the kernel the same way, by a differential over generated states, built edge states and governed histories; what it cannot express is refused (`value` lookups, an extremum over a set inside arithmetic or over a position that is not a decimal, an `if(...)` inside a sum's target, a value of a kind other than a decimal that is not a literal, a key or an `if(...)` choosing between them, time arithmetic, an `or` directly in a sum's body whose branches can hold together). A domain may call a condition whose body is an `or`, such as a permission held either as a superuser or through a group, so the condition the gates use is the one the view reads; each key tuple the branches bind is kept once. An `or` that only tests names already found reads live wherever it is written: in the `over` line after the claims, in a condition it calls, or under `not` or `exists`, `Entry(order, size) and (Cancel(order) or size > 5)`. Every branch is computed, as in the kernel, so a branch that fails marks the row even where another holds. An `or` written in the `over` line whose branches find a key, or a name a later condition reads, is refused: name it with `define` and call it first. A sum's target may be computed from each matched row, over the decimals the body binds and literals, such as an order total `sum(q * price * (1 - d / 100) | SalesLine(l, order, _, q) and LinePrice(l, price, _, d))`, so a total needs no stored line amount kept in step with its inputs. The target may also call a value definition, `sum(net(price, q, d) | ...)`, so one formula serves every view that sums it. The body may call a condition that binds, such as the rate in force, `sum(q * in_base(p, r) | Line(_, order, q, p, c) and current_rate(c, r))`, even when the condition can raise: a row where it does names the failure, as the kernel would. So a gate and a view read one conversion. Two sums need another spelling, and the refusal says which: a called condition that works out a sum of its own must come after the claim that supplies its names, `sum(q | Line(l, part, q) and short(part, l, q))`; and a sum over a condition alone is a choice, `if(is_open(order), 1, 0)`, not `sum(1 | is_open(order))`. Adding a claim beside that condition would count the claims instead. Division rounds as the kernel's does. A target that brings in an aggregate of its own, or that carries a unit, is refused by name.

`provision indexes` adds the indexes a live view's joins seek on, named as the derived claim's need; without them each row's sum scans its predicate (measured on a view over 5,000 lines and 5,000 allocations: 120 seconds without the indexes, 43 milliseconds with them). A filter on a live view's key reaches the domain before any key is computed, so a read of one key computes that key alone (measured on a view over 10,000 orders and 30,000 fills: one order's figure in about 4 milliseconds, against about 106 when every key was computed). Finding that key's rows still scans the domain's predicate, as a filter on a base view does: the typed columns are not the seek expressions. Only a comparison of the key with values reaches the domain: `WHERE key = $1`, `WHERE key = ANY($1)` or `IN ('a', 'b')`, under a custom or a generic plan. A join on the key, `IN (SELECT ...)` or a `LATERAL` subquery computes every key first: on this generated view, PostgreSQL's planner does not move a join condition into its `DISTINCT ON`, and a later planner might plan differently (measured on a view over 10,000 orders and 24,000 fills: a page of 25 orders by a literal `IN (...)` in 5 milliseconds and 444 buffers, by `= ANY($1)` in 7 milliseconds and 443, by a join in 136 milliseconds and 44,580). So to show a live figure beside a page of a list, read the page's keys, then read the view by `= ANY` of them; for most of a list, one join over the whole view costs no more than computing it once. A key column shows its value only where the stored value is of the key's declared kind, and NULL otherwise, as a history view's field does: a deployment can hold such a value from before admission held each claim to its kinds. A key of a collection or of any kind can be spelt two ways under one value key, so a filter on it waits for the whole view.

**A stored copy of a costly figure** is the application's own, over the generated view:

```sql
CREATE MATERIALIZED VIEW exposure AS TABLE morpholog_views.exposure WITH NO DATA;
```

PostgreSQL refuses a read of it until the first `REFRESH MATERIALIZED VIEW`. It is as old as its last refresh, and it keeps a changed programme's old figures until the next: its `_morpholog_model_hash` column says which programme they are from.

**Up to v0.0.24 a derived view read a cache**, unless it was generated with `--derived live`. Such a view has other columns, and PostgreSQL refuses `CREATE OR REPLACE VIEW` when a view's columns change (`cannot drop columns from view`, or `cannot change name of view column`), so the script fails and nothing of it is applied. `migrate` removes the tables behind the cache, so it needs those views gone too: `migrate --check` prints the statements that drop them, your own views over them included ([the upgrade](operating.md#upgrading-to-a-new-release)). Drop them, migrate, apply the script, then recreate your own.

Where the kernel could not compute a row (a sum past the decimal range, a value of another kind in a sum, a comparison in a sum's body over a stored value of another kind, a sum's computed target with a zero divisor, a figure no decimal holds, an operand of another kind, or a result that carries a unit, on one of its rows), the live view does not hide it and does not invent a value: the values that raise are NULL and `_morpholog_error` names the class of failure, `sum_range`, `sum_kind`, `compare`, `value` (a calculation with any part of it that cannot be computed, a raising condition inside it included, a sum's computed target among them, or a key or a value held in another kind or unit than its column), `lookup_none` and `lookup_many` for a `value P(...)` that meets no claim or several, `extremum_empty` for a `max` or `min` over nothing, `extremum_kind` for one over a value of another kind, `scope` for a raising condition inside a sum, a `max` or `min`, or a call, or `domain` for a row the `over` line cannot decide (below); on every row the kernel computes it is NULL. A `max(x | body)` or `min(x | body)` over a decimal, an amount with a unit, a date, an instant or a duration renders as a whole value line or a branch of an `if(...)`. Over a decimal or an amount `x` can be a calculation, `max(a + b * k | Line(run, _, a, b))`; one that divides must be rounded to a step written out, `max(round(a / b, 0.01) | ...)`, and a matched row where it cannot be computed is a `value` failure; where the body can be empty and "none" has a meaning, say it: `if(sum(1 | body) > 0, max(x | body), 0)`. A number written straight into the table that Morpholog does not read, such as `NaN` or `1e3`, counts as a value of another kind wherever a figure adds it, orders by it or shows it (#1025). Read the two together: an empty sum is a zero, a computed value is a value, and a named failure is neither. `inspect derived` errors in the same case.

**A row marked `domain` may not be a row at all, so check for errors before you rely on a total.** An `over` line may compare, as "the terms in force" does:

```morph
derived LatestTerms(trade, version, mw):
    over Terms(trade, version, d, mw) and not (exists later: Terms(trade, _, later, _) and later after d)
```

A record from an older programme can hold a `d` that is no date. The kernel then cannot say which version is the latest, and fails the whole read. The view answers for each key: it shows every version of that one trade with `_morpholog_error = 'domain'`, and every other trade as usual. A marked row keeps the fields named in the derived claim's parentheses, `mw` among them here, since they say which row it is; what a `value` line computes is NULL. So a sum that ignores the mark counts an `mw` that may not belong. It marks a key wherever the kernel would fail on one of the rows behind it, even if another row of the same key is certain. So if no row names an error, the view is the whole claim. A condition named with `define` and called in the `over` line gives the same view as the condition written there: the same marks, and the same work. So does a condition of claims and tests called in a sum, if the call names every argument and the condition hides none. A call that hides one with `_` counts claims that differ only there as one, as the kernel does, and PostgreSQL then sorts the matches to find them.

Filtering the marked rows out is enough to list what is established. It is not enough for a total, a settlement or a risk figure, which would be short without saying so. Let the query give no figure where a row is marked. One statement reads the rows and the marks from one state of the record:

```sql
SELECT CASE WHEN count(_morpholog_error) = 0 THEN sum(mw) END AS mw,
       count(_morpholog_error) AS undecided
FROM morpholog_views.latest_terms;
```

Write every claim pattern of the `over` line before its comparisons. A claim still to be matched after a comparison that fails might match nothing, and the row would be lost, so a live view refuses that order by name. A call such as `terms_in_force_on(...)` matches a claim and then compares, so it goes after the patterns, and only one fits. Under `not`, `exists` or `forall` there is no such limit. A condition that compares in the branches of an `or` is refused where the call binds a name.

A value's `if(...)` is a `CASE`. As in the kernel, the test is always computed and then only the chosen branch, so a branch that is not chosen never names a failure. So it is with the default of a lookup: `value Order(order: order, currency: _, ..) default #none` computes the default only where no claim matches.

Arithmetic is for decimals and amounts with a unit. A subject, a flag, a date, an instant or a duration can be shown: a value the domain binds, a looked-up field, a literal of any of these kinds but a duration, the `max` or `min` of an ordered kind, or an `if(...)` choosing between them. A date computed from another (`placed_on + span(P1M)`) and a duration written out (`duration(PT1H)`) are refused by name. A column of kind `Decimal[GBP]` is the amount alone, so an amount held in another unit is never added in or shown: the row names the failure. Such a row was most likely written under an earlier declaration. The kernel gives a lone one as it stands, so there, and only there, the view fails a row that `inspect derived` shows.

**A figure several derived claims need is a value definition they all call.** A derived claim cannot read another derived claim, so the way to share a figure is not to compute it in one and read it from the other: name it once, `define completed_of(part) = (sum(q | Build(b, part) and Output(b, q)))`, and call `completed_of(part)` in each derived claim's `value` line. The kernel and a live view compute it the same way, so the figure is spelt once, and a derived claim that calls it renders live when the figure's body and the claim's own domain and values do.

A decimal or an amount can be calculated where the call is written: `height(a + 1, b)`. As in the kernel, it is computed once, before the figure, so one that cannot be computed fails the call even where the figure would not have read it. A figure that matches a claim on such an argument, `value Rate(k, _)` called with `k + 1`, is refused by name, and so is a sum that calls a figure this way for each row.

**A filtered list beside a live figure.** With `on_hand` as a live view and `item` as a base view, this can take seconds where the list without its filter takes milliseconds:

```sql
SELECT item, held
FROM morpholog_views.item JOIN morpholog_views.on_hand USING (item)
WHERE site = 'north' AND owner = 'us'
```

PostgreSQL has no statistics for a view's columns, so it can guess that the filter keeps one row, and then work out the whole of `on_hand` again for every row it does keep. In the plan this shows as a nested loop with the live view on its inner side and a guess of 1 row. Read the live view once instead:

```sql
WITH on_hand AS MATERIALIZED (SELECT * FROM morpholog_views.on_hand)
SELECT item, held
FROM morpholog_views.item JOIN on_hand USING (item)
WHERE site = 'north' AND owner = 'us'
```

This works out every figure once, so it suits a list. For one item, or a page of them, filter the live view by its key as above. An index on a filtered column does not reliably cure the slow plan.

### Reading a view often: keep the connection, prepare the read

A generated view is a relational expression over `morpholog.claims`, and a live derived view is a whole definition rendered as SQL. A selective read of one can take far longer to plan than to run: the planner expands every view it names and weighs the indexes `provision indexes` added to `claims` for each scan in it. A read sent as new text on a new connection is planned every time.

Measured on a read of one order by its key, joining a live derived view with four base views (19 scans of `claims`, 41 indexes on it):

| How the read is sent | ms a read |
|---|---:|
| a new connection for each read | 15.8 |
| one kept connection, not prepared | 8.7 |
| one kept connection, prepared | 0.23 |

Keep one connection (or a pool) for the reads an application repeats, pass values as parameters, and let the driver prepare the statement. Preparing saves parsing; whether it saves planning is PostgreSQL's choice. It plans the first five executions for their values, then uses one generic plan only if its estimated cost is below their average, counted with an estimate of what planning them cost. Here it switched and kept the generic plan; a read whose good plan depends on the value may keep being planned. A prepared statement is also planned again after a schema change to a table it reads, or new statistics for one (`ANALYZE`, including autovacuum's).

```python
import os

import psycopg
from psycopg.rows import dict_row

ORDER = 'SELECT status, remaining FROM morpholog_views.order_state WHERE "order" = %s'

conn = psycopg.connect(os.environ["DATABASE_URL"], autocommit=True, row_factory=dict_row)

def order_state(order_id: str) -> dict | None:
    # One text whatever the key, so it is prepared once on this connection.
    return conn.execute(ORDER, (order_id,), prepare=True).fetchone()
```

psycopg prepares a query by itself after five executions on one connection (`prepare_threshold`); `prepare=True` does it from the first. Formatting a value into the SQL text defeats both: every key is a new statement. So check rather than assume: `generic_plans` and `custom_plans` in `pg_prepared_statements` on that connection say which it did. Proposals still go through Morpholog; this connection is for the application's own reads.

**Several reads that must agree.** A page that shows a status from claims and a figure from a derived claim over them reads both through the generated views, in one transaction begun with `BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE`. `--as-of` is not for this. It rebuilds a past state from the log.

### History views (`--history`)

```sh
morpholog generate views x.morph --history --out views.sql &&
  psql -v ON_ERROR_STOP=1 -f views.sql "$DATABASE_URL"
```

The audit log records every operation a commit performed on the claims table. With `--history` each base predicate gains a second view, `<view>_history`, that shows those operations for the predicate with the base view's field names and kinds:

```sql
SELECT _morpholog_transformation, _morpholog_actor, _morpholog_ordered_at, _morpholog_op, quantity
FROM morpholog_views.stock_item_history
WHERE item = 'i3'
ORDER BY _morpholog_audit_order, _morpholog_act_ordinal, _morpholog_operation;
```

One row is one operation: `_morpholog_op` is `del` for a claim the act removed and `ins` for one it added, so a revision reads as a `del` and an `ins` in the same act. An admission that found the claim already present changed nothing and is left out. `(_morpholog_audit_order, _morpholog_act_ordinal, _morpholog_operation)` is the order of effects, and `(_morpholog_transition_id, _morpholog_operation)` is the row's identity, as the description says. The other metadata columns are the act's name, the attested actor, and `_morpholog_ordered_at`, the instant the transaction took its place in the order. That is the log's time, not the time anything happened in the world; a business that needs that time records it as a claim. Without `--history` the generated SQL is unchanged, and a derived predicate has no history view, since the log records no operations on it.

Replaying a history view from empty, each `ins` adding and each `del` removing, gives the predicate's claims exactly. The view adds no account of its own: it is the record `audit verify` already holds to the claims table. Morpholog supplies the changes; what a "stock movement" or a "shipment" is on a history page stays the host's reading of them.

**Where the history starts.** A database created by `init` on v0.0.17 or later is ordered from its first row, and the view is the whole history. A database migrated across 027 shows its baseline first: one `ins` for each claim the table held at the migration, under the name `morpholog.baseline`, with `_morpholog_asserted_in` naming the earlier transition that admitted the claim (NULL on every other row). The acts before the migration are not decoded. A baseline row carries the activation's own model hash, not the hash of the programme that admitted the claim, so it cannot say how the claim was declared then; `_morpholog_asserted_in` is where to look for the earlier admission.

**A row written under an earlier declaration.** The log outlives every declaration, so a history view generated from today's programme also reads operations written when the predicate was declared differently. Three columns are there for that:

- `_morpholog_arguments` holds the original tagged arguments on every row, and `_morpholog_model_hash` names the programme that wrote the row (on a baseline row, the activation: see above). These two are the authority for an old record.
- A field is decoded only where the stored value has the declared kind, a quantity's unit included, as in a base view. Otherwise the field is NULL, and the read still succeeds.
- `_morpholog_shape_matches` is true when the row has today's number of fields and every one shows its value. It is a statement about structure, never about meaning: a field renamed from `wholesale_price` to `retail_price` keeps its position and kind, so its old values decode under the new name with the flag true. A predicate the programme no longer declares has no view.

**A read is consistent within its snapshot, and promises nothing more.** Transactions commit out of audit order, so an act still in flight can commit later with a lower order than rows a reader has already seen. This holds for one entity's rows as for the whole log: two acts that admit different claims about the same item do not conflict. A reader that pages incrementally, or assumes nothing can appear before its last-seen row, follows the recipe under "For direct SQL readers" above: read `morpholog.audit_watermark()`, take the snapshot, and page strictly below it.

**Reading a past moment.** "What did the record say at 10:00" asks for the rows whose `_morpholog_ordered_at` is at or before that moment, and a transaction still open can add one. So the same question can give two answers, unless the moment is settled. Ask first: read `morpholog.audit_horizon()`, as the same recipe says, or make an `--as-of` read of the moment and go on only if it answers, since it refuses one that is not settled. Then read the view.

**Switching history off removes the views.** A script generated without `--history` drops the history views and their lookups, unless something of yours reads one, which stops it.
**One entity's history.** Each key a predicate declares (`unique by`, `current pointer by`, an `effective by` key without its date) gets a lookup function beside its history view, named for the view and the key: `stock_item_history_by_item('i3')` returns that item's rows of `stock_item_history`, in the log's order, with the view's columns. A composite key takes each of its fields, in the key's order. A predicate that declares no key gets none: no field is guessed to identify it. The description lists each history view's `lookups`, each with its function and key fields. A lookup reads the log with its owner's rights, as its view does, so a reader granted only the view surface needs no access to Morpholog's own schema; and like a view it is granted to no one until you grant it: `GRANT EXECUTE ON FUNCTION` where you grant `SELECT` on its view. A lookup returns its view's rows, so dropping a history view needs `DROP VIEW ... CASCADE`.

**What a read costs.** A history view unnests the audit log's operations. Without help, every read walks the whole log, whatever it asks for. `provision indexes --history` builds one GIN index over the log's operations, `morpholog_audit_operations`. Each history view carries a condition that index serves, so a view reads only the audit rows that touch its predicate. A lookup reads only those that mention its key, and then decides the key by position, so a subject appearing in another field never comes through. Measured on a log of 200,000 audit rows of six operations each:

| Read | Without the index | With it |
|---|---:|---:|
| one item's lookup | 349 ms | 9 ms, 1,338 buffers |
| the view filtered by item | 100 ms | 100 ms, 33,334 buffers |
| a view of a predicate 1 in 50 rows touch | 49 ms | 17 ms, 4,046 buffers |
| a view of a predicate every row touches | 98 ms | 98 ms, a scan as before |

So read one entity through its lookup, not by filtering the view. And build the index wherever lookups are used: without it a lookup is the slower of the two. The index costs writes little; paired runs of 1 and 8 writers committed about 1 to 2% fewer per second, within the runs' spread. History readers did not raise the writers' retries at READ COMMITTED, at SERIALIZABLE, or at SERIALIZABLE READ ONLY DEFERRABLE, which is the level for several reads that must agree. The index is the deployment's choice, not the programme's: a run without `--history` leaves it alone, and no run prunes it.

## Disciplines on the manifest (additive)

A predicate declaration may carry claim disciplines (`unique by`,
`append only`, `current pointer by`, `superseded via`; see
[`runtime-semantics.md`](runtime-semantics.md)). They appear in
`schema --all` and `inspect predicates` as an additional `disciplines`
array on the predicate object, serialised only when present - a
programme without disciplines produces byte-identical output to
before the field existed, so existing consumers are unaffected. The
field is informative for embedders (the enforcement happens inside
Morpholog, as generated invariants and authoring-time checks); a
client that surfaces it should treat unknown discipline tags as
opaque.

## Batch proposals (`propose --batch`)

`morpholog propose <file.morph> --batch <rows.ndjson>` (`-` reads stdin)
admits many governed transitions in one invocation. One JSON object
per line:

```json
{"transformation": "post_simple_entry", "actor": "jordan", "args_named": {"entry_id": "e1", "...": "..."}}
```

`args` (the tagged codec) may replace `args_named`; exactly one per
row, decoded by the same codecs as the flags. Each row commits or
rolls back on its own - an import is explicitly NOT all-or-nothing -
and produces one NDJSON receipt on stdout in input order: the
single-proposal envelope above plus `"row"`, the 1-based input line number
(blank lines skip silently, so receipts map back to the file). A
malformed row (bad JSON, a field other than `transformation`, `actor`,
`args` and `args_named`, unknown transformation, undecodable args) is
never proposed and yields `{"row": N, "status": "error", "code": "...", "error": "..."}` and
processing continues; `code` is the same stable set a session error
receipt carries (`invalid_request`, `actor_assertion_unauthorised`,
`serialization_failure`, `deadlock_detected`, ...) minus the session-only `unknown_operation`,
so a control test matches a refusal by code through both batch and
session, never by prose. A single `propose` prints the same codes in its
error object. `--explain-on-reject` composes per row, exactly as in
single proposals; it is a flag on the command, and a row that carries
`explain_on_reject` is refused rather than ignored. A summary line lands on stderr.

**Exit code contract - deliberately different from a single `propose`.**
A single `propose` exits 1 on a rejection; a batch exits 0 whenever every
row was processed, because partial admission is an import's normal
outcome - the receipts are the result, not the exit code. Non-zero is
reserved for what cannot be a receipt: a batch refused before its first
row (unreadable input, a programme that fails validation, a failed
connection), which prints one error object with no `row` - nothing ran;
a broken stream; or a receipt the binary could not write after its row's
proposal returned, which leaves that row without one. Each receipt is
flushed as soon as its row is done, so a caller whose batch dies - a
crash, a kill, its own timeout - holds the receipt of every row that
finished. The first row without a receipt may have committed; the rows
after it never ran. That holds only when the output simply stops. A
receipt the caller cannot trust - a line that does not parse, a row out of
order, a code it does not know - says nothing about what the binary did
next, so every row from there is unknown. The generated client's
`propose_batch` raises `MorphologBatchIncomplete` with exactly that split:
the receipts, the `unknown_rows`, and the rows `not_attempted`, which is
empty unless the output stopped. A serialization conflict
(SQLSTATE 40001) or a deadlock (40P01) surfaces in that row's error
receipt, and so does the
database refusing or failing a row before anything was recorded
(`not_committed`: nothing changed, re-submit once the cause is fixed)
and a row whose COMMIT failed without a server verdict
(`commit_outcome_unknown`: read the record before re-submitting) -
each proposal is its own transaction, so the rows after either still
run. Retries stay the caller's: the runtime never retries a proposal on its own.

## Several proposals as one decision (`transact`)

`morpholog transact <file.morph> --acts <acts.ndjson>` (`-` reads
stdin) applies several acts as one decision: every act commits or none
does. The acts are batch rows, one per line, applied in order inside
one `SERIALIZABLE` transaction, and each act's gates, rules and actor
authorisation are evaluated against what the acts before it staged -
a correction and the re-run that depends on it, a day's related acts,
where committing half is worse than committing none. This is the
other contract from `propose --batch`, and it is chosen by name: the
import shape keeps its per-row receipts and carries on; `transact`
never does.

One JSON object on stdout, the `atomic_outcome` union:

- `{"status": "committed", "acts": [...]}` - one receipt per act, in
  order, each the committed outcome's fields (no `status` of its own)
  plus its 1-based `row`, with its own `transition_id`, its own
  `drawn_subjects` and its own `new_claims`, counted against the record
  as the acts before it left it. Audit replay order within the batch is
  act order (every act shares the transaction's `committed_at`; the
  ids carry the order). The last act's `transition_id` is therefore the
  record just after the decision: use it as the `--as-of` or `--after`
  coordinate for "the record after this decision". Intents reach the
  outbox with the commit and never before it. Exit 0.
- `{"status": "rejected", "act": N, "reason": ..., "rule"?: ...,
  "witness"?: [...], "compared"?: {...}}` - the first refused act by 1-based position, and
  nothing written. The acts before it were staged and rolled back;
  they get no receipt, because a receipt would read as committed. The
  witness may name values the rolled-back prefix staged. Exit 1. With
  `--explain-on-reject` it also carries `explanation`, below.
- `{"status": "error", "code": ..., "error": ...}` - a known error of
  the whole batch, with the proposal-row code set: a malformed or
  undecodable act (`invalid_request`, `invalid_arguments`,
  `unknown_transformation`, named by position), `serialization_failure`
  or `deadlock_detected` (the codes that are safe to re-submit, as a
  whole batch),
  `not_committed` (nothing was committed: the programme did not parse,
  the acts could not be read, the connection failed, or the database
  refused before anything was recorded; re-submit once the cause is
  fixed), or `commit_outcome_unknown` (COMMIT failed without a server
  verdict). Exit 1, except `commit_outcome_unknown`, which exits 3 as on
  `propose`. As on `propose`, every known error prints the coded
  object, so a caller never parses prose to learn whether re-submitting
  is safe, and no object means the outcome is unknown.

**Why the batch was refused.** With `--explain-on-reject` a refusal
carries the `explanation` of the act that refused, in the shape
`explain --json` gives: every gate of that act that fails, or the rule it
broke. It is judged on the state the act was refused in, which holds what
the acts before it staged, with the same decision time and the same new
subjects. It tells you every reported problem with that act, never every
problem in the batch: the acts after it were not judged. Asking for it
does not change what is decided or recorded, and adds no work to a batch
that commits.

**An unknown outcome is not retriable.** Atomicity means zero or all
acts committed; if all committed and only the acknowledgement was
lost, re-submitting applies the whole operation twice, and nothing in
a proposal identifies it durably enough to deduplicate. Read the
governed record first, or give the act an identifier it refuses to take
twice ([When the answer is lost](#when-the-answer-is-lost)). The generated client's `retriable` property is
the one retry predicate: true only on a `serialization_failure` or a
`deadlock_detected`.

The rejection recorded in the operational log for an atomic batch
describes the refusing act against the staged prefix of that
transaction; earlier staged acts may have contributed to its witness
even though all of them were rolled back. The log stays deliberately
weaker than the caller's envelope, which names the act.

The session answers `{"op": "transact", "acts": [...]}` with the same
object plus the request `row`; a known error is the session's ordinary
coded receipt, and the session stays in step. The generated client has
`transact(acts, explain_on_reject=False)` on both the one-shot client and the session,
returning `AtomicCommitted` or `AtomicRejected` - both lawful
outcomes - and raising `MorphologRequestError` with the code for a
known error, `MorphologOutcomeUnknown` for `commit_outcome_unknown`, a
timeout after submission, or no statement at all.

`submit_all` is the typed form, as `submit` is for one proposal: it
takes (request, actor) pairs of generated request models, so acts by
different actors need no hand-built rows. Here `capture` is a
`CaptureTradeRequest` built earlier:

```python
grant = models.GrantConfirmAuthorityRequest(principal="desk", commodity="oil")
decision = client.submit_all([(grant, "desk"), (capture, "trader")])
```

A list built ahead of the call is annotated `list[tuple[Request, str]]`
(`Request` is exported by the package), since two request classes
share no other type.

**A rule that holds only once an operation completes.** Each act in a
`transact` is its own transition, with its own audit row, receipt and
`--as-of` position, and rules are checked after every act, so every
state the record holds is a lawful one. A rule that is false part way
through an operation cannot be an invariant over the whole of it, and
there is no rule checked only at a batch's end: the record would then
hold, and show, a state that breaks a rule. Two forms cover the need.

1. **One operation, one act.** When a rule ties claims together, the
   act that is the operation admits them together. A record whose rule
   says every idea answers a stated problem raises the idea with its
   answer in one act, `raise_idea_answering(idea, statement, problem)`,
   rather than raising the idea and answering it next. With `for` and
   `if`, one act can do what took several. Prefer this whenever the
   operation is one decision.
2. **An open state the record names.** When an operation must span
   acts, as an exchange's order entry does (`place`, each `fill`, then
   `rest`, `done` or `expire`), keep what is in flight apart from what
   is settled: the incoming order is `Working`, the book is `Resting`.
   Gate the closing act on the end condition (`rest` requires
   `nothing_crosses`) and the opening act on no operation being open
   (`place` refuses while a `Working` order exists), so a refusal names
   the step that failed. The rule over the settled part can then also
   be a standing invariant, true after every act, so no act can break
   it, including one written later:

   ```morph
   invariant the_resting_book_is_never_crossed:
       Resting(_, c, #buy, bid) and Resting(_, c, #sell, ask) implies bid < ask
   ```

   The standing rule is the stronger guarantee: with `rest`'s gate
   removed, a crossing order is still refused, at the act that would
   cross. One embedder measured its cost. Through PostgreSQL, on the
   compiled route, it made no difference they could measure at about
   16 ms an order. Checked in memory, it took the decision from 174 to
   404 microseconds an order on a book of 1,000 orders, and it grows
   with the book: it reads the whole side on every act, as reading the
   best order does.

**Sizing.** The bench's `transact` scenario times N acts as one
decision against the same N one by one, with optional concurrent
writers on the same period; its readings are in
`crates/morpholog-bench/README.md`.

Two things follow. Uncontended, the one decision is cheaper than the
same acts one by one - one transaction, one state load, one commit -
so size is not the concern up to the embedder's realistic day. Under
contention it is: in this benchmark the atomic batch lost whenever a
concurrent writer committed on its footprint during the batch window,
at every size tried, and a batch re-runs whole on every conflict.
That is the workload's result, not a law of `SERIALIZABLE`:
PostgreSQL aborts on dependency patterns that could break
serializability, not on every overlapping write, and this batch's
broad predicate reads make such a pattern with almost any writer on
the same predicates. Run a `transact` when its footprint is quiet for
longer than it takes, or partition the footprint (the `contend`
lesson: value sharding does not relieve it, predicate partitioning
does), and give the retry budget the interval between writes.

## Calendar claims as proposal rows (`generate local-days`, `generate business-days`)

A calendar is data that changes over time: clocks change on days the
law decides, and a holiday list has an authority and an edition. So a
day enters the record as a claim with its source on it, never as a
runtime lookup, and the two day generators are what write a year of
such claims without typing them.

```bash
morpholog generate local-days delivery.morph publish_delivery_day \
  --actor cal_uk --arg calendar=uk \
  --zone Europe/London --from 2026-01-01 --until 2026-12-31 > days.ndjson
morpholog generate business-days bank.morph admit_business_day \
  --actor ops --arg calendar=uk \
  --holidays uk_2026.json --from 2026-01-01 --until 2026-12-31 > days.ndjson
```

Each writes `propose --batch` rows to stdout, one per day, proposing
the named transformation. Each row is already the act that `transact`
and `propose_batch` take, decoded through the named codec before it was
written. The generated client runs either generator and returns those
rows, so a calendar is admitted whole with
`client.transact(client.local_days("publish_delivery_day", "cal_uk",
first="2026-01-01", until="2026-12-31", zone="Europe/London",
fixed={"calendar": "uk"}))`; `business_days` takes `holidays` instead
of `zone`, and a refusal raises `MorphologError` with the binary's
reason. No typed request has to be rebuilt from the rows, and the tzdb
release stays the one the generator stamped. `local-days` fills `local_date`, `starts_at`,
`ends_at` and `tzdb_version`: the day's bounds as UTC instants and the
release the zone was read under. A clock change makes a day shorter or
longer, by an hour in most zones and half an hour in some. So count
a day's periods from its bounds, never from a constant: in
Europe/London 29 March 2026 has 46 half-hour periods and 25 October
50, and a fixed 48 loses the last hour of the long day. A day starts
at its local midnight, or at the local time `--at HH:MM` names: a GB
gas day is `--zone Europe/London --at 05:00`, which is 04:00 UTC all
summer, 23 hours on the spring change and 25 on the autumn one. A
clock change can skip the start time or show it twice. `--skipped
after` (the default) starts that day at the change itself, and
`--skipped refuse` stops the run; `--repeated first` (the default) or
`second` names the occurrence, and `--repeated refuse` stops the run.
A deadline in local time is generated the same way: `--at 13:00` gives
13:00 London on every date, never an offset from another instant that
a clock change would put an hour out. A transformation that declares
`tzdb_digest` also gets `sha256:` of the zone file's bytes, which pins
the rules the instants came from; `tzdb_version` is only the release
the directory's `tzdata.zi` declares. A date a zone skips entirely, as
Samoa skipped 30 December 2011, is refused rather than written with no
instants. `business-days`
fills `date`, `authority` and `version` for every Monday to Friday the
holiday list does not name. The list is one JSON object:

```json
{"authority": "uk_bank_holidays", "version": "2026-03",
 "from": "2026-01-01", "until": "2026-12-31",
 "holidays": ["2026-01-01", "2026-04-03", "..."]}
```

The range must lie inside the dates the list covers: a weekday absent
from a list that does not cover it is not a business day. The coverage
is the authority's statement, which the generator requires and does not
verify. Every other parameter of the transformation comes from
`--arg name=value`; a Bool or collection parameter's value is written
as JSON (`--arg provisional=true`, `--arg 'tags=["a"]'`), everything
else as the text the named codec reads. The parameters must be exactly
the generated fields plus those, and a generated field cannot be
overridden. The range is inclusive at both ends. Every row is decoded
as `propose` decodes it before any is written, so a refusal writes
nothing to stdout.

**Generation admits nothing.** The rows are an input like any other
batch: `propose --batch` commits them one by one, keeps going past a
refusal, and reports each in its receipt; when a calendar must land
whole or not at all, the same rows go through `transact --acts`. A day
published twice is refused by the programme's own gate, which is where
that rule belongs.

A gate on a horizon in business days counts these claims against
`decided_at`; the syntax sheet's `horizon` block is the pattern.

**The version stamp is the directory's declared release.** The zone
file and the `tzdata.zi` header are read from one zoneinfo directory
(`--zoneinfo`, else `TZDIR`, else `/usr/share/zoneinfo`), and the
header's `# version` line is what every row carries. A directory
without that header stops the run: the version is part of the claim,
so no claim is written without it. It is the source's own statement of
what it holds, not a proof that each file belongs to that release.

**The local date of an instant is the day whose bounds hold it.** An act that records which day something happened, where the moment is `decided_at`, finds that day among the published `LocalDay` claims instead of converting the instant, since the zone is the business's and the kernel does not guess it. A condition states the bounds test, and a `bind` finds the day:

```morph
define day_holding(calendar, day, at):
    LocalDay(calendar, day, starts_at, ends_at, _) and starts_at at_or_before at and at strictly_before ends_at

transformation create_part(part, calendar):
    let now = decided_at
    bind day_holding(calendar, day, now)
    admit PartCreated(part, day)
```

The act is refused when no published day holds the instant, so a calendar that runs out stops the act rather than dating it wrongly.

## Concurrent proposals and retries

A serialization conflict is a known non-commit: the binary reports it with the code `serialization_failure`, on one-shot `propose` and `transact`, in a batch receipt and in a session receipt, and the generated client raises `MorphologRequestError` with `retriable` true. A deadlock is the same kind of answer with its own code, `deadlock_detected`: PostgreSQL found two transactions each waiting for a lock the other holds and aborted this one, so nothing was recorded. Both are safe to submit again as they are. They differ in what to look at when they recur: a serialization failure points at contention, transaction length and read footprints; a deadlock at the order in which transactions take their locks, which a batch of several acts and the ordering lock every commit takes can both bring about. Morpholog does not retry for you, because how many attempts, how long to wait and when to give up depend on the caller: an interactive request and a nightly import want different answers. With the generated client:

```python
import random
import time

from morpholog_client import MorphologRequestError

def submit_with_retries(client, request, actor, attempts=8):
    for attempt in range(attempts):
        try:
            return client.submit(request, actor)
        except MorphologRequestError as err:
            if not err.retriable or attempt == attempts - 1:
                raise
            time.sleep(random.uniform(0, 0.02 * 2**attempt))
```

Anything else propagates: `MorphologOutcomeUnknown` in particular means the proposal may have committed. [When the answer is lost](#when-the-answer-is-lost) says what to do then.

A retry is a new decision at a new time. A body that reads `decided_at` sees the start of the transaction deciding it, so a deadline gate that passed on the first attempt can refuse on the second, a second later. Nothing the caller sends can set that instant: it is the database server's clock, read by the adapter, and recorded as the audit row's `committed_at`. Two consequences are worth designing for. Decision times are not in log order, because a transaction that began first can commit last. And a gate on time is not a seal: a bid whose transaction began a moment before a close passes `decided_at strictly_before closes` however late it commits. When a rule must hold across that race, admit the close as a claim and gate the bid on its absence; SERIALIZABLE then places the bid before the close in its logical order, though not necessarily before it on the wall clock. `explain` and other tools that run a body with no recorded instant refuse a body that reads `decided_at` rather than guess one; `rehearse` gives each row the instant it recorded.

How often you retry depends on what your proposals read; `runtime-semantics.md` ("Concurrency: when two proposals conflict") states when two proposals conflict. The current readings, sixteen writers posting to one ledger on both routes, are in `crates/morpholog-bench/README.md` with the method; in short, the compiled route with its indexes provisioned retries a small fraction of what the interpreted route does.

Those rows are the ledger posting, whose only gate reads an empty predicate. The shape that contends is a gate that reads the predicate it then writes, a capture: sixteen writers admitting distinct items into one predicate of five thousand rows, each first requiring its item absent:

| Reads | Retries per commit | Commits per second |
|---|---|---|
| whole predicate (no indexes provisioned) | 8.5 | 60 |
| keyed by the item, indexes provisioned | 0.08 | 5,500 |

A keyed read remembers the index pages it searched, not the whole predicate, so proposals on different items conflict far less. They can still conflict when their entries share a page: see [Independent cases on one database](#independent-cases-on-one-database). Without its index a keyed read scans the predicate and computes a key per row, which is slower than the old whole read (about 45 against 60 commits a second here) and locks the same relation, so run `provision indexes` for every programme, interpreted or compiled. On the interpreted route the invariants' predicates are still read whole, so a programme whose invariants mention the predicate a gate writes keeps the first row's retries until that is narrowed.

Keyed reads can still add up to a lock on the whole table. Under SERIALIZABLE, every read leaves predicate locks behind. They block nothing: PostgreSQL uses them to notice when two transactions depend on each other. Once one transaction holds more than `max_pred_locks_per_relation` of them under one table, PostgreSQL replaces them with a single lock on the whole table. After that, conflicts between unrelated proposals become more likely. The limit defaults to half of `max_pred_locks_per_transaction`, which is 32. Every claim lives in `morpholog.claims`, so a proposal that reads a few dozen rows of a large record can reach the limit even when every read is keyed.

This was measured with sixteen allocators on a 50,435-part tree. Each allocation reads about twenty rows and walks three steps up the tree. At the defaults, 7 of 8 runs retried 0.45 to 0.51 times per commit, and some allocations ran out of attempts. The same workload with each part's ancestors kept as claims retried about 0.2. With `max_pred_locks_per_transaction = 256`, both retried about 0.2 and none gave up. On that machine, at 100 connections, the setting took 6.7 MiB more shared memory.

To tell whether a deployment is affected, look in `pg_locks` while proposals run, for `SIReadLock` rows of locktype `relation` on `morpholog.claims`. Two settings move the limit:

- `max_pred_locks_per_transaction` is the measured fix above. It needs a server restart and grows the shared lock table with it.
- `max_pred_locks_per_relation` takes effect on a reload, but the shared lock table keeps its size. Raised to 1024 on its own, it removed the whole-table locks in the same workload, but a bulk load running at the same time ran out of shared memory.

`check -v` lists each read in a transformation body that loads its predicate whole: the transformation, the predicate, the statement, its rule name when it has one, and the definitions the read goes through. A read is keyed only by values the transformation knows before it runs: a parameter no statement rebinds, `actor`, or a literal. A variable a gate binds as it runs, such as a trade it sums over, does not key anything, and the selector `effective by` generates looks for a later version by its keys alone, so passing it another field does not key that read. A limit gate that sums every trade's terms in force through that selector therefore reads every organisation's terms. A definition that names the organisation in its reads, passed the parameter, keys it. The list is text in `check -v`, not part of `check --json`.

### When the answer is lost

A connection can drop after a proposal is sent and before its answer arrives. The change may be in the record or not. Sending the proposal again could make it twice, unless the act itself refuses a second one.

Give the act an identifier that the caller chooses, and refuse one already used:

```morph
program payments

predicate Payment(payment: Subject, account: Subject, amount: Decimal)
    unique by (payment)
    append only

transformation pay(payment, account, amount):
    require payment_is_new: not Payment(payment, _, _)
    require amount_is_positive: amount > 0
    admit Payment(payment, account, amount)
```

The caller chooses `payment` once, stores it with its own order before the first attempt, and sends the same one every time. A new identifier for each attempt would protect nothing. Now a lost answer can be sent again:

```python
import random
import time

from morpholog_client import MorphologError, MorphologOutcomeUnknown
from morpholog_client.envelopes import Committed
from morpholog_client.models import PaymentClaim

class PaymentUnverified(Exception):
    """The identifier is in the record. What it paid could not be read."""

def pay(client, request, actor, lost=False, attempts=8):
    """True if this payment is in the record, False if a rule refused it.

    Pass lost=True if an earlier call may have been sent and not answered."""
    for attempt in range(attempts):
        try:
            answer = client.submit(request, actor)
        except MorphologOutcomeUnknown:
            lost = True
        except MorphologError as err:
            if not err.retriable or attempt == attempts - 1:
                if lost:
                    break
                raise
        else:
            if isinstance(answer, Committed):
                return True
            if answer.rule == "payment_is_new":
                verify(client, request)
                return True
            if lost:
                break
            return False
        time.sleep(random.uniform(0, 0.02 * 2**attempt))
    raise MorphologOutcomeUnknown(f"payment {request.payment} may be in the record")

def verify(client, request):
    """Raise unless the identifier names the payment that was asked for."""
    try:
        [found] = client.claims_named("Payment", where={"payment": request.payment})
        payment = PaymentClaim.from_named(found.args)
    except Exception as err:
        raise PaymentUnverified(request.payment) from err
    if (payment.account, payment.amount) != (request.account, request.amount):
        raise ValueError(f"{request.payment} already names another payment")
```

**A later failed attempt cannot show that an earlier attempt failed.** That is why the code remembers `lost`. After a lost answer, only two answers settle the matter:

- The new attempt commits. The payment is in the record once, because the act would have refused a second.
- The act refuses with `payment_is_new`. The identifier is in the record already.

Anything else says something about the new attempt only. A `serialization_failure` means that attempt recorded nothing. A refusal by another rule, a database that cannot be reached, or a binary that does not start, does too. The first attempt may have committed, or may still be running and commit a moment later. For the same reason, finding no `Payment` in the record straight after a lost answer does not show that there will be none.

So keep the identifier, report the outcome as unknown, and ask again later with the same one and `lost=True`. Do the same after a restart, if an attempt may have been under way.

**Knowing that a payment is in the record is not the same as reading it back.** They can fail separately, so the code keeps them apart:

- A commit settles it. The payment is recorded as it was asked for, and there is nothing to look up. If your application reads something back after a commit, and that read fails, the payment still stands.
- A `payment_is_new` refusal says only that the identifier is used. It does not repeat the first answer, and the identifier may have been used for something else by mistake. So the code reads the claim and compares. If the read fails, it raises `PaymentUnverified`: do not pay again under a new identifier, read again later.

The claim's `asserted_in` is the id of the transition that admitted it. A subject the act draws for itself was in the lost answer, so admit it in the same claim as the identifier if the caller needs it.

An act with no such identifier cannot be sent again safely. Read the record and let someone decide.

With a session, open a new one before asking again. The retries stay in the caller's hands here too: Morpholog never sends a proposal twice by itself.

### Independent cases on one database

Case-local admission limits which cases a check judges. It does not limit what PostgreSQL remembers the check read. PostgreSQL tracks serializable reads by index page, and one page holds the entries of many cases. When two proposals on unrelated cases read and write entries on the same page, PostgreSQL can link them, and with a third proposal it aborts one as a `serialization_failure`. No rule relates the two cases, so the retry commits, with the same claims.

An exchange measured this with three contracts and one worker per contract. On one database it answered 17 to 23 orders a second, with a few hundred serialization failures a run, every one between different contracts. With a database per contract it answered 35 a second, with none.

Two shapes make it worse:
- **A small predicate.** Its entries fit on a few pages, so every case shares them.
- **A claim every act rewrites,** such as a counter per contract. Its index holds a handful of entries on one page, and every act on every contract reads and writes there. Removing the exchange's counter cut its failures by about 30%, but did not remove them.

Two things do not help. The exchange's record conflicted just as much with indexes rebuilt without B-tree deduplication, and its checks did not reach the predicate-lock limits above.

So today: retry on `serialization_failure` as above, and keep each proposal's transaction short. Retrying a known serialization failure is safe, but it may not succeed in time: under load, an exchange has had orders still conflicting when their retries ran out. Nothing was recorded for such an order, so report it as failed and let the caller submit it again. Expect independent cases sharing one database to run slower than the same cases kept apart. Separate databases avoid the conflicts, but give up one record, so Morpholog does not recommend them. The adapter's tests pin what holds: overlapping proposals on independent cases either commit or fail as a `serialization_failure`. In those tests a retry then commits; that is a test result, not a promise that a retry always will.

### A walk in a recorded order

Some host code walks claims in order, and each pass depends on the ones before it. InvenTree ships a shipment this way. It visits the shipment's allocations with a running quantity per stock item: an allocation splits the item when it takes less than the item has left, and otherwise takes the item whole. A `for` pass reads the record as the act began, so there is no running value. But the running quantity is a prefix sum. What an item has left when an allocation is reached is its quantity, less the allocations of it that come earlier. Given an order that is a recorded fact, each pass computes that from the record:

```morph
program shipping

predicate Item(item: Subject, quantity: Decimal)
    unique by (item)
predicate Shipment(shipment: Subject, next: Decimal)
    unique by (shipment)
predicate Alloc(alloc: Subject, shipment: Subject, item: Subject, quantity: Decimal, seq: Decimal)
    unique by (alloc)
predicate Shipped(item: Subject, shipment: Subject)
predicate ShipsAs(alloc: Subject, item: Subject)

transformation stock(item, quantity):
    admit Item(item, quantity)

transformation open_shipment(shipment):
    admit Shipment(shipment, 0)

-- The order is a recorded fact: each allocation takes the shipment's
-- next place, so no two allocations in a shipment share one.
transformation allocate(alloc, shipment, item, quantity):
    bind Shipment(shipment, next)
    let after = (next + 1)
    retract Shipment(shipment, next)
    admit Shipment(shipment, after)
    admit Alloc(alloc, shipment, item, quantity, next)

-- A merge moves allocations onto the item they now draw from, and each
-- keeps its place in the shipment.
transformation merge_stock(source, target):
    bind Item(source, moved)
    bind Item(target, held)
    let total = (held + moved)
    retract Item(source, moved)
    retract Item(target, held)
    admit Item(target, total)
    for Alloc(a, s, source, q, seq):
        retract Alloc(a, s, source, q, seq)
        admit Alloc(a, s, target, q, seq)

-- Each pass reads the record as the act began. What an item has left
-- when an allocation is reached is its quantity, less the allocations
-- of it that come earlier in the shipment. Only the item's last pass
-- writes its remainder, and the shipment's unique places make that
-- pass one.
transformation ship(shipment):
    for Alloc(a, shipment, i, q, seq):
        bind Item(i, held)
        let before = (sum(q2 | Alloc(_, shipment, i, q2, s2) and s2 < seq))
        let left = (held - before)
        if q < left:
            let child = new Subject()
            admit Item(child, q)
            admit Shipped(child, shipment)
            admit ShipsAs(a, child)
            if not (exists s3: Alloc(_, shipment, i, _, s3) and s3 > seq):
                let rest = (left - q)
                retract Item(i, held)
                admit Item(i, rest)
        else:
            admit ShipsAs(a, i)
            admit Shipped(i, shipment)
            retract Item(i, held)
            admit Item(i, left)
```

- **The order is recorded.** Each allocation takes the shipment's next place from a counter claim. InvenTree's own result depends on an order the database happens to return: which allocation keeps the original item when two use it up exactly, for one.
- **The order is unique across the whole shipment, not per item.** A merge moves allocations onto the item they now draw from, and each keeps its place. With an order per item, two allocations that were each first for their own item would share one place after a merge.
- **Only the item's last pass writes its remainder.** The prefix sum reads only the same item's earlier allocations. Two passes that write different remainders are refused by the item's `unique by`. Two that write the same one write one claim, and nothing refuses them: two allocations sharing a place do exactly that, which is why the place must be unique.
- **Each pass does not read the shipment again.** The prefix sum and the last-pass test are each answered from one sorted group of the item's allocations per act, which `check -v` lists under `eligible ordered sums and tests`.

**What it costs.** Every allocation into a shipment retracts and re-admits its one counter claim, so allocations into one shipment conflict whichever item they draw from. On the InvenTree fork, sixteen allocations racing into one shipment, on distinct items, retried 2.85 to 2.98 times per commit. Allocations into different shipments share no counter. Each conflict is a `serialization_failure`, safe to submit again as it is, with a retry loop like the one above. Orders built from `decided_at` and a tie-break were measured too. The ones that retried less were not unique across the shipment, and a merge broke them; the ones that were unique retried as much as the counter.

## The resident session (`morpholog session`)

```bash
morpholog session <file.morph> --database-url ...
```

One process, many operations: parse and validate once, hold one warm
connection, then answer NDJSON requests on stdin with the same pinned
envelopes the one-shot commands print - one compact line per request,
in order. This is the escape from the per-call subprocess and
connection tax when an embedder drives many operations
(`scripts/embedder_latency.sh` measures both paths side by side; a
steady-state session proposal took about half the time of a one-shot
`propose` locally, as recorded in `docs/benchmarking.md`, and over a
remote link it also removes a connection handshake per call). The generated Python client wraps it
as a context manager with the same method names the one-shot client
carries, opened through the generated `open_session`:

```python
from morpholog_client import open_session

with open_session("model.morph", DATABASE_URL) as session:
    receipt = session.propose("record_delivery", "meter_gateway", args)
    rows = session.claims_named("DeliveredQty")
```

`open_session` pins the model hash the client package was generated
against, so a binary serving other rules is refused at the handshake
rather than part-way through a run. Constructing `Session` directly
is the lower-level escape hatch for a deliberately unpinned open.

`open_session` raises `MorphologError` when the binary cannot start or
its handshake cannot be trusted. Handle that on purpose, and never
switch to one-shot calls without saying so: after a proposal whose
outcome is unknown, a quiet fallback can submit the same proposal
twice.

**The protocol is lockstep.** One request line in, one response line
out, strictly in order, no correlation ids. The first line out -
unprompted - is the ready line (`session_ready` in the pinned
schema): `status: "ready"`, the `protocol` number this wire speaks,
`model_hash`, the canonical rules-identity hash of the programme
the session pinned at startup, and `identity`, whether the deployment
was closed when the session connected (see "Closing a deployment"). The programme is read once: editing
the file does not change a running session, and rolling out a new
model means starting new sessions and draining old ones - the ready
line tells a client what it got; it does not prevent an obsolete
process from continuing to write. A deployment that must not run
against the wrong model asserts the hash at open - which
`open_session` does for you, and `Session(expected_model_hash=...)`
does explicitly.

**The runtime can hold the hash itself.** `morpholog session
<file.morph> --expect-hash sha256:... --database-url ...` refuses to
start, before it connects and before any ready line, when the file
hashes to anything else; the refusal names both hashes and exits
non-zero. The client's pin says what the client was generated for.
This flag says what the deployment authorised, and it lives with
whoever starts the process, so an edited file cannot make a
runtime started under one hash serve other rules. A caller that
spawns the session itself still chooses the file; the flag holds a
process a deployment starts, it does not hold the caller.

**A runtime that does not fit does not start.** `session` and `serve`
ask once, before the ready line and before the socket exists, whether
the programme [fits the claims](#a-programme-must-fit-to-commit), and
refuse where a proposal would be refused. Stderr names each field, the
kind declared and the kind stored, and the exit is non-zero. A
predicate the programme does not declare is left alone, since another
programme may own it. If the question cannot be answered, the runtime
does not start either, and says that instead. There is no flag to skip
the check.

A programme already recorded is answered from its row. A new one costs
a read of the claims of each predicate whose fields are not known yet,
and the first start after an upgrade is the case to leave a client's
`timeout` room for, since that also covers the wait for the ready line.

When a start is refused, there are three ways on:

- keep running the programme that fits;
- change the record through a transformation designed for it, if the
  programme has one that permits it;
- start a fresh database, where the existing record need not be kept.

**Requests.** One JSON object per line, an `op` field naming the
operation, remaining fields exactly the generated client's
parameters. Unknown fields are refused, not ignored - a misspelt
`predciates` must never silently mean "all predicates".

- `{"op": "propose", "transformation": ..., "actor": ...,
  "args"|"args_named": ..., "explain_on_reject"?: true}` - answered
  with the batch receipt shape verbatim (`row` = the 1-based request
  line number).
- `{"op": "explain", "transformation": ..., "actor": ...,
  "args"|"args_named": ...}` - the one-shot `explain`, answered with
  its `explanation` plus `row`. One read of the state, the kernel in
  memory, nothing recorded: no claim, audit row, rejection row or
  intent, whatever the verdict. A kernel error is a verdict inside the
  explanation (`kind: error`), as on the one-shot command, and the
  session goes on; an unknown transformation or bad arguments are the
  coded receipts a proposal gets. An admissible answer is a rehearsal,
  not a reservation: it does not check the actor-assertion policy,
  hold a snapshot, or promise that a later `propose` commits (the
  `explain` section above). The generated client's `explain()` returns
  the same `Explanation` the one-shot client does, and a lost response
  is a plain `MorphologError`, never outcome-unknown, because nothing
  could have committed.
- `{"op": "claims", "predicates"?: [...], "named"?: true,
  "as_of"?: ..., "where"?: {...}}` - answered with the pinned claim
  array (tagged or named), compact on one line.
- `{"op": "derived", "name": ..., "named"?: true, "as_of"?: ...,
  "where"?: {...}}` - the derived read, same array shapes.
- `{"op": "transact", "acts": [...], "explain_on_reject"?: true}` -
  several proposals as one decision (the section above), answered with the atomic outcome plus
  `row`.
- `{"op": "explain_acts", "acts": [...]}` - the one-shot `explain
  --acts`, answered with its `explained_acts` plus `row`. It needs the
  `explain` grant.
- `{"op": "audit", "after"?: ..., "named"?: true, "mentions"?: ...,
  "limit"?: n}` - the audit tail, answered
  with an array of `audit_row` (or `audit_row_named`).
- `{"op": "rejections", "limit"?: n, "mentions"?: ...}` - the
  rejection log, newest first, answered with an array of
  `rejection_row`. The default limit is 100, as on the one-shot read.
- `{"op": "ping"}` - a database check, answered with the ready line
  again.

**The audit read is the one-shot tail, answered whole.** Each request
opens its own tail, so the horizon and the lossless resume work as in
`inspect audit`: rows of writers still in flight are held back for a
later request, never skipped. The difference is the answer. The
one-shot command streams one line per row; the session returns one
array. So a resident loop passes `limit` and resumes `after` the last
row it got. The session reads no more rows from the database than the
limit asks for. A full page does not mean more rows are waiting, and a
short one does not mean the tail is done: read until an answer is
empty. A database that cannot give a sound horizon (hidden sessions,
an incomplete writer set) aborts the session, because an empty answer
would read as "nothing happened". Coverage stays a one-shot command:
it replays the whole log.

**A ping proves the database answered, not that the next commit
will.** It reads the database's recorded migrations and checks they
still suit the binary, so a migration under a running session shows up
on the next ping. That is a few small queries, not one. The connection pool reconnects on its own after a dropped
connection, so a ping that answers says the database was reachable
just now. One that cannot reach it ends the session like any
operational failure. The generated client's `ping()` checks the
answer against the handshake and poisons the session if they differ.

**New requests do not move the protocol number.** `protocol` changes
when an existing exchange changes meaning. A request added to the
session leaves it alone: an older client never sends the new request,
and an older binary answers it with `unknown_operation`. The pinned
`open_session` refuses a binary of a version it does not work with at the handshake
anyway.

**Per-request failure is a coded receipt; operational failure aborts.**
A malformed line, an unknown operation or transformation, undecodable
arguments, a serialization conflict, a kernel error, a colliding
intent, or a database failure on a proposal answers with
`session_error_receipt`: `status: "error"`, the `row`, the prose, and
a stable `code` - because a caller deciding whether a retry is safe
must never parse prose. `serialization_failure` and `deadlock_detected`
are safe to re-submit on as is; `not_committed` (the database refused or failed before
anything was recorded - nothing changed) once its cause is fixed;
`commit_outcome_unknown` (COMMIT failed without a server verdict)
only after reading the record. A rejection that was decided but could
not be recorded in the operational log is `not_committed` too: the
rollback came first, so nothing became durable. The session stays
healthy after every coded receipt. What aborts the process with a
non-zero exit and no receipt is a failure that cannot be a receipt: a
broken stream, an operational failure on a read, or a proposal's
receipt that could not be written after the proposal returned - that
one leaves the outcome unknown. The batch aborts on the same failure.

**A lost response is an unknown outcome.** Once a propose request has
been written, a session that dies, hangs, or answers garbage leaves
the commit outcome UNKNOWN - the database may have committed before
the failure reached the caller. The generated client poisons the
session (no later call can consume a late line) and raises
`MorphologOutcomeUnknown`, distinct from both a coded refusal
(`MorphologRequestError`) and an ordinary operational error: blind
re-submission after an unknown outcome can duplicate a business
action, so read the record first. A `commit_outcome_unknown` receipt
raises the same error for the same reason, but does NOT poison: the
response arrived, so the wire is in step, and what is unknown is the
database's side. Retries stay the caller's in every case: the runtime never retries
a proposal on its own. To test that your code never retries an unknown
outcome, kill `session.process` (the child's `Popen`; `None` for a
`connect_service` session) while a `propose` waits: the call raises
`MorphologOutcomeUnknown`.

**Attestation is the batch's, documented.** Every commit still
records `authenticated_by` from its own connection's `session_user`
inside the committing transaction - which for a resident process is
the session's role for its whole lifetime, exactly as a batch import
records one role for all its rows. The per-request `actor` remains a
caller assertion. Lineage granularity is therefore the process: a
deployment that needs `authenticated_by` to discriminate callers runs
one session per PostgreSQL role. The session holds exactly one
connection, so many application workers each holding a session stay
bounded on the database.

**Behind a multi-worker web server.** Use a resident session when repeated
governed operations need lower latency; a one-shot `propose` per request
is correct too, and on a local workload of a few hundred proposals it
was already fast enough for a few a second. The session is an efficiency,
not a prerequisite. The pattern:

- One session per worker process. Open it in the worker, after the
  server forks - never in a prefork master, whose child process would be
  shared by every worker. Open it lazily on the first request, or when
  the worker starts, and close it when the worker shuts down.
- One request at a time per session. The client serialises callers with
  a lock, so threads in one worker queue behind each other rather than
  run concurrently; more throughput means more workers, each with its
  own session and its own database connection.
- `open_session` checks the ready line against the package's stamps;
  `ping()` checks, when you want to, that the database still answers and
  its migrations still suit the binary.
- A session that has died or been poisoned stays unusable: every call
  refuses. Replace it by opening a new one, never by reusing its stream.
- Replacing a session never settles the request that broke it. A
  proposal whose response was lost raised `MorphologOutcomeUnknown`; it
  may have committed. Reconcile it against the record before deciding to
  propose it again ([When the answer is lost](#when-the-answer-is-lost));
  the new session only makes new requests possible.
  A `commit_outcome_unknown` receipt raises the same error without
  poisoning the session, because the wire stayed in step.
- Retry automatically only on `serialization_failure` and
  `deadlock_detected`, a bounded number of times, with backoff and
  jitter. Those codes say the proposal was decided as not committed;
  every other refusal is the programme's answer, and an unknown outcome
  is reconciled, not retried.

What was not measured: several workers proposing at once, and the time
inside a web request. How a burst before a deadline behaves depends on
the programme's own rules and state; measure it against that programme.

The whole conversation is pinned: the session's envelopes are in
`schema --result` and the golden set, and a golden transcript
(`crates/morpholog-cli/tests/golden/session/transcript.ndjson`) pins the request bytes the
generated client emits and the response lines it parses - the Rust
end-to-end test records it against a real database, the Python
session tests replay it.

## Serving callers you do not trust (`morpholog serve`)

A caller that holds a writer login can write claims and audit rows
without Morpholog. A caller that starts its own session chooses the file
it serves. `serve` is for a caller you want governed without trusting it:
an agent, a script, a service you do not control. The service holds the
database logins and the programme. The caller holds a socket.

```bash
morpholog serve rules.morph \
  --expect-hash sha256:... \
  --socket /run/morpholog/serve.sock \
  --presenter 1001=m_operator \
  --presenter 1002=m_agent \
  --grant 1001=claims,derived,audit \
  --database-url postgres:///ledger
```

**Each caller is a presenter.** `--presenter UID=LOGIN` maps the OS user
a connection comes from to the database login it is served as. The
service opens one connection per presenter, as that login, and checks
that PostgreSQL logged it in as exactly that login before it listens.
Leave the user out of the database URL. A connection from any other uid
is closed before anything is read or written, and the service logs the
uid. One uid on two logins, or two uids on one login, refuses to start:
the rules could not tell such callers apart.

**What the audit row means here.** The row's `authenticated_by` is the
presenter's login, so `ActorAssertionAuthority` grants (see "Restricting
who may assert an actor") work as they do for a direct connection. But
PostgreSQL authenticated the service, not the caller. The service read
the caller's uid from the socket and chose the login. So the service is
part of what the row's evidence trusts.

**The wire is the session's.** Each connection gets the ready line, then
the lockstep requests and receipts above. A presenter may `propose`,
`transact` and `ping`. Reads (`claims`, `derived`, `audit`, `rejections`)
and explanations (`explain`, `explain_acts`, and `explain_on_reject` on a proposal or a batch) need
`--grant UID=OP,...`. A read can show state a caller has no business
seeing. An explanation shows every gate that fails, those after an
authority check included, and repeated ones can map out a path the rules
allow. An
ungranted operation answers `unknown_operation`; `explain_on_reject`
without the grant answers `invalid_request`. No request can name a
programme or a hash.

**Bounds.** A request line is at most 1 MiB; a longer one closes its
connection. A presenter holds at most four connections at once, and a
fifth is closed. They share the presenter's one database connection, so
no presenter can take another's connections. The database itself is
shared: an expensive proposal, or contention on the same claims, still
slows the others. Refusals are logged at most once a minute
per caller, with a count of those held back, so a caller that keeps
connecting cannot flood the log.

**Failures.** A failure that cannot be a receipt closes that connection,
not the service. A caller whose connection closes with a request in
flight cannot know whether it committed: read the record before
re-submitting, as after a session abort.

**From Python.** The generated package's `connect_service` opens one
connection, pinned to the version and model hash the package was
generated for:

```python
from morpholog_client import connect_service

with connect_service("/run/morpholog/serve.sock") as session:
    receipt = session.propose("place_order", "agent", args)
```

It is the session client above, over a socket, with the same methods and
the same rules. A connection that falls out of lockstep (a timeout, a
hang-up, an answer out of step) refuses every later call, so a late
answer is never read as the next one: open a new connection. A proposal
whose answer is lost raises `MorphologOutcomeUnknown`, and nothing is
sent again. If the service hangs up before its ready line, the error
names the possible causes (an OS user that is not a presenter, one at
its connection limit, a service that stopped) and the service's log
says which. A `timeout` bounds each send as well as each wait for an
answer, so a service that stops reading cannot hold a call forever; a
proposal whose send times out is outcome-unknown, like any failed write.
`Session.connect` opens a connection unpinned.

**An unknown outcome may need a person.** Reading the record before
re-submitting is safe, but a caller without a read grant cannot do it,
and a caller with one may not be able to tell its proposal from another:
`examples/21_closed_loop_execution` makes each order's identifier inside
Morpholog. Such a caller stops and asks its operator instead of
proposing again.

**The socket.** Its mode is set to 0666: who is served is the uid map's
to decide, and a user who cannot write the socket cannot connect at all.
Its path must not be changeable by anyone but the service's user or root.
The service refuses to start when any directory above the socket is owned
by someone else or writable by group or others (a sticky directory such
as `/tmp` is allowed above it, since others cannot rename or remove an
entry there they do not own). A caller that could swap the socket could
answer the other presenters in the service's place. A directory made
with `install -d -m 755 -o <service user> /run/morpholog` will do.

**Starting and stopping.** `--expect-hash` is required. The socket path
must not exist; SIGTERM or SIGINT stops the service and removes it. A new
programme is a stop, then a start with the new hash. Never run two
services on one database under different hashes.

**What the deployment must hold.** Morpholog checks the programme's hash,
the login of each connection, the uid of each caller and the socket's
directory. It cannot check
that a caller has no other way in. The deployment makes the writer logins
reachable only through the service. In `pg_hba.conf`, before every
general rule (the first matching line decides):

```
local  all  +morpholog_writer      peer    map=serve
host   all  +morpholog_writer  all reject
```

and in `pg_ident.conf`, one line per presenter login, from the service's
OS user:

```
serve  morpholog  m_operator
serve  morpholog  m_agent
```

`+morpholog_writer` matches every member of the writer role, so a writer
login added later is covered; with a role prefix, name that writer role.
Without these lines, Ubuntu's packaged `local all all peer` lets an OS
user log in as a writer login of the same name, with no password. Set
`listen_addresses` explicitly. Bootstrap before the socket opens:
migrate, provision, and make the programme's trust-root acts (appointing
an operator, its first grants) as the service's OS user with the
operator's login, the one route to that login, so no caller can race to
become the trust root.

## One view for every write

A web application usually writes through a view per change. Each view restates the change: a serializer for its fields, the validation, a call into the model, and a mapping of errors to responses. In Morpholog the transformation already says all of that, through its parameters, their kinds and the rules that refuse a change. So one view in the host's own framework can serve every write it exposes. It stays as it is when a rule changes, because it holds no rule.

The view does four things:

1. **Expose by name.** An allow-list maps a public name to a transformation. Any other name answers 404, so nothing is callable that the host did not list.
2. **Pass the body through.** The body's JSON object goes to `Session.propose` as named arguments, as it came. A list of objects goes to `Session.transact`: every act commits, or none does. The view validates nothing itself. The client's codec refuses a malformed argument, and the rules refuse a well-formed one.
3. **Take the actor from the login.** The actor is the authenticated user, never the body. A body that names an actor is refused without being read.
4. **Answer by outcome.** Each answer is mapped by its type and code, never by its message text:

| Outcome | Status | The body carries |
|---|---|---|
| `Committed`, `AtomicCommitted` | 201 | the transition ids and `drawn_subjects` |
| `invalid_arguments`, `invalid_request` | 400 | `code`, and `parameter` when one argument is at fault |
| a name not on the list, `unknown_transformation` | 404 | |
| `Rejected`, `AtomicRejected` | 422 | `rule`, `reason`, and `act` for a list |
| `actor_assertion_unauthorised` | 403 | `code` |
| a retriable code, still failing after a bounded retry | 503 | `code` |
| `MorphologOutcomeUnknown` | 502 | `code: "outcome_unknown"` |
| anything else | 500 | `code` |

```python
import json
import random
import time

from morpholog_client import MorphologOutcomeUnknown, MorphologRequestError
from morpholog_client.envelopes import AtomicCommitted, AtomicRejected, Committed, Rejected

EXPOSED = {"allocations": "allocate", "variants": "add_variant"}
STATUS = {
    "invalid_arguments": 400,
    "invalid_request": 400,
    "unknown_transformation": 404,
    "actor_assertion_unauthorised": 403,
}


def write(session, name: str, raw_body: bytes, user: str) -> tuple[int, dict]:
    transformation = EXPOSED.get(name)
    if transformation is None:
        return 404, {"title": "No such operation"}
    try:
        body = json.loads(raw_body)
    except ValueError:
        return 400, {"title": "The body is not JSON"}
    items = body if isinstance(body, list) else [body]
    if not items or not all(isinstance(item, dict) for item in items):
        return 400, {"title": "The body is an object or a list of objects"}
    if any("actor" in item for item in items):
        return 400, {"title": "The actor is the authenticated user"}
    for attempt in range(8):
        try:
            if isinstance(body, list):
                acts = [{"transformation": transformation, "actor": user, "args_named": i} for i in items]
                out = session.transact(acts)
            else:
                out = session.propose(transformation, user, body)
        except MorphologOutcomeUnknown:
            return 502, {"code": "outcome_unknown"}
        except MorphologRequestError as err:
            if err.retriable:
                time.sleep(random.uniform(0, 0.02 * 2**attempt))
                continue
            return STATUS.get(err.code, 500), {"code": err.code, "parameter": err.parameter}
        if isinstance(out, Rejected):
            return 422, {"rule": out.rule, "reason": out.reason}
        if isinstance(out, AtomicRejected):
            return 422, {"rule": out.rule, "reason": out.reason, "act": out.act}
        if isinstance(out, Committed):
            return 201, {"transition_id": out.transition_id, "drawn_subjects": out.drawn_subjects}
        if isinstance(out, AtomicCommitted):
            return 201, {"acts": [{"transition_id": a.outcome.transition_id, "drawn_subjects": a.outcome.drawn_subjects} for a in out.acts]}
        return 500, {"code": "unrecognised_outcome"}
    return 503, {"code": "serialization_failure"}
```

A real view takes its session from the host's own pool.

**An unknown outcome is never sent again.** On a 502 the change may already be committed. The view's retry loop stops there. Anything between the caller and the view must not retry a 502 on its own either, because a second request is a new proposal. The caller reads the record first. If the act takes an identifier from the caller and refuses it a second time, the caller may ask again ([When the answer is lost](#when-the-answer-is-lost)).

The InvenTree spike built this view for one family of writes (#728). Its handler and allow-list replaced that family's serializers and views:
- 106 of the 232 lines of write plumbing went, and more would follow if the host's own fields moved off one request.
- Through the view, the spike's scenario left the same audit and rejection rows as through the CLI.
- 139 checks covered every status above, the actor and an incomplete list.
- Three rule changes later touched the programme only. The view and its allow-list changed by no lines.

What the host gives up is a public contract shaped for its existing clients, such as field names, OpenAPI and translated messages. Each of those is work on the host's side.

## Running the action outside the proposer

`serve` keeps the agent from writing the record. The action in the world
needs the same: the agent may propose `place_order`, but it must never
hold the venue's key. The executor holds the key. It takes only intents
the record admitted, from the outbox, and does what each one says.

**The executor's role.** `init --least-privilege` provisions a third role
beside the writer and the reader, `<prefix>executor` (`morpholog_executor`
by default). Grant it to the executor's login:

```sql
GRANT morpholog_executor TO m_executor;
```

The role can read the outbox and move a row through delivery: claim it,
mark it delivered, schedule a retry, mark it failed. That is all. It
cannot change what an admitted intent says (its arguments, type,
idempotency key or transition), add or remove an intent, read or write
claims or the audit log, or propose. Run the outbox worker with that
login, in process or through `morpholog outbox claim` / `complete`. The
executor does not compensate: a compensation is a proposal, and proposing
needs a writer. Run it without a compensation spec; a failed row waits for
a writer to deal with it.

The writer cannot change an admitted intent either. It needs to add
intents, not rewrite them. That does not make the writer safe to hand an
agent: it can still write claims, audit rows and new intents, which is why
`serve` holds it.

**The target is the deployment's, never the intent's.** A worker serves
one intent type, and its adapter owns where the action goes: the endpoint,
the credential, the method, and the check of the payload's shape. The
intent's arguments are business data only. They never choose a URL or a
host, a credential or its name, a method, headers, TLS trust, a command or
a path. That is why there is no generic HTTP deliverer that reads its URL
from the payload. A venue the rules accept is not a target the executor is
configured for: `examples/21_closed_loop_execution` declares a venue named
like an address, the record admits an order there, and the executor fails
it closed.

**What the executor is still trusted with.** It holds the key, so it can
misuse it, and its role lets it mark a row delivered without acting, or
fail it. The grants stop it from rewriting what was admitted, not from
misbehaving. Reconciliation exposes an order the venue never saw, or one it
saw and the record never admitted (example 21). Delivery is at least once:
a redelivery carries the same intent id and idempotency key, so a receiver
that deduplicates on the key acts once. Morpholog cannot promise exactly
once across two systems.

**What the deployment must hold.** Morpholog checks the grants. It cannot
check that the key exists nowhere else, or that the agent cannot reach the
venue by another route. Like the writer logins, the executor's login is
reachable only from the executor's OS user, before every general rule in
`pg_hba.conf`:

```
local  all  +morpholog_executor      peer    map=executor
host   all  +morpholog_executor  all reject
```

and in `pg_ident.conf`:

```
executor  morpholog-executor  m_executor
```

Otherwise an agent that learns the executor's password could mark admitted
intents delivered without anything happening. `scripts/serve_acceptance.sh`
runs this whole path with separate OS users.

### When an approval may go stale

An approval can wait while the rules change, or the mandate behind it is
withdrawn. If the approval emitted the intent, the worker sends it all the
same. So let the approval only record the decision, and let a second act
emit:

```morph
transformation release(order):
    bind Approved(order, trader, qty)
    require Mandate(trader, max_qty) and qty <= max_qty
    require not Released(order)
    admit Released(order)
    emit PlaceOrder(order, qty)
```

Propose it when the worker is ready to send, from a process that runs the
new programme. It is judged by the rules and the record as they are then,
and a refused release leaves nothing in the outbox. To stop a waiting
order, withdraw the mandate: the release is then refused.

Nothing is checked after the release. A worker that is down or retrying can
send much later, so where that matters, the receiver needs a check of its
own.
