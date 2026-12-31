//! A value that is written into an already marked object survives the running cycle.
//!
//! Each test marks the object `target`, does one write, ends the cycle and reads the value back.

use crate::vm::gc::collector::GcPhase;
use crate::{AnyUserData, Function, Lua, LuaApi, LuaApiMut, LuaResult, Table, Val};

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

fn in_mark_phase(lua: &Lua) -> bool {
    lua.state().gc.gc_state.phase == GcPhase::Propagate
}

fn is_marked(lua: &Lua, target: Val) -> bool {
    let gc = &lua.state().gc;
    let color = match target {
        Val::Function(r) => gc.closures.color(r),
        Val::Table(r) => gc.tables.color(r),
        Val::Userdata(r) => gc.userdata.color(r),
        _ => None,
    };
    in_mark_phase(lua) && color.is_some_and(super::Color::is_black)
}

fn with_marked_target(setup: &str) -> LuaResult<Lua> {
    let mut lua = Lua::new()?;
    lua.gc_stop();
    lua.exec(setup)?;
    let target: Val = lua.global("target")?;
    step_until(&mut lua, |lua| is_marked(lua, target))?;
    Ok(lua)
}

fn assert_kept(
    setup: &str,
    write: impl FnOnce(&mut Lua) -> LuaResult<()>,
    read: &str,
) -> LuaResult<()> {
    let mut lua = with_marked_target(setup)?;
    write(&mut lua)?;
    assert!(in_mark_phase(&lua), "the write must not end the cycle");
    step_until(&mut lua, |lua| {
        lua.state().gc.gc_state.phase == GcPhase::Pause
    })?;
    lua.exec(read)
}

fn assert_script_keeps(setup: &str, write: &str, read: &str) -> LuaResult<()> {
    assert_kept(setup, |lua| lua.exec(write), read)
}

fn fresh_table(lua: &mut Lua) -> LuaResult<Table> {
    let fresh: Function = lua.global("fresh")?;
    let values = lua.call_function(&fresh, &[])?;
    crate::FromLua::from_lua(values[0], lua)
}

#[test]
fn setfenv_keeps_the_new_environment() -> LuaResult<()> {
    let write = |lua: &mut Lua| lua.exec("setfenv(target, fresh())");
    assert_kept(PLAIN_TARGET, write, READ_ENVIRONMENT)
}

#[test]
fn debug_setfenv_keeps_the_new_environment() -> LuaResult<()> {
    let write = |lua: &mut Lua| lua.exec("debug.setfenv(target, fresh())");
    assert_kept(PLAIN_TARGET, write, READ_ENVIRONMENT)
}

#[test]
fn debug_setfenv_keeps_the_new_environment_of_a_native_function() -> LuaResult<()> {
    let write = |lua: &mut Lua| lua.exec("debug.setfenv(target, fresh())");
    assert_kept(
        "target = math.sin; function fresh() return {marker = 'kept'} end",
        write,
        "assert(debug.getfenv(target).marker == 'kept')",
    )
}

#[test]
fn api_set_fenv_keeps_the_new_environment() -> LuaResult<()> {
    let write = |lua: &mut Lua| {
        let target: Function = lua.global("target")?;
        let env = fresh_table(lua)?;
        lua.set_fenv(&target, &env)
    };
    assert_kept(PLAIN_TARGET, write, READ_ENVIRONMENT)
}

#[test]
fn api_state_set_fenv_keeps_the_new_environment() -> LuaResult<()> {
    let write = |lua: &mut Lua| {
        let target: Function = lua.global("target")?;
        let env = fresh_table(lua)?;
        crate::api::state_set_fenv(lua.state_mut(), &target, &env)
    };
    assert_kept(PLAIN_TARGET, write, READ_ENVIRONMENT)
}

