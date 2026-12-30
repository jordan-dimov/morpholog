//! Lint hints: shapes that are usually, but not always, a mistake.
//! `morpholog check` prints them as hints; `--strict` makes them errors.
//! A [`crate::ValidationError`] is different: it means the programme
//! cannot mean what it says.

use std::collections::BTreeSet;

use crate::analysis::{has_admission_gate, predicates_written_by};
use crate::definitions::DefinitionTable;
use crate::disciplines::append_only_predicates;
use crate::fold;
use crate::impact::ImpactPlan;
use crate::ir::{
    DeclaredKind, DefinitionName, Discipline, Intent, Invariant, InvariantOrigin, PredicateArgKind,
    PredicateName, Program, Prop, Stmt, Term, Value, ValueExpr, Var,
};
use crate::prepared::PreparedProgram;
use crate::state::EvalValue;

/// Python's hard keywords (3.12 floor). A declared name among them cannot
/// be a dataclass field of the generated client, and renaming it there
/// would break the link to the wire name.
pub const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "try", "while",
    "with", "yield",
];

/// Member names the generated client's classes define; a declared name
/// sharing one would shadow it. The uppercase entries are class metadata.
pub const PYTHON_CLIENT_MEMBERS: &[&str] = &[
    "to_args_named",
    "from_named",
    "from_args",
    "TRANSFORMATION",
    "PREDICATE",
    "INTENT",
    "_ARG_ORDER",
];

/// Whether the generated Python client refuses `name` as a field or
/// parameter.
pub fn client_refuses_name(name: &str) -> bool {
    PYTHON_KEYWORDS.contains(&name) || PYTHON_CLIENT_MEMBERS.contains(&name)
}

/// What joins the two parts of a [`Lint::NameNotShared`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Joined {
    And,
    Implies,
    Or,
}

/// What to write in place of a [`Lint::NameNotShared`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Remedy {
    /// A spelling that ties the name, and changes what no other name means.
    Write(String),
    /// Bind the name before any part uses it.
    BindFirst,
    /// Two names: no one kind fits every use. The kinds the uses have.
    Rename(Vec<PredicateArgKind>),
}

/// One lint finding. See the module doc for the error-vs-lint line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lint {
    /// A `sum` whose body takes a variable from a definition called with
    /// `_` for a parameter. A call yields each distinct projection of its
    /// named arguments once, so claims that differ only at the wildcarded
    /// position count as one, and the sum can undercount them. A hint,
    /// because collapsing them can be what the author means; otherwise
    /// name the argument. Not raised where the call only tests rows the
    /// rest of the body supplies: every named argument bound elsewhere,
    /// or the call under `exists`. `owner` is the rule the sum sits in,
    /// as "transformation `name`".
    WildcardedCallUnderSum {
        owner: String,
        definition: String,
        parameters: Vec<String>,
    },

    /// A `sum` that takes its figure from a definition which leaves out a
    /// name able to tell two claims apart: the `line` of `define
    /// charge(invoice, amount): Line(line, invoice, amount)`. The call
    /// yields each answer once, so two lines of one amount count as one.
    /// `definition` is the one the sum calls, `pattern` the claim or
    /// condition that can match twice with one answer, `fields` what it
    /// leaves out. A hint, because counting them once can be what the
    /// author means.
    ///
    /// Silent where the declared keys, an equality or "no later version"
    /// leave one match for each answer, where the figure comes from
    /// elsewhere, and for matches that differ only by the branch of an
    /// `or`, which are meant to count once. `owner` as in
    /// [`Lint::WildcardedCallUnderSum`].
    HiddenNameUnderSum {
        owner: String,
        definition: String,
        pattern: String,
        fields: Vec<String>,
    },

    /// A `sum` whose body holds an `or` whose branches can hold together.
    /// A disjunction keeps every branch's matches, so a row that
    /// satisfies two branches counts twice, and the total is not the one
    /// the rows hold. A hint, because counting per branch can be what the author
    /// means. Silent where the branches cannot hold together by
    /// construction (equalities of one variable against distinct
    /// literals, the `in (a, b)` form, each branch carrying one), and
    /// where the `or` only answers yes or no (under `exists`, `not`, a
    /// `forall` or an implication) or sits inside a definition the sum
    /// calls, whose distinct projection collapses it. `owner` as in
    /// [`Lint::WildcardedCallUnderSum`]; `disjunction` is the `or` as
    /// written.
    OverlappingOrUnderSum { owner: String, disjunction: String },

    /// A name that two parts of a rule seem to share and do not:
    /// `not Paid(o) implies not Shipped(o)`. A part that only answers yes
    /// or no, or gives a figure, keeps the names it binds, so where
    /// nothing has bound `o` before it, it asks about every `o` at once,
    /// and the other `o` is another one. A hint, because the reading is
    /// valid; `exists` says it on purpose, with a name of its own.
    ///
    /// Raised where a later conjunct binds the name, where both sides of
    /// an implication use it and the left does not bind it, and where
    /// another branch of an `or` uses it. Silent for two parts of an `and`
    /// that both keep the name: `not A(x) and not B(x)` means what it seems
    /// to. Silent for a `xor`, neither side of which may bind a name.
    ///
    /// `effect` is what the rule asks instead. `free_in_a_call` marks a
    /// definition's parameter, read this way only where a call leaves it
    /// unbound. `owner` as in
    /// [`Lint::WildcardedCallUnderSum`].
    NameNotShared {
        owner: String,
        name: String,
        joined: Joined,
        free_in_a_call: bool,
        effect: String,
        remedy: Remedy,
    },

    /// An invariant whose antecedent positively references an
    /// append-only predicate and whose consequent positively requires a
    /// current-pointer predicate. Retracting the pointer would make
    /// admitted records violate the rule, so the retraction is blocked
    /// or history must be rewritten. A hint, because re-checking standing
    /// over old records can be deliberate; otherwise move the check into
    /// the admitting transformation's gate.
    ///
    /// Forward direction only. The reverse ("the pointer names a figure
    /// that exists") is fine: retracting the pointer makes it vacuous.
    GateVsInvariant {
        invariant: String,
        append_only: String,
        pointer: String,
    },

    /// An authored invariant whose antecedent depends on predicates no
    /// transformation admits, so it cannot fire on a fresh ledger.
    /// `missing` lists them together: every branch of an `or`, each
    /// required conjunct of an `and`. Not proof of a dead rule: stored
    /// claims may still match.
    UnsuppliedAntecedent {
        invariant: String,
        missing: Vec<String>,
    },

    /// An authored invariant whose antecedent selects "the version of `P`
    /// in force at a date" (a dated `P` on or before it, with no strictly
    /// later `P`), while no other invariant backs `P`'s totality, either
    /// by declaring `total over` or by guaranteeing a dated `P` exists.
    /// Where no version is in force, the rule silently does not apply.
    /// `predicates` names only the unbacked predicates. Whether the
    /// backstop covers the same dates is not checked.
    GoverningSelectionWithoutTotality {
        invariant: String,
        predicates: Vec<String>,
    },

    /// A predicate declared `effective by` (not `partial`) with no
    /// invariant declaring `total over` it. Where no version is in force
    /// the selector returns nothing, so every rule reading it quietly
    /// does not apply, and the source does not say if that is intended.
    ///
    /// A rule that reads `P`'s own selector cannot declare `P`'s
    /// totality: it only applies where a version already exists. Such a
    /// declaration is ignored.
    ///
    /// A hint, because a rule that should not apply before the first
    /// version is a valid model.
    EffectiveWithoutDeclaredTotality { predicate: String },

    /// An authored invariant that admission checks case by case over one
    /// claim pattern, where the pattern constrains no uniqueness key the
    /// disciplines enforce on that predicate. Its case is then every
    /// claim sharing the constrained fields, not the one claim a
    /// proposal identifies, so a touching proposal reads them all.
    /// `case` names the constrained fields; `key` the fields still
    /// missing from the enforced key closest to constrained (not the
    /// whole key), empty when the predicate declares none; `unnamed`
    /// every unconstrained field. A literal counts as constraining only
    /// where admission's impact plan compares it.
    ///
    /// A hint, because the rule means the same thing either way; the
    /// cost shows only when many claims share those values. Silent when
    /// admission checks the whole invariant anyway, when the body reads a
    /// second claim pattern, or when it calls a definition (the fix
    /// might belong in the definition, not here).
    CaseWiderThanClaim {
        invariant: String,
        predicate: String,
        case: Vec<String>,
        key: Vec<String>,
        unnamed: Vec<String>,
    },

    /// A transformation of this programme writes a predicate another
    /// programme also writes. In one database they share those rows, and
    /// neither is bound by the other's gates. Reads are not findings. A
    /// hint, because sharing may be deliberate. `guarded` says only
    /// whether a transformation has a top-level gate, not how strong.
    SharedWriter {
        transformation: String,
        predicate: String,
        guarded: bool,
        other_program: String,
        other_writers: Vec<SharedWriterPeer>,
    },

    /// An authored implication whose antecedent joins an append-only
    /// predicate with a retractable one and whose consequent reads what
    /// the retractable pattern binds. Changing the retractable claim
    /// (retract, admit anew) joins the new figure to every append-only
    /// record ever admitted, so every one is checked again and a
    /// tightening is refused by history. A hint, because re-checking
    /// history can be the intended standing; otherwise a gate on the
    /// act that admits the append-only record checks the figure in
    /// force at the time.
    ///
    /// Claims written directly in the antecedent only; a retractable
    /// whose figure the consequent never reads is not reported, since
    /// retracting it makes the rule vacuous for those records.
    ChangeRechecksHistory {
        invariant: String,
        append_only: String,
        retractable: String,
    },

    /// A declared name the generated Python client cannot carry: a
    /// Python keyword, or a member name the generated classes define.
    /// `generate python-client` refuses the whole programme on it, after
    /// the programme has been hashed and provisioned; this says so at
    /// `check`. `owner` says whose name it is.
    ClientName { owner: String, name: String },

    /// A variable a `require` matches, named again by a later statement
    /// of the same transformation while still unbound. A `require` keeps
    /// none of its matches, so the later statement matches it afresh, and
    /// the two need not agree. `first` and `again` are 0-based top-level
    /// statement indexes. A hint, because two independent matches are
    /// sometimes meant; renaming one says so in the source.
    RequireRematch {
        transformation: String,
        variable: String,
        first: usize,
        again: usize,
    },

    /// A name that stands in one pattern of a transformation and nowhere
    /// else in it: it matches anything, as `_` does. Usually a parameter's
    /// name misspelt, and then a gate asks for any claim at all.
    /// `statement` is a 0-based top-level
    /// index. A hint, because a name can be there for the reader; `_` says
    /// the same and cannot be a slip. Inside a `sum`, `max` or `min` only a
    /// claim's arguments are held to it: `_` in a call can change what is
    /// counted ([`Lint::WildcardedCallUnderSum`]), and `sum(1 | x in list)`
    /// is how a list is counted. Not raised in a rule, whose names say
    /// what a case is.
    NameUsedOnce {
        transformation: String,
        variable: String,
        statement: usize,
    },

    /// A loop over a list that replaces a claim's figure with one worked
    /// out from the stored figure and from the row: `held - taken`. No row
    /// sees what another did, so two rows alike in `alike`, the names that
    /// find the claim and those the figure uses, write one claim, and the
    /// act keeps one change of the two. `keys` are the names that find the
    /// claim, and `statement` is the loop's 0-based top-level index.
    ///
    /// Not raised where those two rows would emit one intent twice, which
    /// refuses the act. A hint, because the caller may never send two, an
    /// invariant may refuse the result, and for a figure such as the higher
    /// of two values one change is right.
    RowsChangeOneFigure {
        transformation: String,
        predicate: String,
        variable: String,
        keys: Vec<String>,
        alike: Vec<String>,
        statement: usize,
    },

    /// A `periods` grid whose window gate still allows a very large grid:
    /// every rule ranging over it runs once per period on every
    /// proposal. `periods` is the most the grid can hold under the gate's
    /// bound and the call's step. A hint, because the cost may be meant;
    /// a shorter bound or a coarser step says so in the source.
    LargeGrid {
        owner: String,
        bound: String,
        step: String,
        periods: u128,
    },

    /// A `bind` that matches a claim only so a later `retract` can name
    /// every field: none of the fields it binds is read anywhere else,
    /// and the fields it keeps cover an enforced uniqueness key, each
    /// grounded before the bind or a literal, so the pattern pins the
    /// one claim the bind did. A retract takes a pattern, so the fields
    /// need not be bound at all. `bind` and `retract` are 0-based
    /// top-level statement indexes; `pattern` is the retract in the
    /// named spelling. A hint, because a `bind` also refuses the act
    /// when no claim matches, where a pattern retract is a no-op; a
    /// `require` keeps that refusal.
    BindOnlyToRetract {
        transformation: String,
        predicate: String,
        bind: usize,
        retract: usize,
        pattern: String,
    },
}

