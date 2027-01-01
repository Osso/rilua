//! Position, name and number of argument errors.

use rilua::stdlib::{arg_error, get_where};
use rilua::vm::state::LuaState;
use rilua::{Lua, LuaApiMut, LuaResult};

fn check(state: &mut LuaState) -> LuaResult<u32> {
    Err(arg_error(state, 2, "boom"))
}

fn check_self(state: &mut LuaState) -> LuaResult<u32> {
    Err(arg_error(state, 1, "boom"))
}

#[test]
fn an_error_outside_every_call_has_no_name() {
    let mut lua = Lua::new().unwrap();
    let error = check(lua.state_mut()).unwrap_err();
    assert_eq!(error.to_string(), "bad argument #2 (boom)");
}

/// Runs `script` as the one line of the chunk `chunk`, so every position is
/// `chunk:1:`; `message(f)` gives the error of `f()`.
fn run(script: &str) {
    let script: Vec<&str> = script
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("--"))
        .collect();
    let script = script.join(" ");
    let mut lua = Lua::new().unwrap();
    lua.register_function("check", check).unwrap();
    lua.register_function("check_self", check_self).unwrap();
    let prelude = "local function message(f) local ok, e = pcall(f) assert(not ok) return e end";
    lua.set_global("script", format!("{prelude} {script}"))
        .unwrap();
    lua.exec("assert(loadstring(script, '=chunk'))()").unwrap();
}

