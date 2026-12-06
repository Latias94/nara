fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    for (key, variable) in [
        ("NARA_PHYSICS_TARGET", "TARGET"),
        ("NARA_PHYSICS_PROFILE", "PROFILE"),
    ] {
        println!(
            "cargo::rustc-env={key}={}",
            std::env::var(variable).unwrap()
        );
    }
}
