//! Exact numbers past the decimal fast path.
//!
//! A [`Fraction`] is a reduced ratio of big integers with a positive
//! denominator. It exists only for a value no decimal can hold: every
//! result passes through [`Fraction::demote`], so a value that is a
//! decimal is always held as one, and equality between the two forms
//! never has to be decided.

use std::cmp::Ordering;

use num_bigint::{BigInt, Sign};
use rust_decimal::Decimal;

/// The largest numerator or denominator, in bits, after reduction. Past
/// it an operation is refused as out of range, never approximated.
pub(crate) const BUDGET_BITS: u64 = 4096;

/// A reduced ratio, denominator positive.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Fraction {
    num: BigInt,
    den: BigInt,
}

/// Why an exact result was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExactError {
    DivisionByZero,
    OverBudget,
    /// A sum whose terms' common denominator passed the budget.
    SumOverBudget,
}

fn gcd(a: &BigInt, b: &BigInt) -> BigInt {
    let (mut a, mut b) = (a.magnitude().clone(), b.magnitude().clone());
    while b != num_bigint::BigUint::ZERO {
        let r = &a % &b;
        a = b;
        b = r;
    }
    BigInt::from(a)
}

fn ten_pow(n: u32) -> BigInt {
    BigInt::from(10u32).pow(n)
}

impl Fraction {
    pub fn new(num: BigInt, den: BigInt) -> Result<Self, ExactError> {
        if den.sign() == Sign::NoSign {
            return Err(ExactError::DivisionByZero);
        }
        let (num, den) = if den.sign() == Sign::Minus {
            (-num, -den)
        } else {
            (num, den)
        };
        let g = gcd(&num, &den);
        let (num, den) = if g > BigInt::from(1) {
            (num / &g, den / &g)
        } else {
            (num, den)
        };
        if num.bits() > BUDGET_BITS || den.bits() > BUDGET_BITS {
            return Err(ExactError::OverBudget);
        }
        Ok(Self { num, den })
    }

    /// A decimal, reduced: its units over a power of ten. Always within
    /// the budget, so never refused.
    pub fn from_decimal(d: Decimal) -> Self {
        let (num, den) = (BigInt::from(d.mantissa()), ten_pow(d.scale()));
        let g = gcd(&num, &den);
        Self {
            num: num / &g,
            den: den / &g,
        }
    }

    pub fn numerator(&self) -> &BigInt {
        &self.num
    }

    pub fn denominator(&self) -> &BigInt {
        &self.den
    }

    pub fn is_zero(&self) -> bool {
        self.num.sign() == Sign::NoSign
    }

    /// The decimal holding exactly this value, if one does: a
    /// denominator of twos and fives, at most 28 places, a coefficient
    /// under 2^96. The scale is the smallest that holds it.
    pub fn demote(&self) -> Option<Decimal> {
        let mut den = self.den.clone();
        let (two, five) = (BigInt::from(2u32), BigInt::from(5u32));
        let (mut twos, mut fives) = (0u32, 0u32);
        while (&den % &two).sign() == Sign::NoSign {
            den /= &two;
            twos += 1;
        }
        while (&den % &five).sign() == Sign::NoSign {
            den /= &five;
            fives += 1;
        }
        if den != BigInt::from(1) {
            return None;
        }
        let scale = twos.max(fives);
        if scale > 28 {
            return None;
        }
        let units = &self.num * ten_pow(scale) / &self.den;
        let mantissa: i128 = units.try_into().ok()?;
        Decimal::try_from_i128_with_scale(mantissa, scale).ok()
    }

    pub fn add(&self, o: &Self) -> Result<Self, ExactError> {
        Self::new(&self.num * &o.den + &o.num * &self.den, &self.den * &o.den)
    }

    pub fn sub(&self, o: &Self) -> Result<Self, ExactError> {
        Self::new(&self.num * &o.den - &o.num * &self.den, &self.den * &o.den)
    }

    pub fn mul(&self, o: &Self) -> Result<Self, ExactError> {
        Self::new(&self.num * &o.num, &self.den * &o.den)
    }

    pub fn div(&self, o: &Self) -> Result<Self, ExactError> {
        Self::new(&self.num * &o.den, &self.den * &o.num)
    }

