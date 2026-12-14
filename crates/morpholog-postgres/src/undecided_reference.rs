//! A model of a derived claim whose domain compares dates, kept away from
//! the kernel and from the SQL: plain loops over plain rows.
//!
//! A stored value can be of another kind than the programme now declares,
//! and the kernel cannot order it. Read from the left, a condition that
//! is false ends its row; one that cannot be decided fails the whole
//! enumeration, whatever comes after it. The model says which candidate
//! rows those are. The kernel is held to it as a whole: it fails exactly
//! when some candidate is undecided. A live view is held to it row by
//! row: an undecided candidate is shown as one, under its own key, even
//! where another row of that key is certain, and no other row is touched.
//! Dates and instants a nanosecond apart, which a column rounds, are both
//! drawn. `DATABASE_URL`-gated.

use std::collections::BTreeMap;

use morpholog_core::{ClaimInstance, State, ValidatedProgram};
use serde_json::{Value, json};

use crate::PgPool;
use crate::compiled_differential::test_pool;
use crate::derived_differential::{SCHEMA, apply, live_rows};
use crate::history_reference::Dice;
use crate::load_differential::seed;
use crate::sql_views::{DerivedSource, render_views};

const STATES: u64 = 120;

/// A stored moment: how it is written, and its place in time, or none
/// for a value of another kind.
#[derive(Clone)]
struct Moment {
    stored: Value,
    place: Option<u8>,
}

struct Kind {
    declared: &'static str,
    /// `<=`, `>` and the cut-off, as this kind is written.
    not_after: &'static str,
    after: &'static str,
    cut: &'static str,
    moments: fn() -> Vec<Moment>,
}

/// The place of `cut` in both kinds' moments.
const CUT: u8 = 1;

fn moment(kind: &str, value: &str, place: Option<u8>) -> Moment {
    Moment {
        stored: json!({"type": kind, "value": value}),
        place,
    }
}

const KINDS: [Kind; 2] = [
    Kind {
        declared: "Date",
        not_after: "on_or_before",
        after: "after",
        cut: "@2026-02-01",
        moments: || {
            vec![
                moment("date", "2025-12-31", Some(0)),
                moment("date", "2026-02-01", Some(1)),
                moment("date", "2026-02-02", Some(2)),
                moment("subject", "2026-02-01", None),
            ]
        },
    },
    Kind {
        declared: "Timestamp",
        not_after: "at_or_before",
        after: "strictly_after",
        cut: "@2026-02-01T00:00:00.000000001Z",
        moments: || {
            vec![
                moment("timestamp", "2026-02-01T00:00:00Z", Some(0)),
                moment("timestamp", "2026-02-01T00:00:00.000000001Z", Some(1)),
                moment("timestamp", "2026-02-01T00:00:00.000000002Z", Some(2)),
                moment("date", "2026-02-01", None),
            ]
        },
    },
];

