//! Statement parsing.
//!
//! Recognises every statement form a transformation body can hold:
//!
//! ```text
//! statement ::= require_stmt | bind_stmt | let_stmt
//!             | admit_stmt | retract_stmt | emit_stmt
//!             | for_stmt
//! require_stmt  ::= "require" proposition
//! bind_stmt     ::= "bind" claim_pattern    -- restricted; see below
//! let_stmt      ::= "let" Ident "=" let_rhs
//! let_rhs       ::= "new" "Subject" "(" ")" | value_expression
//! admit_stmt    ::= "admit" constructive_pattern
//! retract_stmt  ::= "retract" claim_pattern
//! emit_stmt     ::= "emit" constructive_pattern    -- Intent shares the shape
//! for_stmt      ::= "for" Ident "in" value_expression ":" Indent statement+ Dedent
//! for_rows_stmt ::= "for" "(" pattern_args ")" "in" value_expression ":" Indent statement+ Dedent
//! for_each_stmt ::= "for" claim_pattern ":" Indent statement+ Dedent
//! claim_pattern ::= Ident "(" term_list ")"
//! constructive_pattern ::= Ident "(" (term | "new" "Subject" "(" ")")* ")"
//! ```
//!
//! An inline `new Subject()` in an `admit` or `emit` argument is sugar: the transformation's
//! naming pass ([`super::mint`]) turns each into `let <generated> = new Subject()` before the
//! statement, so the IR, the kernel and the draw record see the two-line form.
//!
//! The claim-shaped verbs share one pattern and differ only in the IR they build:
//!
//! - `bind Foo(args)`    -> `Stmt::BindOne(Prop::Claim { .. })`
//! - `admit Foo(args)`   -> `Stmt::Assert(Claim { predicate, args })`
//! - `retract Foo(args)` -> `Stmt::Retract { predicate, args }`
//! - `emit Foo(args)`    -> `Stmt::Emit(Intent { name, args })`
//!
//! `if <proposition>:` with an optional `else:` is `Stmt::If`, both blocks indented.
//!
//! `bind` accepts only a claim-shaped pattern although the IR's `Stmt::BindOne` could hold any
//! `Prop`: the surface allows only what authors meaningfully write. The name resolves against the
//! predicates and then the definitions, so a `bind` of a condition exports its arguments.

use chumsky::input::ValueInput;
use chumsky::prelude::*;
use morpholog_core::{
    Claim, Intent, LoopBinding, PredicateArgKind, Prop, Stmt, Term, ValueExpr, Var,
};

use crate::lexer::Token;

use super::expr::{
    PatternArgs, Slot, expression_parser, pattern_args_over, pattern_args_parser, resolve_pattern,
    slot_parser, value_expr_parser,
};
use super::field_table::{FieldTable, Vocabulary, resolve_fields};

/// What a loop over rows names at each place, in declared order.
fn row_places(
    args: PatternArgs,
    collection: &ValueExpr,
    table: &FieldTable,
    span: SimpleSpan,
    refuse: &mut dyn FnMut(SimpleSpan, String),
) -> Vec<Option<Var>> {
    let terms = match args {
        PatternArgs::Positional(terms) => terms,
        PatternArgs::Named { entries, rest } => {
            let declared = match collection {
                ValueExpr::Term(Term::Var(name)) => table
                    .rows_of(name.as_str(), span.start)
                    .map(|fields| (name.as_str(), fields)),
                _ => None,
            };
            let Some((name, fields)) = declared else {
                refuse(
                    span,
                    "named fields need a parameter that declares its rows, as in \
                     `rows: Collection(day: Date, amount: Decimal)`"
                        .to_string(),
                );
                return Vec::new();
            };
            match resolve_fields(name, "field", fields, &entries, rest, span) {
                Ok(terms) => terms,
                Err(refusals) => {
                    for (span, message) in refusals {
                        refuse(span, message);
                    }
                    return Vec::new();
                }
            }
        }
    };
    terms
        .into_iter()
        .map(|term| match term {
            Term::Var(name) => Some(name),
            Term::Wildcard => None,
            Term::Literal(_) | Term::Actor | Term::DecidedAt => {
                refuse(
                    span,
                    "a loop over rows gives each place a name or `_`; test a value with `if` \
                     or `require` in the body"
                        .to_string(),
                );
                None
            }
        })
        .collect()
}

