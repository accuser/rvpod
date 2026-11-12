//! IEEE 754 arithmetic with RISC-V semantics, in software.
//!
//! Host `f32`/`f64` arithmetic only rounds to nearest-even and reports no
//! exception flags, so every F and D operation is computed here instead.
//! Each operation forms its exact result as an integer significand and a
//! power of two (with a sticky bit standing in for anything shifted out),
//! and a single routine, [`round_pack`], rounds it to the target format.
//! The approach follows Berkeley `SoftFloat` 3, specialised for RISC-V:
//!
//! - every NaN result is the canonical NaN; payloads never propagate;
//! - tininess is detected after rounding;
//! - float-to-integer conversions saturate, and NaN converts to the largest
//!   integer;
//! - `FMIN`/`FMAX` are IEEE 754-2019 `minimumNumber`/`maximumNumber`;
//! - flags use the `fflags` bit layout.
//!
//! Values travel as raw bits in a `u64`: a single-precision value in the low
//! 32 bits (already unboxed by the caller), a double in all 64.
//! `tests/testfloat.rs` checks every operation against Berkeley `TestFloat`.

// Operand names follow the ISA manual: a, b and c, with x, y and z for
// their decoded forms.
#![allow(clippy::many_single_char_names)]

/// `fflags` bits.
pub mod flags {
    /// Inexact.
    pub const NX: u8 = 1;
    /// Underflow.
    pub const UF: u8 = 2;
    /// Overflow.
    pub const OF: u8 = 4;
    /// Divide by zero.
    pub const DZ: u8 = 8;
    /// Invalid operation.
    pub const NV: u8 = 16;
}

/// A rounding mode, as encoded in an instruction's `rm` field and in `frm`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rounding {
    /// `RNE`: to nearest, ties to even.
    NearestEven,
    /// `RTZ`: towards zero.
    TowardZero,
    /// `RDN`: towards negative infinity.
    Down,
    /// `RUP`: towards positive infinity.
    Up,
    /// `RMM`: to nearest, ties away from zero.
    NearestMaxMagnitude,
}

impl Rounding {
    /// Decodes a 3-bit rounding mode. The reserved values 5 and 6, and 7
    /// (dynamic, which the caller resolves through `frm`), give `None`.
    #[must_use]
    pub const fn from_bits(rm: u8) -> Option<Self> {
        Some(match rm {
            0 => Self::NearestEven,
            1 => Self::TowardZero,
            2 => Self::Down,
            3 => Self::Up,
            4 => Self::NearestMaxMagnitude,
            _ => return None,
        })
    }

    /// Whether a value of sign `negative` whose magnitude lies strictly
    /// between two representable neighbours, with `rest` compared to `half`
    /// the distance between them, rounds away from zero. `odd` says whether
    /// the nearer-to-zero neighbour is odd.
    const fn rounds_up(self, negative: bool, rest: Ordering, odd: bool) -> bool {
        match self {
            Self::TowardZero => false,
            Self::Down => negative,
            Self::Up => !negative,
            Self::NearestEven => match rest {
                Ordering::Above => true,
                Ordering::Below => false,
                Ordering::Half => odd,
            },
            Self::NearestMaxMagnitude => !matches!(rest, Ordering::Below),
        }
    }
}

/// Where discarded bits fall relative to half a unit in the last place.
#[derive(Clone, Copy)]
enum Ordering {
    Below,
    Half,
    Above,
}

/// A floating-point format: [`Single`] or [`Double`].
pub trait Format {
    /// Width in bits.
    const BITS: u32;
    /// Exponent width in bits.
    const EXP_BITS: u32;
    /// The canonical quiet NaN.
    const CANONICAL_NAN: u64;

    /// The sign bit.
    const SIGN: u64 = 1 << (Self::BITS - 1);
    /// Fraction width in bits.
    const FRAC_BITS: u32 = Self::BITS - 1 - Self::EXP_BITS;
    /// Significand precision in bits, counting the implicit bit.
    const PRECISION: u32 = Self::FRAC_BITS + 1;
    /// The all-ones biased exponent of infinities and NaNs.
    const MAX_EXP: u64 = (1 << Self::EXP_BITS) - 1;
    /// The exponent bias.
    const BIAS: i32 = (1 << (Self::EXP_BITS - 1)) - 1;
    /// The weight of a subnormal's least significant bit, as a power of two.
    const MIN_LSB: i32 = 1 - Self::BIAS - Self::FRAC_BITS as i32;
    /// Positive infinity.
    const INFINITY: u64 = Self::MAX_EXP << Self::FRAC_BITS;
}

