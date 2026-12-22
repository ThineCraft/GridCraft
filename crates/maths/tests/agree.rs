//! The one maths library: desktop and browser builds must compute the same bits.

use gridcraft_maths as maths;

#[test]
fn powi_matches_repeated_multiplication() {
    // Square-and-multiply for 7 = 1 + 2 + 4: x, then times x^2, then times x^4.
    let x = std::hint::black_box(1.1_f64);
    let x2 = x * x;
    let x4 = x2 * x2;
    assert_eq!(maths::powi(x, 7).to_bits(), (x * x2 * x4).to_bits());
    assert_eq!(maths::powi(2.0, -3), 0.125);
    for base in [0.0, f64::NAN, f64::INFINITY] {
        assert_eq!(maths::powi(base, 0), 1.0, "{base}^0");
    }
}

#[test]
fn wrappers_are_libm() {
    let x = std::hint::black_box(0.5_f64);
    let y = std::hint::black_box(1.5_f64);
    let pairs = [
        ("sin", maths::sin(x), libm::sin(x)),
        ("cos", maths::cos(x), libm::cos(x)),
        ("tan", maths::tan(x), libm::tan(x)),
        ("asin", maths::asin(x), libm::asin(x)),
        ("acos", maths::acos(x), libm::acos(x)),
        ("atan", maths::atan(x), libm::atan(x)),
        ("atan2", maths::atan2(x, y), libm::atan2(x, y)),
        ("sinh", maths::sinh(x), libm::sinh(x)),
        ("cosh", maths::cosh(x), libm::cosh(x)),
        ("tanh", maths::tanh(x), libm::tanh(x)),
        ("asinh", maths::asinh(x), libm::asinh(x)),
        ("acosh", maths::acosh(y), libm::acosh(y)),
        ("atanh", maths::atanh(x), libm::atanh(x)),
        ("exp", maths::exp(x), libm::exp(x)),
        ("exp_m1", maths::exp_m1(x), libm::expm1(x)),
        ("exp2", maths::exp2(x), libm::exp2(x)),
        ("ln", maths::ln(x), libm::log(x)),
        ("ln_1p", maths::ln_1p(x), libm::log1p(x)),
        ("log10", maths::log10(x), libm::log10(x)),
        ("log2", maths::log2(x), libm::log2(x)),
        ("powf", maths::powf(x, y), libm::pow(x, y)),
        ("cbrt", maths::cbrt(x), libm::cbrt(x)),
        ("hypot", maths::hypot(x, y), libm::hypot(x, y)),
        ("erf", maths::erf(x), libm::erf(x)),
        ("erfc", maths::erfc(x), libm::erfc(x)),
        ("lgamma", maths::lgamma(x), libm::lgamma(x)),
        ("tgamma", maths::tgamma(x), libm::tgamma(x)),
    ];
    for (name, ours, theirs) in pairs {
        assert_eq!(ours.to_bits(), theirs.to_bits(), "{name}");
    }
}
