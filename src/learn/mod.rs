//! The learning layer: what, in the recorded data, separates trades that
//! would have made money from trades that would not.
//!
//! Reads recorded tape only. Nothing here trades, and nothing here decides
//! whether the bot trades: findings become gate rules only after the
//! parameter sweep's train-then-held-out protocol confirms them.

pub mod expectancy;
pub mod features;
pub mod kol;
pub mod study;