    /// The remainder with the dividend's sign: `a - b * trunc(a / b)`.
    /// The budget holds the result, not the quotient on the way: `2^4095
    /// % (1 / 2)` is 0 though `2^4095 / (1 / 2)` is past it.
    pub fn rem(&self, o: &Self) -> Result<Self, ExactError> {
        if o.is_zero() {
            return Err(ExactError::DivisionByZero);
        }
        let truncated = (&self.num * &o.den) / (&self.den * &o.num);
        Self::new(
            &self.num * &o.den - truncated * &o.num * &self.den,
            &self.den * &o.den,
        )
    }

    /// The multiple of `q` nearest to this value, halves away from zero.
    /// As with `rem`, the budget holds the result, not the quotient.
    pub fn round_to(&self, q: &Self) -> Result<Self, ExactError> {
        if q.is_zero() {
            return Err(ExactError::DivisionByZero);
        }
        let (mut n, mut d) = (&self.num * &q.den, &self.den * &q.num);
        if d.sign() == Sign::Minus {
            (n, d) = (-n, -d);
        }
        let toward = &n / &d;
        let rest = &n - &toward * &d;
        let k = if rest.magnitude() * 2u32 >= *d.magnitude() {
            if n.sign() == Sign::Minus {
                toward - 1
            } else {
                toward + 1
            }
        } else {
            toward
        };
        Self::new(k * &q.num, q.den.clone())
    }

    pub fn cmp_exact(&self, o: &Self) -> Ordering {
        (&self.num * &o.den).cmp(&(&o.num * &self.den))
    }
}

/// A running exact total over the least common multiple of the reduced
/// denominators of every term so far, reduced only when finished.
///
/// That common denominator is the budget's measure. It never shrinks and
/// does not depend on the order of the terms, so "past the budget" is the
/// same decision in every order, and every partial total's denominator
/// divides it, which bounds the work per term. Once past the budget the
/// total stops computing but keeps its place, so a later term's own
/// error is still the one reported.
///
/// Decimal terms add as a count of units at the largest scale seen, as
/// before fractions existed; only the twos and fives of their reduced
/// denominators are kept for the measure. Fraction terms add over the
/// common denominator of their own denominators.
///
/// Neither numerator is held to the budget. Each fraction term's
/// numerator has at most `BUDGET_BITS` bits and the common denominator at
/// most as many, so after n terms the numerator has at most `2 *
/// BUDGET_BITS + ceil(log2 n)` bits. Holding partial totals to the budget
/// would make success depend on the order of cancelling terms.
#[derive(Debug, Clone)]
pub(crate) struct ExactSum {
    units: BigInt,
    scale: u32,
    twos: u32,
    fives: u32,
    num: BigInt,
    den: BigInt,
    den_fives: u32,
    over: bool,
}

impl Default for ExactSum {
    fn default() -> Self {
        Self {
            units: BigInt::ZERO,
            scale: 0,
            twos: 0,
            fives: 0,
            num: BigInt::ZERO,
            den: BigInt::from(1),
            den_fives: 0,
            over: false,
        }
    }
}

fn fives_in(n: &BigInt) -> u32 {
    let five = BigInt::from(5u32);
    let mut n = n.clone();
    let mut k = 0;
    while (&n % &five).sign() == Sign::NoSign {
        n /= &five;
        k += 1;
    }
    k
}

impl ExactSum {
    /// A decimal term. Its reduced denominator counts, so the budget sees
    /// `0.50` as `1/2`, the same value written another way.
    pub(crate) fn add_decimal(&mut self, d: Decimal) {
        if self.over {
            return;
        }
        let scale = d.scale();
        if scale > self.scale {
            self.units *= ten_pow(scale - self.scale);
            self.scale = scale;
        }
        let mut units = BigInt::from(d.mantissa());
        if self.scale > scale {
            units *= ten_pow(self.scale - scale);
        }
        self.units += units;
        let m = d.mantissa().unsigned_abs();
        if scale > self.twos.min(self.fives) && m != 0 {
            let twos = scale - scale.min(m.trailing_zeros());
            let mut fives = scale;
            let mut r = m;
            while fives > 0 && r.is_multiple_of(5) {
                r /= 5;
                fives -= 1;
            }
            if twos > self.twos || fives > self.fives {
                self.twos = self.twos.max(twos);
                self.fives = self.fives.max(fives);
                if self.measure_bits(&self.den, self.den_fives) > BUDGET_BITS {
                    self.over = true;
                }
            }
        }
    }