/// Above this many periods per proposal, a grid earns [`Lint::LargeGrid`].
pub(crate) const LARGE_GRID_PERIODS: u128 = 10_000;

/// A writing transformation on the other side of a [`Lint::SharedWriter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedWriterPeer {
    pub transformation: String,
    pub guarded: bool,
}

/// The cross-programme findings for `this` against `other`: one per
/// (transformation, predicate) of `this` that `other` also writes, in
/// declaration order. The caller names which file `other` came from.
pub fn shared_writer_lints(this: &Program, other: &Program) -> Vec<Lint> {
    let writers: Vec<(&crate::ir::Transformation, BTreeSet<PredicateName>)> = other
        .transformations
        .iter()
        .map(|t| (t, predicates_written_by(t)))
        .collect();
    let mut out = Vec::new();
    for t in &this.transformations {
        for predicate in predicates_written_by(t) {
            let other_writers: Vec<SharedWriterPeer> = writers
                .iter()
                .filter(|(_, written)| written.contains(&predicate))
                .map(|(o, _)| SharedWriterPeer {
                    transformation: o.name.to_string(),
                    guarded: has_admission_gate(o),
                })
                .collect();
            if other_writers.is_empty() {
                continue;
            }
            out.push(Lint::SharedWriter {
                transformation: t.name.to_string(),
                predicate: predicate.to_string(),
                guarded: has_admission_gate(t),
                other_program: other.name.clone(),
                other_writers,
            });
        }
    }
    out
}

impl std::fmt::Display for Lint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Lint::WildcardedCallUnderSum {
                owner,
                definition,
                parameters,
            } => {
                let named: Vec<String> = parameters.iter().map(|p| format!("`{p}`")).collect();
                write!(
                    f,
                    "{owner} sums over `{definition}` called with `_` for {}: a call counts each \
                     distinct projection of its named arguments once, so claims that differ only \
                     there count as one and the sum can come out too low. Name the argument when \
                     each claim must count",
                    named.join(" and ")
                )
            }
            Lint::HiddenNameUnderSum {
                owner,
                definition,
                pattern,
                fields,
            } => {
                let named: Vec<String> = fields.iter().map(|p| format!("`{p}`")).collect();
                write!(
                    f,
                    "{owner} sums over `{definition}`, which leaves out {} of `{pattern}`: a call \
                     counts each different answer once, so two that differ only there count as \
                     one and the sum can come out too low. Pass it on as a parameter when each \
                     must count",
                    named.join(" and ")
                )
            }
            Lint::OverlappingOrUnderSum { owner, disjunction } => write!(
                f,
                "{owner} sums over `{disjunction}`, an `or` whose branches can hold together: a \
                 disjunction keeps every branch's matches, so a row that satisfies two branches \
                 counts twice and the total is not the one the rows hold. Make the branches \
                 exclusive, or \
                 test the `or` under `exists` when any branch holding is what counts"
            ),
            Lint::NameNotShared {
                owner,
                name,
                joined,
                free_in_a_call,
                effect,
                remedy,
            } => {
                let place = match joined {
                    Joined::And => "in every part of this `and`",
                    Joined::Implies => "on both sides of this implication",
                    Joined::Or => "in every branch of this `or`",
                };
                write!(
                    f,
                    "in {owner}, `{name}` does not mean the same `{name}` {place}"
                )?;
                if *free_in_a_call {
                    write!(f, " when a call leaves `{name}` unbound")?;
                }
                write!(f, ". {effect}. ")?;
                match remedy {
                    Remedy::Write(instead) => write!(
                        f,
                        "To ask it of each `{name}`, write `{instead}`; to keep the two apart, \
                         rename one"
                    ),
                    Remedy::BindFirst => write!(
                        f,
                        "If one `{name}` is meant, bind it before any part uses it, with a claim \
                         pattern that binds no other name they use; if not, rename one"
                    ),
                    Remedy::Rename(kinds) => {
                        write!(f, "Its uses are of different kinds")?;
                        // An equality alone can rule a kind out unnamed.
                        if kinds.len() > 1 {
                            let kinds: Vec<_> = kinds.iter().map(|k| format!("`{k}`")).collect();
                            write!(f, " ({})", kinds.join(", "))?;
                        }
                        write!(
                            f,
                            ", so no one `{name}` can be meant: give each its own name"
                        )
                    }
                }
            }
            Lint::LargeGrid {
                owner,
                bound,
                step,
                periods,
            } => write!(
                f,
                "{owner} builds a grid of up to {periods} periods on every proposal \
                 (a window up to {bound} in steps of {step}), and each rule over the grid runs \
                 once per period. If that cost is not meant, shorten the window bound or coarsen \
                 the step"
            ),
            Lint::BindOnlyToRetract {
                transformation,
                predicate,
                bind,
                retract,
                pattern,
            } => write!(
                f,
                "`{transformation}` binds `{predicate}` in statement {} only to retract it in \
                 statement {}; `retract {pattern}` retracts the matching claim without binding \
                 its fields, and is a no-op when none matches, so keep a `require` before it if \
                 the act must refuse then",
                bind + 1,
                retract + 1
            ),
            Lint::NameUsedOnce {
                transformation,
                variable,
                statement,
            } => write!(
                f,
                "`{variable}` at statement {} of `{transformation}` is used nowhere else in it, \
                 so it matches anything; check its spelling, or write `_` if anything will do",
                statement + 1
            ),
            Lint::RowsChangeOneFigure {
                transformation,
                predicate,
                variable,
                keys,
                alike,
                statement,
            } => {
                let named = |names: &[String]| {
                    names
                        .iter()
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let claim = if keys.is_empty() {
                    "the act's own parameters".to_string()
                } else {
                    named(keys)
                };
                write!(
                    f,
                    "two rows alike in {} in the list at statement {} of `{transformation}` \
                     change `{predicate}` once, not twice: each works out `{variable}` from the \
                     claim as it was before the act; send one act a row through `transact`, or \
                     `emit` an intent naming only {claim}, which refuses the act at a second row \
                     for the same claim",
                    named(alike),
                    statement + 1
                )
            }
            Lint::RequireRematch {
                transformation,
                variable,
                first,
                again,
            } => {
                if first == again {
                    write!(
                        f,
                        "`{variable}` is matched by a `require` inside statement {} of \
                         `{transformation}` and named again later inside it",
                        first + 1
                    )?;
                } else {
                    write!(
                        f,
                        "`{variable}` is matched by the `require` at statement {} of \
                         `{transformation}` and named again at statement {}",
                        first + 1,
                        again + 1
                    )?;
                }
                write!(
                    f,
                    "; a `require` keeps none of its matches, so the second is a fresh match \
                     that need not agree with the first. If they must agree, match it with \
                     `bind` instead; if they are independent, renaming one says so"
                )
            }
            Lint::CaseWiderThanClaim {
                invariant,
                predicate,
                case,
                key,
                unnamed,
            } => {
                let sharing = backticked(case);
                if key.is_empty() {
                    write!(
                        f,
                        "invariant `{invariant}` checks every `{predicate}` sharing {sharing}: its \
                         pattern leaves {} unnamed, and `{predicate}` has no declared uniqueness \
                         key proving the remaining bindings identify one claim. Name a field \
                         that identifies the claim, if one exists",
                        backticked(unnamed)
                    )
                } else {
                    let (fields, vars) = if key.len() == 1 {
                        ("field", "a fresh variable")
                    } else {
                        ("fields", "fresh, distinct variables")
                    };
                    let key = backticked(key);
                    write!(
                        f,
                        "invariant `{invariant}` checks every `{predicate}` sharing {sharing}, \
                         because its pattern leaves declared-key {fields} {key} unconstrained; \
                         constraining {key} completes a uniqueness key and narrows the case \
                         to the one `{predicate}` a proposal identifies. Binding {key} to \
                         {vars} keeps the rule's meaning and moves the programme's hash; a \
                         variable the rule already uses, or a literal, narrows the rule"
                    )
                }
            }
            Lint::EffectiveWithoutDeclaredTotality { predicate } => write!(
                f,
                "`{predicate}` is effective-dated but no invariant declares `total over \
                 {predicate}`: where no version is in force the generated selector matches \
                 nothing, so every rule reading it passes vacuously. Mark the invariant that \
                 guarantees a version exists with `total over {predicate}`, or - if the \
                 gaps are intended, and rules reading it are meant not to apply there - say \
                 so on the declaration with `effective by (...) on (...) partial`"
            ),
            Lint::GateVsInvariant {
                invariant,
                append_only,
                pointer,
            } => write!(
                f,
                "invariant `{invariant}` conditions append-only `{append_only}` \
                 records on the presence of retractable pointer `{pointer}`; \
                 retracting `{pointer}` would make already-admitted \
                 `{append_only}` records violate this rule - blocking the \
                 retraction or forcing history to be rewritten. If continuous \
                 re-checking is intended (a compliance shape), keep it \
                 deliberately; otherwise the check belongs in the admitting \
                 transformation's gate"
            ),
            Lint::UnsuppliedAntecedent { invariant, missing } => {
                let names = missing
                    .iter()
                    .map(|m| format!("`{m}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "invariant `{invariant}` references predicates the \
                     current programme never admits in an implication \
                     antecedent: {names}. On a fresh ledger that \
                     implication is vacuous; persisted or historically \
                     admitted claims may still match it, so this is a \
                     hint - keep them if forward-declared or supplied by \
                     migration, otherwise check for a typo or a dropped \
                     transformation"
                )
            }
            Lint::GoverningSelectionWithoutTotality {
                invariant,
                predicates,
            } => {
                let names = predicates
                    .iter()
                    .map(|p| format!("`{p}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "invariant `{invariant}` appears to select the governing \
                     version of {names} in force at a coordinate (the \
                     not-a-later-one pattern), but no other invariant has \
                     the recognised totality shape for it. When no version \
                     is in force at a coordinate, this rule may pass \
                     vacuously - the edge the selection cannot see. Add a \
                     totality backstop (an invariant guaranteeing every \
                     governed coordinate an effective version, e.g. \
                     `... implies (exists e: {names_first}(..., e) and e \
                     on_or_before d)` - `at_or_before` for timestamps) \
                     beside the ordinary action's `require` gate",
                    names_first = predicates.first().map(String::as_str).unwrap_or("P"),
                )
            }
            Lint::ChangeRechecksHistory {
                invariant,
                append_only,
                retractable,
            } => write!(
                f,
                "invariant `{invariant}` joins retractable `{retractable}` with append-only \
                 `{append_only}` and compares what `{retractable}` binds; whenever \
                 `{retractable}` changes, every `{append_only}` ever admitted is checked \
                 against the new figure, so tightening it is refused by old records. If \
                 re-checking history is intended, keep it; otherwise a gate on the act that \
                 admits `{append_only}` checks the `{retractable}` in force at the time"
            ),
            Lint::ClientName { owner, name } => write!(
                f,
                "`{name}` ({owner}) is a Python keyword or a name the generated client \
                 reserves, so `generate python-client` refuses this programme; rename it"
            ),
            Lint::SharedWriter {
                transformation,
                predicate,
                guarded,
                other_program,
                other_writers,
            } => {
                let gate = |g: bool| {
                    if g {
                        "has an admission gate"
                    } else {
                        "ungated"
                    }
                };
                let peers = other_writers
                    .iter()
                    .map(|p| format!("`{}`: {}", p.transformation, gate(p.guarded)))
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "`{predicate}` is writable by another programme `{other_program}` \
                     ({peers}); `{transformation}` here also writes it and {this}. Both \
                     programmes hold write authority over the same persisted predicate, \
                     each ungoverned by the other's gates",
                    this = if *guarded {
                        "has an admission gate"
                    } else {
                        "is ungated"
                    },
                )
            }
        }
    }
}

