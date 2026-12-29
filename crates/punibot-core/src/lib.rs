//! punibot runtime. Everything here runs without any UI; front ends drive it
//! through [`runtime::Runtime`], [`commands`], [`sessions`] and the event bus in
//! [`events`].

/// Text the user reads, in the app's language: `say!("English", "Tiếng Việt")`,
/// with format arguments after the two texts.
#[macro_export]
macro_rules! say {
    ($en:literal, $vi:literal $(, $($arg:tt)*)?) => {
        if $crate::island::ui_vi() { format!($vi $(, $($arg)*)?) } else { format!($en $(, $($arg)*)?) }
    };
}

pub mod agent;
pub mod agent_defs;
pub mod ask_user;
pub mod assets;
pub mod automation;
pub mod bedrock;
pub mod channels;
pub mod chat_model;
pub mod cli_apps;
pub mod coding;
pub mod commands;
pub mod config;
pub mod context;
pub mod context_condense;
pub mod context_report;
pub mod cron_jobs;
mod cron_run;
pub mod db;
pub mod effort;
pub mod events;
pub mod crew;
pub mod frontmatter;
pub mod gemini_api;
pub mod gemini_web;
pub mod island;
pub mod exec_sessions;
pub mod goals;
pub mod mcp;
pub mod mcp_oauth;
pub mod mcp_transport;
pub mod oauth;
pub mod oauth_aizen;
pub mod oauth_chatgpt;
pub mod media_ai;
pub mod memory;
pub mod model_errors;
pub mod model_limits;
pub mod model_list;
pub mod mood;
pub mod pairing;
pub mod plan_mode;
pub mod plugins;
pub mod proc;
pub mod prompt;
pub mod providers;
pub mod registry;
pub mod remote;
pub mod runner;
pub mod rules;
pub mod runtime;
pub mod session_search;
pub mod sessions;
pub mod skills;
pub mod skills_market;
pub mod sieve;
pub mod state;
pub mod stream_text;
pub mod subagents;
pub mod talk_end;
pub mod templates;
mod thrift;
pub mod theme;
pub mod titles;
pub mod tools;
pub mod tts;
pub mod turn_tools;
pub mod utility;
pub mod workspaces;
