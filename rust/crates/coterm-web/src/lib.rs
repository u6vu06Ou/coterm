//! HTTP, WebSocket, and agent API services for Coterm.

pub mod access;
pub mod agent_api;
pub mod agent_auth;
pub mod agent_browser;
mod agent_mail;
mod agent_rate_limit;
pub mod config;
pub mod live_socket;
pub mod mcp_server;
pub mod orchestration;
pub mod rpc;
pub mod semantic;
pub mod server;