/// Collect every lint finding for a programme, deterministically:
/// `effective by` findings first, then each invariant's findings in
/// declaration order (gate-vs-invariant, unsupplied antecedent, then
/// governing selection).
pub fn lints(prepared: &PreparedProgram) -> Vec<Lint> {
    let program = prepared.program();
    let definitions = prepared.definition_table();
    let append_only = append_only_predicates(program);
    let pointers: BTreeSet<PredicateName> = program
        .predicates
        .iter()
        .filter(|d| {
            d.disciplines
                .iter()
                .any(|disc| matches!(disc, Discipline::CurrentPointerBy { .. }))
        })
        .map(|d| d.name.clone())
        .collect();
    let declared = crate::analysis::declared_supplier_predicates(program);
    let do_gate = !append_only.is_empty() && !pointers.is_empty();

    // The totality each invariant declares, by position so a consumer can
    // skip the invariant under test. Dropped when the rule reads the
    // selector for the predicate it vouches for: it only applies where a
    // version exists, so it cannot be why one exists.
    let declared_totality: Vec<Option<PredicateName>> = program
        .invariants
        .iter()
        .map(|inv| {
            if inv.origin != InvariantOrigin::Authored {
                return None;
            }
            let target = inv.totality_for.clone()?;
            let selector: DefinitionName = crate::in_force_define_name(&target).into();
            (!calls_definition(&inv.body, &selector, definitions)).then_some(target)
        })
        .collect();

    // The totality recognised by shape, for programmes that declare
    // nothing. By position, since a backstop must be a different rule.
    let witnesses: Vec<BTreeSet<PredicateName>> = program
        .invariants
        .iter()
        .map(|inv| {
            if inv.origin == InvariantOrigin::Authored {
                crate::analysis::guaranteed_dated_witnesses(&inv.body, definitions)
            } else {
                BTreeSet::new()
            }
        })
        .collect();

    let mut out = Vec::new();
    for decl in &program.predicates {
        // `partial` declares the gaps intended. Contradicting it with a
        // `total over` is a validation error.
        let effective = decl
            .disciplines
            .iter()
            .any(|d| matches!(d, crate::ir::Discipline::EffectiveBy { partial: false, .. }));
        let declared = declared_totality.iter().flatten().any(|p| *p == decl.name);
        if effective && !declared {
            out.push(Lint::EffectiveWithoutDeclaredTotality {
                predicate: decl.name.to_string(),
            });
        }
    }

    client_name_findings(program, &mut out);
    for t in &program.transformations {
        name_used_once_findings(t, &mut out);
        rows_change_one_figure_findings(t, &mut out);
        require_rematch_findings(t, &mut out);
        bind_only_to_retract_findings(program, t, &mut out);
    }

    for (index, inv) in program.invariants.iter().enumerate() {
        let implications = implications_of(&inv.body, definitions);
        if do_gate {
            gate_vs_invariant_findings(
                inv,
                &implications,
                &append_only,
                &pointers,
                definitions,
                &mut out,
            );
        }
        // Generated discipline invariants are not in the source, so they
        // get no hints of these kinds.
        if inv.origin == InvariantOrigin::Authored {
            change_rechecks_history_findings(inv, &implications, &append_only, &mut out);
            case_width_findings(program, inv, &prepared.admission().plans()[index], &mut out);
            unsupplied_antecedent_findings(inv, &implications, &declared, definitions, &mut out);
            governing_selection_findings(
                inv,
                index,
                &implications,
                &witnesses,
                &declared_totality,
                definitions,
                &mut out,
            );
        }
    }
    wildcarded_call_findings(program, &definitions, &mut out);
    large_grid_findings(program, &mut out);
    overlapping_or_findings(program, &mut out);
    crate::split_names::findings(program, definitions, &mut out);
    out
}

/// Each `periods` grid in `t` whose gate still allows more than
/// [`LARGE_GRID_PERIODS`] periods, in statement order. The gate is
/// matched by name here; validation has already held every grid to one.
/// Every grid an owner builds, with the most periods its bound and step
/// allow: a `require` before the grid in a body, a conjunct before it in
/// a rule.
fn large_grid_findings(program: &Program, out: &mut Vec<Lint>) {
    use crate::check::grid;
    for (owner, _, nodes) in rules(program) {
        let frame = grid::frame(&nodes);
        for node in &nodes {
            if let fold::Node::Value(expr) = node
                && let Some(size) = grid::grid_size(expr, &frame)
                && size.periods > LARGE_GRID_PERIODS
            {
                out.push(Lint::LargeGrid {
                    owner: owner.clone(),
                    bound: size.bound.to_string(),
                    step: size.step.to_string(),
                    periods: size.periods,
                });
            }
        }
    }
}

/// Every sum in the programme whose body takes a variable from a
/// definition called with a wildcard argument, once per call and owner,
/// with the parameters the wildcards stand for.
fn wildcarded_call_findings(
    program: &Program,
    definitions: &crate::definitions::DefinitionTable<'_>,
    out: &mut Vec<Lint>,
) {
    let mut conditions = crate::hidden_names::Conditions::new(program, *definitions);
    for (owner, declared, nodes) in rules(program) {
        calls_under_sums_of(&owner, declared, &nodes, definitions, &mut conditions, out);
    }
}

/// Every sum in the programme whose body holds an `or` whose branches
/// can hold together, once per `or` and owner.
fn overlapping_or_findings(program: &Program, out: &mut Vec<Lint>) {
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for (owner, _, nodes) in rules(program) {
        for node in nodes {
            let fold::Node::Value(ValueExpr::Sum { body, .. }) = node else {
                continue;
            };
            let mut ors = Vec::new();
            witness_ors(body, &mut ors);
            for branches in ors {
                if exclusive_literal_branches(branches) {
                    continue;
                }
                let disjunction = crate::format::format_prop_inline(&Prop::Or(branches.to_vec()));
                if seen.insert((owner.clone(), disjunction.clone())) {
                    out.push(Lint::OverlappingOrUnderSum {
                        owner: owner.clone(),
                        disjunction,
                    });
                }
            }
        }
    }
}

/// The rules a sum can sit in, each as "transformation `name`" style
/// owner, the names it declares, and every node under it: every
/// transformation, invariant, derived claim and definition.
fn rules(program: &Program) -> Vec<(String, &[Var], Vec<fold::Node<'_>>)> {
    let mut rules = Vec::new();
    for t in &program.transformations {
        let mut nodes = Vec::new();
        for stmt in &t.body {
            fold::walk_stmt(stmt, &mut |node| nodes.push(node));
        }
        rules.push((
            format!("transformation `{}`", t.name),
            t.parameters.as_slice(),
            nodes,
        ));
    }
    for inv in &program.invariants {
        let mut nodes = Vec::new();
        fold::walk_prop(&inv.body, &mut |node| nodes.push(node));
        rules.push((format!("invariant `{}`", inv.name), &[][..], nodes));
    }
    for d in &program.derived_claims {
        let mut nodes = Vec::new();
        fold::walk_prop(&d.domain, &mut |node| nodes.push(node));
        for value in &d.values {
            fold::walk_value(&value.expr, &mut |node| nodes.push(node));
        }
        rules.push((format!("derived `{}`", d.predicate), &[][..], nodes));
    }
    for def in &program.definitions {
        let mut nodes = Vec::new();
        match &def.body {
            crate::ir::DefinitionBody::Prop(body) => {
                fold::walk_prop(body, &mut |node| nodes.push(node));
            }
            crate::ir::DefinitionBody::Value(body) => {
                fold::walk_value(body, &mut |node| nodes.push(node));
            }
        }
        rules.push((
            format!("definition `{}`", def.name),
            def.parameters.as_slice(),
            nodes,
        ));
    }
    rules
}

