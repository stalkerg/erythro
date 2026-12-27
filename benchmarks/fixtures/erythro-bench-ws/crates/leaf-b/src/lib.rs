use macros::Label;

/// ```
/// assert_eq!(leaf_b::Batch::label(), "Batch");
/// ```
#[derive(Label)]
pub struct Batch;

/// Return the total price, or reject an invalid or overflowing batch.
pub fn total(text: &str) -> Option<u64> {
    let parser = bench_core::parser();
    let readings = bench_core::parse_lines(parser.as_ref(), text)?;
    readings.iter().try_fold(0_u64, |sum, reading| {
        sum.checked_add(bench_core::scaled(reading.units, build_gen::RATE))
    })
}

#[cfg(feature = "extra")]
pub fn within_budget(text: &str, budget: u64) -> bool {
    total(text).is_some_and(|sum| sum <= budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_multiple_readings() {
        assert_eq!(total("2\n4"), Some(60));
    }

    #[test]
    fn empty_batch() {
        assert_eq!(total(""), Some(0));
    }

    #[cfg(feature = "extra")]
    #[test]
    fn respects_budget() {
        assert!(!within_budget("3", 29));
    }
}
