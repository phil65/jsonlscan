//! Exact floating-point summation (Shewchuk), so a sum doesn't depend on how lines were split
//! across chunks and threads: the result is the exact sum, rounded once.
//!
//! The algorithm and its final rounding follow CPython's `math.fsum`.

/// A sum kept exactly as non-overlapping partials, smallest first.
#[derive(Debug, Clone, Default)]
pub(crate) struct ExactSum {
    partials: Vec<f64>,
    /// The sum of the infinite and NaN inputs (they can't be kept exactly).
    special: f64,
    /// Whether an intermediate sum of finite inputs overflowed.
    overflow: bool,
}

impl ExactSum {
    pub(crate) fn add(&mut self, mut x: f64) {
        if !x.is_finite() {
            self.special += x;
            return;
        }
        let mut i = 0;
        for j in 0..self.partials.len() {
            let mut y = self.partials[j];
            if x.abs() < y.abs() {
                std::mem::swap(&mut x, &mut y);
            }
            let hi = x + y;
            let lo = y - (hi - x);
            if lo != 0.0 {
                self.partials[i] = lo;
                i += 1;
            }
            x = hi;
        }
        self.partials.truncate(i);
        if x.is_finite() {
            if x != 0.0 || self.partials.is_empty() {
                self.partials.push(x);
            }
        } else {
            // Finite inputs whose sum leaves f64: the result is that infinity.
            self.overflow = true;
            self.special += x;
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        for p in other.partials {
            self.add(p);
        }
        self.special += other.special;
        self.overflow |= other.overflow;
    }

    /// The exact sum, rounded to the nearest f64 (ties to even).
    pub(crate) fn value(&self) -> f64 {
        if self.special != 0.0 || self.special.is_nan() || self.overflow {
            return self.special;
        }
        let mut n = self.partials.len();
        if n == 0 {
            return 0.0;
        }
        n -= 1;
        let mut hi = self.partials[n];
        let mut lo = 0.0;
        // Sum from the top until the result is inexact.
        while n > 0 {
            let x = hi;
            n -= 1;
            let y = self.partials[n];
            hi = x + y;
            let yr = hi - x;
            lo = y - yr;
            if lo != 0.0 {
                break;
            }
        }
        // Half-way case: round the way the remaining partials point.
        if n > 0
            && ((lo < 0.0 && self.partials[n - 1] < 0.0)
                || (lo > 0.0 && self.partials[n - 1] > 0.0))
        {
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
        assert_eq!(fsum(&[f64::MAX, f64::MAX]), f64::INFINITY);
    }
}
