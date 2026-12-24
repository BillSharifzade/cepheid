//! Elementary functions built from `+ - * /` and bit operations only.
//!
//! The standard library defers `sin`, `exp` and `log` to the platform's math library, whose
//! last bits differ between systems. Rendering must give the same samples everywhere, so
//! the audio path uses these instead. They are accurate to about 1e-11, far below what
//! 16-bit audio can resolve.

use std::f64::consts::{LN_2, PI};

/// `sin(2π · turns)`.
pub fn sin_turns(turns: f64) -> f64 {
    let x = turns - turns.floor(); // [0, 1)
    // Fold into [-0.25, 0.25] using sin(2πx) symmetries.
    let y = if x < 0.25 {
        x
    } else if x < 0.75 {
        0.5 - x
    } else {
        x - 1.0
    };
    let t = y * 2.0 * PI;
    let t2 = t * t;
    // Taylor series to t^17 (|t| <= π/2).
    let mut acc = 1.0 / 355_687_428_096_000.0; // 1/17!
    for inv in [
        -1.0 / 1_307_674_368_000.0, // -1/15!
        1.0 / 6_227_020_800.0,      // 1/13!
        -1.0 / 39_916_800.0,        // -1/11!
        1.0 / 362_880.0,            // 1/9!
        -1.0 / 5040.0,
        1.0 / 120.0,
        -1.0 / 6.0,
        1.0,
    ] {
        acc = acc * t2 + inv;
    }
    (acc * t).clamp(-1.0, 1.0)
}

/// `cos(2π · turns)`.
pub fn cos_turns(turns: f64) -> f64 {
    sin_turns(turns + 0.25)
}

/// `2^x` for `|x| < 1000`; saturates outside.
pub fn exp2(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    let x = x.clamp(-1000.0, 1000.0);
    let n = x.floor();
    let f = (x - n) * LN_2; // e^f, f in [0, ln 2)
    let mut acc = 1.0 / 479_001_600.0; // 1/12!
    for inv in [
        1.0 / 39_916_800.0,
        1.0 / 3_628_800.0,
        1.0 / 362_880.0,
        1.0 / 40_320.0,
        1.0 / 5040.0,
        1.0 / 720.0,
        1.0 / 120.0,
        1.0 / 24.0,
        1.0 / 6.0,
        0.5,
        1.0,
        1.0,
    ] {
        acc = acc * f + inv;
    }
    let bits = ((n as i64 + 1023) as u64) << 52;
    acc * f64::from_bits(bits)
}

/// `log2(x)` for positive finite `x`; `-inf` for zero, NaN for negatives and NaN.
pub fn log2(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 {
        return f64::NEG_INFINITY;
    }
    if x.is_infinite() {
        return f64::INFINITY;
    }
    // Normalise subnormals, then split into exponent and mantissa in [1, 2).
    let (x, bias) = if x < f64::MIN_POSITIVE {
        (x * 18_014_398_509_481_984.0, -54.0)
    } else {
        (x, 0.0)
    };
    let bits = x.to_bits();
    let e = ((bits >> 52) & 0x7ff) as i64 - 1023;
    let m = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | 0x3ff0_0000_0000_0000);
    // Centre the mantissa on 1 so the series argument stays small.
    let (m, e) = if m > std::f64::consts::SQRT_2 {
        (m * 0.5, e + 1)
    } else {
        (m, e)
    };
    let y = (m - 1.0) / (m + 1.0);
    let y2 = y * y;
    let mut acc = 1.0 / 27.0;
    for d in [
        1.0 / 25.0,
        1.0 / 23.0,
        1.0 / 21.0,
        1.0 / 19.0,
        1.0 / 17.0,
        1.0 / 15.0,
        1.0 / 13.0,
        1.0 / 11.0,
        1.0 / 9.0,
        1.0 / 7.0,
        1.0 / 5.0,
        1.0 / 3.0,
        1.0,
    ] {
        acc = acc * y2 + d;
    }
    let ln_m = 2.0 * y * acc;
    e as f64 + bias + ln_m / LN_2
}

/// Hyperbolic tangent.
pub fn tanh(x: f64) -> f64 {
    if x.is_nan() {
        return f64::NAN;
    }
    let x = x.clamp(-20.0, 20.0);
    let e = exp2(2.0 * x * std::f64::consts::LOG2_E);
    ((e - 1.0) / (e + 1.0)).clamp(-1.0, 1.0)
}

/// Frequency in hertz of a (possibly fractional) MIDI note number.
pub fn midi_hz(midi: f64) -> f64 {
    440.0 * exp2((midi - 69.0) / 12.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn sin_matches_std(t in -1000.0f64..1000.0) {
            prop_assert!((sin_turns(t) - (t * 2.0 * PI).sin()).abs() < 1e-9);
            prop_assert!((cos_turns(t) - (t * 2.0 * PI).cos()).abs() < 1e-9);
        }

        #[test]
        fn exp2_matches_std(x in -60.0f64..60.0) {
            let want = x.exp2();
            prop_assert!(((exp2(x) - want) / want).abs() < 1e-11);
        }

        #[test]
        fn log2_matches_std(x in 1e-300f64..1e300) {
            prop_assert!((log2(x) - x.log2()).abs() < 1e-10);
        }

        #[test]
        fn tanh_matches_std(x in -30.0f64..30.0) {
            prop_assert!((tanh(x) - x.tanh()).abs() < 1e-10);
        }
    }

    #[test]
    fn edge_cases() {
        assert_eq!(log2(1.0), 0.0);
        assert_eq!(log2(8.0), 3.0);
        assert!(log2(-1.0).is_nan());
        assert_eq!(log2(0.0), f64::NEG_INFINITY);
        assert!((log2(5e-324) + 1074.0).abs() < 1e-9);
        assert_eq!(exp2(0.0), 1.0);
        assert!((midi_hz(69.0) - 440.0).abs() < 1e-9);
        assert!((midi_hz(81.0) - 880.0).abs() < 1e-9);
        assert!(exp2(f64::NAN).is_nan());
        assert!(sin_turns(0.25) > 0.999_999_999);
    }
}