/// The disjunctions whose matches become the sum's rows: those reached
/// through `and`, `or`, `xor` and `pre` alone, nested ones included.
/// An `or` under `exists`, `forall`, `not` or an implication only
/// answers yes or no; one inside a definition the sum calls is the
/// definition's, and its distinct projection collapses the repeats.
fn witness_ors<'a>(prop: &'a Prop, out: &mut Vec<&'a [Prop]>) {
    match prop {
        Prop::Or(props) => {
            out.push(props);
            for p in props {
                witness_ors(p, out);
            }
        }
        Prop::And(props) => {
            for p in props {
                witness_ors(p, out);
            }
        }
        Prop::Xor(left, right) => {
            witness_ors(left, out);
            witness_ors(right, out);
        }
        Prop::Pre(inner) => witness_ors(inner, out),
        Prop::Claim { .. }
        | Prop::Defined { .. }
        | Prop::Implies { .. }
        | Prop::Exists { .. }
        | Prop::Forall { .. }
        | Prop::Not(_)
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::Compare { .. }
        | Prop::In(..) => {}
    }
}

/// Whether the branches cannot hold together by construction: each one
/// is, or conjoins, an equality of one and the same variable against a
/// literal, and the literals are pairwise distinct as the evaluator
/// compares them, so `5.0` and `5.00` are one literal here as they are
/// one number at runtime. The shape `x in (a, b)` desugars to, and the
/// one a status-dependent sum writes.
fn exclusive_literal_branches(branches: &[Prop]) -> bool {
    fn literal_equality(prop: &Prop) -> Option<(&Var, &Value)> {
        match prop {
            Prop::Eq(left, right) => match (&**left, &**right) {
                (ValueExpr::Term(Term::Var(v)), ValueExpr::Term(Term::Literal(l)))
                | (ValueExpr::Term(Term::Literal(l)), ValueExpr::Term(Term::Var(v))) => {
                    Some((v, l))
                }
                _ => None,
            },
            Prop::And(props) => props.iter().find_map(literal_equality),
            Prop::Claim { .. }
            | Prop::Defined { .. }
            | Prop::Implies { .. }
            | Prop::Exists { .. }
            | Prop::Or(_)
            | Prop::Pre(_)
            | Prop::Not(_)
            | Prop::Xor(..)
            | Prop::Neq(..)
            | Prop::Compare { .. }
            | Prop::Forall { .. }
            | Prop::In(..) => None,
        }
    }
    let mut tested: Vec<(&Var, &Value)> = Vec::with_capacity(branches.len());
    for branch in branches {
        let Some(found) = literal_equality(branch) else {
            return false;
        };
        tested.push(found);
    }
    let Some((first, _)) = tested.first() else {
        return false;
    };
    tested.iter().all(|(v, _)| v == first)
        && tested.iter().enumerate().all(|(i, (_, l))| {
            tested[..i]
                .iter()
                .all(|(_, other)| EvalValue::from(*other) != EvalValue::from(*l))
        })
}

/// The findings of one rule, given every node in it and the names it
/// declares.
///
/// A wildcarded call is hinted only where it brings a variable into the
/// sum: one of its named arguments is bound by nothing else the sum can
/// see. With every named argument bound elsewhere the call answers yes
/// or no for a row the rest supplies, and collapses nothing.
///
/// "Elsewhere" errs towards silence. It is every claim pattern,
/// wildcard-free call, `in`, `let` and `for` in the rule, wherever it
/// stands, except inside another sum this one is not part of, whose
/// names never reach it.
fn calls_under_sums_of<'a>(
    owner: &str,
    declared: &'a [Var],
    nodes: &[fold::Node<'a>],
    definitions: &crate::definitions::DefinitionTable<'_>,
    conditions: &mut crate::hidden_names::Conditions<'_>,
    out: &mut Vec<Lint>,
) {
    struct Sum<'a> {
        value: &'a ValueExpr,
        body: &'a Prop,
        binds: Vec<&'a Var>,
        holds: Vec<&'a Prop>,
    }
    fn sum_of<'a>(node: fold::Node<'a>) -> Option<(&'a ValueExpr, &'a Prop)> {
        match node {
            fold::Node::Value(ValueExpr::Sum { value, body, .. }) => Some((value, body)),
            fold::Node::Stmt(_)
            | fold::Node::Prop(_)
            | fold::Node::Value(_)
            | fold::Node::Slot(_)
            | fold::Node::Binder(_) => None,
        }
    }
    let sums: Vec<Sum<'a>> = nodes
        .iter()
        .filter_map(|node| sum_of(*node))
        .map(|(value, body)| {
            let mut binds = Vec::new();
            let mut holds = Vec::new();
            fold::walk_prop(body, &mut |node| {
                binding_sites(node, &mut binds);
                holds.extend(sum_of(node).map(|(_, body)| body));
            });
            Sum {
                value,
                body,
                binds,
                holds,
            }
        })
        .collect();
    let mut rule_binds: Vec<&Var> = Vec::new();
    for node in nodes {
        binding_sites(*node, &mut rule_binds);
    }
    let mut seen: BTreeSet<(&str, Vec<String>)> = BTreeSet::new();
    for sum in &sums {
        // Names bound inside a sum stay there, so this one sees only
        // the sums it sits in. The sites are told apart by address,
        // since two sums often reuse a name.
        let hidden: BTreeSet<*const Var> = sums
            .iter()
            .filter(|other| {
                !std::ptr::eq(other.body, sum.body)
                    && !other.holds.iter().any(|held| std::ptr::eq(*held, sum.body))
            })
            .flat_map(|other| other.binds.iter().map(|v| std::ptr::from_ref(*v)))
            .collect();
        let bound: Vec<&Var> = declared
            .iter()
            .chain(
                rule_binds
                    .iter()
                    .copied()
                    .filter(|v| !hidden.contains(&std::ptr::from_ref(*v))),
            )
            .collect();
        let mut amounts = BTreeSet::new();
        crate::hidden_names::amounts(sum.value, &mut amounts);
        let mut calls = Vec::new();
        witness_calls(sum.body, &mut calls);
        for (name, args) in calls {
            let Some(def) = definitions.get(name) else {
                continue;
            };
            let parameters: Vec<String> = def
                .parameters
                .iter()
                .zip(args)
                .filter(|(_, arg)| matches!(arg, Term::Wildcard))
                .map(|(param, _)| param.to_string())
                .collect();
            // What the call itself binds is not bound elsewhere.
            let brings = |v: &Var| {
                !bound.iter().any(|other| {
                    *other == v
                        && !args
                            .iter()
                            .any(|arg| matches!(arg, Term::Var(own) if std::ptr::eq(own, *other)))
                })
            };
            if parameters.is_empty() {
                let brings_the_amount = args
                    .iter()
                    .any(|arg| matches!(arg, Term::Var(v) if amounts.contains(v) && brings(v)));
                if brings_the_amount
                    && let Some(open) = conditions.hides(name)
                    && seen.insert((name.as_str(), parameters))
                {
                    out.push(Lint::HiddenNameUnderSum {
                        owner: owner.to_string(),
                        definition: name.to_string(),
                        pattern: open.pattern,
                        fields: open.fields,
                    });
                }
                continue;
            }
            let brings_a_variable = args
                .iter()
                .any(|arg| matches!(arg, Term::Var(v) if brings(v)));
            if !brings_a_variable {
                continue;
            }
            if seen.insert((name.as_str(), parameters.clone())) {
                out.push(Lint::WildcardedCallUnderSum {
                    owner: owner.to_string(),
                    definition: name.to_string(),
                    parameters,
                });
            }
        }
    }
}

/// The variables `node` binds for what stands beside it. A call with a
/// wildcard is left out: it is the thing being judged.
fn binding_sites<'a>(node: fold::Node<'a>, out: &mut Vec<&'a Var>) {
    let args: &[Term] = match node {
        fold::Node::Prop(Prop::Claim { args, .. }) => args,
        fold::Node::Prop(Prop::Defined { args, .. })
            if !args.iter().any(|arg| matches!(arg, Term::Wildcard)) =>
        {
            args
        }
        fold::Node::Prop(Prop::In(element, _)) => std::slice::from_ref(element),
        fold::Node::Stmt(Stmt::Let { name, .. } | Stmt::LetNewSubject { name }) => {
            out.push(name);
            return;
        }
        fold::Node::Stmt(Stmt::For { binding, .. }) => {
            out.extend(binding.names());
            return;
        }
        fold::Node::Stmt(Stmt::ForEach { args, .. }) => args,
        fold::Node::Stmt(_)
        | fold::Node::Prop(_)
        | fold::Node::Value(_)
        | fold::Node::Slot(_)
        | fold::Node::Binder(_) => return,
    };
    out.extend(args.iter().filter_map(|arg| match arg {
        Term::Var(v) => Some(v),
        Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt => None,
    }));
}

/// The definition calls whose matches become the sum's rows: those
/// reached through `and`, `or`, `xor` and `pre` alone. A call under
/// `exists`, `forall`, `not` or an implication only answers yes or no.
fn witness_calls<'a>(prop: &'a Prop, out: &mut Vec<(&'a DefinitionName, &'a [Term])>) {
    match prop {
        Prop::Defined { name, args } => out.push((name, args)),
        Prop::And(props) | Prop::Or(props) => {
            for p in props {
                witness_calls(p, out);
            }
        }
        Prop::Xor(left, right) => {
            witness_calls(left, out);
            witness_calls(right, out);
        }
        Prop::Pre(inner) => witness_calls(inner, out),
        Prop::Claim { .. }
        | Prop::Implies { .. }
        | Prop::Exists { .. }
        | Prop::Forall { .. }
        | Prop::Not(_)
        | Prop::Eq(..)
        | Prop::Neq(..)
        | Prop::Compare { .. }
        | Prop::In(..) => {}
    }
}

/// Declared names the generated client would refuse: predicate and
/// intent fields, transformation parameters.
fn client_name_findings(program: &Program, out: &mut Vec<Lint>) {
    let mut push = |owner: String, name: &str| {
        if client_refuses_name(name) {
            out.push(Lint::ClientName {
                owner,
                name: name.to_string(),
            });
        }
    };
    for decl in &program.predicates {
        for arg in &decl.args {
            push(
                format!("a field of predicate `{}`", decl.name),
                arg.name.as_str(),
            );
        }
    }
    for decl in &program.intents {
        for arg in &decl.args {
            push(
                format!("a field of intent `{}`", decl.name),
                arg.name.as_str(),
            );
        }
    }
    for t in &program.transformations {
        for param in &t.parameters {
            push(
                format!("a parameter of transformation `{}`", t.name),
                param.as_str(),
            );
        }
        for declared in t.declared_kinds.iter().flatten() {
            if let DeclaredKind::Rows(fields) = declared {
                for field in fields {
                    push(
                        format!("a field of the rows of transformation `{}`", t.name),
                        &field.name,
                    );
                }
            }
        }
    }
}

