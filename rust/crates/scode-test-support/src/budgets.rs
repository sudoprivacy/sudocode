//! Time limits shared by the PTY and managed controller fixtures.
use std::time::Duration;

/// Bound a single control exchange independently of provider latency.
pub const LIVE_TIMEOUT: Duration = Duration::from_secs(30);

/// A live turn can include several model requests and tool executions.
pub const LIVE_TURN_BUDGET: Duration = Duration::from_mins(3);