#[test]
fn module_keeps_the_environment_of_its_caller() -> LuaResult<()> {
    let write = |lua: &mut Lua| {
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
    let write = |lua: &mut Lua| lua.exec("debug.setupvalue(target, 1, fresh())");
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
    let write = |lua: &mut Lua| lua.exec("coroutine.resume(weak.thread)");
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

const FRESH: &str = "function fresh() return {marker = 'kept'} end";
const READ_METATABLE: &str = "assert(debug.getmetatable(target).marker == 'kept')";

fn table_target() -> String {
    format!("target = {{}} {FRESH}")
}

fn userdata_target() -> String {
    format!("target = newproxy() {FRESH}")
}

#[test]
fn debug_setmetatable_keeps_the_metatable_of_a_table() -> LuaResult<()> {
    let write = "debug.setmetatable(target, fresh())";
    assert_script_keeps(&table_target(), write, READ_METATABLE)
}

#[test]
fn debug_setmetatable_keeps_the_metatable_of_a_userdata() -> LuaResult<()> {
    let write = "debug.setmetatable(target, fresh())";
    assert_script_keeps(&userdata_target(), write, READ_METATABLE)
}

#[test]
fn debug_setmetatable_keeps_the_metatable_of_a_type() -> LuaResult<()> {
    let read = "assert(debug.getmetatable(1).marker == 'kept')";
    assert_script_keeps(&table_target(), "debug.setmetatable(1, fresh())", read)
}

#[test]
fn table_handle_keeps_the_metatable() -> LuaResult<()> {
    let write = |lua: &mut Lua| {
        let target: Table = lua.global("target")?;
        let metatable = fresh_table(lua)?;
        target.set_metatable(lua.state_mut(), Some(metatable))
    };
    assert_kept(&table_target(), write, READ_METATABLE)
}

#[test]
fn userdata_handle_keeps_the_metatable() -> LuaResult<()> {
    let write = |lua: &mut Lua| {
        let target: AnyUserData = lua.global("target")?;
        let metatable = fresh_table(lua)?;
        target.set_metatable(lua.state_mut(), Some(metatable))
    };
    assert_kept(&userdata_target(), write, READ_METATABLE)
}

#[test]
fn debug_setfenv_keeps_the_environment_of_a_userdata() -> LuaResult<()> {
    let read = "assert(debug.getfenv(target).marker == 'kept')";
    assert_script_keeps(&userdata_target(), "debug.setfenv(target, fresh())", read)
}

const FRESH_GLOBALS: &str = "target = {}
    function fresh() return setmetatable({marker = 'kept'}, {__index = _G}) end
    function end_cycle() repeat until collectgarbage('step', 1000) end";

#[test]
fn setfenv_keeps_the_environment_of_the_main_thread() -> LuaResult<()> {
    assert_script_keeps(
        FRESH_GLOBALS,
        "setfenv(0, fresh())",
        "assert(marker == 'kept')",
    )
}

#[test]
fn debug_setfenv_keeps_the_environment_of_the_running_coroutine() -> LuaResult<()> {
    let mut lua = with_marked_target(FRESH_GLOBALS)?;
    lua.exec(
        "assert(coroutine.resume(coroutine.create(function()
             debug.setfenv(coroutine.running(), fresh())
             end_cycle()
             assert(getfenv(0).marker == 'kept')
         end)))",
    )
}

#[test]
fn a_running_coroutine_keeps_the_environment_of_its_resumer() -> LuaResult<()> {
    let mut lua = with_marked_target(FRESH_GLOBALS)?;
    lua.exec(
        "local coroutine_with_old_globals = coroutine.create(function() end_cycle() end)
         setfenv(0, fresh())
         assert(coroutine.resume(coroutine_with_old_globals))
         assert(getfenv(0).marker == 'kept')",
    )
}

#[test]
fn seeall_keeps_a_new_metatable() -> LuaResult<()> {
    let read = "assert(target.print == print)";
    assert_script_keeps("target = {}", "package.seeall(target)", read)
}

#[test]
fn seeall_keeps_the_globals_in_a_present_metatable() -> LuaResult<()> {
    assert_script_keeps(
        &format!("target = {{}} holder = setmetatable({{}}, target) {FRESH}"),
        "setfenv(0, fresh()) package.seeall(holder) setfenv(0, _G)",
        "assert(holder.marker == 'kept')",
    )
}

#[test]
fn module_keeps_a_new_table_in_the_globals() -> LuaResult<()> {
    let read = "assert(type(barrier_outer.inner) == 'table')";
    assert_script_keeps("target = _G", "module('barrier_outer.inner')", read)
}

#[test]
fn module_keeps_a_new_table_in_package_loaded() -> LuaResult<()> {
    assert_script_keeps(
        "target = package.loaded",
        "local globals = _G module('barrier_module') globals.barrier_module = nil",
        "assert(package.loaded.barrier_module._NAME == 'barrier_module')",
    )
}

#[test]
fn module_keeps_the_fields_of_a_present_table() -> LuaResult<()> {
    assert_script_keeps(
        "target = {} package.loaded['barrier_outer.inner'] = target",
        "module('barrier_outer.inner')",
        "assert(target._PACKAGE == 'barrier_outer.')",
    )
}

const LOADER: &str = "target = package.loaded
    table.insert(package.loaders, 1, function() return function() return result() end end)";

#[test]
fn require_keeps_the_result_of_the_loader() -> LuaResult<()> {
    assert_script_keeps(
        &format!("{LOADER} function result() return {{marker = 'kept'}} end"),
        "require('barrier_module')",
        "assert(package.loaded.barrier_module.marker == 'kept')",
    )
}

#[test]
fn require_keeps_the_name_of_a_module_without_result() -> LuaResult<()> {
    assert_script_keeps(
        &format!("{LOADER} function result() end"),
        "require('barrier_module')",
        "assert(package.loaded.barrier_module == true)",
    )
}

#[test]
fn register_function_keeps_a_new_global_function() -> LuaResult<()> {
    let write = |lua: &mut Lua| lua.register_function("fresh_global", |_| Ok(0));
    assert_kept("target = _G", write, "fresh_global()")
}

#[test]
fn set_global_keeps_the_new_value() -> LuaResult<()> {
    let write = |lua: &mut Lua| {
        let value = fresh_table(lua)?;
        lua.set_global("fresh_global", value)
    };
    let setup = format!("target = _G {FRESH}");
    assert_kept(&setup, write, "assert(fresh_global.marker == 'kept')")
}

#[test]
fn io_output_keeps_the_new_default_file() -> LuaResult<()> {
    assert_script_keeps(
        "target = debug.getregistry()",
        "io.output('/dev/null')",
        "assert(io.type(io.output()) == 'file')",
    )
}
