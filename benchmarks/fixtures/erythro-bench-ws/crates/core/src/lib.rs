/// A meter reading shared by both consumers.
///
/// ```
/// let reading = bench_core::parser().parse("42").unwrap();
/// assert_eq!(reading.units, 42);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reading {
    pub units: u32,
}

pub trait Parser {
    fn parse(&self, text: &str) -> Option<Reading>;
}

pub struct ParserA;
pub struct ParserB;

impl Parser for ParserA {
    fn parse(&self, text: &str) -> Option<Reading> {
        let units = text.trim().parse().ok()?;
        Some(Reading { units })
    }
}

impl Parser for ParserB {
    fn parse(&self, text: &str) -> Option<Reading> {
        text.trim().parse().ok().map(|units| Reading { units })
    }
}

/// The only dispatch point. ParserB has no callers in the baseline coverage map.
pub fn parser() -> Box<dyn Parser> {
    Box::new(ParserA)
}

/// Parse an entire batch or reject it at the first invalid line.
pub fn parse_lines<P: Parser + ?Sized>(parser: &P, text: &str) -> Option<Vec<Reading>> {
    text.lines().map(|line| parser.parse(line)).collect()
}

/// ```
/// assert_eq!(bench_core::scaled(3, 10), 30);
/// ```
pub fn scaled(units: u32, rate: u32) -> u64 {
    u64::from(units) * u64::from(rate)
}

#[cfg(feature = "dev-helper")]
pub fn sample() -> Reading {
    Reading { units: 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_partial_batch() {
        assert_eq!(parse_lines(&ParserA, "2\nbad"), None);
    }

    #[test]
    fn scale_widens_before_multiplication() {
        assert_eq!(scaled(u32::MAX, 2), 2 * u64::from(u32::MAX));
    }
}
