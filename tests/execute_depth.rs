//! A host function that calls `precall` and `execute` itself takes part in the
//! limit of nested calls. Without it, the Rust stack ends the process.
use rilua::vm::callinfo::LUA_MULTRET;
use rilua::vm::execute::{CallResult, execute};
use rilua::vm::state::LuaState;
use rilua::{Lua, LuaApiMut, LuaResult, Val};

/// `reenter(f, ...)`: calls `f` as a host does that has its own call code.
fn reenter(state: &mut LuaState) -> LuaResult<u32> {
    let (base, ci) = (state.base, state.ci);
    let call = match state.precall(base, LUA_MULTRET) {
        Ok(CallResult::Lua) => execute(state),
        Ok(CallResult::Rust) => Ok(()),
        Err(error) => Err(error),
    };
    state.base = base;
    state.ci = ci;
    call?;
    Ok((state.top - base) as u32)
}

fn call_depth(state: &mut LuaState) -> LuaResult<u32> {
    let depth = state.call_depth;
    state.push(Val::Num(f64::from(depth)));
    Ok(1)
}

fn lua_with_host() -> LuaResult<Lua> {
    let mut lua = Lua::new()?;
    lua.register_function("reenter", reenter)?;
    lua.register_function("call_depth", call_depth)?;
    Ok(lua)
}

/// A debug build needs more than 8 MiB of Rust stack for 200 levels; a release build passes with 1 MiB.
const RECURSION_STACK_BYTES: usize = 16 << 20;

#[test]
fn recursion_through_a_host_call_is_a_lua_error() {
    std::thread::Builder::new()
        .stack_size(RECURSION_STACK_BYTES)
        .spawn(|| recurse_through_a_host_call().unwrap())
        .unwrap()
        .join()
        .unwrap();
}

fn recurse_through_a_host_call() -> LuaResult<()> {
    let mut lua = lua_with_host()?;
    lua.exec(
        r#"
        local deepest = 0
        local function nest()
            deepest = deepest + 1
            reenter(nest)
        end
        local ok, message = pcall(nest)
        assert(not ok)
        assert(string.find(message, "stack overflow", 1, true), message)
        -- 200 levels: the chunk and pcall hold two, the last one is refused.
        assert(deepest == 198, deepest)
        assert(reenter(function() return "again" end) == "again")
    "#,
    )?;
    assert_eq!(lua.state_mut().call_depth, 0);
    Ok(())
}

#[test]
fn nested_resumes_share_the_limit_of_calls() {
    std::thread::Builder::new()
        .stack_size(RECURSION_STACK_BYTES)
        .spawn(|| nest_resumes().unwrap())
        .unwrap()
        .join()
        .unwrap();
}

fn nest_resumes() -> LuaResult<()> {
    let mut lua = lua_with_host()?;
    lua.exec(
        r#"
        local deepest, refusal = 0
        local function nest()
            deepest = deepest + 1
            local ok, message = coroutine.resume(coroutine.create(nest))
            if not ok then refusal = message end
        end
        nest()
        assert(refusal == "C stack overflow", refusal)
        -- The chunk holds the first level, and each resume holds one more.
        assert(deepest == 200, deepest)

        local function wrapped() coroutine.wrap(wrapped)() end
        local ok, message = pcall(wrapped)
        assert(not ok and string.find(message, "C stack overflow", 1, true), message)
    "#,
    )?;
    assert_eq!(lua.state_mut().call_depth, 0);
    Ok(())
}

#[test]
fn a_resume_has_the_level_of_its_caller() -> LuaResult<()> {
    let mut lua = lua_with_host()?;
    lua.exec(
        r"
        local function levels()
            while true do coroutine.yield(call_depth()) end
        end
        local next_level = coroutine.wrap(levels)
        assert(next_level() == 2)
        assert(select(2, pcall(next_level)) == 3)
        assert(next_level() == 2)
        assert(call_depth() == 1)
    ",
    )
}

#[test]
fn each_host_call_is_one_level() -> LuaResult<()> {
    let mut lua = lua_with_host()?;
    lua.exec(
        r"
        local outer = call_depth()
        assert(outer == 1, outer)
        assert(reenter(function() return call_depth() end) == 2)
        assert(select(2, pcall(function() return call_depth() end)) == 2)
        assert(call_depth() == 1)
    ",
    )
}

#[test]
fn a_coroutine_keeps_its_depth_over_many_yields() -> LuaResult<()> {
    let mut lua = lua_with_host()?;
    lua.exec(
        r"
        local thread = coroutine.wrap(function()
            local function step() coroutine.yield(call_depth()) end
            for _ = 1, 500 do step() end
            return 'done'
        end)
        for _ = 1, 500 do
            local depth = thread()
            assert(depth == 1, depth)
        end
        assert(thread() == 'done')
        assert(call_depth() == 1)
    ",
    )
}