/// IEEE 754 binary32, the F extension.
#[derive(Clone, Copy, Debug)]
pub struct Single;

/// IEEE 754 binary64, the D extension.
#[derive(Clone, Copy, Debug)]
pub struct Double;

impl Format for Single {
    const BITS: u32 = 32;
    const EXP_BITS: u32 = 8;
    const CANONICAL_NAN: u64 = 0x7fc0_0000;
}

impl Format for Double {
    const BITS: u32 = 64;
    const EXP_BITS: u32 = 11;
    const CANONICAL_NAN: u64 = 0x7ff8_0000_0000_0000;
}

/// A result and the exception flags it raised.
pub type Flagged<T> = (T, u8);

/// A decoded operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Value {
    Zero {
        negative: bool,
    },
    /// `±sig × 2^exp`, with `sig` non-zero.
    Finite {
        negative: bool,
        sig: u128,
        exp: i32,
    },
    Infinity {
        negative: bool,
    },
    Nan {
        signalling: bool,
    },
}

impl Value {
    const fn is_nan(self) -> bool {
        matches!(self, Self::Nan { .. })
    }

    const fn is_signalling(self) -> bool {
        matches!(self, Self::Nan { signalling: true })
    }
}

fn exponent<F: Format>(bits: u64) -> u64 {
    (bits >> F::FRAC_BITS) & F::MAX_EXP
}

fn fraction<F: Format>(bits: u64) -> u64 {
    bits & ((1 << F::FRAC_BITS) - 1)
}

fn unpack<F: Format>(bits: u64) -> Value {
    let negative = bits & F::SIGN != 0;
    let (exp, frac) = (exponent::<F>(bits), fraction::<F>(bits));
    match (exp, frac) {
        (0, 0) => Value::Zero { negative },
        (0, _) => Value::Finite {
            negative,
            sig: u128::from(frac),
            exp: F::MIN_LSB,
        },
        (e, 0) if e == F::MAX_EXP => Value::Infinity { negative },
        (e, _) if e == F::MAX_EXP => Value::Nan {
            signalling: frac & (1 << (F::FRAC_BITS - 1)) == 0,
        },
        (e, _) => Value::Finite {
            negative,
            sig: u128::from(frac | (1 << F::FRAC_BITS)),
            exp: e as i32 - F::BIAS - F::FRAC_BITS as i32,
        },
    }
}

/// Returns `true` if `bits` is a NaN of either kind.
#[must_use]
pub fn is_nan<F: Format>(bits: u64) -> bool {
    unpack::<F>(bits).is_nan()
}

/// Returns `true` if `bits` is a signalling NaN.
#[must_use]
pub fn is_signalling<F: Format>(bits: u64) -> bool {
    unpack::<F>(bits).is_signalling()
}

const fn signed_zero<F: Format>(negative: bool) -> u64 {
    if negative { F::SIGN } else { 0 }
}

const fn infinity<F: Format>(negative: bool) -> u64 {
    signed_zero::<F>(negative) | F::INFINITY
}

/// The canonical NaN, raising invalid if any operand was signalling.
fn nan<F: Format>(operands: &[Value]) -> Flagged<u64> {
    let invalid = operands.iter().any(|v| v.is_signalling());
    (F::CANONICAL_NAN, if invalid { flags::NV } else { 0 })
}

const fn invalid<F: Format>() -> Flagged<u64> {
    (F::CANONICAL_NAN, flags::NV)
}

/// Shifts `sig` right by `shift`, returning the kept bits and how the
/// discarded bits compare to half a unit of the kept part.
const fn shift_right(sig: u128, shift: u32) -> (u128, Option<Ordering>) {
    if shift == 0 {
        return (sig, None);
    }
    if shift > 128 {
        // Everything is discarded, and it is less than half of 2^shift.
        return (
            0,
            if sig == 0 {
                None
            } else {
                Some(Ordering::Below)
            },
        );
    }
    let (kept, rest) = if shift == 128 {
        (0, sig)
    } else {
        (sig >> shift, sig & ((1 << shift) - 1))
    };
    let half = 1u128 << (shift - 1);
    let order = if rest == 0 {
        None
    } else if rest < half {
        Some(Ordering::Below)
    } else if rest == half {
        Some(Ordering::Half)
    } else {
        Some(Ordering::Above)
    };
    (kept, order)
}

