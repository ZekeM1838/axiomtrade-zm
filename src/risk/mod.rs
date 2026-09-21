//! Risk rails.
//!
//! Pure decision logic: what may enter, how many slots are taken, whether the
//! breaker has tripped, whether the main loop has stalled. Nothing here places
//! or cancels an order — it returns permissions and verdicts that the executor
//! consumes later in the build order.
//!
//! The design puts these rails before any strategy that could act on them, and
//! proves them with injected faults rather than by waiting for a bad day.

pub mod attribution;
pub mod kill;
pub mod liveness;
pub mod rails;