#[test]
fn a_lua_caller_gives_its_position_and_its_name_for_the_function() {
    run(r#"
        local e = message(function() check() end)
        assert(e == "chunk:1: bad argument #2 to 'check' (boom)", e)
        local f = check
        e = message(function() f() end)
        assert(e == "chunk:1: bad argument #2 to 'f' (boom)", e)
        e = message(function() return check() end)
        assert(e == "chunk:1: bad argument #2 to 'check' (boom)", e)
    "#);
}

#[test]
fn a_method_call_counts_without_self() {
    run(r#"
        local object = { check = check, check_self = check_self }
        local e = message(function() object:check() end)
        assert(e == "chunk:1: bad argument #1 to 'check' (boom)", e)
        e = message(function() object:check_self() end)
        assert(e == "chunk:1: calling 'check_self' on bad self (boom)", e)
    "#);
}

#[test]
fn a_caller_that_is_not_lua_gives_no_position_and_no_name() {
    run(r#"
        local ok, e = pcall(check)
        assert(not ok and e == "bad argument #2 to '?' (boom)", e)
        e = message(function() table.foreach({1}, check) end)
        assert(e == "bad argument #2 to '?' (boom)", e)
    "#);
}

#[test]
fn a_missing_argument_names_the_function_from_the_call() {
    run(r#"
        local ok, e = pcall(getmetatable)
        assert(not ok and e == "bad argument #1 to '?' (value expected)", e)
        local f = getmetatable
        e = message(function() f() end)
        assert(e == "chunk:1: bad argument #1 to 'f' (value expected)", e)
    "#);
}

#[test]
fn library_functions_report_the_call_that_failed() {
    run(r#"
        local e = message(function() local f = string.rep f() end)
        assert(e == "chunk:1: bad argument #1 to 'f' (string expected, got no value)", e)
        e = message(function() ("x"):rep("y") end)
        assert(e:find("^chunk:1: bad argument #1 to 'rep' %(number expected, got string"), e)
        e = message(function() local t = { rep = string.rep } t:rep(1) end)
        assert(e == "chunk:1: calling 'rep' on bad self (string expected, got table)", e)
        local ok
        ok, e = pcall(string.rep)
        assert(not ok and e == "bad argument #1 to '?' (string expected, got no value)", e)
        e = message(function() return math.floor("x") end)
        assert(e == "chunk:1: bad argument #1 to 'floor' (number expected, got string)", e)
    "#);
}

#[test]
fn a_failed_pairs_call_names_pairs_and_its_caller() {
    run(r#"
        local e = message(function() pairs(1) end)
        assert(e == "chunk:1: bad argument #1 to 'pairs' (table expected, got number)", e)
        e = message(function() for k in pairs, 1 do end end)
        assert(e:find("^chunk:1: bad argument #1 to "), e)
    "#);
}

#[test]
fn getfenv_shows_the_environment_field_of_a_protected_environment() {
    run(r#"
        local function with(value)
            local f = function() end
            local env = setmetatable({}, { __environment = value })
            setfenv(f, env)
            return f, env
        end
        local shown = {}
        assert(getfenv((with(shown))) == shown)
        local function never() error("called") end
        assert(getfenv((with(never))) == never)
        assert(getfenv((with(false))) == false)
        local f, env = with(nil)
        assert(getfenv(f) == env)
    "#);
}

#[test]
fn setfenv_rejects_a_function_whose_old_environment_is_protected() {
    run(r#"
        local expected = "chunk:1: cannot change a protected environment"
        for _, value in ipairs({ false, "locked" }) do
            local f = function() end
            local protected = setmetatable({}, { __environment = value })
            -- The new table is not tested.
            assert(setfenv(f, protected) == f)
            local e = message(function() setfenv(f, {}) end)
            assert(e == expected, e)
            -- Argument 2 is checked first.
            e = message(function() setfenv(f, 1) end)
            assert(e == "chunk:1: bad argument #2 to 'setfenv' (table expected, got number)", e)
        end
        local e = message(function() setfenv(print, {}) end)
        assert(e == "chunk:1: 'setfenv' cannot change environment of given object", e)
    "#);
}

#[test]
fn a_type_error_names_the_expected_and_the_given_type() {
    run(r##"
        local cases = {
            { function() table.concat(1) end, "#1 to 'concat' (table expected, got number)" },
            { function() next(nil) end, "#1 to 'next' (table expected, got nil)" },
            { function() next() end, "#1 to 'next' (table expected, got no value)" },
            { function() table.insert(1, 2) end, "#1 to 'insert' (table expected, got number)" },
            { function() table.foreach({}, 1) end, "#2 to 'foreach' (function expected, got number)" },
            { function() string.len({}) end, "#1 to 'len' (string expected, got table)" },
            { function() string.char("abc") end, "#1 to 'char' (number expected, got string)" },
            { function() string.format("%d", "abc") end, "#2 to 'format' (number expected, got string)" },
            { function() string.format("%d") end, "#2 to 'format' (number expected, got no value)" },
            { function() math.abs() end, "#1 to 'abs' (number expected, got no value)" },
            { function() math.max() end, "#1 to 'max' (number expected, got no value)" },
            { function() select({}) end, "#1 to 'select' (number expected, got table)" },
            { function() tonumber("1", {}) end, "#2 to 'tonumber' (number expected, got table)" },
            { function() unpack(true) end, "#1 to 'unpack' (table expected, got boolean)" },
            { function() io.write({}) end, "#1 to 'write' (string expected, got table)" },
            { function() io.stdout:write(1, {}) end, "#2 to 'write' (string expected, got table)" },
            { function() io.read(true) end, "#1 to 'read' (invalid option)" },
            { function() io.stdout:setvbuf("x") end, "#1 to 'setvbuf' (invalid option)" },
            { function() os.time(1) end, "#1 to 'time' (table expected, got number)" },
            { function() debug.setfenv({}) end, "#2 to 'setfenv' (table expected, got no value)" },
        }
        for _, case in ipairs(cases) do
            local e = message(case[1])
            assert(e == "chunk:1: bad argument " .. case[2], e)
        end
    "##);
}

#[test]
fn each_argument_is_checked_in_the_order_of_lua_5_1() {
    run(r##"
        local cases = {
            { function() type() end, "#1 to 'type' (value expected)" },
            { function() tostring() end, "#1 to 'tostring' (value expected)" },
            { function() assert() end, "#1 to 'assert' (value expected)" },
            { function() pcall() end, "#1 to 'pcall' (value expected)" },
            { function() xpcall(print) end, "#2 to 'xpcall' (value expected)" },
            { function() rawequal() end, "#1 to 'rawequal' (value expected)" },
            { function() rawequal(1) end, "#2 to 'rawequal' (value expected)" },
            { function() rawget() end, "#1 to 'rawget' (table expected, got no value)" },
            { function() rawget({}) end, "#2 to 'rawget' (value expected)" },
            { function() rawset(1) end, "#1 to 'rawset' (table expected, got number)" },
            { function() rawset({}, 1) end, "#3 to 'rawset' (value expected)" },
            { function() setmetatable({}) end, "#2 to 'setmetatable' (nil or table expected)" },
            { function() setmetatable() end, "#1 to 'setmetatable' (table expected, got no value)" },
            { function() tonumber() end, "#1 to 'tonumber' (value expected)" },
            { function() tonumber(nil, {}) end, "#2 to 'tonumber' (number expected, got table)" },
            { function() tonumber({}, 99) end, "#1 to 'tonumber' (string expected, got table)" },
            { function() pairs() end, "#1 to 'pairs' (table expected, got no value)" },
            { function() select() end, "#1 to 'select' (number expected, got no value)" },
            { function() setfenv() end, "#2 to 'setfenv' (table expected, got no value)" },
            { function() string.rep() end, "#1 to 'rep' (string expected, got no value)" },
            { function() string.sub("x") end, "#2 to 'sub' (number expected, got no value)" },
            { function() string.find() end, "#1 to 'find' (string expected, got no value)" },
            { function() string.gsub("x", "y") end, "#3 to 'gsub' (string/function/table expected)" },
            { function() table.concat(1, {}) end, "#2 to 'concat' (string expected, got table)" },
            { function() debug.getupvalue(1) end, "#2 to 'getupvalue' (number expected, got no value)" },
        }
        for _, case in ipairs(cases) do
            local e = message(case[1])
            assert(e == "chunk:1: bad argument " .. case[2], e)
        end
    "##);
}

#[test]
fn a_nan_has_the_text_of_the_clients() {
    let mut lua = Lua::new().unwrap();
    lua.exec(
        r#"
        local function is(got, expected) assert(got == expected, tostring(got)) end
        local zero, inf = 0, 1/0
        -- The compiler does not fold these; the VM divides.
        is(tostring(0/0), "-nan(ind)")
        is(tostring(zero/zero), "-nan(ind)")
        is(tostring(-(0/0)), "nan")
        is(tostring(-(zero/zero)), "nan")
        local nan = zero/zero
        is("<" .. nan .. ">", "<-nan(ind)>")
        is(table.concat({ nan, -nan }, " "), "-nan(ind) nan")
        is(string.len(nan), 9)
        is(string.format("%.14g", nan), "-nan(ind)")
        is(string.format("%.14g", -nan), "nan")
        is(string.format("%G", nan), "-NAN(IND)")
        is(string.format("%f", nan), "-nan(ind)")
        is(string.format("%f", -nan), "nan")
        is(string.format("%+f", -nan), "+nan")
        is(string.format("%s", nan), "-nan(ind)")
        is(tostring(inf), "inf")
        is(string.format("%.14g", -inf), "-inf")
        -- Text input does not change: strtod reads "nan" without the sign.
        is(tostring(tonumber("nan")), "nan")
    "#,
    )
    .unwrap();
}

fn usage(state: &mut LuaState) -> LuaResult<u32> {
    let text = format!("{}Usage: usage()", get_where(state, 1));
    Err(rilua::runtime_error(text))
}

#[test]
fn an_embedder_reads_the_position_of_the_lua_caller() {
    let mut lua = Lua::new().unwrap();
    lua.register_function("usage", usage).unwrap();
    lua.set_global(
        "script",
        "local ok, e = pcall(function() usage() end)\n\
         assert(e == 'chunk:1: Usage: usage()', e)\n\
         ok, e = pcall(usage)\n\
         assert(e == 'Usage: usage()', e)",
    )
    .unwrap();
    lua.exec("assert(loadstring(script, '=chunk'))()").unwrap();
}

fn freeze(state: &mut LuaState) -> LuaResult<u32> {
    let value = state.stack_get(state.base);
    let rilua::Val::Table(table) = value else {
        return Err(arg_error(state, 1, "table expected"));
    };
    state.gc.tables.get_mut(table).unwrap().make_read_only();
    state.push(value);
    Ok(1)
}

#[test]
fn a_frozen_table_keeps_its_metatable_after_the_other_checks() {
    let mut lua = Lua::new().unwrap();
    lua.register_function("freeze", freeze).unwrap();
    lua.exec(
        r#"
        local function message(t, mt) local ok, e = pcall(setmetatable, t, mt) assert(not ok) return e end
        local frozen = freeze({})
        assert(message(frozen, {}) == "attempted to replace metatable of a frozen table")
        assert(message(frozen, 1) == "bad argument #2 to '?' (nil or table expected)")
        local protected = freeze(setmetatable({}, { __metatable = false }))
        assert(message(protected, {}) == "cannot change a protected metatable")
    "#,
    )
    .unwrap();
}

#[test]
fn a_write_to_a_frozen_table_has_the_native_text() {
    let mut lua = Lua::new().unwrap();
    lua.register_function("freeze", freeze).unwrap();
    lua.exec(
        r#"
        local frozen = freeze({ 1 })
        for _, write in ipairs({
            function() frozen.key = 1 end,
            function() rawset(frozen, 1, 2) end,
            function() table.insert(frozen, 2) end,
        }) do
            local ok, e = pcall(write)
            assert(not ok and e:find("attempted to perform indexed assignment on a frozen table", 1, true), e)
        end
    "#,
    )
    .unwrap();
}

#[test]
fn a_rejected_write_in_lua_code_names_its_line() {
    let mut lua = Lua::new().unwrap();
    lua.register_function("freeze", freeze).unwrap();
    lua.exec(
        r#"
        local function message(source, ...)
            local ok, e = pcall(assert(loadstring(source, "@write.lua")), ...)
            assert(not ok)
            return e
        end
        local frozen_text = "attempted to perform indexed assignment on a frozen table"
        local frozen = freeze({ key = 1 })
        local with_metatable = freeze(setmetatable({ key = 1 }, {}))
        for _, target in ipairs({ frozen, with_metatable }) do
            assert(message("local t = ...\nt.key = 2", target) == "write.lua:2: " .. frozen_text)
            assert(message("local t = ...\n\nt.new = 2", target) == "write.lua:3: " .. frozen_text)
        end
        assert(message("local t = {}\nt[nil] = 1") == "write.lua:2: table index is nil")
        assert(message("local t = {}\nt[0/0] = 1") == "write.lua:2: table index is NaN")
        assert(select(2, pcall(rawset, frozen, "key", 2)) == frozen_text)
    "#,
    )
    .unwrap();
}