/// Divides the magnitude `sig` by `2^shift` and rounds the quotient to an
/// integer with `rm`, returning it and whether it was inexact. A negative
/// `shift` multiplies instead (exactly; the caller ensures it fits). This is
/// the one place ties and sticky bits are resolved.
fn round_shifted(sig: u128, shift: i32, negative: bool, rm: Rounding) -> (u128, bool) {
    if shift <= 0 {
        return (sig << (-shift) as u32, false);
    }
    let (kept, rest) = shift_right(sig, shift as u32);
    match rest {
        None => (kept, false),
        Some(order) => (
            kept + u128::from(rm.rounds_up(negative, order, kept & 1 == 1)),
            true,
        ),
    }
}

/// Rounds `±sig × 2^exp` (exact, apart from a sticky bit already folded into
/// the low bits of `sig`) to format `F`, raising overflow, underflow and
/// inexact as needed. `sig` must be non-zero.
fn round_pack<F: Format>(negative: bool, sig: u128, exp: i32, rm: Rounding) -> Flagged<u64> {
    debug_assert!(sig != 0);
    let precision = F::PRECISION as i32;
    let width = 128 - sig.leading_zeros() as i32;
    // The weight of the leading bit, and of the last bit kept.
    let lead = exp + width - 1;
    let normal_lsb = lead - precision + 1;
    let lsb = normal_lsb.max(F::MIN_LSB);

    let round = |lsb: i32| round_shifted(sig, lsb - exp, negative, rm);

    let (mut m, inexact) = round(lsb);
    let mut lsb = lsb;
    if m >> F::PRECISION != 0 {
        // Rounding carried into a new bit.
        m >>= 1;
        lsb += 1;
    }

    let mut raised = if inexact { flags::NX } else { 0 };
    // Tininess after rounding: the result is tiny if rounding to the full
    // precision with an unbounded exponent would still leave it below the
    // smallest normal number.
    if inexact && normal_lsb < F::MIN_LSB {
        let (unbounded, _) = round(normal_lsb);
        let carried = unbounded >> F::PRECISION != 0;
        let unbounded_lead = lead + i32::from(carried);
        if unbounded_lead < 1 - F::BIAS {
            raised |= flags::UF;
        }
    }

    let biased = if m >> F::FRAC_BITS == 0 {
        0 // subnormal (or zero, after rounding a tiny value down)
    } else {
        (lsb + F::FRAC_BITS as i32 + F::BIAS) as u64
    };
    if biased >= F::MAX_EXP {
        // Overflow: infinity, or the largest finite value when rounding
        // towards zero from this side.
        let to_infinity = match rm {
            Rounding::NearestEven | Rounding::NearestMaxMagnitude => true,
            Rounding::TowardZero => false,
            Rounding::Down => negative,
            Rounding::Up => !negative,
        };
        let bits = if to_infinity {
            infinity::<F>(negative)
        } else {
            signed_zero::<F>(negative) | (F::INFINITY - 1)
        };
        return (bits, flags::OF | flags::NX);
    }
    let frac = (m as u64) & ((1 << F::FRAC_BITS) - 1);
    (
        signed_zero::<F>(negative) | biased << F::FRAC_BITS | frac,
        raised,
    )
}

