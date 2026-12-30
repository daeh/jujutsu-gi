//! ji exposes a Rust API so its binary, integration tests, and `xtask` can share code.
//! The project does not aim to support downstream Rust consumers.

pub mod action_history;
pub mod approvals;
pub mod cli;
pub mod commands;
pub mod completion;
pub mod config;
pub mod config_layers;
pub mod finder_xattrs;
pub mod graph;
pub mod hooks;
pub mod jj_json;
pub mod jj_utils;
pub mod jujutsu;
pub mod mutation_rev;
pub mod operations;
pub mod shell;
mod state_dir;
pub mod subprocess_log;
pub mod text_utils;
pub mod tui;
pub mod workspace_link;
