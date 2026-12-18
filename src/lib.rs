//! Clean-room Rust implementation of a Claude Code-style agentic coding CLI.
//!
//! `claude-code-rs` is an independent MIT-licensed Rust binary. It is not
//! affiliated with Anthropic; "Claude Code" is their product. The leaked
//! Claude Code source was read as reference only for behaviour and file
//! formats — no code, prompt text, strings or assets were copied.
//!
//! The crate is organised as a small library plus a thin binary:
//!
//! - config, permission, hooks: settings, modes, rules and hooks
//! - memory, commands, agents, skills, output_style: markdown-defined configuration
//! - api, sse, oauth: Anthropic Messages API client (streaming + non-streaming), OAuth refresh
//! - tools, mcp, background: file, shell, search and web tools; MCP stdio client; background tasks
//! - agent: the model/tool loop, subagents and compaction
//! - session, cost: JSONL transcripts, markdown export and the cost estimate
//! - repl, cli: interactive REPL, slash commands and one-shot mode
//! - mock: local scripted Messages API server for tests and demos
//!
//! # Example
//!
//! ```no_run
//! use claude_code_rs::api::{resolve_model, MessageRequest};
//! let request = MessageRequest {
//!     model: resolve_model(Some("sonnet")),
//!     max_tokens: 1024,
//!     system: "You are a test.".to_string(),
//!     messages: vec![claude_code_rs::types::Msg::user_text("hi")],
//!     tools: Vec::new(),
//!     cache: true,
//!     stream: true,
//!     thinking: None,
//! };
//! assert_eq!(request.model, "claude-sonnet-5-5");
//! ```

#![forbid(unsafe_code)]

pub mod acp;
pub mod agent;
pub mod agents;
pub mod api;
pub mod background;
pub mod cli;
pub mod commands;
pub mod config;
pub mod cost;
pub mod frontmatter;
pub mod hooks;
pub mod mcp;
pub mod memory;
pub mod mock;
pub mod oauth;
pub mod output_style;
pub mod permission;
pub mod prompt;
pub mod repl;
pub mod session;
pub mod skills;
pub mod sse;
pub mod tools;
pub mod types;

/// Clean-room and legal notice, available to embedders and docs.
pub const CLEAN_ROOM_NOTICE: &str = "claude-code-rs is an original, clean-room MIT-licensed Rust implementation. \
It contains no Claude Code source code, prompt text, strings or assets. \
The leaked Claude Code source archive was read as reference only for behaviour and file formats. \
Claude Code is a product and trademark of Anthropic; this project is independent and not affiliated with Anthropic.";
