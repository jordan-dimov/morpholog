//! Generated rules, records and acts for the checks that admission rests
//! on: judging only the cases a change touches decides as judging the
//! whole record does.
//!
//! The rules reach for what narrowing finds hard: a quantity in the rule
//! spelled another way in the act, a condition called twice or through
//! another, one name given to two parameters, an aggregate or a test before
//! the claim that binds its name, an aggregate over a join or a condition,
//! and acts that touch more than 32 cases or take one claim of a case and
//! give another. One seed gives one programme, whose bound names the
//! caller picks, since a name must change nothing.

use crate::{claim_instance, coll, date, qty, subj};
use morpholog_core::{ClaimInstance, EvalValue};

/// The bound names of a generated programme: the rule's two variables, and
/// the conditions' parameters and local name.
#[derive(Debug, Clone, Copy)]
pub struct Names {
    pub rule: [&'static str; 2],
    pub parameters: [&'static str; 2],
    pub local: &'static str,
}

/// A condition's parameters spelled as the rule's variables, spelled apart,
/// and crossed over, with the local name spelled as a variable of the rule.
pub const SPELLINGS: [Names; 3] = [
    Names {
        rule: ["a", "b"],
        parameters: ["a", "b"],
        local: "c",
    },
    Names {
        rule: ["a", "b"],
        parameters: ["q", "r"],
        local: "s",
    },
    Names {
        rule: ["a", "b"],
        parameters: ["b", "s"],
        local: "a",
    },
];

/// One record, one act on it, and the record the act should leave.
#[derive(Debug, Clone)]
pub struct Act {
    /// With no claim twice.
    pub before: Vec<ClaimInstance>,
    /// The parties the act withdraws, then those it admits.
    pub args: Vec<EvalValue>,
    /// What else it does, as statements.
    body: String,
    pub after: Vec<ClaimInstance>,
}

struct Draws(u64);

impl Draws {
    fn from_seed(seed: u64) -> Self {
        let mut draws = Draws(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        for _ in 0..8 {
            draws.below(2);
        }
        draws
    }

    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn one<T: Clone>(&mut self, of: &[T]) -> T {
        of[usize::try_from(self.below(of.len() as u64)).expect("a small index")].clone()
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// Equal amounts under different spellings, and two others.
const AMOUNTS: [&str; 5] = ["5", "5.00", "5.0", "7", "3.50"];
const DATES: [&str; 3] = ["2026-05-01", "2026-06-30", "2026-07-01"];

/// A test of `v`, or of both variables: a condition's call, or its like
/// written out. None binds a name.
fn test(draws: &mut Draws, v: &str, w: &str) -> String {
    match draws.below(22) {
        0..=2 => format!("cleared({v})"),
        3 => format!("busy({v})"),
        4 => format!("vouched({v})"),
        5 => format!("linked({v}, {w})"),
        6 => format!("linked({w}, {v})"),
        7 => format!("not Ban({v}, _)"),
        8 => format!("Fee({v}, {} USD)", draws.one(&AMOUNTS)),
        9 => format!("(exists by: Ban({v}, by))"),
        10 => format!("5 USD < sum(fee | Fee({v}, fee))"),
        11 => format!("max(on | Filed({v}, on)) before @2026-06-30"),
        12 => format!("settled({v}, {w})"),
        13 => format!("not settled({w}, {v})"),
        14 => format!("settled(#p1, {v})"),
        15 => format!("selfish({v})"),
        16 => format!("linked({v}, {v})"),
        17 => format!("sum(1 | Pays({v}, _)) < 2"),
        18 => format!("sum(fee | linked({v}, z) and Fee(z, fee)) < 9 USD"),
        19 => format!("suspect({v}, {w})"),
        20 => format!("backed({v})"),
        _ => format!("not late({v})"),
    }
}

/// A test only a bound name may be given: a figure's call is refused
/// before its arguments have values.
fn test_of_bound(draws: &mut Draws, v: &str, w: &str) -> String {
    match draws.below(14) {
        0 => format!("fees({v}) < 9 USD"),
        1 => format!("owed({v}, {w}) < 13 USD"),
        2 => format!("owed({v}, {v}) < 13 USD"),
        3 => format!("fees({v}) <= fees({w})"),
        4 | 5 => format!("Pays({w}, {v})"),
        _ => test(draws, v, w),
    }
}

fn rule(draws: &mut Draws, [a, b]: [&str; 2]) -> String {
    let (binding, w, over_rest) = match draws.below(14) {
        0 | 1 => (format!("Pays({a}, {b})"), b, None),
        2 => (format!("Pays({a}, {b}) and Party({b})"), b, None),
        3 | 4 => (format!("Party({a}) and Pays({a}, {b})"), b, None),
        5 => (format!("Party({a})"), a, None),
        6 => (format!("Fee({a}, {} USD)", draws.one(&AMOUNTS)), a, None),
        9 => (format!("Pays({a}, {b}) and Pays({b}, {a})"), b, None),
        10 => (format!("Pays({a}, {a})"), a, None),
        11 => (format!("Pays({a}, {b}) and Pays({b}, _)"), b, None),
        12 => (format!("Fee({a}, fee) and Fee({b}, fee)"), b, None),
        7 | 8 => (
            format!("Party({a}) and Fee({a}, fee)"),
            a,
            Some(draws.one(&["5 USD <= fee", "fee = 5 USD"])),
        ),
        _ => (
            format!("Party({a}) and Filed({a}, on)"),
            a,
            Some("on before @2026-07-01"),
        ),
    };
    let mut antecedent = binding;
    if draws.chance(40) {
        antecedent = if draws.chance(60) {
            format!("{} and {antecedent}", test(draws, a, w))
        } else {
            format!("{antecedent} and {}", test_of_bound(draws, a, w))
        };
    }
    if draws.chance(15) {
        return format!("not ({antecedent})");
    }
    let first = test_of_bound(draws, a, w);
    let consequent = match (draws.below(4), over_rest) {
        // What one match of a case binds beyond the case.
        (0 | 1, Some(over_rest)) => over_rest.to_string(),
        // The same condition called of each variable.
        (0 | 1, None) if w != a => format!("cleared({a}) and cleared({w})"),
        (2, _) => format!("{first} and {}", test_of_bound(draws, w, a)),
        (3, _) => format!("({first} or {})", test_of_bound(draws, w, a)),
        _ => first,
    };
    format!("{antecedent} implies {consequent}")
}

fn conditions([q, r]: [&str; 2], s: &str) -> String {
    format!(
        "define cleared({q}):\n    Party({q}) and not Ban({q}, _)\n\n\
         define busy({q}):\n    5 USD < sum(fee | Fee({q}, fee)) and Party({q})\n\n\
         define late({q}):\n    @2026-06-30 before max(on | Filed({q}, on)) and Party({q})\n\n\
         define vouched({q}):\n    Ban({q}, {s}) and Party({s})\n\n\
         define linked({q}, {r}):\n    Pays({q}, {r}) or Pays({r}, {q})\n\n\
         define settled({q}, {r}):\n    linked({r}, {q}) and cleared({q})\n\n\
         define selfish({q}):\n    settled({q}, {q})\n\n\
         define suspect({q}, {r}):\n    busy({r}) and cleared({q})\n\n\
         define backed({s}):\n    vouched({s})\n\n\
         define fees({q}) = (sum(fee | Fee({q}, fee)))\n\n\
         define owed({q}, {r}) = (fees({r}) + fees({q}))\n\n"
    )
}

fn party(i: u64) -> EvalValue {
    subj(&format!("p{i}"))
}

fn claim(draws: &mut Draws, parties: u64) -> ClaimInstance {
    let p = party(draws.below(parties));
    let other = party(draws.below(parties));
    match draws.below(7) {
        0 => claim_instance("Party", &[p]),
        1 => claim_instance("Ban", &[p, other]),
        2 | 3 => claim_instance("Pays", &[p, other]),
        4 | 5 => claim_instance("Fee", &[p, qty(draws.one(&AMOUNTS), "USD")]),
        _ => claim_instance("Filed", &[p, date(draws.one(&DATES))]),
    }
}

/// The programme of one seed, with a transformation for each act, named
/// `act_0` and on.
pub fn programme(seed: u64, names: &Names, acts: &[Act]) -> String {
    let rule = rule(&mut Draws::from_seed(seed), names.rule);
    let mut source = format!(
        "program narrowing\n\n\
         predicate Party(party: Subject)\n\
         predicate Ban(party: Subject, by: Subject)\n\
         predicate Pays(payer: Subject, payee: Subject)\n\
         predicate Fee(party: Subject, amount: Decimal[USD])\n\
         predicate Filed(party: Subject, on: Date)\n\n\
         {}invariant rule:\n    {rule}\n",
        conditions(names.parameters, names.local)
    );
    for (n, act) in acts.iter().enumerate() {
        source.push_str(&format!(
            "\ntransformation act_{n}(no_party, party):\n\
             \x20   for p in no_party:\n        retract Party(p)\n\
             \x20   for p in party:\n        admit Party(p)\n{}",
            act.body
        ));
    }
    source
}

/// A record and an act on it. Some acts are large: they withdraw or admit
/// more than half of 40 parties, so a rule over two of them has more than
/// 32 cases to judge.
pub fn act(seed: u64) -> Act {
    let mut draws = Draws::from_seed(seed);
    let large = draws.chance(30);
    let parties = if large { 40 } else { 3 };
    let withdraws = draws.chance(50);

    let mut before: Vec<ClaimInstance> = Vec::new();
    if large && withdraws {
        before.extend((0..parties).map(|i| claim_instance("Party", &[party(i)])));
    }
    // Half the time about a few parties, so that one has several claims.
    let about = if draws.chance(50) { 3 } else { parties };
    for _ in 0..draws.below(13) {
        let held = claim(&mut draws, about);
        if !before.contains(&held) {
            before.push(held);
        }
    }

    let first = draws.below(parties);
    let touched = if large {
        20 + draws.below(16)
    } else {
        draws.below(4)
    };
    let listed: Vec<EvalValue> = (first..first + touched)
        .map(|i| party(i % parties))
        .collect();
    let of_parties = |p: &EvalValue| claim_instance("Party", std::slice::from_ref(p));
    let mut retracted: Vec<ClaimInstance> = Vec::new();
    let mut admitted: Vec<ClaimInstance> = Vec::new();
    let args = if withdraws {
        retracted.extend(listed.iter().map(of_parties));
        vec![coll(listed), coll(vec![])]
    } else {
        admitted.extend(listed.iter().map(of_parties));
        vec![coll(vec![]), coll(listed)]
    };
    let mut body = String::new();
    // One claim of a case for another, or for itself.
    let swaps = !before.is_empty() && draws.chance(35);
    if swaps {
        let taken = draws.one(&before);
        let mut given = taken.clone();
        if draws.chance(80) {
            let positions: Vec<usize> = (0..given.args.len()).collect();
            let arg = &mut given.args[draws.one(&positions)];
            *arg = match arg {
                EvalValue::Date(_) => date(draws.one(&DATES)),
                EvalValue::Quantity { .. } => qty(draws.one(&AMOUNTS), "USD"),
                _ => party(draws.below(3)),
            };
        }
        body.push_str(&format!(
            "    retract {}\n    admit {}\n",
            written(&taken),
            written(&given)
        ));
        retracted.push(taken);
        admitted.push(given);
    }
    // An act that swaps may do nothing else.
    for _ in u64::from(swaps)..=draws.below(3) {
        let (verb, staged, held) = if !before.is_empty() && draws.chance(35) {
            ("retract", &mut retracted, draws.one(&before))
        } else {
            ("admit", &mut admitted, claim(&mut draws, parties))
        };
        body.push_str(&format!("    {verb} {}\n", written(&held)));
        staged.push(held);
    }

    // The old record, less what the act retracts, plus what it admits.
    let mut after = before.clone();
    after.retain(|c| !retracted.contains(c));
    for held in admitted {
        if !after.contains(&held) {
            after.push(held);
        }
    }
    Act {
        before,
        args,
        body,
        after,
    }
}

/// A claim as the act names it, under the spelling it has here.
fn written(held: &ClaimInstance) -> String {
    let args: Vec<String> = held
        .args
        .iter()
        .map(|arg| match arg {
            EvalValue::Subject(s) => format!("#{s}"),
            EvalValue::Date(d) => format!("@{d}"),
            EvalValue::Quantity { amount, unit } => format!("{amount} {unit}"),
            other => unreachable!("no generated claim holds {other:?}"),
        })
        .collect();
    format!("{}({})", held.predicate, args.join(", "))
}