/// The third gate-vs-invariant shape: an append-only record and a
/// retractable claim joined in the antecedent, the consequent comparing
/// a value the retractable pattern introduces. A variable the append-only
/// patterns also bind is a join key, not a figure: changing the claim
/// cannot move the rule's truth through it. Once per retractable
/// predicate, at the first pattern that supplies such a value.
fn change_rechecks_history_findings(
    inv: &Invariant,
    implications: &[CollectedImplication<'_>],
    append_only: &BTreeSet<PredicateName>,
    out: &mut Vec<Lint>,
) {
    for implication in implications {
        if !implication.calls.is_empty() {
            continue;
        }
        let patterns = direct_positive_patterns(implication.antecedent);
        let Some(first_append_only) = patterns
            .iter()
            .map(|(p, _)| *p)
            .find(|p| append_only.contains(*p))
        else {
            continue;
        };
        let join_keys: BTreeSet<&crate::ir::Var> = patterns
            .iter()
            .filter(|(p, _)| append_only.contains(*p))
            .flat_map(|(_, args)| pattern_vars(args))
            .collect();
        let compared = compared_vars(implication.consequent);
        let mut reported: BTreeSet<&PredicateName> = BTreeSet::new();
        for (predicate, args) in &patterns {
            if append_only.contains(*predicate) || reported.contains(predicate) {
                continue;
            }
            let introduces_a_compared_figure =
                pattern_vars(args).any(|v| !join_keys.contains(v) && compared.contains(v));
            if introduces_a_compared_figure {
                reported.insert(predicate);
                out.push(Lint::ChangeRechecksHistory {
                    invariant: inv.name.to_string(),
                    append_only: first_append_only.to_string(),
                    retractable: predicate.to_string(),
                });
            }
        }
    }
}

/// The variables a claim pattern names.
fn pattern_vars(args: &[Term]) -> impl Iterator<Item = &crate::ir::Var> {
    args.iter().filter_map(|t| match t {
        Term::Var(v) => Some(v),
        Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt => None,
    })
}

/// The variables a proposition compares: those named inside the operands
/// of its comparisons and equalities, anywhere in it.
fn compared_vars(prop: &Prop) -> BTreeSet<&crate::ir::Var> {
    let mut out = BTreeSet::new();
    crate::fold::walk_prop(prop, &mut |node| {
        let operands: &[&ValueExpr] = match node {
            crate::fold::Node::Prop(Prop::Compare { left, right, .. })
            | crate::fold::Node::Prop(Prop::Eq(left, right))
            | crate::fold::Node::Prop(Prop::Neq(left, right)) => &[left, right],
            crate::fold::Node::Stmt(_)
            | crate::fold::Node::Prop(_)
            | crate::fold::Node::Value(_)
            | crate::fold::Node::Slot(_)
            | crate::fold::Node::Binder(_) => return,
        };
        for operand in operands {
            crate::fold::walk_value(operand, &mut |n| {
                if let crate::fold::Node::Value(ValueExpr::Term(Term::Var(v))) = n {
                    out.insert(v);
                }
            });
        }
    });
    out
}

/// The claim patterns an antecedent asserts positively, written in it
/// directly: through `and`, and under `not` only at the flipped
/// polarity, which is never positive here. Calls are not followed, since
/// the variables a body binds are its own.
fn direct_positive_patterns(prop: &Prop) -> Vec<(&PredicateName, &[Term])> {
    fn go<'a>(prop: &'a Prop, positive: bool, out: &mut Vec<(&'a PredicateName, &'a [Term])>) {
        match prop {
            Prop::Claim { predicate, args } => {
                if positive {
                    out.push((predicate, args));
                }
            }
            Prop::Not(inner) => go(inner, !positive, out),
            Prop::And(props) => {
                for p in props {
                    go(p, positive, out);
                }
            }
            Prop::Defined { .. }
            | Prop::Implies { .. }
            | Prop::Exists { .. }
            | Prop::Or(_)
            | Prop::Pre(_)
            | Prop::Xor(..)
            | Prop::Eq(..)
            | Prop::Neq(..)
            | Prop::Compare { .. }
            | Prop::Forall { .. }
            | Prop::In(..) => {}
        }
    }
    let mut out = Vec::new();
    go(prop, true, &mut out);
    out
}

/// The re-match hints for one transformation: once per variable, at the
/// first later statement that names it while it is still unbound.
fn bind_only_to_retract_findings(
    program: &Program,
    t: &crate::ir::Transformation,
    out: &mut Vec<Lint>,
) {
    use crate::ir::Stmt;
    let mut bound: BTreeSet<&crate::ir::Var> = t.parameters.iter().collect();
    for (b, stmt) in t.body.iter().enumerate() {
        if let Stmt::BindOne {
            prop: Prop::Claim { predicate, args },
            ..
        } = stmt
        {
            let introduced: BTreeSet<&crate::ir::Var> =
                pattern_vars(args).filter(|v| !bound.contains(v)).collect();
            let retract = t.body.iter().enumerate().skip(b + 1).find(|(_, s)| {
                matches!(s, Stmt::Retract { predicate: p, args: a } if p == predicate && a == args)
            });
            // A `bind` refuses when several claims match; a pattern
            // retract removes them all. The hint is safe only where the
            // fields kept pin one claim: an enforced uniqueness key, every
            // field of it grounded before the bind or a literal.
            let kept = |i: usize| match &args[i] {
                Term::Var(v) => !introduced.contains(v),
                Term::Literal(_) => true,
                Term::Wildcard | Term::Actor | Term::DecidedAt => false,
            };
            let keyed = crate::disciplines::uniqueness_keys_for(program, predicate)
                .iter()
                .any(|key| key.iter().all(|&i| kept(i)));
            if let Some((r, _)) = retract
                && !introduced.is_empty()
                && keyed
                && !t.body.iter().enumerate().any(|(i, s)| {
                    i != b && i != r && mentions(s).iter().any(|v| introduced.contains(v))
                })
            {
                out.push(Lint::BindOnlyToRetract {
                    transformation: t.name.to_string(),
                    predicate: predicate.to_string(),
                    bind: b,
                    retract: r,
                    pattern: pattern_without(program, predicate, args, &introduced),
                });
            }
        }
        match stmt {
            Stmt::BindOne { prop, .. } => bound.extend(matched_by(prop)),
            Stmt::Let { name, .. } | Stmt::LetNewSubject { name } => {
                bound.insert(name);
            }
            Stmt::Require { .. }
            | Stmt::Assert(_)
            | Stmt::Retract { .. }
            | Stmt::For { .. }
            | Stmt::ForEach { .. }
            | Stmt::If { .. }
            | Stmt::Emit(_) => {}
        }
    }
}

/// The claim pattern with `dropped` elided: the named form over the
/// declaration's field names where every kept term is a variable, the
/// positional form with wildcards otherwise.
fn pattern_without(
    program: &Program,
    predicate: &PredicateName,
    args: &[Term],
    dropped: &BTreeSet<&crate::ir::Var>,
) -> String {
    let decl = program.predicates.iter().find(|d| d.name == *predicate);
    let kept: Vec<(usize, &crate::ir::Var)> = args
        .iter()
        .enumerate()
        .filter_map(|(i, term)| match term {
            Term::Var(v) if !dropped.contains(v) => Some((i, v)),
            Term::Var(_) | Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt => {
                None
            }
        })
        .collect();
    let all_vars = kept.len() + dropped.len() == args.len();
    if let Some(decl) = decl
        && all_vars
    {
        let fields: Vec<String> = kept
            .iter()
            .map(|(i, v)| format!("{}: {v}", decl.args[*i].name))
            .collect();
        return format!("{predicate}({}, ..)", fields.join(", "));
    }
    crate::format::format_prop_inline(&Prop::Claim {
        predicate: predicate.clone(),
        args: args
            .iter()
            .map(|term| match term {
                Term::Var(v) if dropped.contains(v) => Term::Wildcard,
                other @ (Term::Var(_)
                | Term::Wildcard
                | Term::Literal(_)
                | Term::Actor
                | Term::DecidedAt) => other.clone(),
            })
            .collect(),
    })
}

/// Every variable a statement names, every nested body included.
fn mentions(stmt: &crate::ir::Stmt) -> BTreeSet<&crate::ir::Var> {
    let mut out = BTreeSet::new();
    crate::fold::walk_stmt(stmt, &mut |node| {
        if let crate::fold::Node::Stmt(inner) = node {
            out.extend(named_here(inner));
        }
    });
    out
}

/// Each name one pattern of `t` has to itself, at that pattern.
fn name_used_once_findings(t: &crate::ir::Transformation, out: &mut Vec<Lint>) {
    use crate::fold::Node;
    // Every place the transformation writes a name, and the last pattern
    // that does, by top-level statement.
    let mut uses: std::collections::BTreeMap<&Var, (usize, Option<usize>)> = t
        .parameters
        .iter()
        .map(|parameter| (parameter, (1, None)))
        .collect();
    for (index, stmt) in t.body.iter().enumerate() {
        let mut exempt: BTreeSet<*const Term> = BTreeSet::new();
        crate::fold::walk_stmt(stmt, &mut |node| {
            let mut seen = |name, pattern: Option<usize>| {
                let (count, at) = uses.entry(name).or_default();
                *count += 1;
                *at = pattern.or(*at);
            };
            match node {
                Node::Slot(term @ Term::Var(name)) => {
                    let exempt = exempt.contains(&std::ptr::from_ref(term));
                    seen(name, (!exempt).then_some(index));
                }
                Node::Value(ValueExpr::Term(Term::Var(name))) | Node::Binder(name) => {
                    seen(name, None);
                }
                Node::Stmt(Stmt::Let { name, .. } | Stmt::LetNewSubject { name }) => {
                    seen(name, None);
                }
                Node::Stmt(Stmt::For { binding, .. }) => {
                    for name in binding.names() {
                        seen(name, None);
                    }
                }
                Node::Value(aggregate @ (ValueExpr::Sum { .. } | ValueExpr::Extremum { .. })) => {
                    crate::fold::walk_value(aggregate, &mut |inner| {
                        if let Node::Prop(Prop::Defined { args, .. }) = inner {
                            exempt.extend(args.iter().map(std::ptr::from_ref));
                        }
                        // `sum(1 | x in list)` is how a list is counted.
                        if let Node::Prop(Prop::In(element, _)) = inner {
                            exempt.insert(std::ptr::from_ref(element));
                        }
                    });
                }
                Node::Slot(_) | Node::Value(_) | Node::Prop(_) | Node::Stmt(_) => {}
            }
        });
    }
    let mut found: Vec<(usize, &Var)> = uses
        .into_iter()
        .filter_map(|(name, (count, at))| at.filter(|_| count == 1).map(|at| (at, name)))
        .collect();
    found.sort_unstable();
    out.extend(
        found
            .into_iter()
            .map(|(statement, variable)| Lint::NameUsedOnce {
                transformation: t.name.to_string(),
                variable: variable.to_string(),
                statement,
            }),
    );
}

