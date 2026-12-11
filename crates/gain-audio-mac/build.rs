fn main() {
    println!("cargo:rerun-if-changed=objc/coreaudio_bridge.h");
    println!("cargo:rerun-if-changed=objc/coreaudio_bridge.m");

    #[cfg(target_os = "macos")]
    {
        cc::Build::new()
            .file("objc/coreaudio_bridge.m")
            .include("objc")
            .flag("-fobjc-arc")
            .flag("-mmacosx-version-min=14.2")
            .compile("gain_coreaudio_bridge");

        for framework in [
            "CoreAudio",
            "AudioToolbox",
            "CoreFoundation",
            "Foundation",
            "AppKit",
            "CoreGraphics",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}