/// Marks a `let` that [`written_out`] made and [`super::generated`] has yet to name. No
/// identifier can spell it.
pub(super) const UNNAMED: char = '\0';

/// The arguments of an `admit` or `emit` as terms, and the `let` behind each one that was
/// written as something else.
fn written_out(args: PatternArgs<Slot>) -> (PatternArgs, Vec<(Var, LetRhs)>) {
    let mut lets = Vec::new();
    let mut term = |slot| {
        let rhs = match slot {
            Slot::Term(term) => return term,
            Slot::NewSubject => LetRhs::NewSubject,
            Slot::Value(value) => LetRhs::Value(value),
        };
        let name = Var::from(format!("{UNNAMED}{}", lets.len()));
        lets.push((name.clone(), rhs));
        Term::Var(name)
    };
    let args = match args {
        PatternArgs::Positional(slots) => {
            PatternArgs::Positional(slots.into_iter().map(term).collect())
        }
        PatternArgs::Named { entries, rest } => PatternArgs::Named {
            entries: entries
                .into_iter()
                .map(|(span, name, slot)| (span, name, term(slot)))
                .collect(),
            rest,
        },
    };
    (args, lets)
}

/// The statement after its `let`s, which run in the order the predicate or intent declares
/// its fields, whatever order they were written in.
fn after_its_lets(
    mut lets: Vec<(Var, LetRhs)>,
    args: Vec<Term>,
    stmt: impl FnOnce(Vec<Term>) -> Stmt,
) -> Vec<Stmt> {
    lets.sort_by_key(|(name, _)| {
        args.iter()
            .position(|arg| matches!(arg, Term::Var(v) if v == name))
    });
    let mut out: Vec<Stmt> = lets
        .into_iter()
        .map(|(name, rhs)| rhs.bound_to(name))
        .collect();
    out.push(stmt(args));
    out
}

