#[test]
fn mean_is_independent_of_order() {
    assert_eq!(small_crate::mean(&[2, 4, 8]), small_crate::mean(&[8, 4, 2]));
}