/// Each loop of `t` over a list in which two rows can replace one claim's
/// figure, each from what the claim held before the act.
fn rows_change_one_figure_findings(t: &crate::ir::Transformation, out: &mut Vec<Lint>) {
    for (index, stmt) in t.body.iter().enumerate() {
        let Stmt::For { binding, body, .. } = stmt else {
            continue;
        };
        let mut figures = RowFigures {
            row: binding.names().collect(),
            ..RowFigures::default()
        };
        figures.read_block(body, &[]);
        if let Some(found) = figures.replaced() {
            let named = |names: &BTreeSet<&Var>| names.iter().map(ToString::to_string).collect();
            out.push(Lint::RowsChangeOneFigure {
                transformation: t.name.to_string(),
                predicate: found.predicate.to_string(),
                variable: found.figure.to_string(),
                keys: named(&found.keys),
                alike: named(&found.alike),
                statement: index,
            });
        }
    }
}

/// A claim two alike rows replace once.
struct Replaced<'a> {
    predicate: &'a PredicateName,
    figure: &'a Var,
    /// The row's names that find the claim.
    keys: BTreeSet<&'a Var>,
    /// Those and the row's names the figure rests on.
    alike: BTreeSet<&'a Var>,
}

/// What a loop's body does with stored figures, in source order.
#[derive(Default)]
struct RowFigures<'a> {
    /// The names the loop binds at each row.
    row: BTreeSet<&'a Var>,
    /// Every name the body binds.
    names: BTreeSet<&'a Var>,
    /// Each claim the body looks up, with the names that hold what it found.
    bound: Vec<(Pattern<'a>, BTreeSet<&'a Var>)>,
    /// Each `let`, with every name its value rests on through earlier ones.
    rests_on: std::collections::BTreeMap<&'a Var, BTreeSet<&'a Var>>,
    retracted: BTreeSet<&'a PredicateName>,
    /// Each claim admitted, with the intents every row that reaches it emits.
    admitted: Vec<(Pattern<'a>, Vec<&'a Intent>)>,
}

#[derive(Clone, Copy)]
struct Pattern<'a> {
    predicate: &'a PredicateName,
    args: &'a [Term],
}

impl<'a> RowFigures<'a> {
    /// One block of the body, and the blocks of its `if`s. `around` holds
    /// the intents the enclosing blocks emit. A loop inside the loop is
    /// left alone: it can run no times.
    fn read_block(&mut self, block: &'a [Stmt], around: &[&'a Intent]) {
        let mut emitted = around.to_vec();
        for stmt in block {
            if let Stmt::Emit(intent) = stmt {
                emitted.push(intent);
            }
        }
        for stmt in block {
            if let Stmt::If {
                then, otherwise, ..
            } = stmt
            {
                self.read_block(then, &emitted);
                self.read_block(otherwise, &emitted);
            } else {
                self.read(stmt, &emitted);
            }
        }
    }

    fn read(&mut self, stmt: &'a Stmt, emitted: &[&'a Intent]) {
        match stmt {
            Stmt::BindOne {
                prop: Prop::Claim { predicate, args },
                ..
            } => {
                let new: BTreeSet<&Var> = args
                    .iter()
                    .filter_map(|arg| match arg {
                        Term::Var(v) if !self.row.contains(v) && !self.names.contains(v) => Some(v),
                        Term::Var(_)
                        | Term::Wildcard
                        | Term::Literal(_)
                        | Term::Actor
                        | Term::DecidedAt => None,
                    })
                    .collect();
                self.names.extend(&new);
                self.bound.push((Pattern { predicate, args }, new));
            }
            Stmt::Let { name, value } => {
                let mut on = BTreeSet::new();
                crate::fold::walk_value(value, &mut |node| {
                    if let crate::fold::Node::Value(ValueExpr::Term(Term::Var(v)))
                    | crate::fold::Node::Slot(Term::Var(v)) = node
                    {
                        on.insert(v);
                        on.extend(self.rests_on.get(v).into_iter().flatten());
                    } else if let crate::fold::Node::Value(ValueExpr::ValueOf {
                        predicate,
                        args,
                        ..
                    }) = node
                    {
                        // A lookup finds a claim as a `bind` does, its
                        // figure held under the `let`'s name.
                        self.bound
                            .push((Pattern { predicate, args }, BTreeSet::from([name])));
                    }
                });
                self.names.insert(name);
                self.rests_on.insert(name, on);
            }
            Stmt::LetNewSubject { name } => {
                self.names.insert(name);
            }
            Stmt::Retract { predicate, .. } => {
                self.retracted.insert(predicate);
            }
            Stmt::Assert(claim) => self.admitted.push((
                Pattern {
                    predicate: &claim.predicate,
                    args: &claim.args,
                },
                emitted.to_vec(),
            )),
            Stmt::Require { .. }
            | Stmt::BindOne { .. }
            | Stmt::Emit(_)
            | Stmt::ForEach { .. }
            | Stmt::For { .. }
            | Stmt::If { .. } => {}
        }
    }

    /// The first claim the body finds by the row's own names and replaces,
    /// those names unchanged, with a figure resting both on what it held
    /// and on another of the row's names, where nothing refuses two rows
    /// alike in all it rests on.
    fn replaced(&self) -> Option<Replaced<'a>> {
        self.admitted.iter().find_map(|(admitted, emitted)| {
            if !self.retracted.contains(admitted.predicate) {
                return None;
            }
            self.bound.iter().find_map(|(found, held)| {
                if found.predicate != admitted.predicate {
                    return None;
                }
                let mut keys = BTreeSet::new();
                for (was, is) in found.args.iter().zip(admitted.args) {
                    match was {
                        Term::Var(v) if held.contains(v) => {}
                        Term::Wildcard => {}
                        // The claim is found by this argument: another claim
                        // is admitted where it changes.
                        _ if was != is => return None,
                        Term::Var(v) if self.row.contains(v) => {
                            keys.insert(v);
                        }
                        Term::Var(_) | Term::Literal(_) | Term::Actor | Term::DecidedAt => {}
                    }
                }
                admitted.args.iter().find_map(|arg| {
                    let Term::Var(figure) = arg else {
                        return None;
                    };
                    let on = self.rests_on.get(figure)?;
                    let uses: BTreeSet<&'a Var> = on.intersection(&self.row).copied().collect();
                    let from_claim = held.contains(figure) || on.iter().any(|v| held.contains(v));
                    if !from_claim || uses.is_subset(&keys) {
                        return None;
                    }
                    let alike: BTreeSet<&'a Var> = keys.union(&uses).copied().collect();
                    let refused = emitted
                        .iter()
                        .any(|intent| intent.args.iter().all(|arg| self.same(arg, &alike, held)));
                    (!refused).then(|| Replaced {
                        predicate: admitted.predicate,
                        figure,
                        keys: keys.clone(),
                        alike,
                    })
                })
            })
        })
    }

    /// Whether `term` has one value for two rows alike in `alike`, which
    /// find one claim holding `held`. A name the body binds any other way,
    /// a fresh subject among them, may differ.
    fn same(&self, term: &Term, alike: &BTreeSet<&Var>, held: &BTreeSet<&Var>) -> bool {
        let one_value = |v: &Var| {
            if self.row.contains(v) {
                alike.contains(v)
            } else {
                !self.names.contains(v) || held.contains(v) || self.rests_on.contains_key(v)
            }
        };
        match term {
            Term::Var(v) => {
                one_value(v)
                    && self
                        .rests_on
                        .get(v)
                        .is_none_or(|on| on.iter().all(|v| one_value(v)))
            }
            Term::Literal(_) | Term::Actor | Term::DecidedAt => true,
            Term::Wildcard => false,
        }
    }
}

fn require_rematch_findings(t: &crate::ir::Transformation, out: &mut Vec<Lint>) {
    let mut rematch = Rematch {
        transformation: t,
        matched: std::collections::BTreeMap::new(),
        reported: BTreeSet::new(),
        visited: 0,
        out,
    };
    let mut bound: BTreeSet<&crate::ir::Var> = t.parameters.iter().collect();
    for (index, stmt) in t.body.iter().enumerate() {
        rematch.visit(stmt, index, &mut bound);
    }
}

struct Rematch<'a, 'o> {
    transformation: &'a crate::ir::Transformation,
    /// Each variable a `require` matched, by the first such statement:
    /// its place in visiting order, and the top-level statement holding it.
    matched: std::collections::BTreeMap<&'a crate::ir::Var, (usize, usize)>,
    reported: BTreeSet<&'a crate::ir::Var>,
    visited: usize,
    out: &'o mut Vec<Lint>,
}

impl<'a> Rematch<'a, '_> {
    /// `index` is the top-level statement, which a nested `for` body keeps.
    fn visit(
        &mut self,
        stmt: &'a crate::ir::Stmt,
        index: usize,
        bound: &mut BTreeSet<&'a crate::ir::Var>,
    ) {
        use crate::ir::Stmt;
        let here = self.visited;
        self.visited += 1;
        for var in named_here(stmt) {
            if bound.contains(var) || !self.reported.insert(var) {
                continue;
            }
            match self.matched.get(var) {
                Some(&(seen, first)) if seen != here => self.out.push(Lint::RequireRematch {
                    transformation: self.transformation.name.to_string(),
                    variable: var.to_string(),
                    first,
                    again: index,
                }),
                _ => {
                    self.reported.remove(var);
                }
            }
        }
        match stmt {
            Stmt::Require { prop, .. } => {
                for var in matched_by(prop) {
                    if !bound.contains(var) {
                        self.matched.entry(var).or_insert((here, index));
                    }
                }
            }
            Stmt::BindOne { prop, .. } => bound.extend(matched_by(prop)),
            Stmt::Let { name, .. } | Stmt::LetNewSubject { name } => {
                bound.insert(name);
            }
            Stmt::For { binding, body, .. } => {
                let mut inner = bound.clone();
                inner.extend(binding.names());
                for s in body {
                    self.visit(s, index, &mut inner);
                }
            }
            Stmt::ForEach { args, body, .. } => {
                let mut inner = bound.clone();
                inner.extend(args.iter().filter_map(|arg| match arg {
                    Term::Var(v) => Some(v),
                    Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt => None,
                }));
                for s in body {
                    self.visit(s, index, &mut inner);
                }
            }
            Stmt::If {
                then, otherwise, ..
            } => {
                for branch in [then, otherwise] {
                    let mut inner = bound.clone();
                    for s in branch {
                        self.visit(s, index, &mut inner);
                    }
                }
            }
            Stmt::Assert(_) | Stmt::Retract { .. } | Stmt::Emit(_) => {}
        }
    }
}

