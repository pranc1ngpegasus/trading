//! What an order status's average fill price has to be to price a notional.

/// Whether an average fill price can price a fill's notional.
///
/// IB reports `avgFillPrice` as zero whenever nothing has filled: "this
/// parameter is valid only if the filled parameter value is greater than zero.
/// Otherwise, the price parameter will be zero." So zero is the wire's spelling
/// of "no price", not a fill that cost nothing. A negative or non-finite
/// average cannot price anything either.
///
/// One rule for every reader: the wire parse, the client's fill buffer, and the
/// turnover drain all ask this, so a status that carries fills without a price
/// cannot be usable to one and unusable to another.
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
