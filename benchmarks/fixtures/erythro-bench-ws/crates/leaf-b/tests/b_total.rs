#[test]
fn rejects_invalid_batch() {
    assert_eq!(leaf_b::total("1\nbad\n3"), None);
}

#[test]
fn handles_zero_units() {
    assert_eq!(leaf_b::total("0"), Some(0));
}
