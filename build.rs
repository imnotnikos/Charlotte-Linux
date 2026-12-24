//! Puts the icon and version into the program file.
fn main() -> std::io::Result<()> {
    if std::env::var_os("CARGO_CFG_WINDOWS").is_none() {
        // The engine's files are next to the program.
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
        return Ok(());
    }
    println!("cargo:rerun-if-changed=src/icon.ico");
    winresource::WindowsResource::new().set_icon("src/icon.ico").compile()
}
