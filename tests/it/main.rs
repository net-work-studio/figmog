//! figmog's integration tests, compiled as one test binary.
//!
//! Each module was once its own `tests/*.rs` binary; one binary links the
//! crate and its dependencies once instead of once per file, which is most of
//! a CI build's time. Run one module with `cargo test --test it <module>::`,
//! e.g. `cargo test --test it compact:: -- --ignored --nocapture`.

#![recursion_limit = "256"]

mod common;
#[path = "../fixtures/deep_file.rs"]
mod deep_file;

mod assets;
mod auth;
mod cli;
mod compact;
mod deep;
mod enterprise_vars;
mod flatten;
mod gitignore;
mod init;
mod map;
mod owner;
mod permissions;
mod project;
mod project_feedback;
mod serve;
mod spec;
mod sync;
mod tokens;
mod vars;
