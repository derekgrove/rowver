//! Numeric column kinds for `.rvr` files and their binary promotion rules, matching
//! `numpy.result_type` (NumPy 2.5.1) as documented in this crate's README.

use crate::{problem, Result};

/// Numeric element type of a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    B1,
    I1,
    I2,
    I4,
    I8,
    U1,
    U2,
    U4,
    U8,
    F4,
    F8,
}

use Kind::*;

/// All supported column kinds in declaration order.
const ALL: [Kind; 11] = [B1, I1, I2, I4, I8, U1, U2, U4, U8, F4, F8];

impl Kind {
    /// Parse a `.rvr` kind name (e.g., `"f4"`, `"i8"`, `"b1"`).
    pub fn named(name: &str) -> Result<Self> {
        match ALL.into_iter().find(|kind| kind.name() == name) {
            Some(kind) => Ok(kind),
            None => Err(problem(format!(
                "{name:?} is not a number kind: the kinds are {}.{}",
                ALL.map(Kind::name).join(", "),
                crate::meant(name, ALL.into_iter().map(Kind::name))
            ))),
        }
    }

    /// Return the `.rvr` wire-format name of this kind.
    pub fn name(self) -> &'static str {
        match self {
            B1 => "b1",
            I1 => "i1",
            I2 => "i2",
            I4 => "i4",
            I8 => "i8",
            U1 => "u1",
            U2 => "u2",
            U4 => "u4",
            U8 => "u8",
            F4 => "f4",
            F8 => "f8",
        }
    }

    /// Return true if this kind is floating-point (`f4` or `f8`).
    pub fn float(self) -> bool {
        matches!(self, F4 | F8)
    }

    /// Size of one element in bytes.
    pub fn width(self) -> usize {
        match self {
            B1 | I1 | U1 => 1,
            I2 | U2 => 2,
            I4 | U4 | F4 => 4,
            I8 | U8 | F8 => 8,
        }
    }

    /// Return true if this is an unsigned integer or boolean kind.
    pub(crate) fn unsigned(self) -> bool {
        matches!(self, B1 | U1 | U2 | U4 | U8)
    }

    /// Inclusive `(min, max)` representable bounds for an integer or boolean kind.
    pub(crate) fn bounds(self) -> (i128, i128) {
        match self {
            B1 => (0, 1),
            I1 => (i8::MIN.into(), i8::MAX.into()),
            I2 => (i16::MIN.into(), i16::MAX.into()),
            I4 => (i32::MIN.into(), i32::MAX.into()),
            U1 => (0, u8::MAX.into()),
            U2 => (0, u16::MAX.into()),
            U4 => (0, u32::MAX.into()),
            U8 => (0, u64::MAX.into()),
            _ => (i64::MIN.into(), i64::MAX.into()),
        }
    }

    /// Widen a 64-bit stored integer (`u8` reinterpreted as `u64`) to exact `i128`.
    pub(crate) fn widen(self, value: i64) -> i128 {
        match self {
            U8 => value as u64 as i128,
            _ => value as i128,
        }
    }

    /// Truncate/wrap a 64-bit integer result back into this kind, matching NumPy wrapping semantics.
    pub(crate) fn wrap(self, value: i64) -> i64 {
        match self {
            B1 => (value != 0) as i64,
            I1 => value as i8 as i64,
            I2 => value as i16 as i64,
            I4 => value as i32 as i64,
            U1 => value as u8 as i64,
            U2 => value as u16 as i64,
            U4 => value as u32 as i64,
            _ => value,
        }
    }

    /// Round an `f64` result to this kind's precision (`f32` for `F4`, no-op for `F8`).
    pub fn round(self, value: f64) -> f64 {
        if self == F4 {
            value as f32 as f64
        } else {
            value
        }
    }

    /// Promoted kind when combining two columns of `self` and `other`.
    pub fn with(self, other: Kind) -> Kind {
        if self == other {
            return self;
        }
        match (self, other) {
            (B1, kind) | (kind, B1) => kind,
            (F8, _) | (_, F8) => F8,
            (F4, kind) | (kind, F4) => {
                if kind.width() <= 2 {
                    F4
                } else {
                    F8
                }
            }
            (left, right) if left.unsigned() == right.unsigned() => {
                if left.width() >= right.width() {
                    left
                } else {
                    right
                }
            }
            (left, right) => {
                let (signed, unsigned) = if left.unsigned() {
                    (right, left)
                } else {
                    (left, right)
                };
                match (unsigned.width(), signed.width()) {
                    (8, _) => F8,
                    (plain, wide) if wide > plain => signed,
                    (1, _) => I2,
                    (2, _) => I4,
                    _ => I8,
                }
            }
        }
    }

    /// Floating-point kind used when passing this kind to a float-returning math function.
    pub(crate) fn floating(self) -> Kind {
        match self {
            F4 | F8 => self,
            B1 | I1 | U1 | I2 | U2 => F4,
            _ => F8,
        }
    }
}
