fn main() {
    // Keep the existing mobile widget appearance across Slint upgrades.
    let config = slint_build::CompilerConfiguration::new().with_style("material".into());
    slint_build::compile_with_config("ui/app.slint", config).unwrap();
}
