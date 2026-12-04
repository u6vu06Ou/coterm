//! Shared Coterm DTOs and typed command/event contracts.
//!
//! Wire names remain byte-for-byte compatible with `src/shared/ipc.ts`.
//! DTOs use the renderer's camelCase JSON representation; nullable and
//! optional fields intentionally have different deserialization behavior.

pub mod dto;
pub mod error;
pub mod event;
pub mod invoke;
mod name;

pub use error::{ContractError, ErrorEnvelope};
pub use event::EventContract;
pub use invoke::InvokeContract;
pub use name::{EventName, InvokeName};
