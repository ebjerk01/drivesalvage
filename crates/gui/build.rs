// SPDX-License-Identifier: GPL-3.0-or-later
//! Compiles the Slint user interface (ui/app.slint). Debug builds keep the
//! element debug info the Slint testing API needs to search the tree.
//!
//! Provenance: original code over the slint-build API.
fn main() {
    let debug = std::env::var("PROFILE").as_deref() == Ok("debug");
    let config = slint_build::CompilerConfiguration::new().with_debug_info(debug);
    slint_build::compile_with_config("ui/app.slint", config).expect("compile the Slint UI");
}
