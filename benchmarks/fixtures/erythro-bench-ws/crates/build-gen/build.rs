use std::{env, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo::rerun-if-changed=data/spec.txt");
    println!("cargo::rerun-if-env-changed=ERYTHRO_BUILD_MODE");
    if env::var("ERYTHRO_BUILD_MODE").as_deref() == Ok("fail") {
        return Err("build-gen: ERYTHRO_BUILD_MODE=fail".into());
    }

    let rate: u32 = fs::read_to_string("data/spec.txt")?.trim().parse()?;
    let output = PathBuf::from(env::var("OUT_DIR")?).join("spec.rs");
    fs::write(output, format!("pub const RATE: u32 = {rate};\n"))?;
    Ok(())
}
