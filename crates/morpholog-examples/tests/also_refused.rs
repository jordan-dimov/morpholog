//! An explanation of a refused act names every gate of the act that fails,
//! not only the one that refused it.

mod common;

use common::{claim_instance, dec, subj};
use morpholog_core::{
    EvalValue, Explanation, GateKind, GateRejection, Outcome, Rejection, State, Subject,
    Transition, Verdict,
};
use morpholog_surface::parse_program;
use morpholog_test_support::{coll, explain, fresh, propose, ts};

const PREDICATES: &str = "program gates
predicate Item(serial: Subject, part: Subject)
predicate Limit(part: Subject, most: Decimal)
predicate Note(n: Subject)
intent Told(n: Subject)
";

fn explained(body: &str, args: Vec<EvalValue>, claims: &[(&str, Vec<EvalValue>)]) -> Explanation {
    let source = format!("{PREDICATES}{body}");
    let program = parse_program(&source).unwrap_or_else(|e| panic!("{e:?}\n{source}"));
    let transition = Transition {
        transformation_name: "act".into(),
        args,
        actor: Subject::from("ann"),
        decided_at: None,
    };
    let state = State::from_claims(
        claims
            .iter()
            .map(|(predicate, args)| claim_instance(predicate, args))
            .collect(),
    );
    // Numbered, so two runs that draw alike read alike.
    let drawn = || (0..).map(|i| Subject::from(format!("new{i}")));
    let explanation = explain(&program, &transition, &state, &mut drawn());
    // A plain proposal keeps no trace, and names the same case.
    if let Verdict::Rejected(Rejection::Gate(gate)) = &explanation.verdict {
        let refused = propose(&program, &transition, &state, &mut drawn());
        let Ok(Outcome::Rejected { reason }) = refused else {
            panic!("refused like its explanation: {refused:?}");
        };
        assert_eq!(reason.witness(), gate.witness, "{source}");
    }
    explanation
}

fn gate(explanation: &Explanation) -> &GateRejection {
    let Verdict::Rejected(Rejection::Gate(gate)) = &explanation.verdict else {
        panic!("refused by a gate: {explanation:?}");
    };
    gate
}

/// The names of the gates that failed, the deciding one first.
fn names(gate: &GateRejection) -> Vec<&str> {
    std::iter::once(gate)
        .chain(&gate.also_refused)
        .map(|g| g.rule.as_deref().unwrap_or("-"))
        .collect()
}

fn value(gate: &GateRejection, name: &str) -> (EvalValue, Option<usize>) {
    let bound = gate
        .witness
        .iter()
        .find(|bound| bound.var.as_str() == name)
        .unwrap_or_else(|| panic!("`{name}` in {gate:?}"));
    (bound.value.clone(), bound.index)
}

/// An order that breaks several rules hears of each, with the values that
/// broke it. The gates that hold are not mentioned.
#[test]
fn an_act_is_told_of_every_gate_that_fails() {
    let explanation = explained(
        "transformation act(part, qty: Decimal, price: Decimal):
    require qty_positive: 0 < qty
    require qty_small: qty <= 5
    admit Note(part)
    let total = qty * price
    require total_small: total <= 100
    require price_positive: 0 < price
",
        vec![subj("p"), dec(20), dec(30)],
        &[],
    );
    let refused = gate(&explanation);
    assert_eq!(names(refused), ["qty_small", "total_small"]);
    assert!(!refused.also_refused_cut);
    let total = &refused.also_refused[0];
    assert_eq!(
        total.compared.as_ref().map(|c| c.left.clone()),
        Some(dec(600))
    );
    assert_eq!(
        total.related_parameters.as_deref(),
        Some(["qty".to_string(), "price".to_string()].as_slice())
    );
}