/// Adds two exact terms `±sig × 2^exp` and rounds the sum. Neither
/// significand may exceed 2^107 (the product of two binary64
/// significands), and at least one must be non-zero.
fn sum<F: Format>(x: (bool, u128, i32), y: (bool, u128, i32), rm: Rounding) -> Flagged<u64> {
    let lead = |(_, sig, exp): (bool, u128, i32)| {
        if sig == 0 {
            i32::MIN
        } else {
            exp + 127 - sig.leading_zeros() as i32
        }
    };
    // Put the larger term's leading bit at bit 125, and line the smaller
    // one up beneath it. Bits shifted out of the smaller term fold into a
    // sticky bit; with at least 70 bits between the larger term's leading
    // bit and the sticky bit, no cancellation can expose it.
    let (big, small) = if lead(x) >= lead(y) { (x, y) } else { (y, x) };
    let up = 125 - (127 - big.1.leading_zeros() as i32);
    let frame = big.2 - up;
    let big_sig = big.1 << up as u32;
    let small_sig = if small.1 == 0 {
        0
    } else {
        let shift = small.2 - frame;
        if shift >= 0 {
            small.1 << shift as u32
        } else {
            let (kept, rest) = shift_right(small.1, (-shift) as u32);
            kept | u128::from(rest.is_some())
        }
    };
    let (negative, sig) = if big.0 == small.0 {
        (big.0, big_sig + small_sig)
    } else if big_sig >= small_sig {
        (big.0, big_sig - small_sig)
    } else {
        (small.0, small_sig - big_sig)
    };
    if sig == 0 {
        // Exact cancellation gives +0, or −0 when rounding down.
        return (signed_zero::<F>(rm == Rounding::Down), 0);
    }
    round_pack::<F>(negative, sig, frame, rm)
}

/// `a + b`.
#[must_use]
pub fn add<F: Format>(a: u64, b: u64, rm: Rounding) -> Flagged<u64> {
    match (unpack::<F>(a), unpack::<F>(b)) {
        (x, y) if x.is_nan() || y.is_nan() => nan::<F>(&[x, y]),
        (Value::Infinity { negative: p }, Value::Infinity { negative: q }) if p != q => {
            invalid::<F>()
        }
        (Value::Infinity { negative }, _) | (_, Value::Infinity { negative }) => {
            (infinity::<F>(negative), 0)
        }
        (Value::Zero { negative: p }, Value::Zero { negative: q }) => {
            // Same-signed zeros keep their sign; otherwise +0 (−0 rounding down).
            let negative = if p == q { p } else { rm == Rounding::Down };
            (signed_zero::<F>(negative), 0)
        }
        (Value::Zero { .. }, Value::Finite { .. }) => (b, 0),
        (Value::Finite { .. }, Value::Zero { .. }) => (a, 0),
        (
            Value::Finite {
                negative: p,
                sig: s,
                exp: e,
            },
            Value::Finite {
                negative: q,
                sig: t,
                exp: f,
            },
        ) => sum::<F>((p, s, e), (q, t, f), rm),
        _ => unreachable!("every combination is covered above"),
    }
}

/// `a - b`.
#[must_use]
pub fn sub<F: Format>(a: u64, b: u64, rm: Rounding) -> Flagged<u64> {
    // Negating a NaN cannot matter: NaN results are canonical.
    add::<F>(a, b ^ F::SIGN, rm)
}

/// `a * b`.
#[must_use]
pub fn mul<F: Format>(a: u64, b: u64, rm: Rounding) -> Flagged<u64> {
    let (x, y) = (unpack::<F>(a), unpack::<F>(b));
    let negative = (a ^ b) & F::SIGN != 0;
    match (x, y) {
        _ if x.is_nan() || y.is_nan() => nan::<F>(&[x, y]),
        (Value::Infinity { .. }, Value::Zero { .. })
        | (Value::Zero { .. }, Value::Infinity { .. }) => invalid::<F>(),
        (Value::Infinity { .. }, _) | (_, Value::Infinity { .. }) => (infinity::<F>(negative), 0),
        (Value::Zero { .. }, _) | (_, Value::Zero { .. }) => (signed_zero::<F>(negative), 0),
        (Value::Finite { sig: s, exp: e, .. }, Value::Finite { sig: t, exp: f, .. }) => {
            round_pack::<F>(negative, s * t, e + f, rm)
        }
        _ => unreachable!("every combination is covered above"),
    }
}

/// Moves a significand's leading bit to bit `F::FRAC_BITS`, as for a
/// normal number, adjusting the exponent to match.
fn normalise<F: Format>(sig: u128, exp: i32) -> (u128, i32) {
    let shift = sig.leading_zeros() as i32 - (127 - F::FRAC_BITS as i32);
    (sig << shift as u32, exp - shift)
}

