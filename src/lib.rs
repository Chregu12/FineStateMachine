#![doc = include_str!("guide.md")]
#![warn(missing_docs)]

pub mod app;
pub mod auth;
pub mod cache;
pub mod client;
pub mod config;
pub mod console;
pub mod definition;
pub mod dispatch;
pub mod effects;
pub mod engine;
pub mod extension;
pub mod guide;
pub mod scenario;
pub mod service;
pub mod store;
pub mod web;
pub mod worker;

pub use app::Fsm;
pub use auth::{AuthenticatedUser, LoginRequest};
pub use client::Client;
pub use dispatch::OutboxMessage;
pub use extension::{Call, EffectCall, EffectError, EffectResult, Extensions, Outcome};
pub use service::Service;