/// The variables a statement names outside any quantifier binding them
/// (a `forall` binds its own in its source too) and outside any `sum`,
/// `max` or `min` body, whose variables are its own; for a `for`, only its
/// collection or pattern, and for an `if`, only its condition, since their
/// bodies are visited apart.
fn named_here<'a>(stmt: &'a crate::ir::Stmt) -> Vec<&'a crate::ir::Var> {
    use crate::fold::Node;
    let term = |node: Node<'a>| match node {
        Node::Slot(t) | Node::Value(ValueExpr::Term(t)) => Some(t),
        Node::Stmt(_) | Node::Prop(_) | Node::Value(_) | Node::Binder(_) => None,
    };
    let mut local: BTreeSet<*const Term> = BTreeSet::new();
    crate::fold::walk_stmt(stmt, &mut |node| match node {
        Node::Value(aggregate @ (ValueExpr::Sum { .. } | ValueExpr::Extremum { .. })) => {
            crate::fold::walk_value(aggregate, &mut |inner| {
                local.extend(term(inner).map(std::ptr::from_ref));
            });
        }
        Node::Prop(Prop::Forall {
            binding, source, ..
        }) => crate::fold::walk_prop(source, &mut |inner| {
            if let Some(t @ Term::Var(v)) = term(inner)
                && v == binding
            {
                local.insert(std::ptr::from_ref(t));
            }
        }),
        Node::Stmt(_) | Node::Prop(_) | Node::Value(_) | Node::Slot(_) | Node::Binder(_) => {}
    });
    let mut out = Vec::new();
    let mut take = |node: Node<'a>, scope: &[&'a crate::ir::Var]| {
        if let Some(t @ Term::Var(v)) = term(node)
            && !scope.contains(&v)
            && !local.contains(&std::ptr::from_ref(t))
        {
            out.push(v);
        }
    };
    match stmt {
        crate::ir::Stmt::For { collection, .. } => {
            crate::fold::walk_value_scoped(collection, &mut take);
        }
        crate::ir::Stmt::ForEach { args, .. } => {
            for arg in args {
                take(Node::Slot(arg), &[]);
            }
        }
        crate::ir::Stmt::If { when, .. } => {
            crate::fold::walk_prop_scoped(when, &mut take);
        }
        other @ crate::ir::Stmt::Require { .. }
        | other @ crate::ir::Stmt::BindOne { .. }
        | other @ crate::ir::Stmt::Let { .. }
        | other @ crate::ir::Stmt::LetNewSubject { .. }
        | other @ crate::ir::Stmt::Assert(_)
        | other @ crate::ir::Stmt::Retract { .. }
        | other @ crate::ir::Stmt::Emit(_) => crate::fold::walk_stmt_scoped(other, &mut take),
    }
    out
}

/// The variables a proposition certainly binds: those of claim and call
/// patterns it matches positively, through `and`, `pre` and `exists`, and
/// those every branch of an `or` binds. Conservative: a hint built on it
/// may miss a re-match, never invent one.
fn matched_by(prop: &Prop) -> BTreeSet<&crate::ir::Var> {
    match prop {
        Prop::Claim { args, .. } | Prop::Defined { args, .. } => args
            .iter()
            .filter_map(|t| match t {
                Term::Var(v) => Some(v),
                Term::Wildcard | Term::Literal(_) | Term::Actor | Term::DecidedAt => None,
            })
            .collect(),
        Prop::And(props) => props.iter().flat_map(matched_by).collect(),
        Prop::Or(props) => {
            let mut branches = props.iter().map(matched_by);
            let first = branches.next().unwrap_or_default();
            branches.fold(first, |acc, b| acc.intersection(&b).copied().collect())
        }
        Prop::Pre(p) => matched_by(p),
        Prop::Exists { binding, body } => {
            let mut vars = matched_by(body);
            vars.remove(binding);
            vars
        }
        Prop::Not(_)
        | Prop::Implies { .. }
        | Prop::Forall { .. }
        | Prop::Xor(_, _)
        | Prop::Eq(_, _)
        | Prop::Neq(_, _)
        | Prop::Compare { .. }
        | Prop::In(_, _) => BTreeSet::new(),
    }
}

/// The case-width hint for one authored invariant. Eligibility is the
/// impact plan's: one bounded claim pattern. Identity is the
/// disciplines': a uniqueness key fully constrained (by a case variable
/// or a literal) means the case is already one claim.
fn case_width_findings(program: &Program, inv: &Invariant, plan: &ImpactPlan, out: &mut Vec<Lint>) {
    if crate::fold::any_prop_node(&inv.body, &|p| matches!(p, Prop::Defined { .. })) {
        return;
    }
    let Some(occ) = plan.single_bounded_occurrence() else {
        return;
    };
    let Some(decl) = program.predicates.iter().find(|d| d.name == *occ.predicate) else {
        return;
    };
    let field = |pos: &usize| {
        decl.args
            .get(*pos)
            .map(|a| a.name.clone())
            .unwrap_or_default()
    };
    let unconstrained: Vec<usize> = (0..decl.args.len())
        .filter(|pos| !occ.constrained.contains(pos))
        .collect();
    if unconstrained.is_empty() {
        return;
    }
    let keys = crate::disciplines::uniqueness_keys_for(program, occ.predicate);
    let key: Vec<usize> = if keys.is_empty() {
        Vec::new()
    } else {
        let missing = |k: &Vec<usize>| -> Vec<usize> {
            k.iter()
                .copied()
                .filter(|pos| !occ.constrained.contains(pos))
                .collect()
        };
        let closest = keys
            .iter()
            .map(missing)
            .min_by_key(Vec::len)
            .unwrap_or_default();
        if closest.is_empty() {
            return;
        }
        closest
    };
    out.push(Lint::CaseWiderThanClaim {
        invariant: inv.name.to_string(),
        predicate: decl.name.to_string(),
        case: occ.constrained.iter().map(field).collect(),
        key: key.iter().map(field).collect(),
        unnamed: unconstrained.iter().map(field).collect(),
    });
}

/// `a`, `` `a` and `b` ``, `` `a`, `b` and `c` ``.
fn backticked(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// Whether `body` reaches `target`, following definition calls through the
/// definitions they in turn call.
fn calls_definition(
    body: &Prop,
    target: &DefinitionName,
    definitions: DefinitionTable<'_>,
) -> bool {
    let mut reached = BTreeSet::new();
    crate::definitions::defined_calls_in_prop(body, &mut reached);
    let mut frontier: Vec<DefinitionName> = reached.iter().cloned().collect();
    while let Some(name) = frontier.pop() {
        if &name == target {
            return true;
        }
        if let Some(def) = definitions.get(&name) {
            let mut inner = BTreeSet::new();
            crate::definitions::defined_calls_in_body(&def.body, &mut inner);
            for call in inner {
                if reached.insert(call.clone()) {
                    frontier.push(call);
                }
            }
        }
    }
    false
}

/// An antecedent that selects the version of a predicate in force at a
/// date, where no other invariant declares or guarantees that
/// predicate's totality. Names only the unbacked predicates.
fn governing_selection_findings(
    inv: &Invariant,
    index: usize,
    implications: &[CollectedImplication<'_>],
    witnesses: &[BTreeSet<PredicateName>],
    declared_totality: &[Option<PredicateName>],
    definitions: DefinitionTable<'_>,
    out: &mut Vec<Lint>,
) {
    let mut selected = BTreeSet::new();
    for implication in implications {
        selected.extend(crate::analysis::governing_selections(
            implication.antecedent,
            definitions,
        ));
    }
    if selected.is_empty() {
        return;
    }
    // A declared backstop or a recognised backstop shape in another
    // invariant both count.
    let unbacked: Vec<String> = selected
        .iter()
        .filter(|p| {
            let declared = declared_totality
                .iter()
                .enumerate()
                .any(|(j, d)| j != index && d.as_ref() == Some(*p));
            let shaped = witnesses
                .iter()
                .enumerate()
                .any(|(j, w)| j != index && w.contains(*p));
            !declared && !shaped
        })
        .map(ToString::to_string)
        .collect();
    if unbacked.is_empty() {
        return;
    }
    out.push(Lint::GoverningSelectionWithoutTotality {
        invariant: inv.name.to_string(),
        predicates: unbacked,
    });
}

/// The revocation-rewrites-history shape: an antecedent positively
/// referencing an append-only predicate, with a consequent positively
/// requiring a current-pointer predicate.
fn gate_vs_invariant_findings(
    inv: &Invariant,
    implications: &[CollectedImplication<'_>],
    append_only: &BTreeSet<PredicateName>,
    pointers: &BTreeSet<PredicateName>,
    definitions: DefinitionTable<'_>,
    out: &mut Vec<Lint>,
) {
    for implication in implications {
        let antecedent_refs = positive_claims_of(implication.antecedent, definitions);
        let consequent_refs = positive_claims_of(implication.consequent, definitions);
        for a in antecedent_refs.iter().filter(|p| append_only.contains(*p)) {
            for q in consequent_refs.iter().filter(|p| pointers.contains(*p)) {
                out.push(Lint::GateVsInvariant {
                    invariant: inv.name.to_string(),
                    append_only: a.to_string(),
                    pointer: q.to_string(),
                });
            }
        }
    }
}

/// An implication whose antecedent the current programme cannot satisfy
/// on a fresh ledger, because it depends on predicates no transformation
/// admits. One finding per invariant, naming only the predicates that
/// genuinely force the result, deduped across its implications.
fn unsupplied_antecedent_findings(
    inv: &Invariant,
    implications: &[CollectedImplication<'_>],
    declared: &BTreeSet<PredicateName>,
    definitions: DefinitionTable<'_>,
    out: &mut Vec<Lint>,
) {
    let mut missing = BTreeSet::new();
    for implication in implications {
        if let Some(blockers) =
            crate::analysis::undeclared_blockers(implication.antecedent, declared, definitions)
        {
            missing.extend(blockers);
        }
    }
    if missing.is_empty() {
        return;
    }
    out.push(Lint::UnsuppliedAntecedent {
        invariant: inv.name.to_string(),
        missing: missing.iter().map(ToString::to_string).collect(),
    });
}

/// One `Defined` call on the way to a collected implication: the
/// definition's name and the call-site arguments. Coverage replays the
/// chain so literal or pre-bound arguments constrain the antecedent. The
/// lint ignores it, since substitution never changes predicate names.
pub(crate) type DefinedCall<'a> = (&'a crate::ir::DefinitionName, &'a [Term]);

/// One collected implication: antecedent, consequent, and the
/// `Defined` calls (outermost first) it was found under, empty when
/// written directly in the invariant body.
pub(crate) struct CollectedImplication<'a> {
    pub(crate) antecedent: &'a Prop,
    pub(crate) consequent: &'a Prop,
    pub(crate) calls: Vec<DefinedCall<'a>>,
}

/// Every implication `prop` asserts, at top level or behind a defined
/// call, each with the call chain it was found under.
pub(crate) fn implications_of<'a>(
    prop: &'a Prop,
    definitions: DefinitionTable<'a>,
) -> Vec<CollectedImplication<'a>> {
    let mut out = Vec::new();
    collect_implications(
        prop,
        true,
        definitions,
        &mut BTreeSet::new(),
        &mut Vec::new(),
        &mut out,
    );
    out
}

/// The predicates `prop` asserts positively, descending defined calls.
pub(crate) fn positive_claims_of(
    prop: &Prop,
    definitions: DefinitionTable<'_>,
) -> BTreeSet<PredicateName> {
    let mut out = BTreeSet::new();
    positive_claims(prop, true, definitions, &mut BTreeSet::new(), &mut out);
    out
}

/// Every `Implies` the invariant asserts, so only at positive polarity:
/// `not (A implies B)` means `A and not B`, and an implication inside
/// another's antecedent enforces nothing. `Not` flips polarity, as does
/// an `Implies` on its left side; everything else keeps it. `Defined`
/// calls are followed (cycles guarded), and each implication carries its
/// call chain so coverage can evaluate it in context.
fn collect_implications<'a>(
    prop: &'a Prop,
    positive: bool,
    definitions: DefinitionTable<'a>,
    seen: &mut BTreeSet<crate::ir::DefinitionName>,
    calls: &mut Vec<DefinedCall<'a>>,
    out: &mut Vec<CollectedImplication<'a>>,
) {
    match prop {
        Prop::Implies { left, right } => {
            if positive {
                out.push(CollectedImplication {
                    antecedent: left,
                    consequent: right,
                    calls: calls.clone(),
                });
            }
            collect_implications(left, !positive, definitions, seen, calls, out);
            collect_implications(right, positive, definitions, seen, calls, out);
        }
        // The same definition at another polarity must be expanded again,
        // which `DefinitionTable::enter`'s stack guard allows.
        Prop::Defined { name, args } => definitions.enter(name, seen, |def_, seen| {
            if let Some(body) = def_.body.as_prop() {
                calls.push((name, args));
                collect_implications(body, positive, definitions, seen, calls, out);
                calls.pop();
            }
        }),
        Prop::Claim { .. } | Prop::In(_, _) => {}
        Prop::And(props) | Prop::Or(props) => {
            for p in props {
                collect_implications(p, positive, definitions, seen, calls, out);
            }
        }
        Prop::Xor(left, right) => {
            collect_implications(left, positive, definitions, seen, calls, out);
            collect_implications(right, positive, definitions, seen, calls, out);
        }
        Prop::Not(p) => collect_implications(p, !positive, definitions, seen, calls, out),
        Prop::Exists { body: p, .. } | Prop::Pre(p) => {
            collect_implications(p, positive, definitions, seen, calls, out);
        }
        Prop::Forall { source, body, .. } => {
            collect_implications(source, positive, definitions, seen, calls, out);
            collect_implications(body, positive, definitions, seen, calls, out);
        }
        Prop::Eq(_, _) | Prop::Neq(_, _) | Prop::Compare { .. } => {}
    }
}