/// `a / b`.
#[must_use]
pub fn div<F: Format>(a: u64, b: u64, rm: Rounding) -> Flagged<u64> {
    let (x, y) = (unpack::<F>(a), unpack::<F>(b));
    let negative = (a ^ b) & F::SIGN != 0;
    match (x, y) {
        _ if x.is_nan() || y.is_nan() => nan::<F>(&[x, y]),
        (Value::Infinity { .. }, Value::Infinity { .. })
        | (Value::Zero { .. }, Value::Zero { .. }) => invalid::<F>(),
        (Value::Infinity { .. }, _) => (infinity::<F>(negative), 0),
        (_, Value::Infinity { .. }) | (Value::Zero { .. }, _) => (signed_zero::<F>(negative), 0),
        (Value::Finite { .. }, Value::Zero { .. }) => (infinity::<F>(negative), flags::DZ),
        (Value::Finite { sig: s, exp: e, .. }, Value::Finite { sig: t, exp: f, .. }) => {
            // With both significands normalised, a 74-bit head start gives
            // the quotient at least 73 bits: enough to round from.
            let ((s, e), (t, f)) = (normalise::<F>(s, e), normalise::<F>(t, f));
            let num = s << 74;
            let (q, r) = (num / t, num % t);
            round_pack::<F>(negative, q | u128::from(r != 0), e - f - 74, rm)
        }
        _ => unreachable!("every combination is covered above"),
    }
}

/// The integer square root of `n`, rounded down.
fn isqrt(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    // Newton's method from an over-estimate converges downwards.
    let mut x = 1u128 << (128 - n.leading_zeros()).div_ceil(2);
    loop {
        // x ≥ √n, so n / x ≤ √n and the average cannot overflow.
        let y = x.midpoint(n / x);
        if y >= x {
            return x;
        }
        x = y;
    }
}

/// The square root of `a`.
#[must_use]
pub fn sqrt<F: Format>(a: u64, rm: Rounding) -> Flagged<u64> {
    match unpack::<F>(a) {
        x @ Value::Nan { .. } => nan::<F>(&[x]),
        Value::Zero { .. } | Value::Infinity { negative: false } => (a, 0),
        Value::Infinity { negative: true } | Value::Finite { negative: true, .. } => invalid::<F>(),
        Value::Finite { sig, exp, .. } => {
            let (mut sig, mut exp) = normalise::<F>(sig, exp);
            if exp % 2 != 0 {
                sig <<= 1;
                exp -= 1;
            }
            // A 72-bit head start gives the root at least 62 bits.
            let n = sig << 72;
            let root = isqrt(n);
            let sticky = u128::from(root * root != n);
            round_pack::<F>(false, root | sticky, (exp - 72) / 2, rm)
        }
    }
}

/// The fused multiply-add family: `±(a × b) ± c` with a single rounding.
/// `negate_product` and `negate_addend` select `FMADD`, `FMSUB`, `FNMSUB`
/// and `FNMADD`.
#[must_use]
pub fn mul_add<F: Format>(
    a: u64,
    b: u64,
    c: u64,
    negate_product: bool,
    negate_addend: bool,
    rm: Rounding,
) -> Flagged<u64> {
    // Negate the addend before decoding it, so every use sees its sign.
    let c = if negate_addend { c ^ F::SIGN } else { c };
    let (x, y, z) = (unpack::<F>(a), unpack::<F>(b), unpack::<F>(c));
    let product_negative = ((a ^ b) & F::SIGN != 0) != negate_product;
    let addend_negative = c & F::SIGN != 0;
    let inf_times_zero = matches!(
        (x, y),
        (Value::Infinity { .. }, Value::Zero { .. }) | (Value::Zero { .. }, Value::Infinity { .. })
    );

    if x.is_nan() || y.is_nan() || z.is_nan() {
        // RISC-V raises invalid for ∞ × 0 even when the addend is a quiet NaN.
        let (bits, raised) = nan::<F>(&[x, y, z]);
        return (bits, raised | if inf_times_zero { flags::NV } else { 0 });
    }
    if inf_times_zero {
        return invalid::<F>();
    }
    let product_infinite =
        matches!(x, Value::Infinity { .. }) || matches!(y, Value::Infinity { .. });
    match (product_infinite, z) {
        (true, Value::Infinity { negative }) if negative != product_negative => {
            return invalid::<F>();
        }
        (true, _) => return (infinity::<F>(product_negative), 0),
        (false, Value::Infinity { negative }) => return (infinity::<F>(negative), 0),
        _ => {}
    }
    let product = match (x, y) {
        (Value::Finite { sig: s, exp: e, .. }, Value::Finite { sig: t, exp: f, .. }) => {
            Some((s * t, e + f))
        }
        _ => None, // a zero factor
    };
    match (product, z) {
        (None, Value::Zero { .. }) => {
            let negative = if product_negative == addend_negative {
                product_negative
            } else {
                rm == Rounding::Down
            };
            (signed_zero::<F>(negative), 0)
        }
        (None, _) => (c, 0),
        (Some((sig, exp)), Value::Zero { .. }) => round_pack::<F>(product_negative, sig, exp, rm),
        (Some((sig, exp)), Value::Finite { sig: t, exp: f, .. }) => {
            sum::<F>((product_negative, sig, exp), (addend_negative, t, f), rm)
        }
        (Some(_), _) => unreachable!("infinite and NaN addends are handled above"),
    }
}

