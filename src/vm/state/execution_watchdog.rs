//! Trusted owner scopes: no ownership state lives in Lua tables.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::time::{Duration, Instant};

use super::LuaState;
use crate::{LuaResult, runtime_error};

pub const DEFAULT_WATCHDOG_DISPATCH_INTERVAL: u32 = 10_001;

pub(super) struct ExecutionWatchdogs {
    owners: Vec<String>,
    pub(super) active: Option<usize>,
    watchdog_deadline: Instant,
    watchdog_interval: u32,
    watchdog_remaining: u32,
    throttle_owner: String,
    throttle_rate: u64,
    throttle_burst: u64,
    throttle_last_charge: Instant,
    throttle_interval: u32,
    throttle_remaining: u32,
    buckets: HashMap<String, ScriptBucket>,
}

#[derive(Clone, Copy)]
struct WatchdogState {
    deadline: Instant,
    interval: u32,
    remaining: u32,
}

struct ThrottleState {
    owner: String,
    rate_ms_per_second: u64,
    burst_ms: u64,
    last_charge: Instant,
    interval: u32,
    remaining: u32,
}

impl Default for ExecutionWatchdogs {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            owners: Vec::new(),
            active: None,
            watchdog_deadline: now,
            watchdog_interval: 0,
            watchdog_remaining: 0,
            throttle_owner: String::new(),
            throttle_rate: 0,
            throttle_burst: 0,
            throttle_last_charge: now,
            throttle_interval: 0,
            throttle_remaining: 0,
            buckets: HashMap::new(),
        }
    }
}

struct ScriptBucket {
    remaining_ms: f64,
    last_refill: Instant,
}

impl LuaState {
    /// Run a host-owned Lua invocation under an elapsed-time watchdog.
    /// The watchdog only checks VM dispatch steps while a trusted owner is active.
    pub fn with_execution_watchdog<T>(
        &mut self,
        timeout: Duration,
        dispatch_interval: u32,
        operation: impl FnOnce(&mut Self) -> LuaResult<T>,
    ) -> LuaResult<T> {
        if dispatch_interval == 0 {
            return Err(runtime_error("watchdog dispatch interval must be positive"));
        }
        let previous = self.take_watchdog_state();
        if self.instruction_budgets.active.is_some() {
            self.set_watchdog_state(WatchdogState {
                deadline: Instant::now() + timeout,
                interval: dispatch_interval,
                remaining: dispatch_interval,
            });
        }
        let result = catch_unwind(AssertUnwindSafe(|| operation(self)));
        self.set_watchdog_state(previous);
        finish_scope(result)
    }

    fn take_watchdog_state(&mut self) -> WatchdogState {
        let budgets = &mut self.instruction_budgets;
        let state = WatchdogState {
            deadline: budgets.watchdog_deadline,
            interval: budgets.watchdog_interval,
            remaining: budgets.watchdog_remaining,
        };
        budgets.watchdog_interval = 0;
        budgets.watchdog_remaining = 0;
        state
    }

    fn set_watchdog_state(&mut self, state: WatchdogState) {
        let budgets = &mut self.instruction_budgets;
        budgets.watchdog_deadline = state.deadline;
        budgets.watchdog_interval = state.interval;
        budgets.watchdog_remaining = state.remaining;
    }

    /// Run Lua execution under an owner's time-based script bucket.
    pub fn with_script_bucket_throttle<T>(
        &mut self,
        owner: &str,
        rate_ms_per_second: u64,
        burst_ms: u64,
        dispatch_interval: u32,
        operation: impl FnOnce(&mut Self) -> LuaResult<T>,
    ) -> LuaResult<T> {
        if dispatch_interval == 0 {
            return Err(runtime_error("throttle dispatch interval must be positive"));
        }
        self.initialize_script_bucket(owner, burst_ms);
        let previous = self.replace_script_bucket_throttle(
            owner,
            rate_ms_per_second,
            burst_ms,
            dispatch_interval,
        );
        let result = catch_unwind(AssertUnwindSafe(|| operation(self)));
        let charge_result = if result.is_ok() {
            self.charge_script_bucket_throttle()
        } else {
            Ok(())
        };
        self.restore_script_bucket_throttle(previous);
        finish_throttle_scope(result, charge_result)
    }