/// Build a parser for a single statement, with the `let`s its arguments stand for before it.
/// Recursive, so a `for` body can hold any statement, including another `for`.
pub(super) fn statement_parser<'a, I>(
    table: &'a FieldTable,
) -> impl Parser<'a, I, Vec<Stmt>, extra::Err<Rich<'a, Token>>>
where
    I: ValueInput<'a, Token = Token, Span = SimpleSpan>,
{
    let proposition = expression_parser(table);
    let value_expr = value_expr_parser(table);

    recursive(move |statement| {
        let ident = select! { Token::Ident(s) => s };

        // claim_pattern ::= Ident "(" pattern_args ")"
        //
        // Each verb resolves the pattern against its own vocabulary.
        let claim_pattern = ident
            .then(pattern_args_parser().delimited_by(just(Token::LParen), just(Token::RParen)));
        // The same, with a computed value or `new Subject()` allowed in a slot: an admitted
        // claim or an emitted intent writes its values down, so one can be made there.
        let constructive_pattern = ident.then(
            pattern_args_over(slot_parser(value_expr.clone()))
                .delimited_by(just(Token::LParen), just(Token::RParen)),
        );

        // An optional `<name>:` prefix. No proposition starts with `Ident :`, so it is unambiguous.
        let rule_name = ident.then_ignore(just(Token::Colon)).or_not();

        // require [<name>:] <proposition>
        let require_stmt = just(Token::KwRequire)
            .ignore_then(rule_name.clone())
            .then(proposition.clone())
            .map(|(name, prop)| Stmt::Require {
                prop,
                name: name.map(Into::into),
            });

        // bind [<name>:] <claim_pattern>
        let bind_stmt = just(Token::KwBind)
            .ignore_then(rule_name)
            .then(
                claim_pattern
                    .clone()
                    .labelled(super::TERM_ARGUMENTS[0].0)
                    .as_context(),
            )
            .validate(move |(name, (predicate, args)), e, emitter| {
                let args = resolve_pattern(
                    &predicate,
                    args,
                    Vocabulary::ClaimShaped,
                    table,
                    e.span(),
                    &mut |span, message| emitter.emit(Rich::custom(span, message)),
                );
                Stmt::BindOne {
                    prop: Prop::Claim {
                        predicate: predicate.into(),
                        args,
                    },
                    name: name.map(Into::into),
                }
            });

        // admit <claim_pattern>
        //
        // Wildcards are refused here, with a span, since the kernel would refuse them anyway.
        let admit_stmt = just(Token::KwAdmit)
            .ignore_then(
                constructive_pattern.clone(),
            )
            .validate(move |(predicate, args), e, emitter| {
                let span: SimpleSpan = e.span();
                let (args, lets) = written_out(args);
                // `..` leaves fields unfilled, the same mistake as a wildcard. Refuse it by name
                // and skip the wildcard check, so one mistake gives one diagnostic.
                let rest_refused = matches!(&args, PatternArgs::Named { rest: true, .. });
                if rest_refused {
                    emitter.emit(Rich::custom(
                        span,
                        "`..` is not allowed in `admit`: admitting a claim supplies every \
                         field, so a named pattern here names them all",
                    ));
                }
                let args = resolve_pattern(
                    &predicate,
                    args,
                    Vocabulary::PredicateOnly,
                    table,
                    span,
                    &mut |span, message| emitter.emit(Rich::custom(span, message)),
                );
                if !rest_refused && args.iter().any(|t| matches!(t, Term::Wildcard)) {
                    emitter.emit(Rich::custom(
                        span,
                        "wildcard `_` is not allowed in `admit`: admitting a claim requires every argument to be concrete; the kernel rejects wildcard-admits as `wildcard not allowed in assert`",
                    ));
                }
                after_its_lets(lets, args, |args| Stmt::Assert(Claim { predicate: predicate.into(), args }))
            });

        // retract <claim_pattern>
        //
        // Wildcards are allowed: `retract Foo(x, _)` retracts every `Foo` whose first arg is `x`.
        let retract_stmt = just(Token::KwRetract)
            .ignore_then(
                claim_pattern
                    .clone()
                    .labelled(super::TERM_ARGUMENTS[1].0)
                    .as_context(),
            )
            .validate(move |(predicate, args), e, emitter| {
                let args = resolve_pattern(
                    &predicate,
                    args,
                    Vocabulary::PredicateOnly,
                    table,
                    e.span(),
                    &mut |span, message| emitter.emit(Rich::custom(span, message)),
                );
                Stmt::Retract {
                    predicate: predicate.into(),
                    args,
                }
            });

        // emit <claim_pattern>
        //
        // Intents look like claims but are not. Wildcards and `..` are refused as in `admit`.
        let emit_stmt = just(Token::KwEmit)
            .ignore_then(
                constructive_pattern,
            )
            .validate(move |(name, args), e, emitter| {
                let span: SimpleSpan = e.span();
                let (args, lets) = written_out(args);
                let rest_refused = matches!(&args, PatternArgs::Named { rest: true, .. });
                if rest_refused {
                    emitter.emit(Rich::custom(
                        span,
                        "`..` is not allowed in `emit`: an intent's arguments are all \
                         supplied, so a named pattern here names every field",
                    ));
                }
                let args = resolve_pattern(
                    &name,
                    args,
                    Vocabulary::Intent,
                    table,
                    span,
                    &mut |span, message| emitter.emit(Rich::custom(span, message)),
                );
                if !rest_refused && args.iter().any(|t| matches!(t, Term::Wildcard)) {
                    emitter.emit(Rich::custom(
                        span,
                        "wildcard `_` is not allowed in `emit`: an intent's arguments must all be concrete values; the kernel rejects wildcard-emits as `wildcard not allowed in emit`",
                    ));
                }
                after_its_lets(lets, args, |args| Stmt::Emit(Intent { name: name.into(), args }))
            });

        // let <name> = <rhs>
        //
        // The right-hand side is `new Subject()` or a value expression. `Subject` lexes as a
        // kind keyword, not an identifier.
        let new_subject_rhs = just(Token::KwNew)
            .ignore_then(select! { Token::Kind(PredicateArgKind::Subject) => () })
            .then_ignore(just(Token::LParen))
            .then_ignore(just(Token::RParen));

        let let_rhs = choice((
            new_subject_rhs.map(|()| LetRhs::NewSubject),
            value_expr.clone().map(LetRhs::Value),
        ));

        let let_stmt = just(Token::KwLet)
            .ignore_then(ident)
            .then_ignore(just(Token::Eq))
            .then(let_rhs)
            .map(|(name, rhs)| rhs.bound_to(name.into()));

        // for <name> in <value-expression> : Indent statement+ Dedent
        //
        // Any value expression parses as the collection; the runtime checks it is one.
        let for_stmt = just(Token::KwFor)
            .ignore_then(ident)
            .then_ignore(just(Token::KwIn))
            .then(value_expr.clone())
            .then_ignore(just(Token::Colon))
            .then_ignore(just(Token::Indent))
            .then(
                statement
                    .clone()
                    .repeated()
                    .at_least(1)
                    .collect::<Vec<Vec<Stmt>>>()
                    .map(|stmts| stmts.concat()),
            )
            .then_ignore(just(Token::Dedent))
            .map(|((binding, collection), body)| Stmt::For {
                binding: LoopBinding::Item(binding.into()),
                collection,
                body,
            });

        // if <proposition> : Indent statement+ Dedent [else : Indent statement+ Dedent]
        //
        // `if` and `else` are contextual, as `if(...)` the value is: a statement starts with a
        // verb, so `if` at statement start is this and nowhere else.
        let block = just(Token::Indent)
            .ignore_then(
                statement
                    .clone()
                    .repeated()
                    .at_least(1)
                    .collect::<Vec<Vec<Stmt>>>()
                    .map(|stmts| stmts.concat()),
            )
            .then_ignore(just(Token::Dedent));

        // for <claim_pattern> : Indent statement+ Dedent
        //
        // Told from `for <name> in` by what follows the identifier: a `(` opens a pattern. The
        // pattern takes what `retract` takes, wildcards and named fields included; a variable
        // not yet bound binds per matching claim.
        let for_each_stmt = just(Token::KwFor)
            .ignore_then(claim_pattern.clone())
            .validate(move |(predicate, args), e, emitter| {
                let args = resolve_pattern(
                    &predicate,
                    args,
                    Vocabulary::PredicateOnly,
                    table,
                    e.span(),
                    &mut |span, message| emitter.emit(Rich::custom(span, message)),
                );
                (predicate, args)
            })
            .then_ignore(just(Token::Colon))
            .then(block.clone())
            .map(|((predicate, args), body)| Stmt::ForEach {
                predicate: predicate.into(),
                args,
                body,
            });

        // for ( <pattern_args> ) in <value-expression> : Indent statement+ Dedent
        //
        // A row taken apart by place, or by the names its parameter declares. Each place takes
        // a new name or `_`.
        let for_rows_stmt = just(Token::KwFor)
            .ignore_then(
                pattern_args_parser().delimited_by(just(Token::LParen), just(Token::RParen)),
            )
            .then_ignore(just(Token::KwIn))
            .then(value_expr.clone())
            .validate(move |(args, collection), e, emitter| {
                let places =
                    row_places(args, &collection, table, e.span(), &mut |span, message| {
                        emitter.emit(Rich::custom(span, message));
                    });
                (LoopBinding::Row(places), collection)
            })
            .then_ignore(just(Token::Colon))
            .then(block.clone())
            .map(|((binding, collection), body)| Stmt::For {
                binding,
                collection,
                body,
            });

        let if_stmt = select! { Token::Ident(s) if s == "if" => () }
            .ignore_then(proposition.clone())
            .then_ignore(just(Token::Colon))
            .then(block.clone())
            .then(
                select! { Token::Ident(s) if s == "else" => () }
                    .ignore_then(just(Token::Colon))
                    .ignore_then(block)
                    .or_not(),
            )
            .map(|((when, then), otherwise)| Stmt::If {
                when,
                then,
                otherwise: otherwise.unwrap_or_default(),
            });

        let alone = choice((
            require_stmt,
            bind_stmt,
            retract_stmt,
            let_stmt,
            for_each_stmt,
            for_rows_stmt,
            for_stmt,
            if_stmt,
        ));
        choice((admit_stmt, emit_stmt, alone.map(|stmt| vec![stmt])))
    })
}

/// The two right-hand sides a `let` can have.
enum LetRhs {
    NewSubject,
    Value(ValueExpr),
}

impl LetRhs {
    fn bound_to(self, name: Var) -> Stmt {
        match self {
            LetRhs::NewSubject => Stmt::LetNewSubject { name },
            LetRhs::Value(value) => Stmt::Let { name, value },
        }
    }
}
