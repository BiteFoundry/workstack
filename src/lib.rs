//! BiteFoundry WorkStack — Work App Multiplexer & personal execution hub.
//!
//! Focus, Board, Unified Plugin Inbox, Review, and OKRs across a CLI, a 3-pane TUI, a hardened
//! loopback HTTP API, and a stdio MCP server.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used))]

pub mod cli;
pub mod config;
pub mod domain;
pub mod mcp;
pub mod models;
pub mod plugins;
pub mod serve;
pub mod shell_alias;
pub mod storage;
pub mod tui;
pub mod ui;
