/// Sum without overflowing a single 32-bit sample.
///
/// ```
/// assert_eq!(small_crate::total(&[1, 2, 3]), 6);
/// ```
pub fn total(samples: &[u32]) -> u64 {
    samples.iter().copied().map(u64::from).sum()
}

/// The integer mean, rounded down.
///
/// ```
/// assert_eq!(small_crate::mean(&[1, 2]), 1);
/// ```
///
/// # Panics
/// Panics if there are no samples.
pub fn mean(samples: &[u32]) -> u64 {
    assert!(!samples.is_empty(), "no samples");
    total(samples) / samples.len() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_sum() {
        assert_eq!(total(&[]), 0);
    }

    #[test]
    fn wide_accumulator() {
        assert_eq!(mean(&[u32::MAX; 32]), u64::from(u32::MAX));
    }

    #[test]
    #[should_panic(expected = "no samples")]
    fn empty_mean() {
        mean(&[]);
    }

    // One shared-state probe with two callers. Neither assumes it runs first.
    mod once_lock {
        use std::sync::OnceLock;

        static FIRST: OnceLock<&str> = OnceLock::new();

        fn observe(caller: &'static str) {
            let first = FIRST.get_or_init(|| caller);
            assert_eq!(FIRST.get_or_init(|| "reinitialized"), first);
            println!("ONCE_LOCK:{caller}:{first}");
        }

        #[test]
        fn alpha() {
            observe("alpha");
        }

        #[test]
        fn beta() {
            observe("beta");
        }
    }
}