/// One gate failing for two rows is two failures, each with its own row.
#[test]
fn a_gate_is_listed_once_for_every_row_it_fails_for() {
    let rows = ["s1", "s2", "s3", "s4"].map(|s| coll(vec![subj(s)]));
    let taken = |s: &str| ("Item", vec![subj(s), subj("old")]);
    let explanation = explained(
        "transformation act(part, items: Collection(serial: Subject)):
    for (serial) in items:
        require serial_free: not Item(serial, _)
        admit Item(serial, part)
    require part_known: Limit(part, _)
",
        vec![subj("p"), coll(rows.to_vec())],
        &[taken("s2"), taken("s4")],
    );
    let refused = gate(&explanation);
    assert_eq!(names(refused), ["serial_free", "serial_free", "part_known"]);
    assert_eq!(value(refused, "serial"), (subj("s2"), Some(1)));
    assert_eq!(
        value(&refused.also_refused[0], "serial"),
        (subj("s4"), Some(3))
    );
    assert_eq!(refused.also_refused[1].directly_missing_claims.len(), 1);
    let told = explanation.render();
    let last = told.rsplit("This gate fails too:\n").next();
    assert_eq!(told.matches("This gate fails too:").count(), 2, "{told}");
    assert!(
        last.is_some_and(|text| text.starts_with("  Limit(part, _)\n")
            && text.contains("Directly missing claims:\n  - Limit(p, _)")),
        "{told}"
    );
}