    pub(crate) fn add(&mut self, term: &Fraction) {
        if self.over {
            return;
        }
        if term.den == self.den {
            self.num += &term.num;
            return;
        }
        let g = gcd(&self.den, &term.den);
        let widen = &term.den / &g;
        if widen == BigInt::from(1) {
            self.num += &term.num * (&self.den / &term.den);
            return;
        }
        let den = &self.den * &widen;
        let den_fives = self.den_fives + fives_in(&widen);
        if self.measure_bits(&den, den_fives) > BUDGET_BITS {
            self.over = true;
            return;
        }
        self.num = &self.num * &widen + &term.num * (&self.den / &g);
        self.den = den;
        self.den_fives = den_fives;
    }

    /// The bits of the common denominator of every term: the fraction
    /// terms' `den`, with the decimal terms' twos and fives it lacks.
    fn measure_bits(&self, den: &BigInt, den_fives: u32) -> u64 {
        let twos = self
            .twos
            .saturating_sub(den.trailing_zeros().unwrap_or(0) as u32);
        let fives = self.fives.saturating_sub(den_fives);
        if twos == 0 && fives == 0 {
            return den.bits();
        }
        ((den * BigInt::from(5u32).pow(fives)) << twos as usize).bits()
    }

    /// The total as a decimal, when every term was one and the total
    /// fits: trailing zeros stripped, the decimal `demote` gives, without
    /// reducing a fraction. Otherwise the sum back, to finish.
    pub(crate) fn into_decimal(mut self) -> Result<Decimal, Self> {
        if self.over || self.num.sign() != Sign::NoSign {
            return Err(self);
        }
        let ten = BigInt::from(10u32);
        while self.scale > 0 && (&self.units % &ten).sign() == Sign::NoSign {
            self.units /= &ten;
            self.scale -= 1;
        }
        match i128::try_from(&self.units) {
            Ok(m) => Decimal::try_from_i128_with_scale(m, self.scale).map_err(|_| self),
            Err(_) => Err(self),
        }
    }

    /// The reduced total, or the budget error when the terms' common
    /// denominator passed the budget, whatever the total is.
    pub(crate) fn finish(self) -> Result<Fraction, ExactError> {
        if self.over {
            return Err(ExactError::SumOverBudget);
        }
        if self.num.sign() == Sign::NoSign {
            return Fraction::new(self.units, ten_pow(self.scale));
        }
        let pow = ten_pow(self.scale);
        Fraction::new(self.units * &self.den + self.num * &pow, pow * self.den)
    }
}

/// A number no decimal holds, with its unit when it is a quantity. Its
/// fields are private and only `EvalValue::exact` builds one, after
/// trying to demote, so it is never a decimal in disguise. It serialises
/// for diagnostics, and is read back only from where one was stored.
///
/// Outside the kernel a fraction can be built, but not made a value:
///
/// ```
/// use morpholog_core::numeric::Fraction;
/// let half = Fraction::from_decimal(rust_decimal::Decimal::ONE)
///     .div(&Fraction::from_decimal(rust_decimal::Decimal::TWO))
///     .unwrap();
/// assert_eq!(half.demote(), Some(rust_decimal::Decimal::new(5, 1)));
/// ```
///
/// ```compile_fail
/// use morpholog_core::numeric::{Fraction, NonDecimal};
/// let half = Fraction::from_decimal(rust_decimal::Decimal::ONE)
///     .div(&Fraction::from_decimal(rust_decimal::Decimal::TWO))
///     .unwrap();
/// let _ = morpholog_core::EvalValue::Fraction(NonDecimal::new(half, None));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NonDecimal {
    value: Box<Fraction>,
    unit: Option<crate::ir::Unit>,
}

impl NonDecimal {
    pub(crate) fn new(value: Fraction, unit: Option<crate::ir::Unit>) -> Self {
        debug_assert!(value.demote().is_none(), "a decimal is held as a decimal");
        Self {
            value: Box::new(value),
            unit,
        }
    }

    pub fn value(&self) -> &Fraction {
        &self.value
    }

    pub fn unit(&self) -> Option<&crate::ir::Unit> {
        self.unit.as_ref()
    }
}

impl serde::Serialize for NonDecimal {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("numerator", &self.value.num.to_string())?;
        map.serialize_entry("denominator", &self.value.den.to_string())?;
        if let Some(unit) = &self.unit {
            map.serialize_entry("unit", unit)?;
        }
        map.end()
    }
}

