// Expose /VERSION to the crate (src/version.rs).
fn main() {
    let version = std::fs::read_to_string("VERSION").unwrap_or_else(|_| "0.0.0".into());
    println!("cargo:rustc-env=CORTANA_FILE_VERSION={}", version.trim());
    println!("cargo:rerun-if-changed=VERSION");
}
