fn main() {
    // ggml-metal (whisper.cpp) uses @available checks; when the deployment
    // target is older than the checked OS version, clang emits calls to
    // __isPlatformVersionAtLeast from compiler-rt, which rustc's link line
    // does not include by default. Link clang's builtins explicitly.
    #[cfg(target_os = "macos")]
    if let Ok(output) = std::process::Command::new("clang")
        .arg("--print-resource-dir")
        .output()
    {
        let resource_dir = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !resource_dir.is_empty() {
            println!("cargo:rustc-link-search=native={resource_dir}/lib/darwin");
            println!("cargo:rustc-link-lib=static=clang_rt.osx");
        }
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        build_apple_intelligence_bridge();
        build_apple_speech_bridge();
        build_pill_panel_bridge();
        // Both bridges link against the Swift runtime, but the rpath belongs
        // to the link line rather than to either of them: emitting it from
        // both made the linker warn that it was ignoring the duplicate.
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }

    // SOU-191: `tauri_build::build()` used to run here. It hard-requires a
    // `tauri` runtime dependency in this same crate (panics with "missing
    // `cargo:dev` instruction" otherwise) — coupling that made it impossible
    // to keep half of, so it is gone along with `tauri` itself rather than
    // left permanently broken. It provided Info.plist/icon generation from
    // `tauri.conf.json`; SOU-192 (packaging without Tauri) replaces that.
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn swift_target() -> String {
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    let minimum = std::env::var("MACOSX_DEPLOYMENT_TARGET").expect("set in .cargo/config.toml");
    format!("arm64-apple-macosx{minimum}")
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn build_apple_speech_bridge() {
    use std::{env, path::PathBuf, process::Command};
    println!("cargo::rustc-check-cfg=cfg(apple_speech_stub)");
    println!("cargo:rerun-if-env-changed=SOUFFLE_FORCE_SPEECH_STUB");
    for file in ["swift/apple_speech.swift", "swift/apple_speech_stub.swift"] {
        println!("cargo:rerun-if-changed={file}");
    }
    let sdk = env::var("SDKROOT").unwrap_or_else(|_| {
        let output = Command::new("xcrun")
            .args(["--sdk", "macosx", "--show-sdk-path"])
            .output()
            .expect("macOS SDK");
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .expect("SDK path")
            .trim()
            .into()
    });
    let interface = PathBuf::from(&sdk).join("System/Library/Frameworks/Speech.framework/Modules/Speech.swiftmodule/arm64e-apple-macos.swiftinterface");
    let real = env::var("SOUFFLE_FORCE_SPEECH_STUB").as_deref() != Ok("1")
        && std::fs::read_to_string(interface)
            .is_ok_and(|text| text.contains("class SpeechTranscriber"));
    let source = if real {
        "swift/apple_speech.swift"
    } else {
        println!("cargo:rustc-cfg=apple_speech_stub");
        println!(
            "cargo:warning=Building Apple Speech with stubs (SpeechTranscriber not found in SDK or SOUFFLE_FORCE_SPEECH_STUB=1)."
        );
        "swift/apple_speech_stub.swift"
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let object = out.join("apple_speech.o");
    let library = out.join("libapple_speech.a");
    let swift = env::var("SWIFTC").unwrap_or_else(|_| "swiftc".into());
    assert!(
        Command::new("xcrun")
            .arg(swift)
            .args([
                "-parse-as-library",
                "-target",
                &swift_target(),
                "-sdk",
                &sdk,
                "-O",
                "-c",
                source,
                "-o"
            ])
            .arg(&object)
            .status()
            .expect("Speech swiftc")
            .success(),
        "Speech bridge compilation failed"
    );
    assert!(
        Command::new("libtool")
            .args(["-static", "-o"])
            .arg(&library)
            .arg(&object)
            .status()
            .expect("Speech libtool")
            .success()
    );
    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=apple_speech");
    if real {
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,Speech");
        println!("cargo:rustc-link-lib=framework=AVFAudio");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn build_apple_intelligence_bridge() {
    use std::env;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const REAL_SWIFT_FILE: &str = "swift/apple_intelligence.swift";
    const STUB_SWIFT_FILE: &str = "swift/apple_intelligence_stub.swift";
    const BRIDGE_HEADER: &str = "swift/apple_intelligence_bridge.h";

    println!("cargo:rerun-if-changed={REAL_SWIFT_FILE}");
    println!("cargo:rerun-if-changed={STUB_SWIFT_FILE}");
    println!("cargo:rerun-if-changed={BRIDGE_HEADER}");
    println!("cargo::rustc-check-cfg=cfg(apple_intelligence_stub)");
    println!("cargo::rustc-check-cfg=cfg(apple_intelligence_real)");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let object_path = out_dir.join("apple_intelligence.o");
    let static_lib_path = out_dir.join("libapple_intelligence.a");

    let sdk_path = env::var("SDKROOT").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--sdk", "macosx", "--show-sdk-path"])
                .output()
                .expect("Failed to locate macOS SDK")
                .stdout,
        )
        .expect("SDK path is not valid UTF-8")
        .trim()
        .to_string()
    });

    let framework_path =
        Path::new(&sdk_path).join("System/Library/Frameworks/FoundationModels.framework");
    let force_stub = env::var("SOUFFLE_FORCE_AI_STUB").as_deref() == Ok("1");
    // Command Line Tools and full Xcode both work once the SDK ships
    // FoundationModels (macOS 26+). Decide from the framework, not xcode-select.
    let has_foundation_models = framework_path.exists() && !force_stub;

    // Stub linkage is surfaced at runtime via is_stub_linked().
    let source_file = if has_foundation_models {
        println!("cargo:rustc-cfg=apple_intelligence_real");
        REAL_SWIFT_FILE
    } else if framework_path.exists() {
        println!("cargo:rustc-cfg=apple_intelligence_stub");
        println!("cargo:warning=Building Apple Intelligence with stubs.");
        STUB_SWIFT_FILE
    } else {
        println!("cargo:rustc-cfg=apple_intelligence_stub");
        println!(
            "cargo:warning=Apple Intelligence SDK not found (FoundationModels.framework missing). \
             Building with stubs. Need macOS SDK 26+ from Command Line Tools or Xcode."
        );
        STUB_SWIFT_FILE
    };

    if !Path::new(source_file).exists() {
        panic!("Source file {source_file} is missing!");
    }

    let swiftc_path = env::var("SWIFTC").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--find", "swiftc"])
                .output()
                .expect("Failed to locate swiftc")
                .stdout,
        )
        .expect("swiftc path is not valid UTF-8")
        .trim()
        .to_string()
    });

    let toolchain_swift_lib = Path::new(&swiftc_path)
        .parent()
        .and_then(|p| p.parent())
        .map(|root| root.join("lib/swift/macosx"))
        .expect("Unable to determine Swift toolchain lib directory");
    let sdk_swift_lib = Path::new(&sdk_path).join("usr/lib/swift");

    let status = Command::new(&swiftc_path)
        .args([
            "-parse-as-library",
            "-target",
            &swift_target(),
            "-sdk",
            &sdk_path,
            "-O",
            "-import-objc-header",
            BRIDGE_HEADER,
            "-c",
            source_file,
            "-o",
            object_path.to_str().expect("object path"),
        ])
        .status()
        .expect("Failed to invoke swiftc for Apple Intelligence bridge");

    if !status.success() {
        panic!("swiftc failed to compile {source_file}");
    }

    let status = Command::new("libtool")
        .args([
            "-static",
            "-o",
            static_lib_path.to_str().expect("static lib path"),
            object_path.to_str().expect("object path"),
        ])
        .status()
        .expect("Failed to create static library for Apple Intelligence bridge");

    if !status.success() {
        panic!("libtool failed for Apple Intelligence bridge");
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=apple_intelligence");
    println!(
        "cargo:rustc-link-search=native={}",
        toolchain_swift_lib.display()
    );
    println!("cargo:rustc-link-search=native={}", sdk_swift_lib.display());
    println!("cargo:rustc-link-lib=framework=Foundation");

    if has_foundation_models {
        println!("cargo:rustc-link-arg=-weak_framework");
        println!("cargo:rustc-link-arg=FoundationModels");
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn build_pill_panel_bridge() {
    use std::env;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const SWIFT_FILE: &str = "swift/pill_panel.swift";
    const BRIDGE_HEADER: &str = "swift/pill_bridge.h";

    println!("cargo:rerun-if-changed={SWIFT_FILE}");
    println!("cargo:rerun-if-changed={BRIDGE_HEADER}");

    souffle_typography::validate_swift(std::path::Path::new(SWIFT_FILE))
        .expect("HUD Typography contract failed");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));
    let object_path = out_dir.join("pill_panel.o");
    let static_lib_path = out_dir.join("libpill_panel.a");
    let assets = souffle_typography::asset_dir();
    souffle_typography::validate_assets(&assets).expect("Inter font validation failed");
    println!("cargo:rerun-if-changed={}", assets.display());
    // Compile the generated projection and the panel in the same module.
    let merged = out_dir.join("pill_panel.swift");
    let source = format!(
        "{}\n{}",
        souffle_typography::swift_projection(),
        std::fs::read_to_string(SWIFT_FILE).expect("pill panel source")
    );
    std::fs::write(&merged, source).expect("merged pill panel source");

    let sdk_path = env::var("SDKROOT").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--sdk", "macosx", "--show-sdk-path"])
                .output()
                .expect("Failed to locate macOS SDK")
                .stdout,
        )
        .expect("SDK path is not valid UTF-8")
        .trim()
        .to_string()
    });

    let swiftc_path = env::var("SWIFTC").unwrap_or_else(|_| {
        String::from_utf8(
            Command::new("xcrun")
                .args(["--find", "swiftc"])
                .output()
                .expect("Failed to locate swiftc")
                .stdout,
        )
        .expect("swiftc path is not valid UTF-8")
        .trim()
        .to_string()
    });

    let toolchain_swift_lib = Path::new(&swiftc_path)
        .parent()
        .and_then(|p| p.parent())
        .map(|root| root.join("lib/swift/macosx"))
        .expect("Unable to determine Swift toolchain lib directory");
    let sdk_swift_lib = Path::new(&sdk_path).join("usr/lib/swift");

    let status = Command::new(&swiftc_path)
        .args([
            "-parse-as-library",
            "-target",
            &swift_target(),
            "-sdk",
            &sdk_path,
            "-O",
            "-import-objc-header",
            BRIDGE_HEADER,
            "-c",
            merged.to_str().expect("merged panel path"),
            "-o",
            object_path.to_str().expect("object path"),
        ])
        .status()
        .expect("Failed to invoke swiftc for pill panel bridge");

    if !status.success() {
        panic!("swiftc failed to compile {SWIFT_FILE}");
    }

    let status = Command::new("libtool")
        .args([
            "-static",
            "-o",
            static_lib_path.to_str().expect("static lib path"),
            object_path.to_str().expect("object path"),
        ])
        .status()
        .expect("Failed to create static library for pill panel bridge");

    if !status.success() {
        panic!("libtool failed for pill panel bridge");
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=pill_panel");
    println!(
        "cargo:rustc-link-search=native={}",
        toolchain_swift_lib.display()
    );
    println!("cargo:rustc-link-search=native={}", sdk_swift_lib.display());
    // AppKit and Foundation needed for the native HUD panel
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=Foundation");
}
