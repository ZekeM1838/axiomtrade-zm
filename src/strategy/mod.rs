//! Strategy layer.
//!
//! Pure decision logic only. Nothing in this module performs I/O, holds a
//! connection, or places an order — it takes a snapshot of what is known about
//! a candidate and returns a verdict with its reasons. Execution is a separate
//! module that consumes these verdicts later in the build order.

pub mod exit;
pub mod gate;