    fn initialize_script_bucket(&mut self, owner: &str, burst_ms: u64) {
        let now = Instant::now();
        self.instruction_budgets
            .buckets
            .entry(owner.to_owned())
            .or_insert(ScriptBucket {
                // INFERRED (R88bn): a new bucket starts at its burst limit.
                remaining_ms: burst_ms as f64,
                last_refill: now,
            });
    }

    fn replace_script_bucket_throttle(
        &mut self,
        owner: &str,
        rate_ms_per_second: u64,
        burst_ms: u64,
        dispatch_interval: u32,
    ) -> ThrottleState {
        let budgets = &mut self.instruction_budgets;
        let previous = ThrottleState {
            owner: std::mem::take(&mut budgets.throttle_owner),
            rate_ms_per_second: budgets.throttle_rate,
            burst_ms: budgets.throttle_burst,
            last_charge: budgets.throttle_last_charge,
            interval: budgets.throttle_interval,
            remaining: budgets.throttle_remaining,
        };
        budgets.throttle_interval = 0;
        budgets.throttle_remaining = 0;
        if budgets.active.is_some() {
            budgets.throttle_owner = owner.to_owned();
            budgets.throttle_rate = rate_ms_per_second;
            budgets.throttle_burst = burst_ms;
            budgets.throttle_last_charge = Instant::now();
            budgets.throttle_interval = dispatch_interval;
            budgets.throttle_remaining = dispatch_interval;
        }
        previous
    }

    fn restore_script_bucket_throttle(&mut self, state: ThrottleState) {
        let budgets = &mut self.instruction_budgets;
        budgets.throttle_owner = state.owner;
        budgets.throttle_rate = state.rate_ms_per_second;
        budgets.throttle_burst = state.burst_ms;
        budgets.throttle_last_charge = state.last_charge;
        budgets.throttle_interval = state.interval;
        budgets.throttle_remaining = state.remaining;
    }

    /// Run Lua execution under a trusted owner scope; timing is configured separately.
    pub fn with_instruction_owner<T>(
        &mut self,
        owner: &str,
        operation: impl FnOnce(&mut Self) -> LuaResult<T>,
    ) -> LuaResult<T> {
        let index = self.find_instruction_owner(owner).unwrap_or_else(|| {
            self.instruction_budgets.owners.push(owner.to_owned());
            self.instruction_budgets.owners.len() - 1
        });
        let previous = self.instruction_budgets.active;
        self.instruction_budgets.active = Some(index);
        let result = catch_unwind(AssertUnwindSafe(|| operation(self)));
        self.instruction_budgets.active = previous;
        finish_scope(result)
    }

    #[inline(always)]
    pub(crate) fn execution_watchdog_modes(&self) -> (bool, bool) {
        let budgets = &self.instruction_budgets;
        (
            budgets.watchdog_interval != 0,
            budgets.throttle_interval != 0,
        )
    }

