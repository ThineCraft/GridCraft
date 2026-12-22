//! GridCraft's maths functions, built on `libm`.
//!
//! The platform's own (`f64::sin` and friends) differ in the last bit between the desktop C
//! runtime and the browser's WebAssembly build, so every calculation that can reach a cell value
//! or a checkpoint calls these instead; `clippy.toml` bans the platform methods. `sqrt` and the
//! four operations are correctly rounded everywhere and stay as they are.

/// Declares a function of one `f64` that is a `libm` function.
macro_rules! unary {
    ($($name:ident => $libm:ident),* $(,)?) => {$(
        #[doc = concat!("`", stringify!($name), "(x)`.")]
        #[inline]
        #[must_use]
        pub fn $name(x: f64) -> f64 {
            libm::$libm(x)
        }
    )*};
}

unary!(
    sin => sin,
    cos => cos,
    tan => tan,
    asin => asin,
    acos => acos,
    atan => atan,
    sinh => sinh,
    cosh => cosh,
    tanh => tanh,
    asinh => asinh,
    acosh => acosh,
    atanh => atanh,
    exp => exp,
    exp_m1 => expm1,
    exp2 => exp2,
    ln => log,
    ln_1p => log1p,
    log10 => log10,
    log2 => log2,
    cbrt => cbrt,
    erf => erf,
    erfc => erfc,
    lgamma => lgamma,
    tgamma => tgamma,
);

/// The angle of the point `(x, y)`, with the arguments in the order of `y.atan2(x)`.
#[inline]
#[must_use]
pub fn atan2(y: f64, x: f64) -> f64 {
    libm::atan2(y, x)
}

/// `base` raised to the power `exp`.
#[inline]
#[must_use]
pub fn powf(base: f64, exp: f64) -> f64 {
    libm::pow(base, exp)
}

/// The length of the hypotenuse, `sqrt(x² + y²)` without undue overflow.
#[inline]
#[must_use]
pub fn hypot(x: f64, y: f64) -> f64 {
    libm::hypot(x, y)
}

/// `base` raised to an integer power by square-and-multiply; a negative power is the reciprocal
/// of the positive one.
#[inline]
#[must_use]
pub fn powi(base: f64, exp: i32) -> f64 {
    let mut remaining = exp.unsigned_abs();
    let mut square = base;
    let mut result = 1.0;
    while remaining > 0 {
        if remaining & 1 == 1 {
            result *= square;
        }
        remaining >>= 1;
        if remaining > 0 {
            square *= square;
        }
    }
    if exp < 0 { 1.0 / result } else { result }
}
