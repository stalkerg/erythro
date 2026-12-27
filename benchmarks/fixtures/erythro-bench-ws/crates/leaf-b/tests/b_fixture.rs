#[test]
fn sums_embedded_batch() {
    assert_eq!(leaf_b::total(include_str!("data/batch.txt")), Some(100));
}
