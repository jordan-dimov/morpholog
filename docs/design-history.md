# What the worked examples forced into the language

Why Morpholog is the way it is: what was decided, what forced it, and what was tried and turned down. Read it before proposing a change, in case the change has been proposed before.

It is arranged by subject. What the system does today is in [`runtime-semantics.md`](runtime-semantics.md) and the [embedder guide](embedder-integration.md); this file holds only the reasons. It used to hold an entry for each piece of work, with its measurements. Those are in git: `git show 2120db13:docs/design-history.md`, and the issues named here.

To add to it, put a few sentences under the subject: what forced the change, the decision, and any alternative a reader might propose again. If the change overturns something written here, edit that instead of adding beside it.

## The model

- **A gate and a rule are different things.** `require` is checked when an act is admitted and never again. An `invariant` is checked by every change that touches what it governs. "Every decision rests on valid standing", written as an invariant, would refuse every later revocation or rewrite history. Authority and currentness belong in gates.
- **Currentness and standing are separate.** "Which claim is in force?" and "which claim may be relied on for this purpose?" work alike but are indexed differently. Merged, they could not say that a figure stands for the bank and not for investors.
- **Content is append-only; pointers are retractable.** So a correction is a new claim, lineage is never lost, and `--as-of` rebuilds any past phase. A lifecycle phase is the claims that have accumulated, not a status field.
- **A claim made in error is answered by another claim.** An erratum names the wrong line, and rules read the line through a definition of standing. A `corrected via` clause was turned down: two hand-written lines in one example do not force one (#534).
- **The kernel has no clock.** A sweep takes "now" as an argument from a scheduler. That left the proposer free to choose it, so `decided_at` gives an act the start of its deciding transaction, recorded and replayed like the actor (#378). No caller can supply it.
- **What can be computed inside.** Arithmetic that expresses a gate or a read is inside. A measurement model, such as metered generation times an emission factor, stays outside and enters as a claim with its provenance. The first version of this line kept multiplication out altogether; the borrowing base's advance rate moved it.
- **A proposal carries the decision its caller may make, not the facts that decide whether they may.** An approver who also stated the document's kind and amount could choose the easier route (#493). The best fix is often to delete a parameter the record can answer.
- **A governed derivation is not a primitive.** Premises are claims, the rule is an invariant and the conclusion is an admitted claim. Example 22 tried it on theorems and needed nothing new.
- **Morpholog claims no more than it can witness.** So "bad state cannot be committed" became: a commit cannot introduce a violation, or leave one, in a case it touches. "Delivered at least once" became retried, possibly repeated, or recorded as failed.
- **One rulebook for one shared responsibility.** A large programme is split into files by a `.parts` manifest and read as one text (#785). Separate programmes over shared claims are separate admission authorities: one can admit what the other gates (#307).

Some ideas were left out early and have not been forced since: lifting a revocation, one authority claim that governs a family of predicates, retracting old decisions when standing is revoked (it contradicts keeping history), and a database schema for each example.

## The language

### Shape

- **The surface is easier to read than the IR and never more powerful.** Where it could outrun the IR, the parser refuses. Sugar is added only when it rewrites to what an author would have written: chained comparisons, `let` in a body, `const`, unary minus, `x in (a, b)`, named fields.
- **A new node, or sugar?** `abs` and `round` are nodes, because the long form evaluates its operand twice, fails on some kinds, or cannot be printed back. A range such as `0 <= x <= 1` is sugar, because the long form is what authors already write.
- **`Prop` and `ValueExpr` are two sorts.** One searches the state and yields bindings; the other computes one value. A single `Expr` needed checks at run time for a mistake the type now rules out.
- **Operators are data.** Comparators and arithmetic were a variant each until every walker paid for all of them. They are one node each, with the operator as a field.
- **Every comparator is kept, though some can be derived.** Without `>`, the formatter would print a limit back as `not (amount <= limit)`. `xor` was added for the same reason, and is evaluated as its long form so the two cannot drift. That form asks each side twice, so a side that gave a name a value changed the question the second time, and `xor` was then not "exactly one". Such a side is refused (#1095): existence and per-case rules already have their own spellings, and a new meaning would have reversed decisions in silence.
- **Identifiers are types.** Subjects, predicates, variables and rules were all strings, so nothing stopped one being passed for another. `PredicateDecl` and `IntentDecl` look alike and stay apart for the same reason.
- **A literal is a value.** The IR once held text that four places parsed, and a malformed literal silently never matched. It is parsed once now, and refused if it cannot be held exactly.
- **Layout is indentation, spaces only.** A tab is refused, not guessed at. Parentheses turn layout off. Every statement starts with a keyword, so no newline token is needed.
- **Dates and subjects carry a sigil**, `@2026-05-22` and `#name`, so `2026 - 05 - 22` stays arithmetic. Date comparisons are words, such as `on_or_before`, because the parser has no kinds to choose by.
- **`.morph` is the only source of a worked example.** The Rust copies were a second authored version. `ir_builder` remains for tests that need IR no parser would produce.

### Names and binding

- **`define` is a relation, not a macro or a closure.** Its body sees only its parameters, and its answers are distinct. `actor` and `pre(...)` are refused inside it. A definition can also be a figure (#299).
- **`=` does not bind.** Reading an equality as a binder would make a misspelt or missing name look like an answer. `if(when, then, otherwise)` covers the case that asked for it.
- **A closed scope exports nothing**: `not`, `implies`, `exists`, `forall`. The checker once disagreed with the runtime about this (#519). What such a scope shows about a name's kind does carry on (#988).
- **A name that only some branches of an `or` bind cannot be matched again.** The written meaning and the evaluation differed there (#979).
- **A quantifier may not reuse a name that already has a value.** `forall person in others`, where `person` was a parameter, ranged over nothing and passed (#996). A name used once in an act's pattern gets a hint, since a misspelling matches anything (#993).
- **A condition may call itself only where `check` can bound it**: one call to itself in each branch, over values the record holds (#727). It answers the question asked. Building the whole relation first was far too slow.
- **A derived claim may not feed a rule.** Nothing admits one, and rows left by an older programme would give the name two sources. A derived `value` must stand in its column's place, since a misplaced one shifted every row unnoticed (#871).
- **An act's parameter kinds are inferred, and may be declared.** A flag that reaches no claim has no kind to infer (#731).

### Statements

- **`bind` matches exactly one claim; `retract` takes a pattern.** Two embedders bound fifteen fields to retract a row because nothing had shown them the short form. `check` hints at it (#390).
- **`if` and `for Pattern(...)`** exist because hosts were choosing between acts and looping over claims themselves (#723, #725). A `for` reads the state before the act.
- **An act may take a list of declared rows** (#586). A row travels with field names, because two swapped numbers in a list pass unnoticed. A row does not see earlier rows of its own act: that would make an act a script and not a proposal. Where two rows would lose a change that way, `check` hints (#1007).
- **`new Subject()` is an input.** The kernel once minted identifiers from the clock. Now its caller supplies them and the record keeps them, so an act can be run again exactly.

### Disciplines

- **Four clauses on a predicate, and no template mechanism**: `unique by`, `append only`, `current pointer by`, `superseded via`. They are properties of a claim's shape. Each lowers to an ordinary invariant, or to a static ban.
- **`effective by ... on ...` selects what is in force on a date, and `total over` says there is always something.** A rule about the governing version passes silently when no version exists. That happened, so `check` hints where nothing guards against it.

### Numbers, units and time

- **Arithmetic is exact.** It first rounded in the last digit without saying so, then refused what did not fit. Now an intermediate value may be a fraction, and only a decimal can be stored: storing anything else is refused with a pointer to `round` (#616, #956). The remainder is computed here because the library's was wrong for wide divisors (#952).
- **`round` has one mode**: to the nearest multiple of a stated quantum, halves away from zero. Written by hand, it is easy to get wrong for negatives.
- **A supplied decimal is held as written or refused.** The wire used to round a long one, so the record held a figure nobody had proposed (#759).
- **A unit is a label, not a dimension.** `Decimal[USD]` must match before arithmetic. There is no registry and no conversion: a rate has a source and a date, so it enters as a claim.
- **Counting is `sum(1 | ...)`.** A `Count` node was turned down, since it would mean the same thing. `count(...)` and `avg(... | ...)` are spellings the parser writes out (#1018).
- **An empty sum is a typed zero; an empty `max` is an error.** There is no honest "latest version" of nothing.
- **A timestamp is an instant in UTC, and the runtime reads no time zone.** A rule that depends on which zone file was installed cannot be replayed. Local days are generated outside as claims that name the zone release (#602, #834).
- **Months are not durations.** `span(P3M)` shifts a date and clamps to the month's end. Adding one to a timestamp is refused, since it needs a zone. `period_index` answers which period a date is in without repeated steps, which would drift.
- **`periods(from, until, step)` needs a stated bound on its window** (#563). A ceiling in the kernel was turned down: it would be a constant that decides whether an act is decided.
- **`digest` hashes the stored values, not their text**, so a commitment made outside can be checked inside (#420). `digest_set` ignores order and has a tag of its own (#1027).
- **Personal data stays out of claims.** Subjects are opaque, and the mapping is kept, and deleted, in the application.

## What an admission checks

- **A change is judged over the cases it touches.** One old violation used to refuse every later act. The kernel works out the change's true effect, then checks each rule only where that effect could matter. An act that changes nothing is admitted whatever the history holds.
- **Naming a condition does not widen a rule's check.** Moving a rule's left side into a `define` once made every change to it check the whole record, hundreds of times slower at 50,000 claims (#1087). A language that asks authors to name what they mean cannot charge for the name, so the case is taken through the call, where the condition is sure to bind it.
- **An `or` on the left side gives cases, and stays one rule** (#945). Authors were writing such a rule twice to have it checked by case, and two rules do not mean the same: over a history already broken, each asks only about its own branch, and an act can slip between them. So the cases come from what every branch binds, and each is put to the whole rule. The SQL asks each branch apart, where it can seek, and only to find out whether anything is wrong; what is wrong is the kernel's to say.
- **When the cases cannot be shown, the whole rule is checked.** Bounding a rule wrongly admits what it forbids, and that has happened: with a scope that read a name before the rule bound it (#668, #954), and with a definition's parameter name (#986). A test now compares the bounded check with the whole rule, both ways, over generated rules and states (#936).
- **Error comes before false.** A rule used to stop at its first failure, so whether an error appeared depended on the order of claims.
- **A value must be of its field's declared kind to be stored** (#715). Older claims of another kind are still read.
- **`SEMANTICS_VERSION` moves when an answer can change**, and only then. A fixed set of questions with recorded answers decides it, not judgement. It is separate from the package version, and every commit records it.
- **`model_hash` names the rules in force.** An author's version number was not enough: a body could be edited without moving it. The encoding is frozen, and what it leaves out is either irrelevant or fixed by validation (#457).
- **Evaluation takes a validated programme.** The argument that evaluation ends starts from validation, so raw rules can be built and printed but not run (#449). Validation measures depth before it walks anything (#450).

## Why a refusal explains itself

- **An explanation is read off the evaluation, never generated.** An auditor must be able to repeat it. The least set of claims that would have been enough is a different problem, and is not attempted.
- **A refusal carries values**: the rule, the case, and what was compared. Prose alone sent people to the database. The rule's name is optional for a gate and is absent when not given, so nobody comes to depend on wording.
- **A failed `or` blames no branch.** Where every branch is a comparison it lists them all (#862).
- **`related_parameters` says which inputs a gate reads, not which is wrong** (#763).
- **`explain` takes the path a refusal takes to explain itself.** With a loader of its own it once named a different case (#1055). An admissible answer is permission to try, not a reservation.
- **Refusals are logged after the rollback, once at most.** They are useful for operations and are not evidence. The audit log is the evidence.
- **Reports say what they cannot show.** `inspect guarantees` names a forbidden state only where the rule spells one out. The map from gates to rules is a correspondence, so its field is `front_loads`, not `protects`. Coverage counts what history shows and does not guess at the rest.
- **An error means a programme cannot mean what it says; a hint means it is probably a mistake.** `--strict` turns hints into failures. Every finding has a stable code, because builds were matching on wording (#669).

## Judging a new programme by an old record

- **`evaluate` asks what new invariants would have refused.** It charges a commit only for a violation that commit introduced. `--train-until` splits the history, since a rule discovered from a record would otherwise be graded on it.
- **`rehearse` decides every act again**, because much of a rulebook is in its gates (#521). It compares whole programmes and does not single out one rule.
- **Both use the record's order, which is not always what a decision read** (#644). Two real histories, one where an act saw another's change and one where it did not, leave the same log. So nothing worked out from the record can tell them apart. Nothing was added to it: an act that must show what it rested on can require that claim and record its name.
- **Names for old rows are not guessed.** Rows from before parameters were stored show none. A flag to fill them in from a current file was turned down: it would record an inference as history (#489).

## The database

- **PostgreSQL only, 18 or later.** A survey of what 18 adds found nothing the adapter needed. Its own `uuidv7()` is refused because the kernel's inputs must be supplied, and temporal constraints because a rule belongs in the programme.
- **Claims are keyed by a digest of their values.** The arguments were the key at first, so PostgreSQL's row limit capped their size (#320). Then the digest was of their text, so `1` and `1.0` were two rows of one claim, and SQL counted both (#995). One function now defines equality for the key, the indexes and the checks.
- **A claims read narrows by stored value and by key** (#257). It still counts each row's fields, because a row of an older shape must be an error and not a gap.
- **Claims are one table to read and several to store.** PostgreSQL plans by what a table holds, so one predicate's reads were planned by the averages of every other's. The whole has no key of its own, which is why putting the old table in it copies nothing. Each transaction locks the claims before it takes its snapshot: with an older snapshot, an act would look in a predicate's new part, find nothing, and decide on that.

### Compiled checks

- **The kernel is the specification and SQL is held to it.** Checking a rule in memory grew with the record. Compiled to SQL, with an index to seek on and only the touched cases to look at, it does not. All three are needed: without its indexes the compiled route was slower than the kernel, and without the case bound it was seldom faster.
- **Each rule is compiled or interpreted on its own**, and the first failure in programme order is the answer. A construct with no faithful rendering is refused by name. `check --json` reports the route, since embedders were reading it out of prose.
- **An error is carried as data.** PostgreSQL promises no order of evaluation, so SQL marks a row it cannot decide and the kernel names the error.
- **PostgreSQL's own division is not used**, and its `LEAST` skips a NULL. Where SQL cannot match the kernel exactly, the kernel decides.
- **Case values stay literals in the SQL.** Binding them saved planning, and lost more in worse plans and extra conflicts (#900).
- **How a check is written decides its plan**, and small differences cost a hundredfold. Cases are grouped into arrays (#796), a value the cases share is an equality (#1066), a claim is sought by its whole unique key, as one value no other index can stand in for (#932, #1066, #1129), claims a rule names apart are read apart, and a rule between two sides asks for their extremes first (#965). A load is split into statements of at most 250 selects, because PostgreSQL recurses once for each and version 19 plans a long union very slowly (#1042). Tests hold the plans, since the answers do not show them.
- **Statistics are part of the design.** PostgreSQL does not estimate from a partial index's statistics, so `provision indexes` keeps its own. Provisioning serves every programme on a database at once, and leaves alone what it did not make.

### Concurrency

- **Serializable isolation, retried.** A conflict is a refusal to guess an order. Overlapping writers on separate cases can still conflict, because PostgreSQL tracks reads by index page (#906). Indexes without deduplication and higher predicate-lock limits made no difference. The guide says to retry.
- **A proposal loads only the rows it can observe.** Loading whole predicates made strangers conflict (#396). A read is keyed by a parameter, by what an earlier `bind` or pattern found, by a list's elements, or by a step up a tree, and is whole otherwise. `check -v` names the whole ones.
- **A narrow load must never change an answer.** It may not hide a row that would raise an error, so a key does not cross a test that can fail. It once changed a refusal's reason, so a refused act is read again more widely (#1055).
- **There is one lifecycle for every proposal** (#1031). A programme checked in memory used to check before it wrote, and retried less when most acts are refused. The answer to that load is a rule that compiles, not a second path.
- **A deadlock is retryable, and named apart from a serialization failure** (#626).

### In memory

- **A candidate state is a view over the state before it.** Copying cost more than deciding (#193, #674). A replay changes one state in place and never copies it.
- **A bounded check seeks its cases.** It once found every match and then kept a few (#668).
- **Repeated work is remembered within one evaluation.** A `let` is substituted, so a figure named once and used three times was computed three times (#864). A running total in a fixed order is answered from one sorted group (#918). Both are held to the direct path.

## The record

- **A tree of hashes, not a chain.** A chain makes every writer wait for the last one, and gives no short proofs. The tree is built by readers. An edit of both the claims and the log is caught only by a checkpoint that has left the database, and the documentation says so.
- **There is one order, and it is stored** (#625). Rows were sorted by when their transactions started, so overlapping writers could replay wrongly. Each transaction now takes a number when it writes, and each row records what it really changed. Older history that cannot be settled is `indeterminate`, not an accusation. The note of who holds which number is keyed by transaction id, which belongs to one server, so a restored database met another server's notes (#1104). A server's start time would nearly have told them apart, but two copies of a running machine share it. A dump leaves a materialised view to be computed by the restore, so the view gives each restore a higher generation, and no clock is asked.
- **"As of" an instant is a prefix of that order**, and an instant that is not settled yet is refused.
- **Snapshots speed up as-of reads and prove nothing.** No verifier, pack or receipt reads them (#377).
- **A row says how it was made**: the parameters' names, the programme, the semantics, the subjects drawn, and how the actor was established. Without them an old row could not say which rules admitted it, or what its arguments meant. A missing value stays missing.
- **Signing keys are claims.** A key is valid for a checkpoint if it was authorised at that point in the log, so revoking it later does not undo the past. A verifier can also pin a key, which narrows that authority and never replaces it (#307).
- **A witness gives a time the operator does not control** (#321). The time is a range, so a deadline is compared with its end (#1061). What this verifier cannot judge is `unsupported`; only what cannot be genuine is `invalid`.
- **A deadline is shown by witnessing a checkpoint that covers the close** (#418), and comparing the latest time its verified witness allows with the deadline. A timestamp token inside each proposal was turned down: it would add cryptography to every commit.
- **A pack proves what it shows.** A window also proves that the earlier history was not rewritten. A selection says nothing about what it leaves out, so it is chosen by transition: choosing by subject would look complete.
- **A pack states one format, whatever its kind.** A ladder of versions existed so that old verifiers refused new rows. A verifier now reads the current format and the one from before the stored order, and names any other before parsing it (#510). A complete pack is streamed, so a laptop can check a large one (#388).
- **A receipt is a derived answer anyone can recompute** from a pack (#403). It proves the statement and not who made it.
- **`audit verify` reports a role that was dropped and created again** (#385), because grants name roles. It is a finding and not a failure.

## Reading

- **A derived view is computed when it is read.** This reverses an early decision. SQL was not to be a second evaluator, so derived rows were computed by the kernel and stored, and `refresh derived` kept them up. The stored rows went stale without saying so: one application's view held no rows where the kernel found 14 (#1012). By then the compiled checks had shown how to hold SQL to the kernel, so live views do the same and the stored copies are gone.
- **What a live view cannot compute, it says.** A claim SQL cannot render is refused by name unless it is excused by name. A row that cannot be computed is shown and marked, never hidden or given a zero (#983, #1025).
- **A read of one key computes one key** (#895, #985, #1011). Views computed every row and kept one.
- **A view cannot be changed quietly.** The script records each definition as PostgreSQL stores it, and the verifier compares. That shows drift and is not a root of trust.
- **A base view shows only what fits the declaration.** It once showed 5000 kW as 5000 under a field in MW (#1019).
- **`generate views --describe` writes down columns and keys**, because hosts were restating both (#735, #789).
- **History views read the log and promise nothing about one entity's order** beyond their snapshot: two acts on one item need not conflict (#734).

## Applications

- **The contract is generated and pinned.** Two embedders had written the same client by hand. The client, the schema and the samples are checked against each other, and the client is strict, so a new field means generating it again. The schema stays hand-written because it is tighter than the one the Rust types would give.
- **The client checks the binary at first use** (#409). A mismatch used to show only when an error happened.
- **An unknown outcome is never reported as "not committed".** The binary states every outcome it knows, and the client treats everything else as unknown (#323). It never sends a proposal again by itself: only a named retryable failure is safe to repeat.
- **`transact` makes several acts one decision** (#317), and `explain --acts` previews one (#1028). A batch is for imports: each row has its own outcome.
- **A resident session saves starting a process.** One that hides behind the ordinary client was turned down, because losing a session leaves an outcome unknown and the caller must see that.
- **Every way of sending an act refuses a field it does not know** (#855).
- **The CLI calls a change `propose`**, because `run` promised something Morpholog exists to prevent.

## Who may do what

- **The record says how an actor was established.** The database login is read inside the transaction and never supplied by the caller.
- **An actor can be restricted to named logins by claims** (#816). Two claims are needed: with grants alone, retracting the last one would open the name to everyone. A closed deployment restricts every actor. Kinds of actor exist so that a host need not grant each user in turn.
- **`serve` holds the logins, so a caller need not** (#475). A login that can write can write anything, and a caller that starts its own session chooses the programme. The service pins the programme and maps each socket peer to a login.
- **Delivery has its own role** (#476). The worker once ran as a writer and could have rewritten what it was delivering. An intent's arguments never choose the target.
- **Record enforcement cannot see a second credential.** Example 21 takes the venue's own record back in and reports what was never authorised. It must be possible to admit the bypass as evidence (#479).
- **Each deployment has roles of its own** (#384), because PostgreSQL's roles belong to the whole cluster.

## Upgrades

- **A binary refuses a schema that is behind it or ahead of it** (#393). Two versions often share a database during an upgrade.
- **A programme that misreads the claims commits nothing** (#576). A field gained, or two swapped, once let a blocked client's order through. The database keeps each predicate's fields and refuses any others. Only its owner can change them, since nothing can tell a rename from an exchange. Taking the fields from the last programme to commit was turned down: that programme may be the one that misread the claims.
- **The baseline moves.** The binary carries migrations from v0.0.17, and an older database goes through v0.0.24 first. A staged migration, built to shorten one long pause, left over 2,000 lines that only three old releases needed, and went with them.
- **What depends on a table to be removed is looked for before the first migration.** Each migration commits by itself, so a late refusal would leave a database neither binary opens. Only that is looked for: a migration can still fail for another reason.
- **`migrate` points at `provision indexes`**, because a release can need new ones (#507).

## How the project is held to this

- **A primitive lands with the example that forces it.** The ones that forced nothing count as evidence too: carbon credits, a trade's lifecycle, a statute and a gas day's cash-out all fitted what was there.
- **Two of each, and a test between them.** The kernel and the SQL, the live view and the kernel, the client and the schema, the fast path and the direct one. Where they disagreed, the defect was sometimes in the one that was trusted.
- **A probe count is not coverage.** Turning a compiled `<=` into `<` passed a sweep of every example. Each construct now has a case that tells the right answer from the nearest wrong one.
- **A performance change may not touch the benchmark.** The first compiled route looked better in a spike than it was, and the frozen suite showed it. See [`benchmarking.md`](benchmarking.md).
- **The public Rust surface is a committed file** (#345), because refactors kept changing it unnoticed. `cargo-semver-checks` was tried and missed the largest break.
- **The kernel reads no clock, randomness or outside world**, and a script checks. The guarantees, and what backs each one, are in [`computational-model.md`](computational-model.md).
