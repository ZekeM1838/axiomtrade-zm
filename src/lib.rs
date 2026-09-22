pub mod auth;
pub mod browser;
pub mod chain;
pub mod cost;
pub mod email;
pub mod journal;
pub mod learn;
pub mod risk;
pub mod strategy;
pub mod tape;
pub mod utils;
pub mod api;
pub mod models;
pub mod websocket;
pub mod client;
pub mod errors;

// Re-export main types for convenience
pub use client::EnhancedClient;
pub use auth::AuthClient;
pub use auth::TokenManager;
pub use websocket::WebSocketClient;
pub use errors::{AxiomError, Result};