#[test]
fn quotes_embedded_reading() {
    assert_eq!(leaf_a::quote(include_str!("data/reading.txt")), Some(120));
}
