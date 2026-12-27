use std::{env, path::PathBuf, process::Command};

use slint_build::{CompilerConfiguration, EmbedResourcesKind};

fn compile(source: &str, output_name: &str) -> Vec<PathBuf> {
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set by Cargo"),
    );
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR is set by Cargo"));
    let source = std::fs::canonicalize(manifest_dir.join(source))
        .unwrap_or_else(|error| panic!("cannot resolve Slint source {source}: {error}"));
    let output = out_dir.join(output_name);

    // Use the Slint 1.19 language edition and raw
    // embedded resources (the original SVG bytes, not pre-rendered textures).
    let config = CompilerConfiguration::new()
        .with_edition((1, 19))
        .embed_resources(EmbedResourcesKind::EmbedFiles);

    slint_build::compile_with_output_path(&source, &output, config)
        .unwrap_or_else(|error| panic!("cannot compile {}: {error}", source.display()))
}

fn main() {
    // Media is mandatory on all three supported application targets.
    // Other desktop targets retain the browser handoff.
    println!("cargo:rustc-check-cfg=cfg(native_media)");
    println!("cargo:rustc-check-cfg=cfg(talk_media_test)");
    if matches!(
        env::var("CARGO_CFG_TARGET_OS").as_deref(),
        Ok("linux" | "windows" | "android")
    ) {
        println!("cargo:rustc-cfg=native_media");
    }
    println!("cargo:rerun-if-env-changed=TALK_GST_STATIC");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        check_media();
    } else if env::var_os("TALK_GST_STATIC").is_some() {
        panic!("TALK_GST_STATIC requires a Linux target");
    }
    let mut dependencies = compile("../../src/slint/desktop.slint", "desktop.rs");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("android") {
        dependencies.extend(compile(
            "../../src/slint/native/NativeTray.slint",
            "native_tray.rs",
        ));
    }
    for dependency in dependencies {
        println!("cargo:rerun-if-changed={}", dependency.display());
    }
}

