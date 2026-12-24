use std::{collections::HashMap, path::PathBuf};

fn main() {
    let sha = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|sha| sha.trim().to_owned())
        .unwrap_or_else(|| "unavailable".to_owned());
    println!("cargo:rustc-env=SOUFFLE_BUILD_GIT_SHA={sha}");
    println!(
        "cargo:rustc-env=SOUFFLE_BUILD_PROFILE={}",
        std::env::var("PROFILE").unwrap_or_else(|_| "unavailable".into())
    );
    println!("cargo:rerun-if-env-changed=PROFILE");

    // souffle_lib's linker arguments do not propagate to this binary crate.
    // The Swift bridge weak-links @rpath/libswift_Concurrency.dylib; without
    // this runtime search path, TaskPriority metadata is null and its first
    // use aborts even on a supported macOS release. Keep the path on the final
    // executable (also used by the isolated FoundationModels helper).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }

    let ui = PathBuf::from("ui");
    let sources = souffle_typography::validate_ui(&ui).expect("Typography contract failed");
    for source in sources {
        println!("cargo:rerun-if-changed={}", source.display());
    }
    println!("cargo:rerun-if-changed=ui");
    let assets = souffle_typography::asset_dir();
    souffle_typography::validate_assets(&assets).expect("Inter font validation failed");
    println!("cargo:rerun-if-changed={}", assets.display());
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    let typography = out_dir.join("typography.slint");
    let projection = souffle_typography::slint_projection();
    slint_kit_build::write_generated(&typography, &projection, &ui.join("main_window.slint"))
        .expect("Typography projection failed");
    let library = HashMap::from([("typography".to_string(), typography)]);
    // Element ids are only kept with debug info; the layout tests in
    // `live_view.rs` look elements up by id (SOU-256). Debug builds only, so
    // release binaries stay exactly as before.
    let debug_build = std::env::var("PROFILE").as_deref() == Ok("debug");
    let config = slint_kit_build::config_with_libraries(library)
        // Keys already name the feature. Moving a control must not change its ID.
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_bundled_translations("lang")
        .with_debug_info(debug_build);
    slint_kit_build::compile_with_config("ui/main_window.slint", config)
        .expect("Slint build failed");
    // Slint registers the kit's generated wrapper as a build input; a freshly
    // written one is newer than this run and would rebuild the crate on the
    // next cargo command. Date it like its stable input.
    let wrapper = out_dir.join("kit-app.slint");
    let contents = std::fs::read_to_string(&wrapper).expect("Slint Kit wrapper missing");
    slint_kit_build::write_generated(&wrapper, &contents, &ui.join("main_window.slint"))
        .expect("Slint Kit wrapper dating failed");
    println!("cargo:rerun-if-changed=lang");
}