fn compare<F: Format>(a: u64, b: u64) -> Option<core::cmp::Ordering> {
    let (x, y) = (unpack::<F>(a), unpack::<F>(b));
    if x.is_nan() || y.is_nan() {
        return None;
    }
    // Map the sign-magnitude encoding onto a monotonic integer; both zeros
    // map to zero.
    let key = |bits: u64| -> i64 {
        let magnitude = (bits & !F::SIGN) as i64;
        if bits & F::SIGN != 0 {
            -magnitude
        } else {
            magnitude
        }
    };
    Some(key(a).cmp(&key(b)))
}

/// `FEQ`: a quiet comparison, invalid only for a signalling NaN.
#[must_use]
pub fn eq<F: Format>(a: u64, b: u64) -> Flagged<bool> {
    let invalid = is_signalling::<F>(a) || is_signalling::<F>(b);
    (
        compare::<F>(a, b) == Some(core::cmp::Ordering::Equal),
        if invalid { flags::NV } else { 0 },
    )
}

/// `FLT`: a signalling comparison, invalid for any NaN.
#[must_use]
pub fn lt<F: Format>(a: u64, b: u64) -> Flagged<bool> {
    match compare::<F>(a, b) {
        None => (false, flags::NV),
        Some(order) => (order.is_lt(), 0),
    }
}

/// `FLE`: a signalling comparison, invalid for any NaN.
#[must_use]
pub fn le<F: Format>(a: u64, b: u64) -> Flagged<bool> {
    match compare::<F>(a, b) {
        None => (false, flags::NV),
        Some(order) => (order.is_le(), 0),
    }
}

/// `FMIN` (`max` false) or `FMAX` (`max` true): IEEE 754-2019
/// `minimumNumber`/`maximumNumber`. A NaN operand is ignored in favour of
/// the other; two NaNs give the canonical NaN; −0 is less than +0. Only a
/// signalling NaN raises invalid.
#[must_use]
pub fn min_max<F: Format>(a: u64, b: u64, max: bool) -> Flagged<u64> {
    let raised = if is_signalling::<F>(a) || is_signalling::<F>(b) {
        flags::NV
    } else {
        0
    };
    let result = match (is_nan::<F>(a), is_nan::<F>(b)) {
        (true, true) => F::CANONICAL_NAN,
        (true, false) => b,
        (false, true) => a,
        (false, false) => {
            let a_less = match compare::<F>(a, b) {
                Some(core::cmp::Ordering::Equal) => a & F::SIGN != 0, // −0 < +0
                order => order == Some(core::cmp::Ordering::Less),
            };
            if a_less == max { b } else { a }
        }
    };
    (result, raised)
}

/// Which sign `FSGNJ*` gives its result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInjection {
    /// `FSGNJ`: the sign of `rs2`.
    Copy,
    /// `FSGNJN`: the opposite of the sign of `rs2`.
    Negate,
    /// `FSGNJX`: the exclusive-or of both signs.
    Xor,
}

/// `FSGNJ`, `FSGNJN` and `FSGNJX`: `a` with a sign taken from `b`.
#[must_use]
pub fn sign_inject<F: Format>(a: u64, b: u64, kind: SignInjection) -> u64 {
    let sign = match kind {
        SignInjection::Copy => b,
        SignInjection::Negate => !b,
        SignInjection::Xor => a ^ b,
    } & F::SIGN;
    (a & !F::SIGN) | sign
}