    /// Poll active watchdog and bucket limits after each VM dispatch step.
    #[inline(always)]
    pub(crate) fn poll_execution_watchdog<const WATCHDOG: bool, const THROTTLE: bool>(
        &mut self,
    ) -> LuaResult<()> {
        if WATCHDOG {
            self.instruction_budgets.watchdog_remaining -= 1;
            if self.instruction_budgets.watchdog_remaining == 0 {
                self.check_watchdog_deadline()?;
            }
        }
        if THROTTLE {
            self.instruction_budgets.throttle_remaining -= 1;
            if self.instruction_budgets.throttle_remaining == 0 {
                self.reset_and_charge_throttle()?;
            }
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn check_watchdog_deadline(&mut self) -> LuaResult<()> {
        let budgets = &mut self.instruction_budgets;
        budgets.watchdog_remaining = budgets.watchdog_interval;
        if Instant::now() >= budgets.watchdog_deadline {
            return Err(runtime_error("script ran too long"));
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn reset_and_charge_throttle(&mut self) -> LuaResult<()> {
        self.instruction_budgets.throttle_remaining = self.instruction_budgets.throttle_interval;
        self.charge_script_bucket_throttle()
    }

    fn charge_script_bucket_throttle(&mut self) -> LuaResult<()> {
        let budgets = &mut self.instruction_budgets;
        if budgets.throttle_interval == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let bucket = budgets.buckets.get_mut(&budgets.throttle_owner).unwrap();
        refill_bucket(bucket, budgets.throttle_rate, budgets.throttle_burst, now);
        let elapsed_ms = now
            .duration_since(budgets.throttle_last_charge)
            .as_secs_f64()
            * 1000.0;
        budgets.throttle_last_charge = now;
        if elapsed_ms >= bucket.remaining_ms {
            bucket.remaining_ms = 0.0;
            let owner = &budgets.throttle_owner;
            return Err(runtime_error(format!(
                "insecure scripts exceeded execution limit for addon {owner}"
            )));
        }
        bucket.remaining_ms -= elapsed_ms;
        Ok(())
    }

    fn find_instruction_owner(&self, owner: &str) -> Option<usize> {
        self.instruction_budgets
            .owners
            .iter()
            .position(|name| name == owner)
    }
}

fn finish_throttle_scope<T>(
    result: std::thread::Result<LuaResult<T>>,
    charge_result: LuaResult<()>,
) -> LuaResult<T> {
    match result {
        Ok(operation_result) => {
            charge_result?;
            operation_result
        }
        Err(panic) => resume_unwind(panic),
    }
}

fn refill_bucket(bucket: &mut ScriptBucket, rate_ms_per_second: u64, burst_ms: u64, now: Instant) {
    if bucket.remaining_ms >= burst_ms as f64 {
        bucket.last_refill = now;
        return;
    }
    let elapsed_seconds = now.duration_since(bucket.last_refill).as_secs();
    if elapsed_seconds == 0 {
        return;
    }
    let credit = elapsed_seconds as f64 * rate_ms_per_second as f64;
    bucket.remaining_ms = (bucket.remaining_ms + credit).min(burst_ms as f64);
    bucket.last_refill = now;
}

fn finish_scope<T>(result: std::thread::Result<T>) -> T {
    match result {
        Ok(value) => value,
        Err(panic) => resume_unwind(panic),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_throttle_charges_the_final_invocation_slice() {
        let mut state = LuaState::new();
        let result = state.with_instruction_owner("ExampleAddon", |state| {
            state.with_script_bucket_throttle("ExampleAddon", 0, 0, 1, |_| Ok(()))
        });
        assert_eq!(
            result.unwrap_err().to_string(),
            "insecure scripts exceeded execution limit for addon ExampleAddon"
        );
    }

    #[test]
    fn watchdog_checks_deadline_at_configured_dispatch_interval() -> LuaResult<()> {
        let mut state = LuaState::new();
        state.with_instruction_owner("Addon", |state| {
            state.with_execution_watchdog(Duration::from_secs(60), 2, |state| {
                state.poll_execution_watchdog::<true, false>()?;
                assert!(state.execution_watchdog_modes() != (false, false));
                state.poll_execution_watchdog::<true, false>()?;
                Ok(())
            })?;
            state.with_execution_watchdog(Duration::ZERO, 2, |state| {
                state.poll_execution_watchdog::<true, false>()?;
                assert!(
                    state
                        .poll_execution_watchdog::<true, false>()
                        .is_err_and(|error| { error.to_string().contains("script ran too long") })
                );
                Ok(())
            })
        })?;
        assert!(state.execution_watchdog_modes() == (false, false));
        Ok(())
    }
}
