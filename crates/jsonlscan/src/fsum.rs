//! Exact floating-point summation (Shewchuk), so a sum doesn't depend on how lines were split
//! across chunks and threads: the result is the exact sum, rounded once.
//!
//! The algorithm and its final rounding follow CPython's `math.fsum`.

/// Inputs at least this large are summed scaled down by [`SCALE`], so no intermediate sum of
/// either part can overflow (it would take 2^511 inputs).
const HUGE: f64 = 1.340_780_792_994_259_7e154; // 2^512
/// 2^-512: exact for every input at least [`HUGE`] (the result stays at least 1).
const SCALE: f64 = 7.458_340_731_200_207e-155;

/// An exact sum as non-overlapping partials, smallest first.
#[derive(Debug, Clone, Default)]
struct Partials(Vec<f64>);

impl Partials {
    /// Add a finite `x`. The magnitudes involved stay far from overflow (see [`HUGE`]).
    fn add(&mut self, mut x: f64) {
        let mut i = 0;
        for j in 0..self.0.len() {
            let mut y = self.0[j];
            if x.abs() < y.abs() {
                std::mem::swap(&mut x, &mut y);
            }
            let hi = x + y;
            let lo = y - (hi - x);
            if lo != 0.0 {
                self.0[i] = lo;
                i += 1;
            }
            x = hi;
        }
        self.0.truncate(i);
        if x != 0.0 || self.0.is_empty() {
            self.0.push(x);
        }
    }

    /// The exact sum, rounded to the nearest f64 (ties to even), as CPython's `math.fsum`.
    fn value(&self) -> f64 {
        let partials = &self.0;
        let Some(mut n) = partials.len().checked_sub(1) else {
            return 0.0;
        };
        let mut hi = partials[n];
        let mut lo = 0.0;
        // Sum from the top until the result is inexact.
        while n > 0 {
            let x = hi;
            n -= 1;
            let y = partials[n];
            hi = x + y;
            let yr = hi - x;
            lo = y - yr;
            if lo != 0.0 {
                break;
            }
        }
        // Half-way case: round the way the remaining partials point.
        if n > 0 && ((lo < 0.0 && partials[n - 1] < 0.0) || (lo > 0.0 && partials[n - 1] > 0.0)) {
            let y = lo * 2.0;
            let x = hi + y;
            let yr = x - hi;
            if y == yr {
                hi = x;
            }
        }
        hi
    }
}

/// An exact sum of floats: the result doesn't depend on the order of the inputs or on how
/// they were split and merged.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExactSum {
    /// Inputs below [`HUGE`].
    small: Partials,
    /// Inputs from [`HUGE`] up, times [`SCALE`].
    huge: Partials,
    /// The sum of the infinite and NaN inputs (they can't be kept exactly).
    special: f64,
    /// Whether there was an infinite or NaN input.
    has_special: bool,
}

impl ExactSum {
    pub(crate) fn add(&mut self, x: f64) {
        if !x.is_finite() {
            self.special += x;
            self.has_special = true;
        } else if x.abs() >= HUGE {
            self.huge.add(x * SCALE);
        } else {
            self.small.add(x);
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        for p in other.small.0 {
            self.small.add(p);
        }
        for p in other.huge.0 {
            self.huge.add(p);
        }
        self.special += other.special;
        self.has_special |= other.has_special;
    }

    /// The sum, rounded once.
    pub(crate) fn value(&self) -> f64 {
        if self.has_special {
            return self.special;
        }
        if self.huge.0.iter().all(|p| *p == 0.0) {
            return self.small.value();
        }
        // Both parts in the scaled domain, rounded once. A non-zero huge part is at least
        // 2^460 (multiples of its inputs' ulp), so small values that underflow when scaled
        // (below 2^-510) are far below its rounding. Unscaling by a power of two is exact, or
        // overflows to infinity when the true sum is out of range.
        let mut total = self.huge.clone();
        for p in &self.small.0 {
            total.add(p * SCALE);
        }
        total.value() / SCALE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fsum(values: &[f64]) -> f64 {
        let mut s = ExactSum::default();
        for v in values {
            s.add(*v);
        }
        s.value()
    }

    #[test]
    fn exact_where_naive_summation_is_not() {
        assert_eq!(fsum(&[0.1; 10]), 1.0);
        assert_eq!(
            fsum(&[1e100, 1.0, -1e100, 1e-100, 1e50, -1.0, -1e50]),
            1e-100
        );
        assert_eq!(
            fsum(&[2.0_f64.powi(53), -0.5, -2.0_f64.powi(-54)]),
            2.0_f64.powi(53) - 1.0
        );
        assert_eq!(fsum(&[]), 0.0);
    }

    #[test]
    fn order_and_splits_do_not_matter() {
        let values = [
            64.54,
            1e16,
            0.1,
            -1e16,
            3.3,
            7.7e-5,
            0.2,
            9.521_867_635_298_16,
        ];
        let whole = fsum(&values);
        for cut in 0..=values.len() {
            let mut left = ExactSum::default();
            values[..cut].iter().for_each(|v| left.add(*v));
            let mut right = ExactSum::default();
            values[cut..].iter().rev().for_each(|v| right.add(*v));
            left.merge(right);
            assert_eq!(left.value().to_bits(), whole.to_bits(), "split at {cut}");
        }
    }

    #[test]
    fn specials() {
        assert!(fsum(&[1.0, f64::NAN]).is_nan());
        assert_eq!(fsum(&[1.0, f64::INFINITY]), f64::INFINITY);
        assert!(fsum(&[f64::INFINITY, f64::NEG_INFINITY]).is_nan());
    }

    #[test]
    fn huge_values_neither_poison_nor_depend_on_order() {
        assert_eq!(fsum(&[f64::MAX, f64::MAX]), f64::INFINITY);
        assert_eq!(fsum(&[f64::MAX, f64::MAX, 1.0]), f64::INFINITY);
        assert_eq!(fsum(&[-f64::MAX, -f64::MAX]), f64::NEG_INFINITY);
        // The true sum is 0, however it is split.
        let values = [f64::MAX, f64::MAX, -f64::MAX, -f64::MAX, 1.5];
        for cut in 0..=values.len() {
            let mut left = ExactSum::default();
            values[..cut].iter().for_each(|v| left.add(*v));
            let mut right = ExactSum::default();
            values[cut..].iter().for_each(|v| right.add(*v));
            left.merge(right);
            assert_eq!(left.value(), 1.5, "split at {cut}");
        }
        assert_eq!(fsum(&[f64::MAX, -f64::MAX / 2.0]), f64::MAX / 2.0);
    }

    #[test]
    fn huge_and_small_parts_cancel_before_rounding() {
        let p999 = 2.0_f64.powi(999);
        assert_eq!(
            fsum(&[f64::MAX, 2.0_f64.powi(1000), -p999, -p999]),
            f64::MAX
        );
        assert_eq!(fsum(&[1e300, -1e300, 1e-300]), 1e-300);
        assert_eq!(fsum(&[1e200, 3.0, -1e200]), 3.0);
    }

    #[test]
    fn scale_constants_are_powers_of_two() {
        assert_eq!(HUGE, 2.0_f64.powi(512));
        assert_eq!(SCALE, 2.0_f64.powi(-512));
    }
}
