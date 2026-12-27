//! A value that is written into an already marked closure or upvalue survives the running cycle.
//!
//! Each test marks the closure `target`, does one write, ends the cycle and reads the value back.

use crate::vm::gc::collector::GcPhase;
use crate::{Function, Lua, LuaApi, LuaApiMut, LuaResult, Table};

const PLAIN_TARGET: &str = "function target() end
    function fresh() return {marker = 'kept'} end";
const READ_ENVIRONMENT: &str = "assert(getfenv(target).marker == 'kept')";

fn step_until(lua: &mut Lua, done: impl Fn(&Lua) -> bool) -> LuaResult<()> {
    for _ in 0..1_000_000 {
        if done(lua) {
            return Ok(());
        }
        lua.state_mut().gc_singlestep()?;
    }
    unreachable!("the collector did not reach the expected point");
}

fn target_is_marked(lua: &Lua, target: Function) -> bool {
    let gc = &lua.state().gc;
    gc.gc_state.phase == GcPhase::Propagate
        && gc
            .closures
            .color(target.gc_ref())
            .is_some_and(|color| color.is_black())
}

fn assert_kept(
    setup: &str,
    write: impl FnOnce(&mut Lua, &Function) -> LuaResult<()>,
    read: &str,
) -> LuaResult<()> {
    let mut lua = Lua::new()?;
    lua.gc_stop();
    lua.exec(setup)?;
    let target: Function = lua.global("target")?;
    step_until(&mut lua, |lua| target_is_marked(lua, target))?;
    write(&mut lua, &target)?;
    assert!(
        target_is_marked(&lua, target),
        "the write must not end the cycle"
    );
    step_until(&mut lua, |lua| {
        lua.state().gc.gc_state.phase == GcPhase::Pause
    })?;
    lua.exec(read)
}

fn fresh_table(lua: &mut Lua) -> LuaResult<Table> {
    let fresh: Function = lua.global("fresh")?;
    let values = lua.call_function(&fresh, &[])?;
    crate::FromLua::from_lua(values[0], lua)
}

#[test]
fn setfenv_keeps_the_new_environment() -> LuaResult<()> {
    let write = |lua: &mut Lua, _: &Function| lua.exec("setfenv(target, fresh())");
    assert_kept(PLAIN_TARGET, write, READ_ENVIRONMENT)
}

#[test]
fn debug_setfenv_keeps_the_new_environment() -> LuaResult<()> {
    let write = |lua: &mut Lua, _: &Function| lua.exec("debug.setfenv(target, fresh())");
    assert_kept(PLAIN_TARGET, write, READ_ENVIRONMENT)
}

#[test]
fn debug_setfenv_keeps_the_new_environment_of_a_native_function() -> LuaResult<()> {
    let write = |lua: &mut Lua, _: &Function| lua.exec("debug.setfenv(target, fresh())");
    assert_kept(
        "target = math.sin; function fresh() return {marker = 'kept'} end",
        write,
        "assert(debug.getfenv(target).marker == 'kept')",
    )
}

#[test]
fn api_set_fenv_keeps_the_new_environment() -> LuaResult<()> {
    let write = |lua: &mut Lua, target: &Function| {
        let env = fresh_table(lua)?;
        lua.set_fenv(target, &env)
    };
    assert_kept(PLAIN_TARGET, write, READ_ENVIRONMENT)
}

#[test]
fn api_state_set_fenv_keeps_the_new_environment() -> LuaResult<()> {
    let write = |lua: &mut Lua, target: &Function| {
        let env = fresh_table(lua)?;
        crate::api::state_set_fenv(lua.state_mut(), target, &env)
    };
    assert_kept(PLAIN_TARGET, write, READ_ENVIRONMENT)
}

#[test]
fn module_keeps_the_environment_of_its_caller() -> LuaResult<()> {
    let write = |lua: &mut Lua, _: &Function| {
        lua.exec("target(); package.loaded.barrier_module = nil; barrier_module = nil")
    };
    assert_kept(
        "function target() module('barrier_module') end",
        write,
        "assert(getfenv(target)._NAME == 'barrier_module')",
    )
}

#[test]
fn debug_setupvalue_keeps_the_new_value() -> LuaResult<()> {
    let write = |lua: &mut Lua, _: &Function| lua.exec("debug.setupvalue(target, 1, fresh())");
    assert_kept(
        "local held; function target() return held end
         function fresh() return {marker = 'kept'} end",
        write,
        "assert(target().marker == 'kept')",
    )
}

/// The coroutine is held by a weak table only, so its own stack does not keep the value.
#[test]
fn a_yield_keeps_the_captured_value_of_a_dropped_coroutine() -> LuaResult<()> {
    let write = |lua: &mut Lua, _: &Function| lua.exec("coroutine.resume(weak.thread)");
    assert_kept(
        "weak = setmetatable({}, {__mode = 'v'})
         function start()
             weak.thread = coroutine.create(function()
                 local held
                 function target() return held end
                 coroutine.yield()
                 held = {marker = 'kept'}
                 coroutine.yield()
             end)
             coroutine.resume(weak.thread)
         end
         start()",
        write,
        "assert(target().marker == 'kept')",
    )
}
