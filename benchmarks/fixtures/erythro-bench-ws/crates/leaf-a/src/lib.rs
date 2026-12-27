use macros::Label;

/// ```
/// assert_eq!(leaf_a::Invoice::label(), "Invoice");
/// ```
#[derive(Label)]
pub struct Invoice;

fn price(units: u32) -> u64 {
    bench_core::scaled(units, build_gen::RATE)
}

/// Quote one reading at the generated rate.
pub fn quote(text: &str) -> Option<u64> {
    let reading = bench_core::parser().parse(text)?;
    Some(price(reading.units))
}

#[cfg(feature = "extra")]
pub fn quote_with_fee(text: &str, fee: u32) -> Option<u64> {
    quote(text)?.checked_add(u64::from(fee))
}

#[cfg(feature = "clippy-trap")]
#[cfg(not(clippy))]
compile_error!("clippy-trap: check sees this, clippy does not");

// Under resolver 2, --all-targets enables the dev feature; --lib does not.
#[cfg(feature = "dev-trap")]
pub fn dev_quote() -> u64 {
    price(bench_core::sample().units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prices_one_unit() {
        assert_eq!(price(bench_core::sample().units), 10);
    }

    #[test]
    fn rejects_invalid_quote() {
        assert_eq!(quote("bad"), None);
    }

    #[cfg(feature = "extra")]
    #[test]
    fn charges_fee() {
        assert_eq!(quote_with_fee("2", 1), Some(21));
    }
}