/// Predicates referenced at positive polarity: required to hold, not
/// required absent. `Not` flips polarity, as does a nested `Implies` on
/// its left side. Negative references are dropped: `implies not
/// Pointer(...)` only gets stronger when the pointer is retracted.
/// `Defined` calls are followed.
fn positive_claims(
    prop: &Prop,
    positive: bool,
    definitions: DefinitionTable<'_>,
    seen: &mut BTreeSet<crate::ir::DefinitionName>,
    out: &mut BTreeSet<PredicateName>,
) {
    match prop {
        Prop::Claim { predicate, .. } => {
            if positive {
                out.insert(predicate.clone());
            }
        }
        Prop::Defined { name, .. } => definitions.enter(name, seen, |def_, seen| {
            if let Some(body) = def_.body.as_prop() {
                positive_claims(body, positive, definitions, seen, out);
            }
        }),
        Prop::Not(inner) => positive_claims(inner, !positive, definitions, seen, out),
        Prop::Implies { left, right } => {
            positive_claims(left, !positive, definitions, seen, out);
            positive_claims(right, positive, definitions, seen, out);
        }
        Prop::And(props) | Prop::Or(props) => {
            for p in props {
                positive_claims(p, positive, definitions, seen, out);
            }
        }
        Prop::Xor(left, right) => {
            // Xor uses each side in both polarities; count both at the
            // current one.
            positive_claims(left, positive, definitions, seen, out);
            positive_claims(right, positive, definitions, seen, out);
        }
        Prop::Exists { body, .. } | Prop::Pre(body) => {
            positive_claims(body, positive, definitions, seen, out);
        }
        Prop::Forall { source, body, .. } => {
            positive_claims(source, positive, definitions, seen, out);
            positive_claims(body, positive, definitions, seen, out);
        }
        Prop::Eq(l, r) | Prop::Neq(l, r) => {
            positive_value_claims(l, positive, definitions, seen, out);
            positive_value_claims(r, positive, definitions, seen, out);
        }
        Prop::Compare { left, right, .. } => {
            positive_value_claims(left, positive, definitions, seen, out);
            positive_value_claims(right, positive, definitions, seen, out);
        }
        Prop::In(_, _) => {}
    }
}

/// Value-sort companion. A `value Pred(...)` lookup without a default
/// requires the claim, so it counts at the enclosing polarity; with a
/// default only the default expression counts. `sum` bodies tolerate
/// zero matches, so they contribute nothing.
fn positive_value_claims(
    expr: &ValueExpr,
    positive: bool,
    definitions: DefinitionTable<'_>,
    seen: &mut BTreeSet<crate::ir::DefinitionName>,
    out: &mut BTreeSet<PredicateName>,
) {
    match expr {
        ValueExpr::Term(_) => {}
        ValueExpr::ValueOf {
            predicate, default, ..
        } => {
            if positive && default.is_none() {
                out.insert(predicate.clone());
            }
            if let Some(d) = default {
                positive_value_claims(d, positive, definitions, seen, out);
            }
        }
        ValueExpr::Arith { left, right, .. } => {
            positive_value_claims(left, positive, definitions, seen, out);
            positive_value_claims(right, positive, definitions, seen, out);
        }
        // A builtin adds nothing itself, but its arguments may.
        ValueExpr::Call { args, .. } => {
            for a in args {
                positive_value_claims(a, positive, definitions, seen, out);
            }
        }
        // A figure's body requires what it would inline.
        ValueExpr::Defined { name, args } => {
            for a in args {
                positive_value_claims(a, positive, definitions, seen, out);
            }
            definitions.enter(name, seen, |def_, seen| {
                if let Some(body) = def_.body.as_value() {
                    positive_value_claims(body, positive, definitions, seen, out);
                }
            });
        }
        // A sum tolerates zero matches, so it requires nothing.
        ValueExpr::Sum { .. } => {}
        // An extremum is the opposite: zero matches is an error, so its
        // body is required, and so is what a match's own figure reads.
        ValueExpr::Extremum { value, body, .. } => {
            positive_claims(body, positive, definitions, seen, out);
            positive_value_claims(value, positive, definitions, seen, out);
        }
        // The condition picks the expected value, so every predicate in
        // it counts, whatever the polarity: retracting a pointer read only
        // here still changes what the rule expects of old records. Either
        // branch may be taken, so both count, as with `or`.
        ValueExpr::Cond {
            when,
            then,
            otherwise,
        } => {
            crate::analysis::prop_refs(when, definitions, &mut BTreeSet::new(), out);
            positive_value_claims(then, positive, definitions, seen, out);
            positive_value_claims(otherwise, positive, definitions, seen, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definitions::DefinitionTable;
    use crate::ir::Term;
    use std::collections::BTreeSet;

    fn claim(pred: &str) -> Prop {
        Prop::Claim {
            predicate: pred.into(),
            args: vec![Term::Wildcard],
        }
    }

    fn implies(l: Prop, r: Prop) -> Prop {
        Prop::Implies {
            left: Box::new(l),
            right: Box::new(r),
        }
    }

    fn implications_in(prop: &Prop) -> usize {
        let out = implications_of(prop, DefinitionTable::new(&[]));
        out.len()
    }

    /// Polarity is part of an implication's meaning: one nested in an
    /// antecedent (or under `not`) is not a rule of its own. Only the
    /// outer, positively-placed implication is collected.
    #[test]
    fn implications_are_collected_at_positive_polarity_only() {
        let nested_in_antecedent = implies(implies(claim("A"), claim("B")), claim("C"));
        assert_eq!(implications_in(&nested_in_antecedent), 1);

        let negated = Prop::Not(Box::new(implies(claim("A"), claim("B"))));
        assert_eq!(implications_in(&negated), 0);

        // In a consequent, polarity is preserved: both count.
        let nested_in_consequent = implies(claim("A"), implies(claim("B"), claim("C")));
        assert_eq!(implications_in(&nested_in_consequent), 2);
    }

    fn positives_in(prop: &Prop) -> BTreeSet<crate::PredicateName> {
        positive_claims_of(prop, DefinitionTable::new(&[]))
    }

    /// `not` flips claim polarity, and flips it back when doubled.
    #[test]
    fn negation_flips_claim_polarity_both_ways() {
        assert!(positives_in(&Prop::Not(Box::new(claim("A")))).is_empty());
        let doubled = Prop::Not(Box::new(Prop::Not(Box::new(claim("A")))));
        assert!(positives_in(&doubled).contains(&"A".into()));
    }

    /// A defaultless `value` lookup demands its claim exist, so the
    /// predicate counts as positively required - but only at positive
    /// polarity, and not once a default absorbs the zero-match case.
    #[test]
    fn value_lookups_count_only_defaultless_and_positive() {
        let lookup = |default: Option<Box<ValueExpr>>| {
            Prop::Eq(
                Box::new(ValueExpr::ValueOf {
                    predicate: "Looked".into(),
                    args: vec![Term::Wildcard],
                    extract: 0,
                    default,
                }),
                Box::new(ValueExpr::Term(Term::Wildcard)),
            )
        };
        assert!(positives_in(&lookup(None)).contains(&"Looked".into()));
        let defaulted = lookup(Some(Box::new(ValueExpr::Term(Term::Wildcard))));
        assert!(positives_in(&defaulted).is_empty());
        assert!(positives_in(&Prop::Not(Box::new(lookup(None)))).is_empty());
    }

    /// The hint text is what `check` prints to stderr: it names the
    /// invariant and, for the unsupplied case, every blocker.
    #[test]
    fn lint_display_names_the_rule_and_its_cause() {
        let gate = Lint::GateVsInvariant {
            invariant: "books_balance".to_string(),
            append_only: "Entry".to_string(),
            pointer: "CurrentTotal".to_string(),
        };
        let rendered = format!("{gate}");
        assert!(rendered.contains("books_balance") && rendered.contains("Entry"));

        let unsupplied = Lint::UnsuppliedAntecedent {
            invariant: "haunting_is_real".to_string(),
            missing: vec!["Ghost".to_string()],
        };
        let rendered = format!("{unsupplied}");
        assert!(rendered.contains("haunting_is_real") && rendered.contains("Ghost"));

        let governing = Lint::GoverningSelectionWithoutTotality {
            invariant: "priced_by_governing_tariff".to_string(),
            predicates: vec!["Tariff".to_string()],
        };
        let rendered = format!("{governing}");
        assert!(
            rendered.contains("priced_by_governing_tariff")
                && rendered.contains("`Tariff`")
                && rendered.contains("totality backstop")
                && rendered.contains("may pass"),
            "the hint names the rule, the predicate, and the mitigation, \
             without overclaiming: {rendered}"
        );
    }
}
