//! WoW taint tracking API functions.
//!
//! Implements Blizzard's security/taint system: per-call-frame taint tags,
//! per-table-slot taint metadata, and the debug/security API functions.

use crate::error::{LuaResult, runtime_error};
use crate::vm::callinfo::{LUA_MULTRET, TaintName};
use crate::vm::closure::{Closure, RustClosure};
use crate::vm::gc::arena::GcRef;
use crate::vm::state::{ClosureTaintCacheEntry, LuaState};
use crate::vm::table::Table;
use crate::vm::value::Val;

const CLOSURE_TAINT_KEY: &str = "__closure_taint";

// ---------------------------------------------------------------------------
// Registration
// ---------------------------------------------------------------------------

/// Register all taint API functions on the Lua state.
pub fn register_taint_api(state: &mut LuaState) -> LuaResult<()> {
    register_debug_functions(state)?;
    register_global_functions(state)?;
    Ok(())
}

fn ensure_runtime_tables(state: &LuaState) -> LuaResult<()> {
    state
        .gc
        .tables
        .get(state.global)
        .ok_or_else(|| runtime_error("global table missing"))?;
    state
        .gc
        .tables
        .get(state.registry)
        .ok_or_else(|| runtime_error("registry table missing"))?;
    Ok(())
}

/// The name in a Lua string. The running code mostly has the same taint: share
/// its text then.
fn decode_taint_name(state: &LuaState, value: Val) -> Option<TaintName> {
    let Val::Str(string_ref) = value else {
        return None;
    };
    let text = String::from_utf8_lossy(state.gc.string_arena.get(string_ref)?.data());
    match &state.call_stack[state.ci].taint {
        Some(current) if **current == *text => Some(TaintName::clone(current)),
        _ => Some(TaintName::from(text)),
    }
}

fn numeric_slot_index(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }

    let whole = value.trunc();
    if (value - whole).abs() > f64::EPSILON {
        return None;
    }

    format!("{whole:.0}").parse().ok()
}

fn register_debug_functions(state: &mut LuaState) -> LuaResult<()> {
    let debug_key = state.gc.intern_string_static(b"debug");
    let debug_table = {
        let global = state
            .gc
            .tables
            .get(state.global)
            .ok_or_else(|| runtime_error("global table missing"))?;
        match global.get_str(debug_key, &state.gc.string_arena) {
            Val::Table(t) => t,
            _ => return Ok(()), // debug lib not loaded
        }
    };
    set_fn(state, debug_table, "isglobalindex", isglobalindex)?;
    set_fn(state, debug_table, "setobjecttaint", setobjecttaint)?;
    set_fn(state, debug_table, "getstacktaint", getstacktaint)?;
    set_fn(state, debug_table, "setstacktaint", setstacktaint)?;
    set_fn(state, debug_table, "settaintmode", settaintmode)?;
    Ok(())
}

fn register_global_functions(state: &mut LuaState) -> LuaResult<()> {
    set_global_fn(state, "issecure", issecure)?;
    set_global_fn(state, "issecurevariable", issecurevariable)?;
    set_global_fn(state, "securecall", securecall)?;
    set_global_fn(state, "securecallfunction", securecall)?; // alias
    set_global_fn(state, "forceinsecure", forceinsecure)?;
    set_global_fn(state, "hooksecurefunc", hooksecurefunc)?;
    set_global_fn(state, "secureexecuterange", secureexecuterange)?;
    Ok(())
}

fn set_fn(
    state: &mut LuaState,
    table: crate::vm::gc::arena::GcRef<Table>,
    name: &str,
    func: fn(&mut LuaState) -> LuaResult<u32>,
) -> LuaResult<()> {
    let key = state.gc.intern_string(name.as_bytes());
    let closure = Closure::Rust(RustClosure::new(func, name));
    let closure_ref = state.gc.alloc_closure(closure);
    if let Some(t) = state.gc.tables.get_mut(table) {
        t.raw_set(
            Val::Str(key),
            Val::Function(closure_ref),
            &state.gc.string_arena,
        )?;
    }
    Ok(())
}