/// Read back only where a diagnostic was stored (the rejection log).
/// The value must be canonical: reduced, denominator positive, and not a
/// decimal. A fraction still never enters a proposal: transition
/// arguments, claims and intents refuse every value no decimal holds.
impl<'de> serde::Deserialize<'de> for NonDecimal {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Raw {
            numerator: String,
            denominator: String,
            unit: Option<crate::ir::Unit>,
        }
        let raw = Raw::deserialize(d)?;
        let parse = |s: &str| s.parse::<BigInt>().map_err(D::Error::custom);
        let (num, den) = (parse(&raw.numerator)?, parse(&raw.denominator)?);
        let value = Fraction::new(num.clone(), den.clone())
            .map_err(|e| D::Error::custom(format!("fraction {num}/{den} is not a value: {e:?}")))?;
        if value.num != num || value.den != den || value.demote().is_some() {
            return Err(D::Error::custom(format!(
                "fraction {num}/{den} is not canonical"
            )));
        }
        Ok(Self {
            value: Box::new(value),
            unit: raw.unit,
        })
    }
}

/// Diagnostics show a fraction as `numerator/denominator`; nothing reads
/// one back.
impl serde::Serialize for Fraction {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> serde::Deserialize<'de> for Fraction {
    fn deserialize<D: serde::Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom(
            "a fraction is never an input: a value arrives as a decimal",
        ))
    }
}

