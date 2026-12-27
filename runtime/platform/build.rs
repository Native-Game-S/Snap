fn main() {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-cdylib-link-arg=/DEF:{manifest_dir}\\gta6_platform.def");
    println!("cargo:rerun-if-changed=gta6_platform.def");
    println!("cargo:rerun-if-changed=src/pc_mods_seh.c");

    cc::Build::new()
        .file("src/pc_mods_seh.c")
        .warnings(true)
        .compile("pc_mods_seh");
}