fn output(command: &mut Command) -> String {
    let result = command
        .output()
        .unwrap_or_else(|e| panic!("{command:?}: {e}"));
    assert!(
        result.status.success(),
        "{command:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).expect("UTF-8 tool output")
}

fn check_media() {
    assert_eq!(
        env::var("HOST"),
        env::var("TARGET"),
        "Run the native Linux media check on the target architecture"
    );
    println!("cargo:rerun-if-env-changed=PKG_CONFIG_PATH");
    println!("cargo:rerun-if-changed=media-elements.txt");
    for tool in ["/usr/bin/pw-cat", "/usr/bin/pw-dump", "/usr/bin/paplay"] {
        println!("cargo:rerun-if-changed={tool}");
        assert!(
            Command::new("test")
                .args(["-x", tool])
                .status()
                .unwrap()
                .success(),
            "Missing required audio tool: {tool}"
        );
    }

    let required = include_str!("media-elements.txt")
        .lines()
        .map(|line| line.split_once(' ').unwrap());
    if let Some(path) = env::var_os("TALK_GST_STATIC") {
        let path = PathBuf::from(path);
        verify_sdk(&path, required);
        static_media(path);
        return;
    }

    let dir = output(Command::new("pkg-config").args(["--variable=pluginsdir", "gstreamer-1.0"]));
    println!("cargo:rerun-if-changed={}", dir.trim());
    for key in [
        "GST_PLUGIN_PATH",
        "GST_PLUGIN_PATH_1_0",
        "GST_PLUGIN_SYSTEM_PATH",
        "GST_PLUGIN_SYSTEM_PATH_1_0",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
        if let Some(paths) = env::var_os(key) {
            for path in env::split_paths(&paths).filter(|p| p.is_dir()) {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    let registry = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("media.registry");
    for name in required
        .flat_map(|(_, elements)| elements.split_whitespace())
        .chain(["v4l2deviceprovider"])
    {
        let status = Command::new("gst-inspect-1.0")
            .env("GST_REGISTRY_1_0", &registry)
            .args(["--exists", name])
            .status()
            .expect("gst-inspect-1.0 required");
        if !status.success() {
            let hint = match name {
                "pipewiresrc" => " On Arch, install gst-plugin-pipewire.",
                "avdec_h264" => " On Arch, install gst-libav.",
                _ => "",
            };
            panic!("Missing required GStreamer feature: {name}.{hint}");
        }
    }
}

// gst-full registers whole plugins or individual factories. A whole
// plugin (e.g. vpx) can itself be built with only a subset of its codecs.
fn verify_sdk(
    path: &std::path::Path,
    required: impl Iterator<Item = (&'static str, &'static str)>,
) {
    let full = path.join("libgstreamer-full-1.0.a");
    let symbols = output(Command::new("nm").arg("-u").arg(&full));
    let imports: std::collections::HashSet<_> = symbols.split_whitespace().collect();
    for (plugin, elements) in required {
        let whole = imports.contains(format!("gst_plugin_{plugin}_register").as_str());
        let provider = (plugin == "video4linux2").then_some("v4l2deviceprovider");
        let archive = path.join(format!("libgst{plugin}.a"));
        let definitions = if whole {
            output(Command::new("nm").arg("--defined-only").arg(&archive))
        } else {
            String::new()
        };
        for name in elements.split_whitespace().chain(provider) {
            let symbol = match name {
                "v4l2deviceprovider" => {
                    "gst_device_provider_register_v4l2deviceprovider".to_owned()
                }
                // These plugins call gst_element_register directly.
                "pipewiresrc" if whole => "gst_pipewire_src_get_type".to_owned(),
                "webrtcbin" if whole => "gst_webrtc_bin_get_type".to_owned(),
                "avdec_h264" if whole => "gst_ffmpegviddec_register".to_owned(),
                "avdec_aac" if whole => "gst_ffmpegauddec_register".to_owned(),
                _ => format!("gst_element_register_{}", name.replace('-', "_")),
            };
            let present = if whole {
                definitions.split_whitespace().any(|s| s == symbol)
            } else {
                imports.contains(symbol.as_str())
            };
            assert!(present, "Missing static GStreamer element: {name}");
            // libav creates decoder factories by iterating FFmpeg's codec
            // registry. Check each required entry when the SDK bundles FFmpeg.
            if whole && let Some(codec) = name.strip_prefix("avdec_") {
                let codecs = path.join("libavcodec.a");
                if codecs.is_file() {
                    println!("cargo:rerun-if-changed={}", codecs.display());
                    let refs = output(Command::new("nm").arg("-u").arg(codecs));
                    assert!(
                        refs.split_whitespace()
                            .any(|s| s == format!("ff_{codec}_decoder")),
                        "Missing static FFmpeg decoder for {name}"
                    );
                }
            }
        }
    }
}

fn static_media(path: PathBuf) {
    let libs = output(Command::new("pkg-config").args(["--libs-only-l", "gstreamer-full-1.0"]));
    println!("cargo:rustc-link-search=native={}", path.display());
    println!("cargo:rustc-link-arg=-fuse-ld=lld");
    println!("cargo:rustc-link-arg=-Wl,--undefined=gst_init_static_plugins");
    for flag in libs.split_whitespace().chain([
        "-lstdc++",
        "-lpthread",
        "-ldl",
        "-lffi",
        "-lmount",
        "-lpcre2-8",
        "-lsysprof-capture-4",
    ]) {
        // Relink when an SDK archive (including a codec) is rebuilt in place.
        if let Some(name) = flag.strip_prefix("-l") {
            let archive = path.join(format!("lib{name}.a"));
            if archive.is_file() {
                println!("cargo:rerun-if-changed={}", archive.display());
            }
            if name.starts_with("gst") {
                assert!(
                    archive.is_file(),
                    "Missing GStreamer archive: {}",
                    archive.display()
                );
                println!("cargo:rustc-link-arg={}", archive.display());
                continue;
            }
        }
        println!("cargo:rustc-link-arg={flag}");
    }
}
