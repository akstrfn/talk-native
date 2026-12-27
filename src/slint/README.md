# Slint desktop UI

[The Rust desktop build](../../crates/talk-desktop/build.rs) compiles
`desktop.slint` and `native/NativeTray.slint` with Slint 1.19.1. The desktop
imports `preferences.slint` and `shared.slint`. The app uses winit with FemtoVG
by default. Set `SLINT_BACKEND=winit-software` for the software renderer.
SVG assets are embedded. See the [build instructions](../../docs/build.md) and [user guide](../../docs/usage.md).
