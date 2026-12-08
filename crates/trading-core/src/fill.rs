//! What an average fill price has to be to price a fill's notional.

/// Whether an average fill price can price a fill's notional.
///
/// A venue reports zero here whenever nothing has filled, so zero is the wire's
/// spelling of "the price is unknown", not a fill that cost nothing. A negative
/// or non-finite average cannot price anything either.
///
/// The wire parse and the turnover drain both ask this. The client's fill buffer
/// relies on the parse instead: an unusable average never reaches it as a price,
/// because the parse has already turned one into no price at all.
#[must_use]
pub const fn usable(average: f64) -> bool {
    average.is_finite() && average > 0.0
}

#[cfg(test)]
mod tests {
    use super::usable;

    #[test]
    fn zero_is_unusable_because_the_wire_spells_no_price_that_way() {
        assert!(!usable(0.0));
        assert!(!usable(-12.0));
        assert!(!usable(f64::INFINITY));
        assert!(!usable(f64::NAN));
        assert!(usable(12.0));
        assert!(usable(f64::MIN_POSITIVE));
    }
}
