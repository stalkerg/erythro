#[test]
fn quotes_trimmed_reading() {
    assert_eq!(leaf_a::quote(" 2 "), Some(20));
}

#[test]
fn rejects_negative_reading() {
    assert_eq!(leaf_a::quote("-1"), None);
}
