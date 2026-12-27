fn main() -> Result<(), Box<dyn std::error::Error>> {
    let samples: Vec<u32> = std::env::args()
        .skip(1)
        .map(|s| s.parse())
        .collect::<Result<_, _>>()?;
    if samples.is_empty() {
        return Err("usage: small-crate NUMBER ...".into());
    }
    println!("{}", small_crate::mean(&samples));
    Ok(())
}
