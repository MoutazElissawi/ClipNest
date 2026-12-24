fn main() {
    // Debug builds (cargo test included) carry Slint's element debug info, which its testing API needs to find
    // controls by accessible role and label. Release builds leave it out.
    let debug = std::env::var("PROFILE").is_ok_and(|profile| profile == "debug");
    let config = slint_build::CompilerConfiguration::new().with_debug_info(debug);
    slint_build::compile_with_config("ui/app.slint", config).expect("ui/app.slint should compile");
}