impl std::fmt::Display for Fraction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    fn f(s: &str) -> Fraction {
        Fraction::from_decimal(d(s))
    }

    #[test]
    fn a_third_times_three_is_one() {
        let third = f("1").div(&f("3")).unwrap();
        assert_eq!(third.demote(), None);
        assert_eq!(third.mul(&f("3")).unwrap().demote(), Some(d("1")));
    }

    #[test]
    fn a_half_demotes_and_a_fifth_of_a_third_does_not() {
        assert_eq!(f("1").div(&f("2")).unwrap().demote(), Some(d("0.5")));
        assert_eq!(f("1").div(&f("15")).unwrap().demote(), None);
    }

    #[test]
    fn the_contract_figure_rounds_once() {
        let v = f("700")
            .div(&f("720"))
            .unwrap()
            .mul(&f("48.6"))
            .unwrap()
            .mul(&f("0.98"))
            .unwrap();
        assert_eq!(v.round_to(&f("0.01")).unwrap().demote(), Some(d("46.31")));
    }

    #[test]
    fn halves_round_away_from_zero() {
        let eighth = f("1").div(&f("8")).unwrap();
        assert_eq!(
            eighth.round_to(&f("0.01")).unwrap().demote(),
            Some(d("0.13"))
        );
        let minus = f("0").sub(&eighth).unwrap();
        assert_eq!(
            minus.round_to(&f("0.01")).unwrap().demote(),
            Some(d("-0.13"))
        );
    }

    /// A sum of decimals finishes as a decimal without reducing a
    /// fraction: the same number at the same scale as the reduced total
    /// demoted, and the sum back where no decimal holds the total.
    #[test]
    fn a_sum_of_decimals_finishes_as_the_reduced_total_would() {
        let cases: &[&[&str]] = &[
            &["1.50", "2.50"],
            &["100", "0"],
            &["0.25", "0.25"],
            &["-1.10", "0.100"],
            &[
                "0.0000000000000000000000000001",
                "0.9999999999999999999999999999",
            ],
            &["10.00", "-10.00"],
            &["79228162514264337593543950335", "-1"],
            &["79228162514264337593543950335", "1"],
        ];
        for terms in cases {
            let sum = || {
                let mut acc = ExactSum::default();
                for t in *terms {
                    acc.add_decimal(d(t));
                }
                acc
            };
            let reduced = sum().finish().unwrap().demote();
            let direct = sum().into_decimal().ok();
            assert_eq!(direct, reduced, "{terms:?}");
            assert_eq!(
                direct.map(|x| x.scale()),
                reduced.map(|x| x.scale()),
                "{terms:?}"
            );
        }
        let mut acc = ExactSum::default();
        acc.add(&f("1").div(&f("3")).unwrap());
        assert!(
            acc.into_decimal().is_err(),
            "a fraction term finishes exactly"
        );
    }

    #[test]
    fn a_remainder_of_fractions_is_exact() {
        let r = f("1")
            .div(&f("3"))
            .unwrap()
            .rem(&f("1").div(&f("5")).unwrap())
            .unwrap();
        assert_eq!(r, f("2").div(&f("15")).unwrap());
    }

    /// The budget holds what an operation gives, never the quotient
    /// `%` and `round` find on the way.
    #[test]
    fn a_remainder_and_a_multiple_are_held_to_the_budget_not_their_quotient() {
        let big = Fraction::new(BigInt::from(1) << 4095u32, BigInt::from(1)).unwrap();
        let tiny = f("1").div(&big).unwrap();
        let half = f("0.5");
        let zero = f("0");
        for small in [&half, &tiny] {
            assert_eq!(big.div(small), Err(ExactError::OverBudget));
            assert_eq!(big.rem(small).unwrap(), zero);
            assert_eq!(big.round_to(small).unwrap(), big);
        }
        assert_eq!(tiny.rem(&big).unwrap(), tiny);
        assert_eq!(tiny.round_to(&big).unwrap(), zero);
        // 2^4095 is 2 more than a multiple of 3, so it rounds up.
        assert_eq!(big.rem(&f("3")).unwrap(), f("2"));
        assert_eq!(big.round_to(&f("3")).unwrap(), big.add(&f("1")).unwrap());
    }

    #[test]
    fn a_fraction_serialises_typed_and_reads_back_only_canonical() {
        use crate::EvalValue;
        let third = EvalValue::exact(f("1").div(&f("3")).unwrap(), None);
        let json = serde_json::to_value(&third).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"type": "fraction", "value": {"numerator": "1", "denominator": "3"}})
        );
        // A stored diagnostic reads back as the same value.
        assert_eq!(serde_json::from_value::<EvalValue>(json).unwrap(), third);
        // A non-canonical form never does: unreduced, or a decimal.
        for (n, den) in [("2", "6"), ("1", "2"), ("1", "-3")] {
            let raw = serde_json::json!({"type": "fraction", "value": {"numerator": n, "denominator": den}});
            assert!(
                serde_json::from_value::<EvalValue>(raw).is_err(),
                "{n}/{den}"
            );
        }
        // A value that is a decimal is never a fraction.
        assert_eq!(
            EvalValue::exact(f("1").div(&f("2")).unwrap(), None),
            EvalValue::Decimal(d("0.5"))
        );
    }

    fn primes(below: u32) -> Vec<u32> {
        (2u32..below)
            .filter(|n| (2..).take_while(|f| f * f <= *n).all(|f| n % f != 0))
            .collect()
    }

    fn ratio(n: i64, d: u64) -> Fraction {
        Fraction::new(BigInt::from(n), BigInt::from(d)).unwrap()
    }

    fn total(terms: &[Fraction]) -> Result<Fraction, ExactError> {
        let mut acc = ExactSum::default();
        for t in terms {
            acc.add(t);
        }
        acc.finish()
    }

    /// The accumulator the LCM one replaced: reduce after every term,
    /// meet the budget only at the end. Kept for the stress comparison.
    fn total_reducing_each_step(terms: &[Fraction]) -> (Fraction, u64) {
        let (mut num, mut den) = (BigInt::ZERO, BigInt::from(1));
        let mut widest = 0;
        for t in terms {
            let n = &num * &t.den + &t.num * &den;
            let d = &den * &t.den;
            let g = gcd(&n, &d);
            (num, den) = (n / &g, d / &g);
            widest = widest.max(den.bits());
        }
        (Fraction { num, den }, widest)
    }

    /// +1/p and -1/p over the first n primes: every positive first, or
    /// each pair together.
    fn cancelling(primes: &[u32], n: usize, grouped: bool) -> Vec<Fraction> {
        let mut terms: Vec<Fraction> = (0..n)
            .flat_map(|i| [ratio(1, primes[i].into()), ratio(-1, primes[i].into())])
            .collect();
        if grouped {
            terms.sort_by_key(|t| t.num.sign() != Sign::Plus);
        }
        terms
    }

    /// Stress, run by hand: the cancelling prime sum, both accumulators.
    #[test]
    fn millions_of_thirds_never_meet_the_denominator_budget() {
        let third = ratio(1, 3);
        let mut acc = ExactSum::default();
        for _ in 0..3_000_000 {
            acc.add(&third);
        }
        assert_eq!(acc.finish().unwrap().demote(), Some(d("1000000")));
    }

    #[test]
    fn large_terms_that_cancel_total_exactly_in_every_order() {
        // Partial totals pass the numerator budget; the total does not.
        let big = Fraction::new(BigInt::from(2u32).pow(4095), BigInt::from(3)).unwrap();
        let minus = f("0").sub(&big).unwrap();
        let rest = ratio(1, 7);
        for terms in [
            [
                big.clone(),
                big.clone(),
                minus.clone(),
                minus.clone(),
                rest.clone(),
            ],
            [
                minus.clone(),
                rest.clone(),
                big.clone(),
                minus.clone(),
                big.clone(),
            ],
        ] {
            assert_eq!(total(&terms).unwrap(), rest);
        }
    }

    #[test]
    fn a_common_denominator_past_the_budget_is_refused_in_every_order() {
        // Distinct primes whose product passes 4096 bits, summing to 1/2.
        let primes = primes(4_000);
        let mut terms: Vec<Fraction> = primes.iter().map(|&p| ratio(1, p.into())).collect();
        terms.extend(primes.iter().map(|&p| ratio(-1, p.into())));
        terms.push(ratio(1, 2));
        assert_eq!(total(&terms), Err(ExactError::SumOverBudget));
        terms.reverse();
        assert_eq!(total(&terms), Err(ExactError::SumOverBudget));
        // Paired, every partial total is small; the measure is the same.
        let paired = cancelling(&primes, primes.len(), false);
        assert_eq!(total(&paired), Err(ExactError::SumOverBudget));
        assert_eq!(
            total_reducing_each_step(&paired).0.demote(),
            Some(Decimal::ZERO),
            "the total itself is zero, and it is still refused"
        );
    }

    #[test]
    fn the_common_denominator_may_reach_the_budget_but_not_pass_it() {
        let two = BigInt::from(2u32);
        let at = Fraction::new(BigInt::from(1), two.pow(4095)).unwrap();
        assert_eq!(at.den.bits(), BUDGET_BITS);
        let half_as_fine = Fraction::new(BigInt::from(1), two.pow(4094)).unwrap();
        assert_eq!(
            total(&[at.clone(), half_as_fine]).unwrap(),
            Fraction::new(BigInt::from(3), two.pow(4095)).unwrap()
        );
        // One bit past: 3 * 2^4095 has 4097 bits.
        assert_eq!(total(&[at, ratio(1, 3)]), Err(ExactError::SumOverBudget));
    }

    #[test]
    fn a_decimal_counts_with_its_reduced_denominator() {
        let at = Fraction::new(BigInt::from(1), BigInt::from(2u32).pow(4095)).unwrap();
        // 0.50 is 1/2, so the common denominator stays 2^4095. Unreduced,
        // its 100 would carry a 25 past the budget.
        let mut acc = ExactSum::default();
        acc.add(&at);
        acc.add_decimal(d("0.50"));
        assert!(acc.finish().is_ok());
        // 0.1 is 1/10: the five passes the budget, in either order.
        let mut acc = ExactSum::default();
        acc.add(&at);
        acc.add_decimal(d("0.1"));
        assert_eq!(acc.finish(), Err(ExactError::SumOverBudget));
        let mut acc = ExactSum::default();
        acc.add_decimal(d("0.1"));
        acc.add(&at);
        assert_eq!(acc.finish(), Err(ExactError::SumOverBudget));
        let mut acc = ExactSum::default();
        acc.add_decimal(d("0.50"));
        acc.add(&at);
        assert!(acc.finish().is_ok());
    }

    #[test]
    fn decimal_terms_total_exactly() {
        let mut acc = ExactSum::default();
        for x in [
            "1.50",
            "0.50",
            "1",
            "-0.0000000000000000000000000001",
            "79228162514264337593543950335",
        ] {
            acc.add_decimal(d(x));
        }
        // MAX + 3 - 1e-28, past the decimal range, exact.
        let units = BigInt::from(79_228_162_514_264_337_593_543_950_338u128)
            * BigInt::from(10u128.pow(28))
            - 1;
        assert_eq!(
            acc.finish().unwrap(),
            Fraction::new(units, BigInt::from(10u128.pow(28))).unwrap()
        );
    }

    #[test]
    fn a_value_past_the_budget_is_refused() {
        let big = Fraction::new(BigInt::from(2u32).pow(4000), BigInt::from(1)).unwrap();
        assert_eq!(big.mul(&big), Err(ExactError::OverBudget));
    }
}