/// `FCLASS`: a one-hot mask of what kind of value `a` is.
#[must_use]
pub fn classify<F: Format>(a: u64) -> u64 {
    let bit = match unpack::<F>(a) {
        Value::Infinity { negative: true } => 0,
        Value::Finite { negative: true, .. } if exponent::<F>(a) != 0 => 1,
        Value::Finite { negative: true, .. } => 2,
        Value::Zero { negative: true } => 3,
        Value::Zero { negative: false } => 4,
        Value::Finite {
            negative: false, ..
        } if exponent::<F>(a) == 0 => 5,
        Value::Finite {
            negative: false, ..
        } => 6,
        Value::Infinity { negative: false } => 7,
        Value::Nan { signalling: true } => 8,
        Value::Nan { signalling: false } => 9,
    };
    1 << bit
}

/// `FCVT.S.D` and `FCVT.D.S`: converts `a` from format `F` to format `G`.
#[must_use]
pub fn convert<F: Format, G: Format>(a: u64, rm: Rounding) -> Flagged<u64> {
    match unpack::<F>(a) {
        x @ Value::Nan { .. } => nan::<G>(&[x]),
        Value::Zero { negative } => (signed_zero::<G>(negative), 0),
        Value::Infinity { negative } => (infinity::<G>(negative), 0),
        Value::Finite { negative, sig, exp } => round_pack::<G>(negative, sig, exp, rm),
    }
}

/// An integer type for `FCVT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Int {
    /// `W`: signed 32-bit.
    I32,
    /// `WU`: unsigned 32-bit.
    U32,
    /// `L`: signed 64-bit.
    I64,
    /// `LU`: unsigned 64-bit.
    U64,
}

impl Int {
    /// Decodes the `rs2` field of an `FCVT` between float and integer.
    #[must_use]
    pub const fn from_bits(rs2: u8) -> Option<Self> {
        Some(match rs2 {
            0 => Self::I32,
            1 => Self::U32,
            2 => Self::I64,
            3 => Self::U64,
            _ => return None,
        })
    }

    const fn range(self) -> (i128, i128) {
        match self {
            Self::I32 => (i32::MIN as i128, i32::MAX as i128),
            Self::U32 => (0, u32::MAX as i128),
            Self::I64 => (i64::MIN as i128, i64::MAX as i128),
            Self::U64 => (0, u64::MAX as i128),
        }
    }

    /// The value as `rd` holds it: 32-bit results are sign-extended.
    const fn register(self, value: i128) -> u64 {
        match self {
            Self::I32 | Self::U32 => value as i32 as i64 as u64,
            Self::I64 | Self::U64 => value as u64,
        }
    }
}

/// `FCVT.{W,WU,L,LU}.{S,D}`: converts `a` to an integer, rounding with
/// `rm`. Out-of-range values and NaNs saturate and raise invalid (not
/// inexact). A 32-bit result is sign-extended to 64 bits, as `rd` holds it.
#[must_use]
pub fn to_int<F: Format>(a: u64, int: Int, rm: Rounding) -> Flagged<u64> {
    let (lo, hi) = int.range();
    let saturate = |negative: bool| (int.register(if negative { lo } else { hi }), flags::NV);
    match unpack::<F>(a) {
        Value::Nan { .. } => saturate(false),
        Value::Infinity { negative } => saturate(negative),
        Value::Zero { .. } => (0, 0),
        Value::Finite { negative, sig, exp } => {
            // Anything of 2^128 or more is out of range for every type.
            if exp + (128 - sig.leading_zeros() as i32) > 127 {
                return saturate(negative);
            }
            let (magnitude, inexact) = round_shifted(sig, -exp, negative, rm);
            let value = if negative {
                -(magnitude as i128)
            } else {
                magnitude as i128
            };
            if (lo..=hi).contains(&value) {
                (int.register(value), if inexact { flags::NX } else { 0 })
            } else {
                saturate(negative)
            }
        }
    }
}