fn set_global_fn(
    state: &mut LuaState,
    name: &str,
    func: fn(&mut LuaState) -> LuaResult<u32>,
) -> LuaResult<()> {
    let key = state.gc.intern_string(name.as_bytes());
    let closure = Closure::Rust(RustClosure::new(func, name));
    let closure_ref = state.gc.alloc_closure(closure);
    if let Some(g) = state.gc.tables.get_mut(state.global) {
        g.raw_set(
            Val::Str(key),
            Val::Function(closure_ref),
            &state.gc.string_arena,
        )?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// debug.isglobalindex()
// ---------------------------------------------------------------------------

fn isglobalindex(state: &mut LuaState) -> LuaResult<u32> {
    state.push(Val::Bool(state.is_syntactic_global_lookup()));
    Ok(1)
}

// ---------------------------------------------------------------------------
// debug.setobjecttaint(func, taint)
// ---------------------------------------------------------------------------

fn setobjecttaint(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    let func_val = state.stack_get(state.base);
    let taint_val = state.stack_get(state.base + 1);

    let Val::Function(cl_ref) = func_val else {
        return Ok(0);
    };

    let name = decode_taint_name(state, taint_val);
    set_closure_taint(state, cl_ref, name.as_deref())?;
    Ok(0)
}

/// Set or clear a closure's taint without invoking Lua code.
///
/// The closure must still be alive. A stamp does not keep it alive during GC.
pub fn set_closure_taint(
    state: &mut LuaState,
    closure: GcRef<Closure>,
    taint: Option<&str>,
) -> LuaResult<()> {
    if state.gc.closures.get(closure).is_none() {
        return Err(runtime_error("closure has been collected"));
    }
    let slot = closure.index() as usize & (state.closure_taint_cache.len() - 1);
    if state.closure_taint_cache[slot]
        .as_ref()
        .is_some_and(|entry| entry.closure == closure)
    {
        state.closure_taint_cache[slot] = None;
    }
    let table = get_or_create_closure_taint_table(state)?;
    let value = taint.map_or(Val::Nil, |name| {
        Val::Str(state.gc.intern_string(name.as_bytes()))
    });
    state
        .gc
        .tables
        .get_mut(table)
        .ok_or_else(|| runtime_error("closure taint table missing"))?
        .raw_set(Val::Function(closure), value, &state.gc.string_arena)?;
    state.gc.barrier_back(table);
    Ok(())
}

/// Read a live closure's stamp without creating registry state.
#[inline]
pub fn get_closure_taint(state: &mut LuaState, closure: GcRef<Closure>) -> Option<TaintName> {
    if state.gc.closures.get(closure).is_none() {
        return None;
    }
    closure_taint_loaded(state, closure)
}

/// Whether a live closure's cached stamp is current and clean.
///
/// Returns false when the cache misses or the closure is tainted; callers
/// then take the full lookup path to recover the stamp name.
#[inline(always)]
pub(crate) fn closure_taint_cached_clean(state: &LuaState, closure: GcRef<Closure>) -> bool {
    let slot = closure.index() as usize & (state.closure_taint_cache.len() - 1);
    let Some(entry) = &state.closure_taint_cache[slot] else {
        return false;
    };
    entry.closure == closure && entry.taint.is_none() && closure_taint_entry_current(state, entry)
}

/// Read a stamp for a closure already confirmed live by the caller.
#[inline]
pub(crate) fn closure_taint_loaded(
    state: &mut LuaState,
    closure: GcRef<Closure>,
) -> Option<TaintName> {
    let slot = closure.index() as usize & (state.closure_taint_cache.len() - 1);
    if let Some(entry) = &state.closure_taint_cache[slot]
        && entry.closure == closure
        && closure_taint_entry_current(state, entry)
    {
        return entry.taint.clone();
    }
    let (taint, versions) = lookup_closure_taint(state, closure);
    if let Some((stamps, registry_version, stamps_version)) = versions {
        state.closure_taint_cache[slot] = Some(ClosureTaintCacheEntry {
            closure,
            stamps,
            registry_version,
            stamps_version,
            taint: taint.clone(),
        });
    }
    taint
}

#[inline(always)]
fn closure_taint_entry_current(state: &LuaState, entry: &ClosureTaintCacheEntry) -> bool {
    state
        .gc
        .tables
        .get(state.registry)
        .is_some_and(|registry| registry.version() == entry.registry_version)
        && state
            .gc
            .tables
            .get(entry.stamps)
            .is_some_and(|stamps| stamps.version() == entry.stamps_version)
}

fn lookup_closure_taint(
    state: &mut LuaState,
    closure: GcRef<Closure>,
) -> (Option<TaintName>, Option<(GcRef<Table>, u32, u32)>) {
    let key = state.gc.intern_string_static(CLOSURE_TAINT_KEY.as_bytes());
    let (value, stamps, registry_version, stamps_version) = {
        let Some(registry) = state.gc.tables.get(state.registry) else {
            return (None, None);
        };
        let registry_version = registry.version();
        let Val::Table(stamps) = registry.get_str(key, &state.gc.string_arena) else {
            return (None, None);
        };
        let Some(stamps_table) = state.gc.tables.get(stamps) else {
            return (None, None);
        };
        let stamps_version = stamps_table.version();
        let value = stamps_table.get(Val::Function(closure), &state.gc.string_arena);
        (value, stamps, registry_version, stamps_version)
    };
    (
        decode_taint_name(state, value),
        Some((stamps, registry_version, stamps_version)),
    )
}

/// Read the existing closure stamp during calls.
pub(crate) fn closure_taint(state: &mut LuaState, closure: GcRef<Closure>) -> Option<TaintName> {
    get_closure_taint(state, closure)
}

fn get_or_create_closure_taint_table(state: &mut LuaState) -> LuaResult<GcRef<Table>> {
    let key = state.gc.intern_string_static(CLOSURE_TAINT_KEY.as_bytes());
    if let Some(reg) = state.gc.tables.get(state.registry)
        && let Val::Table(t) = reg.get_str(key, &state.gc.string_arena)
    {
        return Ok(t);
    }
    let new_table = create_weak_closure_taint_table(state)?;
    state
        .gc
        .tables
        .get_mut(state.registry)
        .ok_or_else(|| runtime_error("registry table missing"))?
        .raw_set(Val::Str(key), Val::Table(new_table), &state.gc.string_arena)?;
    state.gc.barrier_back(state.registry);
    Ok(new_table)
}

fn create_weak_closure_taint_table(state: &mut LuaState) -> LuaResult<GcRef<Table>> {
    let mode_key = state.gc.intern_string_static(b"__mode");
    let weak_keys = state.gc.intern_string_static(b"k");
    let metatable = state.gc.alloc_table(Table::new());
    state
        .gc
        .tables
        .get_mut(metatable)
        .ok_or_else(|| runtime_error("closure taint metatable missing"))?
        .raw_set(
            Val::Str(mode_key),
            Val::Str(weak_keys),
            &state.gc.string_arena,
        )?;
    let new_table = state.gc.alloc_table(Table::new());
    state
        .gc
        .tables
        .get_mut(new_table)
        .ok_or_else(|| runtime_error("closure taint table missing"))?
        .set_metatable(Some(metatable));
    Ok(new_table)
}

// ---------------------------------------------------------------------------
// debug.getstacktaint()
// ---------------------------------------------------------------------------

fn getstacktaint(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    match crate::api::innermost_taint(state).cloned() {
        Some(name) => {
            let s = state.gc.intern_string(name.as_bytes());
            state.push(Val::Str(s));
            Ok(1)
        }
        None => Ok(0),
    }
}

// ---------------------------------------------------------------------------
// debug.setstacktaint(taint)
// ---------------------------------------------------------------------------

fn setstacktaint(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    let val = state.stack_get(state.base);
    let taint = match val {
        Val::Str(_) => decode_taint_name(state, val),
        _ => None,
    };
    // Apply the taint to the CALLER's CallInfo, not our own. Elune keeps
    // taint on a single per-thread slot (`L->stacktaint`) that persists
    // across the call; rilua uses per-CI storage, so the equivalent
    // "persist past this call" behavior requires writing to the frame
    // that will keep executing after setstacktaint returns.
    // Our own frame too: the caller takes the taint that this call leaves.
    let target = state.ci.saturating_sub(1);
    for frame in &mut state.call_stack[target..=state.ci] {
        frame.set_taint(taint.clone());
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// debug.settaintmode(mode)
// ---------------------------------------------------------------------------

fn settaintmode(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    let val = state.stack_get(state.base);
    state.taint_mode = !matches!(val, Val::Nil | Val::Bool(false) | Val::Num(0.0));
    Ok(0)
}

// ---------------------------------------------------------------------------
// issecure()
// ---------------------------------------------------------------------------

fn issecure(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    let secure = crate::api::state_is_secure(state);
    state.push(Val::Bool(secure));
    Ok(1)
}

// ---------------------------------------------------------------------------
// issecurevariable(table, key)
// ---------------------------------------------------------------------------

fn issecurevariable(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    let table_val = state.stack_get(state.base);
    let key_val = state.stack_get(state.base + 1);

    let Val::Table(table_ref) = table_val else {
        state.push(Val::Bool(true));
        return Ok(1);
    };

    let taint = match key_val {
        Val::Str(s) => {
            let bytes = state.gc.string_arena.get(s).map(|ls| ls.data().to_vec());
            bytes.and_then(|b| {
                state
                    .gc
                    .tables
                    .get(table_ref)
                    .and_then(|t| t.get_slot_taint_str(&b).map(ToString::to_string))
            })
        }
        Val::Num(n) => numeric_slot_index(n).and_then(|index| {
            state
                .gc
                .tables
                .get(table_ref)
                .and_then(|t| t.get_slot_taint_int(index).map(ToString::to_string))
        }),
        _ => None,
    };

    match taint {
        None => {
            state.push(Val::Bool(true));
            Ok(1)
        }
        Some(addon_name) => {
            let s = state.gc.intern_string(addon_name.as_bytes());
            state.push(Val::Bool(false));
            state.push(Val::Str(s));
            Ok(2)
        }
    }
}

// ---------------------------------------------------------------------------
// securecall(func, ...)
// ---------------------------------------------------------------------------

fn securecall(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    if state.base >= state.top {
        return Ok(0);
    }

    // Security queries inspect ancestors, so suspend the entire caller chain.
    // The callee still receives its own closure stamp through precall.
    let saved_taints: Vec<_> = state.call_stack[..=state.ci]
        .iter_mut()
        .map(|frame| frame.taint.take())
        .collect();

    let func_pos = state.base;
    let result = state.call_function(func_pos, LUA_MULTRET);
    let n_results = state.top.saturating_sub(func_pos) as u32;

    for (frame, taint) in state.call_stack.iter_mut().zip(saved_taints) {
        frame.taint = taint;
    }

    result?;
    Ok(n_results)
}

/// Call the function at `func_idx` with `taint` as the only visible stack taint.
///
/// Caller frames are suspended for the call, as in `securecall`, so
/// `issecure()` and `debug.getstacktaint()` inside the callee report `taint`
/// (`None` = secure). The callee frame receives `taint` instead of its closure
/// stamp; the stamp is not modified, so the call is reentrant. Caller taints
/// are restored on success and on error.
pub fn call_with_stack_taint(
    state: &mut LuaState,
    func_idx: usize,
    num_results: i32,
    taint: Option<TaintName>,
) -> LuaResult<()> {
    let saved_taints: Vec<_> = state.call_stack[..=state.ci]
        .iter_mut()
        .map(|frame| frame.taint.take())
        .collect();
    let result = state.call_function_with_taint(func_idx, num_results, taint);
    for (frame, taint) in state.call_stack.iter_mut().zip(saved_taints) {
        frame.taint = taint;
    }
    result
}

// ---------------------------------------------------------------------------
// forceinsecure()
// ---------------------------------------------------------------------------

fn forceinsecure(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    if let Some(ci) = state.call_stack.get_mut(state.ci) {
        ci.set_taint(Some(TaintName::from("")));
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// hooksecurefunc(table_or_name, name_or_hook, hook?)
// ---------------------------------------------------------------------------

fn hooksecurefunc(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    // TODO: full implementation needs wrapping original + hook
    // For now, no-op stub matching WoW's permissive behavior
    Ok(0)
}

// ---------------------------------------------------------------------------
// secureexecuterange(table, callback, ...)
// ---------------------------------------------------------------------------

fn secureexecuterange(state: &mut LuaState) -> LuaResult<u32> {
    ensure_runtime_tables(state)?;
    let table = state.stack_get(state.base);
    let callback = state.stack_get(state.base + 1);
    let (Val::Table(table_ref), Val::Function(_)) = (table, callback) else {
        return Err(runtime_error("Usage: secureexecuterange(table, callback)"));
    };

    let extra_args = (state.base + 2..state.top)
        .map(|idx| state.stack_get(idx))
        .collect::<Vec<_>>();
    // The traversal is live, as with `next`. Only the current key is kept on the
    // stack: a callback can remove it and run the collector.
    let key_slot = state.top;
    state.ensure_stack(1);
    state.push(Val::Nil);

    while let Some((key, value)) = next_secure_range_entry(state, table_ref, key_slot)? {
        state.stack_set(key_slot, key);
        let mut args = Vec::with_capacity(2 + extra_args.len());
        args.push(key);
        args.push(value);
        args.extend(extra_args.iter().copied());
        if let Err(error) = call_secure_range_callback(state, table_ref, callback, &args) {
            report_secure_range_error(state, error);
        }
    }

    state.top = key_slot;
    Ok(0)
}

fn next_secure_range_entry(
    state: &LuaState,
    table_ref: GcRef<Table>,
    key_slot: usize,
) -> LuaResult<Option<(Val, Val)>> {
    let key = state.stack_get(key_slot);
    crate::table_security::check_table_access(
        state,
        table_ref,
        Some(key),
        crate::table_security::TableAccess::Iterate,
    )?;
    state
        .gc
        .tables
        .get(table_ref)
        .ok_or_else(|| runtime_error("secureexecuterange table missing"))?
        .next(key, &state.gc.string_arena)
}

/// Hands the error to the host with the caller's stack and taint restored.
fn report_secure_range_error(state: &mut LuaState, error: Val) {
    let Some(reporter) = state.callback_error_reporter else {
        return;
    };
    let top = state.top;
    state.ensure_stack(1);
    state.stack_set(top, error);
    state.top = top + 1;
    reporter(state, error);
    state.top = top;
}

/// Calls one entry with the caller's taint, plus the taint of the entry that
/// `args` starts with. `Err` holds the error object, as `pcall` returns it.
fn call_secure_range_callback(
    state: &mut LuaState,
    table_ref: GcRef<Table>,
    callback: Val,
    args: &[Val],
) -> Result<(), Val> {
    let caller = SecureRangeCaller::capture(state);
    push_secure_range_call(state, callback, args);
    crate::vm::execute::propagate_slot_read_taint(state, table_ref, args[0]);

    state.error_object = None;
    let result = state
        .call_function(caller.call_base, 0)
        .map_err(|error| take_error_object(state, &error));
    caller.restore(state, result.is_err());
    result
}

fn push_secure_range_call(state: &mut LuaState, callback: Val, args: &[Val]) {
    let call_base = state.top;
    state.ensure_stack(1 + args.len());
    state.stack_set(call_base, callback);
    for (offset, arg) in args.iter().copied().enumerate() {
        state.stack_set(call_base + 1 + offset, arg);
    }
    state.top = call_base + 1 + args.len();
}

fn take_error_object(state: &mut LuaState, error: &crate::LuaError) -> Val {
    state
        .error_object
        .take()
        .unwrap_or_else(|| Val::Str(state.gc.intern_string(error.to_string().as_bytes())))
}

/// What one callback must leave unchanged for the next entry.
struct SecureRangeCaller {
    call_base: usize,
    base: usize,
    ci: usize,
    n_ccalls: u16,
    call_depth: u16,
    taint: Option<TaintName>,
    stamped: bool,
}

impl SecureRangeCaller {
    fn capture(state: &LuaState) -> Self {
        let frame = &state.call_stack[state.ci];
        Self {
            call_base: state.top,
            base: state.base,
            ci: state.ci,
            n_ccalls: state.n_ccalls,
            call_depth: state.call_depth,
            taint: frame.taint.clone(),
            stamped: frame.stamped,
        }
    }

    fn restore(self, state: &mut LuaState, failed: bool) {
        if failed {
            state.ci = self.ci;
            state.base = self.base;
            state.n_ccalls = self.n_ccalls;
            state.call_depth = self.call_depth;
            if state.ci < crate::vm::state::MAXCALLS {
                state.ci_overflow = false;
            }
            state.close_upvalues(self.call_base);
        }

        state.top = self.call_base;
        if let Some(ci) = state.call_stack.get_mut(state.ci) {
            ci.taint = self.taint;
            ci.stamped = self.stamped;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::stdlib::{StdLib, open_libs_selective};
    use crate::{Lua, LuaApiMut};

    fn new_state_with_taint_api() -> LuaState {
        let mut state = LuaState::new();
        open_libs_selective(&mut state, StdLib::BASE | StdLib::DEBUG)
            .expect("failed to open stdlib with taint api");
        state
    }

    fn string_val(state: &mut LuaState, value: &str) -> Val {
        Val::Str(state.gc.intern_string(value.as_bytes()))
    }

    fn decode_string(state: &LuaState, value: Val) -> String {
        match value {
            Val::Str(string_ref) => state
                .gc
                .string_arena
                .get(string_ref)
                .map(|s| String::from_utf8_lossy(s.data()).into_owned())
                .expect("missing string ref"),
            other => panic!("expected string, got {other:?}"),
        }
    }

    fn set_args(state: &mut LuaState, args: &[Val]) {
        state.base = 0;
        state.call_stack[state.ci].base = 0;
        state.top = 0;
        state.ensure_stack(args.len());
        for (idx, arg) in args.iter().enumerate() {
            state.stack_set(idx, *arg);
        }
        state.top = args.len();
    }

    fn assert_table_has_function(
        state: &mut LuaState,
        table_ref: crate::vm::gc::arena::GcRef<Table>,
        name: &str,
    ) {
        let key = state.gc.intern_string(name.as_bytes());
        let table = state.gc.tables.get(table_ref).expect("missing table");
        assert!(
            matches!(
                table.get(Val::Str(key), &state.gc.string_arena),
                Val::Function(_)
            ),
            "expected {name} to be a function"
        );
    }

    fn noop_callback(_state: &mut LuaState) -> LuaResult<u32> {
        Ok(0)
    }

    fn count_args_callback(state: &mut LuaState) -> LuaResult<u32> {
        let nargs = state.top.saturating_sub(state.base);
        state.push(Val::Num(nargs as f64));
        Ok(1)
    }

    fn sum_secure_range_callback(state: &mut LuaState) -> LuaResult<u32> {
        if state.call_stack[state.ci].taint.as_deref() != Some("CallerAddon") {
            return Err(runtime_error(
                "secureexecuterange callback has not the taint of its caller",
            ));
        }

        let value = state.stack_get(state.base + 1);
        let Val::Num(amount) = value else {
            return Err(runtime_error(
                "secureexecuterange callback expected number value",
            ));
        };

        let total_key = state.gc.intern_string_static(b"secure_range_total");
        let previous_total = state
            .gc
            .tables
            .get(state.global)
            .map(|global| global.get(Val::Str(total_key), &state.gc.string_arena))
            .unwrap_or(Val::Nil);
        let previous_total = match previous_total {
            Val::Num(total) => total,
            _ => 0.0,
        };

        state
            .gc
            .tables
            .get_mut(state.global)
            .expect("missing global table")
            .raw_set(
                Val::Str(total_key),
                Val::Num(previous_total + amount),
                &state.gc.string_arena,
            )?;

        if matches!(state.stack_get(state.base), Val::Num(1.0)) {
            return Err(runtime_error("keep going"));
        }

        Ok(0)
    }

    #[test]
    fn open_libs_selective_registers_taint_api() {
        let mut state = new_state_with_taint_api();
        let global_ref = state.global;
        assert_table_has_function(&mut state, global_ref, "issecure");
        assert_table_has_function(&mut state, global_ref, "issecurevariable");
        assert_table_has_function(&mut state, global_ref, "securecall");
        assert_table_has_function(&mut state, global_ref, "securecallfunction");
        assert_table_has_function(&mut state, global_ref, "forceinsecure");
        assert_table_has_function(&mut state, global_ref, "hooksecurefunc");
        assert_table_has_function(&mut state, global_ref, "secureexecuterange");

        let debug_key = state.gc.intern_string_static(b"debug");
        let debug_table_ref = match state
            .gc
            .tables
            .get(state.global)
            .expect("missing global table")
            .get(Val::Str(debug_key), &state.gc.string_arena)
        {
            Val::Table(table_ref) => table_ref,
            other => panic!("expected debug table, got {other:?}"),
        };

        assert_table_has_function(&mut state, debug_table_ref, "setobjecttaint");
        assert_table_has_function(&mut state, debug_table_ref, "getstacktaint");
        assert_table_has_function(&mut state, debug_table_ref, "setstacktaint");
        assert_table_has_function(&mut state, debug_table_ref, "settaintmode");
    }

    #[test]
    fn stack_taint_round_trips_and_updates_issecure() {
        let mut state = new_state_with_taint_api();

        let addon = string_val(&mut state, "MyAddon");
        set_args(&mut state, &[addon]);
        assert_eq!(setstacktaint(&mut state).expect("setstacktaint failed"), 0);
        assert_eq!(state.call_stack[state.ci].taint.as_deref(), Some("MyAddon"));

        set_args(&mut state, &[]);
        let result_start = state.top;
        assert_eq!(getstacktaint(&mut state).expect("getstacktaint failed"), 1);
        assert_eq!(
            decode_string(&state, state.stack_get(result_start)),
            "MyAddon"
        );

        set_args(&mut state, &[]);
        let result_start = state.top;
        assert_eq!(issecure(&mut state).expect("issecure failed"), 1);
        assert_eq!(state.stack_get(result_start), Val::Bool(false));

        set_args(&mut state, &[Val::Nil]);
        assert_eq!(setstacktaint(&mut state).expect("clear taint failed"), 0);
        assert_eq!(state.call_stack[state.ci].taint, None);

        set_args(&mut state, &[]);
        assert_eq!(getstacktaint(&mut state).expect("getstacktaint failed"), 0);

        set_args(&mut state, &[]);
        let result_start = state.top;
        assert_eq!(issecure(&mut state).expect("issecure failed"), 1);
        assert_eq!(state.stack_get(result_start), Val::Bool(true));
    }

    #[test]
    fn settaintmode_toggles_falsey_and_truthy_values() {
        let mut state = new_state_with_taint_api();

        set_args(&mut state, &[Val::Bool(false)]);
        assert_eq!(settaintmode(&mut state).expect("settaintmode failed"), 0);
        assert!(!state.taint_mode);

        set_args(&mut state, &[Val::Num(0.0)]);
        assert_eq!(settaintmode(&mut state).expect("settaintmode failed"), 0);
        assert!(!state.taint_mode);

        let addon = string_val(&mut state, "enabled");
        set_args(&mut state, &[addon]);
        assert_eq!(settaintmode(&mut state).expect("settaintmode failed"), 0);
        assert!(state.taint_mode);
    }

    #[test]
    fn issecurevariable_reports_tainted_slots() {
        let mut state = new_state_with_taint_api();
        let table_ref = state.gc.alloc_table(Table::new());
        {
            let table = state.gc.tables.get_mut(table_ref).expect("missing table");
            table.set_slot_taint_str(b"foo", "AddonA");
            table.set_slot_taint_int(7, "AddonB");
        }

        let foo = string_val(&mut state, "foo");
        set_args(&mut state, &[Val::Table(table_ref), foo]);
        let result_start = state.top;
        assert_eq!(
            issecurevariable(&mut state).expect("issecurevariable failed"),
            2
        );
        assert_eq!(state.stack_get(result_start), Val::Bool(false));
        assert_eq!(
            decode_string(&state, state.stack_get(result_start + 1)),
            "AddonA"
        );

        set_args(&mut state, &[Val::Table(table_ref), Val::Num(7.0)]);
        let result_start = state.top;
        assert_eq!(
            issecurevariable(&mut state).expect("issecurevariable failed"),
            2
        );
        assert_eq!(state.stack_get(result_start), Val::Bool(false));
        assert_eq!(
            decode_string(&state, state.stack_get(result_start + 1)),
            "AddonB"
        );

        let bar = string_val(&mut state, "bar");
        set_args(&mut state, &[Val::Table(table_ref), bar]);
        let result_start = state.top;
        assert_eq!(
            issecurevariable(&mut state).expect("issecurevariable failed"),
            1
        );
        assert_eq!(state.stack_get(result_start), Val::Bool(true));
    }

    fn leaf_taint_probe(state: &mut LuaState) -> LuaResult<u32> {
        let in_leaf = state.in_leaf_call();
        let secure = crate::api::state_is_secure(state);
        let origin = crate::api::stack_taint_origin(state).map(str::to_owned);
        state.leaf_result(0, Val::Bool(in_leaf));
        state.leaf_result(1, Val::Bool(secure));
        let origin_val = match origin {
            Some(origin) => Val::Str(state.gc.intern_string(origin.as_bytes())),
            None => Val::Nil,
        };
        state.leaf_result(2, origin_val);
        Ok(3)
    }

    #[test]
    fn leaf_dispatch_rejects_directly_written_and_replaced_closure_stamps() {
        let mut lua = Lua::new().expect("failed to create Lua state");
        crate::table_security::register_table_security(&mut lua).expect("register table security");
        lua.exec(
            r#"
            debug.settaintmode(true)
            local t, p, registry = {}, pairs, debug.getregistry()
            settablesecurity(t, 0)
            _warmClean = pcall(p, t)
            registry.__closure_taint = { [p] = 'Owner' }
            _warmStamped, _warmError = pcall(p, t)
            registry.__closure_taint = { [p] = 'ReplacementOwner' }
            _replacedStamped, _replacedError = pcall(p, t)
            "#,
        )
        .expect("warm stamp script should execute");
        assert!(lua.global::<bool>("_warmClean").expect("warm clean result"));
        assert!(
            !lua.global::<bool>("_warmStamped")
                .expect("warm stamped result")
        );
        assert!(
            lua.global::<bool>("_replacedStamped")
                .expect("replaced stamped result")
                == false
        );

        let mut cold = Lua::new().expect("failed to create cold Lua state");
        crate::table_security::register_table_security(&mut cold)
            .expect("register cold table security");
        cold.exec(
            r#"
            debug.settaintmode(true)
            local t, p, registry = {}, pairs, debug.getregistry()
            settablesecurity(t, 0)
            registry.__closure_taint = { [p] = 'ColdOwner' }
            _coldStamped, _coldError = pcall(p, t)
            "#,
        )
        .expect("cold stamp script should execute");
        assert!(
            !cold
                .global::<bool>("_coldStamped")
                .expect("cold stamped result")
        );
    }

    fn leaf_secure_iterator(state: &mut LuaState) -> LuaResult<u32> {
        let secure = Val::Bool(crate::api::state_is_secure(state));
        if state.in_leaf_call() {
            state.leaf_result(0, secure);
        } else {
            state.push(secure);
        }
        Ok(1)
    }

    #[test]
    fn leaf_iterator_dispatch_rejects_direct_closure_stamp() {
        let mut lua = Lua::new().expect("failed to create Lua state");
        LuaApiMut::register_leaf_function(&mut lua, "leafiter", leaf_secure_iterator)
            .expect("register leaf iterator");
        lua.exec(
            r#"
            debug.settaintmode(true)
            _iterClean = true
            for secure in leafiter do
                _iterClean = secure
                break
            end
            debug.getregistry().__closure_taint = { [leafiter] = 'Owner' }
            for secure in leafiter do
                _iterStamped = secure
                break
            end
            "#,
        )
        .expect("leaf iterator script should execute");
        assert!(
            lua.global::<bool>("_iterClean")
                .expect("clean iterator result"),
            "clean iterator should use the leaf path"
        );
        assert!(
            !lua.global::<bool>("_iterStamped")
                .expect("stamped iterator result"),
            "stamped iterator must run with its closure stamp"
        );
    }

    fn empty_rust_function(_state: &mut LuaState) -> LuaResult<u32> {
        Ok(0)
    }

    #[test]
    fn leaf_dispatch_reads_replaced_rust_closure_function_pointer() {
        let mut lua = Lua::new().expect("failed to create Lua state");
        lua.exec(
            r#"
            _firstIsNext = (pairs({}) == next)
            _observed = pairs({})
            "#,
        )
        .expect("initial pairs script should execute");
        let Val::Function(handle) = lua.get_global_val("pairs") else {
            panic!("pairs is not a function");
        };
        let rust = match lua.state_mut().gc.closures.get_mut(handle) {
            Some(Closure::Rust(rust)) => rust,
            _ => panic!("pairs closure is not a Rust function"),
        };
        rust.func = empty_rust_function;
        lua.exec("_observedAfterReplace = pairs({})")
            .expect("replaced pairs script should execute");
        assert!(
            lua.global::<bool>("_firstIsNext")
                .expect("first pairs result"),
            "original pairs should return next"
        );
        assert_eq!(
            lua.global::<Option<String>>("_observedAfterReplace")
                .expect("post-replacement result"),
            None,
            "replaced zero-result function must not return next"
        );
    }

    #[test]
    fn leaf_fast_path_runs_under_taint_with_stack_wide_taint_visible() {
        let mut lua = Lua::new().expect("failed to create Lua state");
        LuaApiMut::register_leaf_function(&mut lua, "leafprobe", leaf_taint_probe)
            .expect("register leaf probe");
        lua.exec(
            r#"
            local function tainted()
                _leaf, _secure, _origin = leafprobe()
                local t = { marker = 1 }
                local iter, state, init = pairs(t)
                _pairsOk = iter == next and state == t and init == nil
            end
            debug.setobjecttaint(tainted, 'LeafCaller')
            securecallfunction(tainted)
            _afterSecure, _afterOrigin = issecure(), debug.getstacktaint()
            "#,
        )
        .expect("leaf taint script should execute");

        let in_leaf: bool = lua.global("_leaf").expect("leaf flag");
        let secure: bool = lua.global("_secure").expect("secure flag");
        let origin: String = lua.global("_origin").expect("taint origin");
        let after_secure: bool = lua.global("_afterSecure").expect("after secure flag");
        let after_origin: Option<String> = lua.global("_afterOrigin").expect("after origin");
        let pairs_ok: bool = lua.global("_pairsOk").expect("pairs result");
        assert!(in_leaf, "tainted caller should still use the leaf path");
        assert!(!secure);
        assert_eq!(origin, "LeafCaller");
        assert!(pairs_ok);
        assert!(after_secure, "taint ends with the secure call");
        assert_eq!(after_origin, None);
    }

    fn call_secure_with_explicit_taint(state: &mut LuaState) -> LuaResult<u32> {
        let func_idx = state.base;
        call_with_stack_taint(state, func_idx, LUA_MULTRET, None)?;
        Ok(state.top.saturating_sub(func_idx) as u32)
    }

    #[test]
    fn call_with_stack_taint_overrides_stamp_for_one_reentrant_call() {
        let mut lua = Lua::new().expect("failed to create Lua state");
        LuaApiMut::register_function(&mut lua, "callsecure", call_secure_with_explicit_taint)
            .expect("register callsecure");
        lua.exec(
            r#"
            local function probe(depth)
                local secure, taint = issecure(), debug.getstacktaint()
                if depth > 0 then
                    local nestedSecure, nestedTaint = probe(depth - 1)
                    return secure, taint, nestedSecure, nestedTaint
                end
                return secure, taint
            end
            debug.setobjecttaint(probe, "OwnerAddon")
            local function failing() error("boom") end
            local function caller()
                local secure, taint, nestedSecure, nestedTaint = callsecure(probe, 1)
                _secure, _taint = secure, taint
                _nestedSecure, _nestedTaint = nestedSecure, nestedTaint
                _afterCallTaint = debug.getstacktaint()
                _okFailing, _failingMessage = pcall(callsecure, failing)
                _afterErrorTaint = debug.getstacktaint()
                _directSecure, _directTaint = probe(0)
            end
            debug.setobjecttaint(caller, "CallerAddon")
            caller()
            "#,
        )
        .expect("explicit taint call script should execute");

        let secure: bool = lua.global("_secure").expect("secure flag");
        let taint: Option<String> = lua.global("_taint").expect("taint");
        let nested_secure: bool = lua.global("_nestedSecure").expect("nested secure flag");
        let nested_taint: String = lua.global("_nestedTaint").expect("nested taint");
        let after_call: String = lua.global("_afterCallTaint").expect("after call taint");
        let ok_failing: bool = lua.global("_okFailing").expect("pcall status");
        let failing_message: String = lua.global("_failingMessage").expect("error message");
        let after_error: String = lua.global("_afterErrorTaint").expect("after error taint");
        let direct_secure: bool = lua.global("_directSecure").expect("direct secure flag");
        let direct_taint: String = lua.global("_directTaint").expect("direct taint");

        assert!(
            secure,
            "explicit secure call must hide caller and stamp taint"
        );
        assert_eq!(taint, None);
        assert!(!nested_secure, "recursive call keeps the closure stamp");
        assert_eq!(nested_taint, "OwnerAddon");
        assert_eq!(after_call, "CallerAddon");
        assert!(!ok_failing);
        assert!(failing_message.ends_with("boom"), "{failing_message}");
        assert_eq!(after_error, "CallerAddon");
        assert!(!direct_secure, "closure stamp must not be modified");
        assert_eq!(direct_taint, "OwnerAddon");
    }

    #[test]
    fn reading_tainted_global_taints_lua_execution_path() {
        let mut lua = Lua::new().expect("failed to create Lua state");
        lua.state_mut().taint_mode = true;

        lua.exec(
            r#"
            debug.setstacktaint("AddonA")
            TaintedHelper = function()
                _calleeSecure = issecure()
                _calleeTaint = debug.getstacktaint()
            end
            _slotSecure, _slotOwner = issecurevariable(_G, "TaintedHelper")

            debug.setstacktaint(nil)
            _beforeSecure = issecure()
            TaintedHelper()
            _afterSecure = issecure()
            "#,
        )
        .expect("taint propagation script should execute");

        let slot_secure: bool = lua.global("_slotSecure").expect("slot secure flag");
        let slot_owner: String = lua.global("_slotOwner").expect("slot owner");
        let before_secure: bool = lua.global("_beforeSecure").expect("before secure flag");
        let callee_secure: bool = lua.global("_calleeSecure").expect("callee secure flag");
        let callee_taint: String = lua.global("_calleeTaint").expect("callee taint");
        let after_secure: bool = lua.global("_afterSecure").expect("after secure flag");

        assert!(!slot_secure);
        assert_eq!(slot_owner, "AddonA");
        assert!(before_secure);
        assert!(!callee_secure);
        assert_eq!(callee_taint, "AddonA");
        assert!(!after_secure);
    }

    #[test]
    fn setobjecttaint_stores_function_taint_with_closure_key() {
        let mut state = new_state_with_taint_api();
        let closure_ref = state
            .gc
            .alloc_closure(Closure::Rust(RustClosure::new(noop_callback, "noop")));
        let addon = string_val(&mut state, "RegistryAddon");

        set_args(&mut state, &[Val::Function(closure_ref), addon]);
        assert_eq!(
            setobjecttaint(&mut state).expect("setobjecttaint failed"),
            0
        );

        let taint_table = get_or_create_closure_taint_table(&mut state).unwrap();
        let stored = state
            .gc
            .tables
            .get(taint_table)
            .expect("missing taint table")
            .get(Val::Function(closure_ref), &state.gc.string_arena);
        assert_eq!(decode_string(&state, stored), "RegistryAddon");
        assert_eq!(
            get_closure_taint(&mut state, closure_ref).as_deref(),
            Some("RegistryAddon")
        );
    }

    #[test]
    fn closure_stamp_cache_tracks_direct_registry_and_stamp_table_writes() {
        let mut lua = Lua::new().expect("failed to create Lua state");
        lua.exec(
            r#"
            local probe = debug.getstacktaint
            local function f(read)
                if read then
                    local name = probe()
                    return name
                end
            end
            debug.setobjecttaint(f, 'A')
            local stamps = debug.getregistry().__closure_taint
            f(false)
            stamps[f] = 'B'
            _observed = f(true)
            local replacement = {}
            replacement[f] = 'C'
            debug.getregistry().__closure_taint = replacement
            _observedReplaced = f(true)
            "#,
        )
        .expect("direct stamp write script should execute");

        let observed: String = lua.global("_observed").expect("observed stamp");
        let observed_replaced: String = lua
            .global("_observedReplaced")
            .expect("observed replaced stamp");
        assert_eq!(observed, "B");
        assert_eq!(observed_replaced, "C");
    }

    #[test]
    fn first_closure_stamp_survives_incremental_registry_publication() {
        let mut state = new_state_with_taint_api();
        let closure = state
            .gc
            .alloc_closure(Closure::Rust(RustClosure::new(noop_callback, "noop")));
        state.push(Val::Function(closure));
        for _ in 0..1000 {
            if state
                .gc
                .tables
                .color(state.registry)
                .is_some_and(|color| color.is_black())
            {
                break;
            }
            state.gc_singlestep().unwrap();
        }
        assert!(
            state
                .gc
                .tables
                .color(state.registry)
                .is_some_and(|color| color.is_black())
        );
        set_closure_taint(&mut state, closure, Some("IncrementalAddon")).unwrap();
        for _ in 0..1000 {
            if state.gc.gc_state.phase == crate::vm::gc::collector::GcPhase::Pause {
                break;
            }
            state.gc_singlestep().unwrap();
        }
        assert_eq!(
            state.gc.gc_state.phase,
            crate::vm::gc::collector::GcPhase::Pause
        );
        assert_eq!(
            get_closure_taint(&mut state, closure).as_deref(),
            Some("IncrementalAddon")
        );
    }

    #[test]
    fn later_closure_stamp_survives_incremental_table_write() {
        let mut state = new_state_with_taint_api();
        let table = get_or_create_closure_taint_table(&mut state).unwrap();
        let closure = state
            .gc
            .alloc_closure(Closure::Rust(RustClosure::new(noop_callback, "noop")));
        state.push(Val::Function(closure));
        for _ in 0..1000 {
            if state
                .gc
                .tables
                .color(table)
                .is_some_and(|color| color.is_black())
            {
                break;
            }
            state.gc_singlestep().unwrap();
        }
        assert!(
            state
                .gc
                .tables
                .color(table)
                .is_some_and(|color| color.is_black())
        );
        set_closure_taint(&mut state, closure, Some("LaterAddon")).unwrap();
        for _ in 0..1000 {
            if state.gc.gc_state.phase == crate::vm::gc::collector::GcPhase::Pause {
                break;
            }
            state.gc_singlestep().unwrap();
        }
        assert_eq!(
            state.gc.gc_state.phase,
            crate::vm::gc::collector::GcPhase::Pause
        );
        assert_eq!(
            get_closure_taint(&mut state, closure).as_deref(),
            Some("LaterAddon")
        );
    }

    #[test]
    fn securecall_returns_results_and_restores_taint() {
        let mut state = new_state_with_taint_api();
        state.call_stack[state.ci].taint = Some("CallerAddon".into());
        let closure_ref = state.gc.alloc_closure(Closure::Rust(RustClosure::new(
            count_args_callback,
            "count_args",
        )));

        set_args(
            &mut state,
            &[Val::Function(closure_ref), Val::Num(1.0), Val::Num(2.0)],
        );
        assert_eq!(securecall(&mut state).expect("securecall failed"), 1);
        assert_eq!(state.stack_get(0), Val::Num(2.0));
        assert_eq!(
            state.call_stack[state.ci].taint.as_deref(),
            Some("CallerAddon")
        );
    }

    #[test]
    fn permissive_taint_stub_functions_remain_noops() {
        let mut state = new_state_with_taint_api();
        assert_eq!(
            hooksecurefunc(&mut state).expect("hooksecurefunc failed"),
            0
        );
        assert_eq!(forceinsecure(&mut state).expect("forceinsecure failed"), 0);
        assert_eq!(state.call_stack[state.ci].taint.as_deref(), Some(""));
    }

    #[test]
    fn secureexecuterange_visits_entries_with_the_callers_taint_and_continues_after_errors() {
        let mut state = new_state_with_taint_api();
        state.call_stack[state.ci].taint = Some("CallerAddon".into());

        let table_ref = state.gc.alloc_table(Table::new());
        state
            .gc
            .tables
            .get_mut(table_ref)
            .expect("missing test table")
            .raw_set(Val::Num(1.0), Val::Num(10.0), &state.gc.string_arena)
            .expect("failed to set array value");
        state
            .gc
            .tables
            .get_mut(table_ref)
            .expect("missing test table")
            .raw_set(Val::Num(2.0), Val::Num(20.0), &state.gc.string_arena)
            .expect("failed to set array value");
        let owner_key = state.gc.intern_string_static(b"owner");
        state
            .gc
            .tables
            .get_mut(table_ref)
            .expect("missing test table")
            .raw_set(Val::Str(owner_key), Val::Num(5.0), &state.gc.string_arena)
            .expect("failed to set hash value");

        let callback_ref = state.gc.alloc_closure(Closure::Rust(RustClosure::new(
            sum_secure_range_callback,
            "sum_secure_range",
        )));

        set_args(
            &mut state,
            &[Val::Table(table_ref), Val::Function(callback_ref)],
        );
        assert_eq!(
            secureexecuterange(&mut state).expect("secureexecuterange failed"),
            0
        );

        let total_key = state.gc.intern_string_static(b"secure_range_total");
        let total = state
            .gc
            .tables
            .get(state.global)
            .expect("missing global table")
            .get(Val::Str(total_key), &state.gc.string_arena);
        assert_eq!(total, Val::Num(35.0));
        assert_eq!(
            state.call_stack[state.ci].taint.as_deref(),
            Some("CallerAddon")
        );
    }

    /// The host side of `callback_error_reporter`: passes each error to Lua.
    fn collect_reported_error(state: &mut LuaState, error: Val) {
        let name = state.gc.intern_string_static(b"collect");
        let collect = state
            .gc
            .tables
            .get(state.global)
            .map(|global| global.get(Val::Str(name), &state.gc.string_arena))
            .unwrap_or(Val::Nil);
        let base = state.top;
        state.ensure_stack(2);
        state.stack_set(base, collect);
        state.stack_set(base + 1, error);
        state.top = base + 2;
        state.call_function(base, 0).expect("collect failed");
    }

    #[test]
    fn secureexecuterange_reports_every_failing_entry_and_continues() {
        let mut lua = Lua::new().expect("Lua::new failed");
        lua.state_mut().callback_error_reporter = Some(collect_reported_error);
        lua.exec(
            r#"
            local seen, visited, object = {}, 0, {}
            function collect(e) seen[#seen + 1] = e end
            secureexecuterange({ 1, 2, 3 }, function(key, value, extra)
                visited = visited + 1
                assert(extra == "extra")
                if value == 1 then error(object) end
                if value == 2 then local x; x.y = 1 end
            end, "extra")
            assert(visited == 3, visited)
            assert(#seen == 2, #seen)
            assert(seen[1] == object, "error object replaced")
            assert(seen[2]:find("attempt to index"), seen[2])

            local many = {}
            for i = 1, 500 do many[i] = i end
            secureexecuterange(many, function(key) error("entry " .. key, 0) end)
            assert(#seen == 502 and seen[502] == "entry 500", seen[#seen])
            "#,
        )
        .expect("script failed");
    }

    #[test]
    fn secureexecuterange_without_a_reporter_still_visits_later_entries() {
        let mut lua = Lua::new().expect("Lua::new failed");
        lua.exec(
            r#"
            local visited = 0
            secureexecuterange({ 1, 2 }, function() visited = visited + 1; error("lost") end)
            assert(visited == 2, visited)
            "#,
        )
        .expect("script failed");
    }

    #[test]
    fn secureexecuterange_traversal_is_live() {
        let mut lua = Lua::new().expect("Lua::new failed");
        lua.state_mut().callback_error_reporter = Some(collect_reported_error);
        lua.exec(
            r#"
            local errors, seen = {}, {}
            function collect(e) errors[#errors + 1] = tostring(e) end
            local entries = { "first", "removed", "old" }
            entries[{ tag = "a" }] = "hash"
            entries[{ tag = "b" }] = "hash"
            secureexecuterange(entries, function(key, value)
                if key == 1 then entries[2], entries[3] = nil, "new" end
                seen[#seen + 1] = value
                if type(key) == "table" then
                    entries[key] = nil
                    collectgarbage("collect")
                    collectgarbage("collect")
                    garbage = {}
                    for i = 1, 100 do garbage[i] = { tag = "reused" } end
                end
            end)
            assert(#errors == 0, errors[1])
            assert(table.concat(seen, " ") == "first new hash hash", table.concat(seen, " "))
            "#,
        )
        .expect("script failed");
    }

    #[test]
    fn secureexecuterange_rejects_wrong_arguments() {
        let mut lua = Lua::new().expect("Lua::new failed");
        lua.exec(
            r#"
            for _, args in ipairs({ { nil, print }, { {}, "print" }, {} }) do
                local ok, message = pcall(secureexecuterange, args[1], args[2])
                assert(not ok)
                assert(message:find("Usage: secureexecuterange(table, callback)", 1, true), message)
            end
            "#,
        )
        .expect("script failed");
    }

    #[test]
    fn secureexecuterange_callbacks_run_with_the_callers_taint() {
        let mut lua = Lua::new().expect("Lua::new failed");
        lua.exec(
            r#"
            debug.settaintmode("rw")
            local seen = {}
            local function note() seen[#seen + 1] = tostring((debug.getstacktaint())) end
            local entries = { 1, 2 }
            local function tainted_caller()
                secureexecuterange(entries, note)
                note()
            end
            debug.setobjecttaint(tainted_caller, "Addon")
            tainted_caller()
            assert(table.concat(seen, ",") == "Addon,Addon,Addon", "tainted caller: " .. table.concat(seen, ","))
            "#,
        )
        .expect("script failed");
    }

    #[test]
    fn secureexecuterange_taint_of_an_entry_covers_only_its_call() {
        let mut lua = Lua::new().expect("Lua::new failed");
        lua.exec(
            r#"
            debug.settaintmode("rw")
            local seen = {}
            local function note(key) seen[key] = tostring((debug.getstacktaint())) end
            entries = { "clean", "dirty", "clean" }
            local function taint_second() entries[2] = "dirty" end
            debug.setobjecttaint(taint_second, "Addon")
            securecallfunction(taint_second)
            secureexecuterange(entries, note)
            local after = tostring((debug.getstacktaint()))
            local result = table.concat(seen, ",") .. ";" .. after
            assert(result == "nil,Addon,nil;nil", result)
            "#,
        )
        .expect("script failed");
    }

    /// Runs `script` with `run(fn)`, which calls `fn` from a function of the
    /// add-on `Addon`, and with `writer(t, k)`, which tells who wrote `t[k]`.
    fn run_taint_script(script: &str) {
        let mut lua = Lua::new().expect("Lua::new failed");
        lua.exec(
            r#"
            debug.settaintmode("rw")
            function run(fn, ...) local a, b = fn(...) return a, b end
            debug.setobjecttaint(run, "Addon")
            function writer(t, k) return select(2, issecurevariable(t, k)) or "secure" end
            "#,
        )
        .expect("prelude failed");
        lua.exec(script).expect("script failed");
    }

    #[test]
    fn store_of_an_unstamped_function_has_the_taint_of_its_caller() {
        run_taint_script(
            r#"
            local t = {}
            local function store(key) t[key] = true end
            local function nested(key) store(key) end
            nested("secure")
            assert(writer(t, "secure") == "secure")
            run(nested, "called")
            run(function() pcall(nested, "protected") end)
            run(function() local o = setmetatable({}, { __call = function() store("metamethod") end }) o() end)
            run(function() return nested("tail") end)
            run(function() for _ in function() store("iterator") end do end end)
            nested("secure")
            for _, key in ipairs({ "called", "protected", "metamethod", "tail", "iterator" }) do
                assert(writer(t, key) == "Addon", key .. ": " .. writer(t, key))
            end
            assert(writer(t, "secure") == "Addon", "a caller without a taint keeps that of the add-on")
            "#,
        );
    }

    #[test]
    fn error_handler_and_caller_have_the_taint_of_the_failed_function() {
        run_taint_script(
            r#"
            local t = {}
            local function record(key) t[key] = true end
            local function fail() run(function() error("boom") end) end
            for name, call in pairs({
                handler = function() xpcall(fail, function() record("handler") end) end,
                native = function() xpcall(function() run(string.rep) end, function() record("native") end) end,
                pcall = function() pcall(fail) end,
            }) do
                securecall(function()
                    call()
                    record("after " .. name)
                end)
                assert(writer(t, "after " .. name) == "Addon", name)
            end
            assert(writer(t, "handler") == "Addon", writer(t, "handler"))
            assert(writer(t, "native") == "Addon", writer(t, "native"))

            local function stamped() pcall(fail); record("own") end
            debug.setobjecttaint(stamped, "Other")
            securecall(stamped)
            assert(writer(t, "own") == "Other", "a function with its own taint gets it back")
            assert(issecure())
            "#,
        );
    }

    #[test]
    fn a_tag_that_a_called_function_reads_stays_with_its_caller() {
        run_taint_script(
            r#"
            shared, other = {}, {}
            local function tag() shared.value = 1 end
            debug.setobjecttaint(tag, "First")
            securecall(tag)
            tag = function() other.value = 1 end
            debug.setobjecttaint(tag, "Second")
            securecall(tag)
            local t = {}
            local function read(from) return from.value end
            local function secure_caller()
                read(shared)
                t.first = true
                pcall(read, other)
                t.second = true
            end
            local function own_caller() read(shared); t.own = true end
            debug.setobjecttaint(own_caller, "Addon")
            securecall(own_caller)
            assert(writer(t, "own") == "Addon", writer(t, "own"))
            securecall(secure_caller)
            assert(writer(t, "first") == "First", writer(t, "first"))
            assert(writer(t, "second") == "Second", writer(t, "second"))
            assert(issecure(), "securecall restores the caller")
            read(shared)
            assert(debug.getstacktaint() == "First")
            "#,
        );
    }

    #[test]
    fn a_finalizer_leaves_no_taint_with_the_running_function() {
        run_taint_script(
            r#"
            local ran
            local function finalize() ran = true end
            debug.setobjecttaint(finalize, "Addon")
            for _ = 1, 3 do getmetatable(newproxy(true)).__gc = finalize end
            collectgarbage()
            assert(ran and issecure())
            "#,
        );
    }

    #[test]
    fn a_tag_that_one_chunk_reads_does_not_stay_with_the_host() {
        let mut lua = Lua::new().expect("Lua::new failed");
        lua.exec(
            r#"
            debug.settaintmode("rw")
            shared = {}
            function tag() shared.value = 1 end
            debug.setobjecttaint(tag, "Addon")
            securecall(tag)
            local _ = shared.value
            assert(not issecure())
            "#,
        )
        .expect("first chunk failed");
        lua.exec("assert(issecure(), 'the next chunk starts secure')")
            .expect("second chunk failed");
    }

    #[test]
    fn a_tag_replaces_an_inherited_taint_but_not_the_stamp_of_the_function() {
        run_taint_script(
            r#"
            shared = {}
            local function tag() shared.value = 1 end
            debug.setobjecttaint(tag, "Other")
            securecall(tag)
            local t = {}
            local function read(key) local _ = shared.value; t[key] = true end
            securecall(run, read, "inherited")
            local function stamped() local _ = shared.value; t.own = true end
            debug.setobjecttaint(stamped, "Addon")
            securecall(stamped)
            assert(writer(t, "inherited") == "Other", writer(t, "inherited"))
            assert(writer(t, "own") == "Addon", writer(t, "own"))
            "#,
        );
    }

    #[test]
    fn coroutine_runs_with_the_taint_of_its_present_resumer() {
        run_taint_script(
            r#"
            local t = {}
            local function store(key) t[key] = true end
            local function body() store("first"); coroutine.yield(); store("second") end
            local tainted, secure = coroutine.create(body), coroutine.create(body)
            securecall(run, coroutine.resume, tainted)
            assert(writer(t, "first") == "Addon", writer(t, "first"))
            assert(coroutine.resume(tainted))
            assert(writer(t, "second") == "secure", writer(t, "second"))
            assert(coroutine.resume(secure))
            assert(writer(t, "first") == "secure", writer(t, "first"))
            securecall(run, coroutine.resume, secure)
            assert(writer(t, "second") == "Addon", writer(t, "second"))

            shared = {}
            local function tag() shared.value = 1 end
            debug.setobjecttaint(tag, "Other")
            securecall(tag)
            for _, stop in ipairs({ coroutine.yield, error, tostring }) do
                local function resume_reader()
                    local co = coroutine.create(function() local _ = shared.value; stop("end") end)
                    coroutine.resume(co)
                    return debug.getstacktaint()
                end
                assert(securecall(resume_reader) == "Other")
            end
            assert(issecure())
            "#,
        );
    }
}