/// After a `bind` that found nothing the names it would have given are
/// missing, so its block ends there; the next row and what follows the
/// loop do not read them.
#[test]
fn a_bind_that_finds_nothing_ends_its_own_block() {
    let rows = ["p1", "p2"].map(|s| coll(vec![subj(s)]));
    let explanation = explained(
        "transformation act(parts: Collection(part: Subject)):
    for (part) in parts:
        bind known: Limit(part, most)
        require room: 5 < most
    require never: 1 = 2
    bind also_known: Limit(#nowhere, wide)
    require unread: wide < 0
",
        vec![coll(rows.to_vec())],
        &[("Limit", vec![subj("p2"), dec(1)])],
    );
    let refused = gate(&explanation);
    assert_eq!(names(refused), ["known", "room", "never", "also_known"]);
    assert_eq!(refused.statement_kind, GateKind::BindOne);
    assert_eq!(
        value(&refused.also_refused[0], "part"),
        (subj("p2"), Some(1))
    );
    assert!(!refused.also_refused_cut);
}

/// A loop over claims visits them all, and an `if` is entered by the
/// branch its condition picks. A block that ends early inside an `if` ends
/// the one around it.
#[test]
fn claims_and_branches_are_walked_as_the_act_walks_them() {
    let limits = [
        ("Limit", vec![subj("a"), dec(1)]),
        ("Limit", vec![subj("b"), dec(2)]),
        ("Limit", vec![subj("c"), dec(30)]),
    ];
    let explanation = explained(
        "transformation act(n: Decimal):
    for Limit(part, most):
        require enough: n <= most
    if 5 < n:
        require large: n < 0
    else:
        require small: n < 0
    if 5 < n:
        bind nothing_here: Item(#none, part)
    require unreached: n < 0
",
        vec![dec(10)],
        &limits,
    );
    let refused = gate(&explanation);
    assert_eq!(
        names(refused),
        ["enough", "enough", "large", "nothing_here"]
    );
    assert_eq!(value(&refused.also_refused[0], "part"), (subj("b"), None));
}

/// A subject drawn past the refusal is there for the gates that read it.
#[test]
fn a_fresh_subject_past_the_refusal_is_drawn() {
    let explanation = explained(
        "transformation act(n):
    let before = new Subject()
    require first: Item(before, n)
    let after = new Subject()
    require second: Item(after, n)
",
        vec![subj("n")],
        &[],
    );
    let refused = gate(&explanation);
    assert_eq!(names(refused), ["first", "second"]);
    assert!(!refused.also_refused_cut);
    // The refusal keeps the subject it was decided with.
    assert_ne!(
        value(refused, "before"),
        value(&refused.also_refused[0], "after")
    );
    assert_eq!(
        value(refused, "before"),
        value(&refused.also_refused[0], "before")
    );
}

/// An error past the refusal is not the answer. It ends the search, and
/// the answer says so, whether or not anything was found before it.
#[test]
fn a_later_error_stops_the_search_and_is_owned_up_to() {
    for (between, expected) in [
        ("", vec!["first"]),
        ("require second: n < 0\n    ", vec!["first", "second"]),
    ] {
        let explanation = explained(
            &format!(
                "transformation act(n: Decimal):
    require first: n < 0
    {between}let ratio = 1 / n
    require third: ratio < 0
"
            ),
            vec![dec(0)],
            &[],
        );
        let refused = gate(&explanation);
        assert_eq!(names(refused), expected);
        assert!(refused.also_refused_cut);
        assert!(
            explanation
                .render()
                .contains("Some of the act was not looked at")
        );
    }
}

/// A hundred beside the first, and the answer says when it left more.
#[test]
fn a_hundred_other_refusals_are_listed() {
    for (rows, listed, cut) in [(100, 99, false), (101, 100, false), (102, 100, true)] {
        let items = (0..rows).map(|i| coll(vec![dec(i)])).collect();
        let explanation = explained(
            "transformation act(items: Collection(n: Decimal)):
    for (n) in items:
        require negative: n < 0
",
            vec![coll(items)],
            &[],
        );
        let refused = gate(&explanation);
        assert_eq!(refused.also_refused.len(), listed, "{rows} rows");
        assert_eq!(refused.also_refused_cut, cut, "{rows} rows");
    }
}

/// A gate that matches one claim and fails on the next names the case it
/// got to, as it would have refusing alone.
#[test]
fn a_listed_gate_is_diagnosed_as_it_would_be_alone() {
    let gate_of = |lines: &str| {
        explained(
            &format!("transformation act(part, qty: Decimal):\n{lines}"),
            vec![subj("p"), dec(9)],
            &[("Limit", vec![subj("p"), dec(4)])],
        )
    };
    let second = "    require within: Limit(part, most) and qty <= most\n";
    let both = gate_of(&format!("    require first: qty < 0\n{second}"));
    let alone = gate_of(second);
    assert_eq!(gate(&both).also_refused, [gate(&alone).clone()]);
    assert_eq!(value(gate(&alone), "most"), (dec(4), None));
}

/// A repeated `emit` refuses alone.
#[test]
fn a_repeated_emit_lists_nothing() {
    let repeated = explained(
        "transformation act(n):
    emit Told(n)
    emit Told(n)
    require after: 1 = 2
    require and_after: 1 = 2
",
        vec![subj("n")],
        &[],
    );
    assert_eq!(gate(&repeated).statement_kind, GateKind::Emit);
    assert_eq!(names(gate(&repeated)), ["-"]);
    let json = serde_json::to_string(&repeated).expect("an explanation serialises");
    assert!(!json.contains("also_refused"), "{json}");
}

/// Of several acts, the first refused one has the list, over the state the
/// acts before it leave, and the acts after it are not reached.
#[test]
fn in_a_batch_the_refused_act_has_the_list() {
    let source = format!(
        "{PREDICATES}transformation act(serial):
    require free: not Item(serial, _)
    require noted: Note(serial)
    admit Item(serial, #p)
transformation note(serial):
    admit Note(serial)
"
    );
    let program = parse_program(&source).expect("the programme parses");
    let step = |name: &str| Transition {
        transformation_name: name.into(),
        args: vec![subj("s")],
        actor: Subject::from("ann"),
        decided_at: None,
    };
    let prepared = morpholog_test_support::prepare(&program);
    let run = |steps: &[&str]| {
        let acts: Vec<Transition> = steps.iter().map(|name| step(name)).collect();
        prepared.explain_acts(&acts, &State::default(), &mut fresh())
    };
    let explanations = run(&["note", "act", "act", "act"]);
    assert_eq!(explanations.len(), 3);
    assert_eq!(names(gate(&explanations[2])), ["free"]);
    assert_eq!(names(gate(&run(&["act"])[0])), ["noted"]);
}

/// An error in one row ends that row. The other rows and what follows the
/// loop are judged, and the answer says that something was not.
#[test]
fn an_error_in_a_row_ends_that_row_alone() {
    let rows = [0, 4, 0, 5].map(|n| coll(vec![dec(n)]));
    let explanation = explained(
        "transformation act(items: Collection(n: Decimal)):
    require first: 1 = 2
    for (n) in items:
        let ratio = 1 / n
        require whole: 1 <= ratio
    require last: 2 = 3
",
        vec![coll(rows.to_vec())],
        &[],
    );
    let refused = gate(&explanation);
    assert_eq!(names(refused), ["first", "whole", "whole", "last"]);
    assert_eq!(value(&refused.also_refused[0], "n"), (dec(4), Some(1)));
    assert_eq!(value(&refused.also_refused[1], "n"), (dec(5), Some(3)));
    assert!(refused.also_refused_cut);
}

/// The witness holds the row as it was when the gate failed, whatever a
/// later `let` calls by the same name: in the row itself, in a loop
/// around it, or in a branch.
#[test]
fn a_name_given_again_later_is_not_the_witness() {
    let rows = [1, 2].map(|n| coll(vec![dec(n)]));
    let explanation = explained(
        "transformation act(outer: Collection(n: Decimal), inner: Collection(m: Decimal)):
    require first: 1 = 2
    for (n) in outer:
        for (m) in inner:
            require negative: n + m < 0
            let m = 98
            let n = 97
        if 0 < n:
            require small: n < 0
            let n = 96
        let n = 99
        require after: n < 0
",
        vec![coll(rows.to_vec()), coll(vec![coll(vec![dec(7)])])],
        &[],
    );
    let refused = gate(&explanation);
    let row = ["negative", "small", "after"];
    assert_eq!(names(refused), [&["first"][..], &row, &row].concat());
    for (at, n) in [(0, 1), (3, 2)] {
        let index = Some(at / 3);
        let failed = &refused.also_refused[at..at + 3];
        assert_eq!(value(&failed[0], "n"), (dec(n), index));
        assert_eq!(value(&failed[0], "m"), (dec(7), Some(0)));
        assert_eq!(value(&failed[1], "n"), (dec(n), index));
        assert_eq!(value(&failed[2], "n"), (dec(99), index));
        for one in failed {
            let sum = one.compared.as_ref().map(|c| c.left.clone());
            let named = value(one, "n").0;
            let expected = if one.rule.as_deref() == Some("negative") {
                dec(n + 7)
            } else {
                named
            };
            assert_eq!(sum, Some(expected), "{one:?}");
        }
    }
}

/// A row's name given again before the gate is the value that failed, in a
/// branch, a nested branch or a loop inside, whether the gate refuses the
/// act or is only listed.
#[test]
fn the_witness_is_the_value_that_was_compared() {
    let shapes = [
        ("        GIVE\n        GATE\n", 0),
        ("        if 1 = 1:\n            GIVE\n            GATE\n", 0),
        ("        GIVE\n        if 1 = 1:\n            GATE\n", 0),
        (
            "        if 1 = 1:\n            if 1 = 1:\n                GIVE\n                GATE\n",
            0,
        ),
        (
            "        if 1 = 1:\n            GIVE\n            if 1 = 1:\n                let k = 5\n                GATE\n",
            0,
        ),
        (
            "        for (m) in inner:\n            GIVE\n            GATE\n",
            1,
        ),
        (
            "        for (m) in inner:\n            if 1 = 1:\n                GIVE\n                GATE\n",
            1,
        ),
        (
            "        for Limit(part, most):\n            GIVE\n            GATE\n",
            0,
        ),
    ];
    let row = |n| coll(vec![dec(n)]);
    for (shape, inner) in shapes {
        for (give, held) in [("let n = n + 90", 91), ("let k = 1", 1)] {
            for first in ["", "    require first: 1 = 2\n"] {
                let body = shape
                    .replace("GIVE", give)
                    .replace("GATE", "require negative: n < 0");
                let explanation = explained(
                    &format!(
                        "transformation act(outer: Collection(n: Decimal), inner: Collection(m: Decimal)):
{first}    for (n) in outer:\n{body}"
                    ),
                    vec![coll(vec![row(1)]), coll(vec![row(7)])],
                    &[("Limit", vec![subj("bolt"), dec(3)])],
                );
                let refused = gate(&explanation);
                let failed = if first.is_empty() {
                    refused
                } else {
                    &refused.also_refused[0]
                };
                assert_eq!(value(failed, "n"), (dec(held), Some(0)), "{body}");
                let compared = failed.compared.as_ref().map(|c| c.left.clone());
                assert_eq!(compared, Some(dec(held)), "{body}");
                if inner == 1 {
                    assert_eq!(value(failed, "m"), (dec(7), Some(0)), "{body}");
                }
            }
        }
    }
}

/// An inner loop over the same name fails on its own item, and what follows
/// it on the outer one.
#[test]
fn an_inner_loop_over_the_same_name_keeps_its_own_row() {
    let row = |n| coll(vec![dec(n)]);
    for first in ["", "    require first: 1 = 2\n"] {
        let explanation = explained(
            &format!(
                "transformation act(outer: Collection(n: Decimal), inner: Collection(n: Decimal)):
{first}    for (n) in outer:
        for (n) in inner:
            if 1 = 1:
                require within: n < 5
        require after: n < 0
"
            ),
            vec![coll(vec![row(1)]), coll(vec![row(2), row(7)])],
            &[],
        );
        let refused = gate(&explanation);
        let mut failed = vec![refused];
        failed.extend(&refused.also_refused);
        let [.., within, after] = failed[..] else {
            panic!("two gates of the loop fail: {refused:?}");
        };
        assert_eq!(value(within, "n"), (dec(7), Some(1)));
        assert_eq!(value(after, "n"), (dec(1), Some(0)));
    }
}

/// A condition's parameter spelt like the row's name is another name. With
/// the row's value it reads as the row; with another, both are named.
#[test]
fn a_conditions_own_name_is_not_taken_for_the_row() {
    let explanation = explained(
        "define small(n): n < 0
transformation act(outer: Collection(n: Decimal)):
    for (n) in outer:
        let k = n + 1
        require row: small(n)
        require other: small(k)
",
        vec![coll(vec![coll(vec![dec(1)])])],
        &[],
    );
    let refused = gate(&explanation);
    assert_eq!(names(refused), ["row", "other"]);
    let named = |gate: &GateRejection| -> Vec<_> {
        gate.witness
            .iter()
            .map(|b| (b.var.to_string(), b.value.clone(), b.index))
            .collect()
    };
    let n = |value, index| ("n".to_string(), dec(value), index);
    assert_eq!(named(refused), [n(1, Some(0))]);
    assert_eq!(named(&refused.also_refused[0]), [n(2, None), n(1, Some(0))]);
}

/// A grid of periods may be laid out only behind a gate on its window's
/// length. Past such a gate that failed none is, however it is written.
/// The two hours here hold 7,200 seconds, and none of them is judged.
#[test]
fn a_window_that_was_refused_is_not_laid_out() {
    let ticks = "periods(starts_at, ends_at, duration(PT1S))";
    let absent = "not Seen(at)";
    for grid in [
        format!("for at in {ticks}:\n        require tick: {absent}"),
        format!("let all = {ticks}\n    for at in all:\n        require tick: {absent}"),
        format!("require ticks: forall at in {ticks}: Seen(at)"),
        format!("if 1 = 1:\n        for at in {ticks}:\n            require tick: {absent}"),
    ] {
        let run = |hours: &str| {
            let source = format!(
                "program windows
predicate Seen(at: Timestamp)
transformation act(starts_at: Timestamp, ends_at: Timestamp, n: Decimal):
    require bounded: ends_at - starts_at no_longer_than duration(PT1H)
    require small: n < 0
    {grid}
    require last: n < 1
"
            );
            let program = parse_program(&source).unwrap_or_else(|e| panic!("{e:?}\n{source}"));
            let transition = Transition {
                transformation_name: "act".into(),
                args: vec![ts("2026-01-01T00:00:00Z"), ts(hours), dec(5)],
                actor: Subject::from("ann"),
                decided_at: None,
            };
            explain(&program, &transition, &State::default(), &mut fresh())
        };
        let refused = run("2026-01-01T02:00:00Z");
        assert_eq!(names(gate(&refused)), ["bounded", "small"], "{grid}");
        assert!(gate(&refused).also_refused_cut, "{grid}");
        // Within its bound the grid is laid out, and the act read on.
        let within = run("2026-01-01T00:00:03Z");
        assert_eq!(names(gate(&within)).last(), Some(&"last"), "{grid}");
        assert!(!gate(&within).also_refused_cut, "{grid}");
    }
}

/// The bound is one row's own: another row is read whole.
#[test]
fn a_window_refused_in_one_row_leaves_the_others() {
    let source = "program windows
predicate Seen(at: Timestamp)
transformation act(windows: Collection(starts_at: Timestamp, ends_at: Timestamp)):
    for (starts_at, ends_at) in windows:
        require bounded: ends_at - starts_at no_longer_than duration(PT2S)
        for at in periods(starts_at, ends_at, duration(PT1S)):
            require seen: Seen(at)
    require last: 1 = 2
";
    let program = parse_program(source).expect("the programme parses");
    let window = |from: &str, until: &str| {
        coll(vec![
            ts(&format!("2026-01-01T00:00:{from}Z")),
            ts(&format!("2026-01-01T00:00:{until}Z")),
        ])
    };
    let transition = Transition {
        transformation_name: "act".into(),
        args: vec![coll(vec![window("00", "30"), window("40", "42")])],
        actor: Subject::from("ann"),
        decided_at: None,
    };
    let explanation = explain(&program, &transition, &State::default(), &mut fresh());
    let refused = gate(&explanation);
    assert_eq!(names(refused), ["bounded", "seen", "seen", "last"]);
    assert!(refused.also_refused_cut);
}

/// Bodies of every kind of statement, built from a number, with a loop
/// over one row and names given again. Take
/// the refusing gate out and propose again: the act is refused next by the
/// next gate in the list, for the same case, until nothing refuses it.
#[test]
fn the_list_is_what_refuses_as_each_gate_is_taken_out() {
    let mut met = [0usize; 5];
    for seed in 0..600u64 {
        let mut body = generated(seed);
        let claims = [
            ("Limit", vec![subj("a"), dec(3)]),
            ("Limit", vec![subj("b"), dec(7)]),
            ("Item", vec![subj("s"), subj("a")]),
        ];
        let run = |body: &[String]| {
            let text = format!(
                "transformation act(p, n: Decimal, items: Collection(r: Decimal)):\n{}\n",
                body.join("\n")
            );
            explained(
                &text,
                vec![subj("a"), dec(5), coll(vec![coll(vec![dec(4)])])],
                &claims,
            )
        };
        let first = run(&body);
        let Verdict::Rejected(Rejection::Gate(whole)) = &first.verdict else {
            continue;
        };
        let mut listed: Vec<GateRejection> = std::iter::once(whole)
            .chain(&whole.also_refused)
            .cloned()
            .collect();
        listed[0].also_refused.clear();
        listed[0].also_refused_cut = false;
        let mut ended = false;
        for (at, expected) in listed.iter().enumerate() {
            let now = run(&body);
            let mut refused = gate(&now).clone();
            refused.also_refused.clear();
            refused.also_refused_cut = false;
            assert_eq!(
                &refused,
                expected,
                "seed {seed}, refusal {at}\n{}",
                body.join("\n")
            );
            let name = expected.rule.as_deref().expect("every gate is named");
            if expected.statement_kind == GateKind::BindOne {
                let place = body
                    .iter()
                    .position(|line| line.contains(&format!("bind {name}:")))
                    .expect("the bind is in the body");
                let in_a_loop = body[place].starts_with("        ")
                    && body[..place]
                        .iter()
                        .rfind(|line| !line.starts_with("        "))
                        .is_some_and(|line| line.starts_with("    for "));
                if in_a_loop {
                    // The row ends here and the act goes on.
                    let rest = body[place..]
                        .iter()
                        .take_while(|line| line.starts_with("        "))
                        .count();
                    body.drain(place..place + rest);
                    met[4] += 1;
                    continue;
                }
                assert_eq!(at + 1, listed.len(), "seed {seed}: its block is the last");
                met[0] += 1;
                ended = true;
                break;
            }
            let line = body
                .iter_mut()
                .find(|line| line.contains(&format!("require {name}:")))
                .expect("the gate is in the body");
            let indent = line.len() - line.trim_start().len();
            *line = format!("{}admit Note(#{name})", " ".repeat(indent));
            met[1] += usize::from(at > 0);
        }
        if !ended {
            match run(&body).verdict {
                Verdict::Admissible => assert!(!whole.also_refused_cut, "seed {seed}"),
                Verdict::Rejected(Rejection::Error(_)) => {
                    assert!(whole.also_refused_cut, "seed {seed}");
                    met[2] += 1;
                }
                other @ Verdict::Rejected(_) => panic!(
                    "seed {seed}: the list left out {other:?}\n{}",
                    body.join("\n")
                ),
            }
            met[3] += 1;
        }
    }
    assert!(met.iter().all(|&n| n > 10), "each ending is met: {met:?}");
}

fn generated(seed: u64) -> Vec<String> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut pick = |of: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 20) % of
    };
    let mut lines = Vec::new();
    // Decimal names in scope, outermost first, and where each block ends.
    let mut names = vec!["n".to_string()];
    let mut inner: Option<(usize, usize)> = None;
    for k in 0..9 {
        let indent = if inner.is_some() { "        " } else { "    " };
        let name = names[pick(names.len() as u64) as usize].clone();
        let part = ["a", "b", "c"][pick(3) as usize];
        let line = match pick(14) {
            0..=3 => format!("require g{k}: {name} < {}", pick(9)),
            4 => format!("require g{k}: Limit(#{part}, m{k}) and {name} <= m{k}"),
            5 => format!("require g{k}: not Item(#s, #{part})"),
            6 => {
                names.push(format!("v{k}"));
                format!("let v{k} = {name} - {}", pick(6))
            }
            7 => {
                names.push(format!("v{k}"));
                format!("let v{k} = 10 / ({name} - {})", pick(6))
            }
            8 => {
                names.push(format!("b{k}"));
                format!("bind g{k}: Limit(#{part}, b{k})")
            }
            9 => format!("retract Limit(#{part}, _)"),
            10 => format!("emit Told(#t{k})"),
            11 => format!("let {name} = {name} + {}", pick(6)),
            _ if inner.is_none() && k < 7 => {
                inner = Some((k + 2, names.len()));
                if pick(2) == 0 {
                    lines.push(format!("    if {name} < {}:", pick(9)));
                } else {
                    lines.push(format!("    for (r{k}) in items:"));
                    names.push(format!("r{k}"));
                }
                format!("        admit Note(#n{k})")
            }
            _ => format!("let s{k} = new Subject()"),
        };
        lines.push(if line.starts_with(' ') {
            line
        } else {
            format!("{indent}{line}")
        });
        if let Some((until, outer)) = inner
            && k >= until
        {
            names.truncate(outer);
            inner = None;
        }
    }
    lines
}