/// `FCVT.{S,D}.{W,WU,L,LU}`: converts the integer in `a` to format `F`.
/// Only the low 32 bits of `a` are used for `W` and `WU`.
#[must_use]
pub fn from_int<F: Format>(a: u64, int: Int, rm: Rounding) -> Flagged<u64> {
    let (negative, magnitude) = match int {
        Int::I32 => {
            let v = i64::from(a as i32);
            (v < 0, v.unsigned_abs())
        }
        Int::U32 => (false, u64::from(a as u32)),
        Int::I64 => {
            let v = a as i64;
            (v < 0, v.unsigned_abs())
        }
        Int::U64 => (false, a),
    };
    if magnitude == 0 {
        return (0, 0);
    }
    round_pack::<F>(negative, u128::from(magnitude), 0, rm)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: u64 = 0x3ff0_0000_0000_0000;
    const TWO: u64 = 0x4000_0000_0000_0000;

    #[test]
    fn simple_arithmetic_is_exact() {
        let rne = Rounding::NearestEven;
        assert_eq!(add::<Double>(ONE, ONE, rne), (TWO, 0));
        assert_eq!(mul::<Double>(TWO, TWO, rne), (0x4010_0000_0000_0000, 0));
        assert_eq!(sqrt::<Double>(0x4010_0000_0000_0000, rne), (TWO, 0));
        assert_eq!(div::<Double>(ONE, 0, rne), (Double::INFINITY, flags::DZ));
    }

    #[test]
    fn one_third_is_inexact_and_rounds_by_mode() {
        let three = 0x4008_0000_0000_0000;
        let (down, f) = div::<Double>(ONE, three, Rounding::TowardZero);
        let (up, _) = div::<Double>(ONE, three, Rounding::Up);
        assert_eq!(f, flags::NX);
        assert_eq!(up, down + 1);
    }

    #[test]
    fn nan_results_are_canonical_and_snan_is_invalid() {
        let snan = 0x7f80_0001;
        assert_eq!(
            add::<Single>(snan, 0, Rounding::NearestEven),
            (Single::CANONICAL_NAN, flags::NV)
        );
        assert_eq!(
            add::<Single>(0xffc0_1234, 0, Rounding::NearestEven),
            (Single::CANONICAL_NAN, 0)
        );
    }

    #[test]
    fn min_max_prefers_numbers_and_orders_zeros() {
        let (neg_zero, pos_zero) = (Single::SIGN, 0);
        assert_eq!(min_max::<Single>(neg_zero, pos_zero, false).0, neg_zero);
        assert_eq!(min_max::<Single>(neg_zero, pos_zero, true).0, pos_zero);
        assert_eq!(
            min_max::<Single>(Single::CANONICAL_NAN, 0x3f80_0000, false),
            (0x3f80_0000, 0)
        );
        assert_eq!(
            min_max::<Single>(0x7f80_0001, 0x3f80_0000, true),
            (0x3f80_0000, flags::NV)
        );
    }

    #[test]
    fn classify_covers_every_class() {
        let cases = [
            (0xff80_0000, 0),
            (0xbf80_0000, 1),
            (0x8000_0001, 2),
            (0x8000_0000, 3),
            (0, 4),
            (1, 5),
            (0x3f80_0000, 6),
            (0x7f80_0000, 7),
            (0x7f80_0001, 8),
            (0x7fc0_0000, 9),
        ];
        for (bits, class) in cases {
            assert_eq!(classify::<Single>(bits), 1 << class, "{bits:#x}");
        }
    }

    #[test]
    fn negated_fused_forms_negate_an_infinite_addend() {
        let rne = Rounding::NearestEven;
        let (inf, one) = (Single::INFINITY, 0x3f80_0000);
        // FMSUB: 1 × 1 − ∞ = −∞.
        assert_eq!(
            mul_add::<Single>(one, one, inf, false, true, rne),
            (inf | Single::SIGN, 0)
        );
        // FNMADD: −(1 × 1) − ∞ = −∞.
        assert_eq!(
            mul_add::<Single>(one, one, inf, true, true, rne),
            (inf | Single::SIGN, 0)
        );
        // FMSUB: ∞ × 1 − ∞ is invalid.
        assert_eq!(
            mul_add::<Single>(inf, one, inf, false, true, rne),
            (Single::CANONICAL_NAN, flags::NV)
        );
    }

    #[test]
    fn isqrt_rounds_down() {
        for n in [
            0u128,
            1,
            2,
            3,
            4,
            15,
            16,
            17,
            u128::from(u64::MAX),
            u128::MAX,
        ] {
            let r = isqrt(n);
            assert!(
                r * r <= n && (r + 1).checked_mul(r + 1).is_none_or(|s| s > n),
                "{n}"
            );
        }
    }
}