fn programme(kind: &Kind) -> String {
    let Kind {
        declared,
        not_after,
        after,
        cut,
        ..
    } = kind;
    format!(
        "program undecided
predicate Terms(trade: Subject, version: Subject, from: {declared})
    effective by (trade) on (from)
predicate Valued(trade: Subject, day: {declared})
predicate Closed(trade: Subject)
predicate Latest(trade: Subject, version: Subject)
predicate InForce(trade: Subject, version: Subject)
predicate DueThenOpen(trade: Subject, versions: Decimal)
predicate OpenThenDue(trade: Subject)
predicate EverDue(trade: Subject, versions: Decimal)
predicate AllBy(trade: Subject)
predicate NoneDue(trade: Subject)
predicate DueAndLast(trade: Subject)
predicate GroundThenLatest(trade: Subject, version: Subject)
predicate SomeThenLatest(trade: Subject, version: Subject)
predicate NotThenLatest(trade: Subject, version: Subject)
predicate ExistsThenLatest(trade: Subject, version: Subject)
predicate LatestThenOpen(trade: Subject, version: Subject)
predicate LatestOfAny(trade: Subject)
predicate PairedWithItself(trade: Subject)
predicate LatestCalled(trade: Subject, version: Subject)
predicate InForceCalled(trade: Subject, version: Subject)
predicate OpenThenDueCalled(trade: Subject)
define due(trade):
    Valued(trade, d) and d {not_after} {cut}
define latest(trade, version):
    Terms(trade, version, d) and not (exists later: Terms(trade, _, later) and later {after} d)
define in_force(trade, version):
    Valued(trade, day) and terms_in_force_on(trade, day, version)
define open_then_due(trade):
    Valued(trade, d) and not Closed(trade) and d {not_after} {cut}
define open_then_due_again(trade):
    open_then_due(trade)
define due_beside_closed(due, closed):
    Valued(due, d) and Closed(closed) and d {not_after} {cut}
derived GroundThenLatest(trade, version):
    over Closed(#a) and latest(trade, version)
derived SomeThenLatest(trade, version):
    over Closed(_) and latest(trade, version)
derived NotThenLatest(trade, version):
    over not Closed(#a) and latest(trade, version)
derived ExistsThenLatest(trade, version):
    over (exists other: Closed(other)) and latest(trade, version)
derived LatestThenOpen(trade, version):
    over latest(trade, version) and not Closed(trade)
derived LatestOfAny(trade):
    over latest(trade, _)
derived PairedWithItself(trade):
    over due_beside_closed(trade, trade)
derived LatestCalled(trade, version):
    over latest(trade, version)
derived InForceCalled(trade, version):
    over in_force(trade, version)
derived OpenThenDueCalled(trade):
    over open_then_due_again(trade)
derived Latest(trade, version):
    over Terms(trade, version, d) and not (exists later: Terms(trade, _, later) and later {after} d)
derived InForce(trade, version):
    over Valued(trade, day) and terms_in_force_on(trade, day, version)
derived DueThenOpen(trade):
    over Valued(trade, d) and d {not_after} {cut} and not Closed(trade)
    value versions = sum(1 | Terms(trade, _, _))
derived OpenThenDue(trade):
    over Valued(trade, d) and not Closed(trade) and d {not_after} {cut}
derived EverDue(trade):
    over Terms(trade, _, d) and d {not_after} {cut}
    value versions = sum(1 | Terms(trade, _, _))
derived AllBy(trade):
    over Valued(trade, day) and (forall f in Terms(trade, _, f): f {not_after} day)
derived NoneDue(trade):
    over Terms(trade, _, _) and not due(trade)
derived DueAndLast(trade):
    over Valued(trade, d) and d {not_after} {cut} and not (exists f: Terms(trade, _, f) and f {after} d)
transformation close(trade):
    admit Closed(trade)
"
    )
}

#[derive(Default)]
struct Rows {
    terms: Vec<(&'static str, String, Moment)>,
    valued: Vec<(&'static str, Moment)>,
    closed: Vec<&'static str>,
}

/// What the kernel would say of one candidate: whether it belongs, or
/// nothing where it cannot tell.
type Belongs = Option<bool>;

fn not_after(a: &Moment, b: &Moment) -> Belongs {
    Some(a.place? <= b.place?)
}

fn after(a: &Moment, b: &Moment) -> Belongs {
    Some(a.place? > b.place?)
}

/// Whether any row holds, every one of them looked at.
fn any(rows: impl Iterator<Item = Belongs>) -> Belongs {
    let answers: Vec<Belongs> = rows.collect();
    let known: Option<Vec<bool>> = answers.into_iter().collect();
    Some(known?.contains(&true))
}

impl Rows {
    fn drawn(dice: &mut Dice, moments: &[Moment]) -> Self {
        // The last is of another kind: seldom drawn, so that most states
        // hold certain rows beside an undecided one.
        let moment = |dice: &mut Dice| {
            let strange = dice.roll(7) == 0;
            let own = moments.len() - 1;
            moments[if strange { own } else { dice.roll(own) }].clone()
        };
        let mut rows = Self::default();
        for trade in ["a", "b", "c"] {
            for v in 0..dice.roll(4) {
                rows.terms
                    .push((trade, format!("{trade}{v}"), moment(dice)));
            }
            for _ in 0..dice.roll(3) {
                rows.valued.push((trade, moment(dice)));
            }
            if dice.roll(3) == 0 {
                rows.closed.push(trade);
            }
        }
        rows
    }

    fn state(&self) -> State {
        let subject = |s: &str| json!({"type": "subject", "value": s});
        let claim = |predicate: &str, args: Vec<Value>| ClaimInstance {
            predicate: predicate.into(),
            args: args
                .into_iter()
                .map(|v| serde_json::from_value(v).expect("a stored value"))
                .collect(),
        };
        let mut claims = Vec::new();
        for (trade, version, from) in &self.terms {
            claims.push(claim(
                "Terms",
                vec![subject(trade), subject(version), from.stored.clone()],
            ));
        }
        for (trade, day) in &self.valued {
            let valued = claim("Valued", vec![subject(trade), day.stored.clone()]);
            if !claims.contains(&valued) {
                claims.push(valued);
            }
        }
        for trade in &self.closed {
            claims.push(claim("Closed", vec![subject(trade)]));
        }
        State::from_claims(claims)
    }

    fn of(&self, trade: &str) -> Vec<&Moment> {
        self.terms
            .iter()
            .filter(|t| t.0 == trade)
            .map(|t| &t.2)
            .collect()
    }

    /// `terms_in_force_on(trade, day, version)`: the whole condition is
    /// computed for a trade and a day, so one undecided version leaves
    /// every version undecided.
    fn in_force(&self, trade: &str, day: &Moment, from: &Moment) -> Belongs {
        let governs = |f: &Moment| -> Belongs {
            if !not_after(f, day)? {
                return Some(false);
            }
            let superseded = any(self.of(trade).into_iter().map(|later| {
                if !not_after(later, day)? {
                    return Some(false);
                }
                after(later, f)
            }))?;
            Some(!superseded)
        };
        any(self.of(trade).into_iter().map(governs))?;
        governs(from)
    }

    /// Every candidate of `derived`: its key, and whether it belongs.
    fn candidates(&self, derived: &str, cut: &Moment) -> Vec<(Vec<String>, Belongs)> {
        let closed = |trade: &str| self.closed.contains(&trade);
        let due = |trade: &str| {
            any(self
                .valued
                .iter()
                .filter(|v| v.0 == trade)
                .map(|v| not_after(&v.1, cut)))
        };
        let terms = self.terms.iter();
        let valued = self.valued.iter();
        let one = |trade: &str| vec![trade.to_string()];
        let latest = || self.candidates("Latest", cut).into_iter();
        // A condition ahead of the call that binds nothing: where it does
        // not hold, the call is never reached.
        let after_gate = |open: bool| {
            latest()
                .map(|(key, is)| (key, if open { is } else { Some(false) }))
                .collect()
        };
        // A condition named and called is the condition.
        match derived.strip_suffix("Called").unwrap_or(derived) {
            "Latest" => terms
                .map(|(t, v, d)| {
                    let later = any(self.of(t).into_iter().map(|l| after(l, d)));
                    (vec![t.to_string(), v.clone()], later.map(|found| !found))
                })
                .collect(),
            "GroundThenLatest" => after_gate(closed("a")),
            "NotThenLatest" => after_gate(!closed("a")),
            "SomeThenLatest" | "ExistsThenLatest" => after_gate(!self.closed.is_empty()),
            "LatestThenOpen" => latest()
                .map(|(key, is)| {
                    let open = !closed(&key[0]);
                    (key, is.map(|is| is && open))
                })
                .collect(),
            "LatestOfAny" => latest().map(|(key, is)| (one(&key[0]), is)).collect(),
            // The whole call is evaluated for every pair before the two
            // arguments are held to be one trade.
            "PairedWithItself" => valued
                .flat_map(|(t, d)| {
                    self.closed
                        .iter()
                        .map(move |c| (one(t), not_after(d, cut).map(|is| is && c == t)))
                })
                .collect(),
            "InForce" => valued
                .flat_map(|(t, day)| {
                    self.terms
                        .iter()
                        .filter(move |row| row.0 == *t)
                        .map(move |(_, v, from)| {
                            let key = vec![t.to_string(), v.clone()];
                            (key, self.in_force(t, day, from))
                        })
                })
                .collect(),
            "DueThenOpen" => valued
                .map(|(t, d)| (one(t), not_after(d, cut).map(|is| is && !closed(t))))
                .collect(),
            "OpenThenDue" => valued
                .map(|(t, d)| {
                    let is = if closed(t) {
                        Some(false)
                    } else {
                        not_after(d, cut)
                    };
                    (one(t), is)
                })
                .collect(),
            "EverDue" => terms.map(|(t, _, d)| (one(t), not_after(d, cut))).collect(),
            "AllBy" => valued
                .map(|(t, day)| {
                    let late = any(self
                        .of(t)
                        .into_iter()
                        .map(|f| not_after(f, day).map(|is| !is)));
                    (one(t), late.map(|found| !found))
                })
                .collect(),
            "NoneDue" => terms
                .map(|(t, _, _)| (one(t), due(t).map(|is| !is)))
                .collect(),
            "DueAndLast" => valued
                .map(|(t, d)| {
                    let is = match not_after(d, cut) {
                        Some(true) => {
                            any(self.of(t).into_iter().map(|f| after(f, d))).map(|found| !found)
                        }
                        ended => ended,
                    };
                    (one(t), is)
                })
                .collect(),
            other => panic!("no model of {other}"),
        }
    }

    /// The keys to be shown, and whether each is undecided: so it is
    /// where any of its candidates is.
    fn shown(&self, derived: &str, cut: &Moment) -> BTreeMap<Vec<String>, bool> {
        let mut shown: BTreeMap<Vec<String>, bool> = BTreeMap::new();
        for (key, belongs) in self.candidates(derived, cut) {
            match belongs {
                Some(false) => {}
                Some(true) => {
                    shown.entry(key).or_insert(false);
                }
                None => {
                    shown.insert(key, true);
                }
            }
        }
        shown
    }
}

const DERIVED: [&str; 18] = [
    "GroundThenLatest",
    "SomeThenLatest",
    "NotThenLatest",
    "ExistsThenLatest",
    "LatestThenOpen",
    "LatestOfAny",
    "PairedWithItself",
    "LatestCalled",
    "InForceCalled",
    "OpenThenDueCalled",
    "Latest",
    "InForce",
    "DueThenOpen",
    "OpenThenDue",
    "EverDue",
    "AllBy",
    "NoneDue",
    "DueAndLast",
];

#[test]
fn the_kernel_fails_exactly_where_a_candidate_is_undecided() {
    for kind in &KINDS {
        let program = morpholog_surface::parse_program(&programme(kind)).expect("parses");
        let validated = program.validated().expect("validates");
        let moments = (kind.moments)();
        let cut = &moments[usize::from(CUT)];
        for derived in DERIVED {
            let (mut failed, mut computed) = (0, 0);
            for n in 0..STATES {
                let rows = Rows::drawn(&mut Dice(n), &moments);
                let place = format!("{} {derived}, state {n}", kind.declared);
                let shown = rows.shown(derived, cut);
                match validated.enumerate_derived(derived, &rows.state()) {
                    Err(_) => {
                        assert!(shown.values().any(|u| *u), "{place}: the kernel failed");
                        failed += 1;
                    }
                    Ok(found) => {
                        let mut kernel: Vec<Vec<String>> = found
                            .expect("declared")
                            .iter()
                            .map(|c| c.args.iter().take(width(derived)).map(label).collect())
                            .collect();
                        kernel.sort();
                        assert!(
                            !shown.values().any(|u| *u),
                            "{place}: the kernel did not fail"
                        );
                        let model: Vec<Vec<String>> = shown.into_keys().collect();
                        assert_eq!(kernel, model, "{place}");
                        computed += 1;
                    }
                }
            }
            assert!(
                failed > 10 && computed > 10,
                "{derived}: {failed} {computed}"
            );
        }
    }
}

/// How many of a derived claim's fields are its key.
fn width(derived: &str) -> usize {
    if derived.contains("Latest") && derived != "LatestOfAny" || derived.starts_with("InForce") {
        2
    } else {
        1
    }
}

fn label(value: &morpholog_core::EvalValue) -> String {
    match value {
        morpholog_core::EvalValue::Subject(s) => s.to_string(),
        other => panic!("a key is a subject here: {other:?}"),
    }
}

/// Each row of a view: its key, whether it is undecided, and whether any
/// value is shown.
type Seen = BTreeMap<Vec<String>, (bool, bool)>;

async fn seen(pool: &PgPool, validated: &ValidatedProgram<'_>, derived: &str) -> Seen {
    let mut seen = Seen::new();
    for (cells, error) in live_rows(pool, validated, derived).await {
        let (key, values) = cells.split_at(width(derived));
        let undecided = match error.as_deref() {
            None => false,
            Some("domain") => true,
            Some(other) => panic!("{derived} names {other}"),
        };
        let shows = values.iter().any(|v| v != "NULL");
        let before = seen.insert(key.to_vec(), (undecided, shows));
        assert!(before.is_none(), "{derived} shows {key:?} twice");
    }
    seen
}

#[tokio::test]
async fn a_live_view_shows_an_undecided_candidate_as_one() {
    let pool = test_pool().await;
    for kind in &KINDS {
        let program = morpholog_surface::parse_program(&programme(kind)).expect("parses");
        let validated = program.validated().expect("validates");
        let moments = (kind.moments)();
        let cut = &moments[usize::from(CUT)];
        assert!(apply(&pool, &validated).await.is_some(), "renders live");
        let mut mixed = 0;
        for n in 0..STATES {
            let rows = Rows::drawn(&mut Dice(n), &moments);
            crate::testing::reset_database(&pool).await.unwrap();
            seed(&pool, &rows.state().claims().to_vec()).await;
            for derived in DERIVED {
                let shown = rows.shown(derived, cut);
                let has_values = matches!(derived, "DueThenOpen" | "EverDue");
                let model: Seen = shown
                    .iter()
                    .map(|(key, undecided)| (key.clone(), (*undecided, has_values && !undecided)))
                    .collect();
                assert_eq!(
                    seen(&pool, &validated, derived).await,
                    model,
                    "{} {derived}, state {n}",
                    kind.declared
                );
                let undecided = shown.values().filter(|u| **u).count();
                mixed += usize::from(undecided > 0 && undecided < shown.len());
            }
        }
        assert!(
            mixed > 50,
            "certain rows stand beside undecided ones: {mixed}"
        );
    }
}

/// The guide's example, with a number in its key: the number says which
/// row is undecided, so it stays, and only what is computed is NULL. An
/// undecided row says so even where its value has no decimal either.
#[tokio::test]
async fn an_undecided_row_keeps_the_number_in_its_key() {
    let pool = test_pool().await;
    let program = morpholog_surface::parse_program(
        "program latest
predicate Terms(trade: Subject, version: Subject, effective_from: Date, mw: Decimal)
predicate LatestTerms(trade: Subject, version: Subject, mw: Decimal, share: Decimal)
derived LatestTerms(trade, version, mw):
    over Terms(trade, version, d, mw) and not (exists later: Terms(trade, _, later, _) and later after d)
    value share = mw / 24
transformation agree(trade, version, effective_from: Date, mw: Decimal):
    admit Terms(trade, version, effective_from, mw)
",
    )
    .expect("parses");
    let validated = program.validated().expect("validates");
    assert!(apply(&pool, &validated).await.is_some(), "renders live");
    crate::testing::reset_database(&pool).await.unwrap();
    let terms = |trade: &str, version: &str, from: Value, mw: &str| -> ClaimInstance {
        serde_json::from_value(json!({"predicate": "Terms", "args": [
            {"type": "subject", "value": trade},
            {"type": "subject", "value": version},
            from,
            {"type": "decimal", "value": mw},
        ]}))
        .expect("a claim")
    };
    let date = |d: &str| json!({"type": "date", "value": d});
    let no_date = json!({"type": "subject", "value": "2026-03-01"});
    seed(
        &pool,
        &[
            terms("a", "v1", date("2026-01-01"), "80"),
            terms("a", "v2", date("2026-02-01"), "100"),
            terms("a", "v2", date("2026-02-01"), "120.5"),
            terms("a", "v3", no_date, "150"),
            terms("b", "v1", date("2026-01-01"), "7"),
            terms("b", "v2", date("2026-02-01"), "9"),
            terms("c", "v1", date("2026-01-01"), "7"),
        ],
    )
    .await;

    type Row = (String, String, String, Option<String>, Option<String>);
    let read = async |filter: &str| -> Vec<Row> {
        // Safe: the filter is this test's own text.
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT trade, version, mw::text, share::text, _morpholog_error
             FROM {SCHEMA}.latest_terms {filter} ORDER BY 1, 2, mw"
        )))
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    let undecided = |version: &str, mw: &str| -> Row {
        (
            "a".into(),
            version.into(),
            mw.into(),
            None,
            Some("domain".into()),
        )
    };
    let of_a = vec![
        undecided("v1", "80"),
        undecided("v2", "100"),
        undecided("v2", "120.5"),
        undecided("v3", "150"),
    ];
    let of_b: Row = (
        "b".into(),
        "v2".into(),
        "9".into(),
        Some("0.375".into()),
        None,
    );
    assert_eq!(read("WHERE trade = 'a'").await, of_a);
    assert_eq!(read("WHERE trade = 'b'").await, vec![of_b.clone()]);
    assert_eq!(read("WHERE mw = 120.5").await, vec![of_a[2].clone()]);
    let of_c: Row = (
        "c".into(),
        "v1".into(),
        "7".into(),
        None,
        Some("value".into()),
    );
    assert_eq!(read("").await, [of_a, vec![of_b, of_c]].concat());

    // The guide's query, read from the guide: no figure where a row is marked.
    let guide = include_str!("../../../docs/embedder-integration.md");
    let start = guide
        .find("SELECT CASE WHEN count(_morpholog_error)")
        .unwrap();
    let query = guide[start..].split(';').next().unwrap();
    let query = query.replace("morpholog_views.", &format!("{SCHEMA}."));
    for (only, expected) in [
        ("", (None, 5)),
        (" WHERE trade = 'b'", (Some("9".to_string()), 0)),
    ] {
        let query = format!("SELECT mw::text, undecided FROM ({query}{only}) q");
        // Safe: the guide's own text and this test's.
        let total: (Option<String>, i64) = sqlx::query_as(sqlx::AssertSqlSafe(query))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(total, expected);
    }
}

/// A row must be there to be shown as undecided. Where a claim is still
/// to be joined when the kernel raises, there may be none to join, so the
/// view is refused rather than left a row short.
#[test]
fn a_domain_that_can_raise_before_its_last_claim_is_refused() {
    for (domain, reason) in [
        (
            "Terms(trade, _, d) and d after @2026-02-01 and Closed(trade)",
            "a claim pattern after an ordering in its scope",
        ),
        (
            "due(trade) and Closed(trade)",
            "a claim pattern after an ordering in its scope",
        ),
        (
            "Closed(trade) and dated(trade, d)",
            "a derived domain that can raise before its last claim pattern",
        ),
    ] {
        let source = format!(
            "program refused
predicate Terms(trade: Subject, version: Subject, from: Date)
predicate Valued(trade: Subject, day: Date)
predicate Closed(trade: Subject)
predicate Shown(trade: Subject)
define due(trade):
    Valued(trade, d) and d after @2026-02-01
define dated(trade, d):
    (Valued(trade, d) and d after @2026-02-01) or (Terms(trade, _, d) and d after @2026-02-01)
derived Shown(trade):
    over {domain}
transformation close(trade):
    admit Closed(trade)
"
        );
        let program = morpholog_surface::parse_program(&source).expect("parses");
        let validated = program.validated().expect("validates");
        let refusal = render_views(
            &validated,
            SCHEMA,
            "sha256:0",
            DerivedSource::Live,
            &BTreeMap::default(),
            false,
        )
        .expect_err(domain)[0]
            .to_string();
        assert!(refusal.contains(reason), "{domain}: {refusal}");
    }
}
