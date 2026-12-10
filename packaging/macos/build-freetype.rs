pub(super) fn build() {
    println!("cargo:rerun-if-changed=src/ft_glyph.c");
    let freetype = pkg_config::Config::new()
        .cargo_metadata(false)
        .probe("freetype2")
        .expect("FreeType development files are required (pkg-config freetype2)");
    cc::Build::new()
        .file("src/ft_glyph.c")
        .includes(&freetype.include_paths)
        .opt_level(2)
        .compile("ft_glyph");
    pkg_config::probe_library("freetype2").expect("linking FreeType");
}
