//! Randomized differential tests for leaf call and string cache fast paths.
//!
//! Each mutated fast-path state runs beside an equivalent state forced onto
//! the ordinary framed or uncached path, or beside an explicit identity model.

use std::collections::BTreeMap;

use proptest::prelude::*;
use rilua::api::{stack_taint_origin, state_is_secure};
use rilua::table_security::register_table_security;
use rilua::vm::closure::{Closure, RustFn};
use rilua::vm::gc::Color;
use rilua::vm::gc::arena::{Arena, GcRef};
use rilua::vm::state::LuaState;
use rilua::vm::string::{LuaString, StringTable, lua_hash};
use rilua::{Lua, LuaApiMut, Val};

fn emit_value(state: &mut LuaState, offset: usize, value: Val) {
    if state.in_leaf_call() {
        state.leaf_result(offset, value);
    } else {
        state.push(value);
    }
}

fn leaf_probe(state: &mut LuaState) -> rilua::LuaResult<u32> {
    let secure = Val::Bool(state_is_secure(state));
    let origin = match stack_taint_origin(state).map(str::to_owned) {
        Some(origin) => Val::Str(state.gc.intern_string(origin.as_bytes())),
        None => Val::Nil,
    };
    let in_leaf = Val::Bool(state.in_leaf_call());
    emit_value(state, 0, secure);
    emit_value(state, 1, origin);
    emit_value(state, 2, in_leaf);
    Ok(3)
}

fn leaf_alt_a(state: &mut LuaState) -> rilua::LuaResult<u32> {
    emit_value(state, 0, Val::Num(11.0));
    Ok(1)
}

fn leaf_alt_b(state: &mut LuaState) -> rilua::LuaResult<u32> {
    emit_value(state, 0, Val::Num(22.0));
    Ok(1)
}

fn leaf_empty(_state: &mut LuaState) -> rilua::LuaResult<u32> {
    Ok(0)
}

fn leaf_counter(state: &mut LuaState) -> rilua::LuaResult<u32> {
    let control = state.stack_get(state.base + 1);
    let Val::Num(next) = control else {
        return Ok(0);
    };
    if next >= 3.0 {
        return Ok(0);
    }
    let secure = state_is_secure(state);
    let origin = stack_taint_origin(state).unwrap_or("nil").to_owned();
    let label = state
        .gc
        .intern_string(format!("secure={secure}|origin={origin}").as_bytes());
    let key = Val::Num(next + 1.0);
    emit_value(state, 0, key);
    emit_value(state, 1, Val::Str(label));
    Ok(2)
}

#[test]
fn substring_leaf_matches_native_values_and_errors() {
    let mut lua = Lua::new().unwrap();
    lua.register_leaf_function("leafsub", rilua::stdlib::string::str_sub_leaf)
        .unwrap();
    lua.exec(
        r#"
        local cases = {
            {'a\000\255bc', 1, 3}, {'abc', -2, -1}, {'abc', 3, 1},
            {'abc', 1}, {'abc', 1, nil}, {'abc', -100, 100},
            {'abc', 1.8, 2.9}, {'abc', 0/0, math.huge}, {'abc', 1, -math.huge},
            {1234, '2', '3'}, {'abc', {}, 2}, {'abc', 1, {}}, {'abc'},
        }
        local function compare(case)
            -- One call site for both: an error text names the function from the call.
            local function call(sub)
                return pcall(function() local v = sub(unpack(case)); return v end)
            end
            local fast_ok, fast = call(leafsub)
            local slow_ok, slow = call(string.sub)
            assert(fast_ok == slow_ok)
            if fast_ok then
                assert(fast == slow)
                assert(({ [slow] = true })[fast])
            else
                assert(fast == slow, fast .. ' / ' .. slow)
            end
        end
        for _, case in ipairs(cases) do compare(case) end
        debug.sethook(function() end, 'cr')
        for _, case in ipairs(cases) do compare(case) end
    "#,
    )
    .unwrap();
}

fn new_probe_state(slow: bool) -> Lua {
    let mut lua = Lua::new().expect("failed to create Lua state");
    register_table_security(&mut lua).expect("register table security");
    LuaApiMut::register_leaf_function(&mut lua, "leaffn", leaf_probe)
        .expect("register leaf function");
    LuaApiMut::register_leaf_function(&mut lua, "iterfn", leaf_counter)
        .expect("register leaf iterator");
    lua.exec(
        r#"
        debug.settaintmode(true)
        secured = {}
        settablesecurity(secured, 0)
        plain = { marker = 1 }
        marker = 'old'
        "#,
    )
    .expect("setup script");
    if slow {
        lua.exec("debug.sethook(function() end, 'cr')")
            .expect("install slow call hook");
    }
    lua
}

fn mutate_stamp(lua: &mut Lua, name: &str, mode: u8) {
    let script = match mode % 4 {
        0 => format!("debug.setobjecttaint({name}, 'Owner')"),
        1 => format!(
            "local r=debug.getregistry(); local s=r.__closure_taint; \
             if type(s)~='table' then s={{}}; r.__closure_taint=s end; \
             s[{name}]='DirectOwner'"
        ),
        2 => format!("debug.getregistry().__closure_taint = {{ [{name}] = 'ReplacedOwner' }}"),
        _ => format!("debug.setobjecttaint({name}, nil)"),
    };
    lua.exec(&script).expect("stamp mutation script");
}

fn set_host_function(lua: &mut Lua, name: &str, func: RustFn, leaf: Option<bool>) {
    let Val::Function(handle) = lua.get_global_val(name) else {
        panic!("{name} is not a function");
    };
    let rust = match lua.state_mut().gc.closures.get_mut(handle) {
        Some(Closure::Rust(rust)) => rust,
        _ => panic!("{name} is not a Rust closure"),
    };
    rust.func = func;
    if let Some(leaf) = leaf {
        rust.leaf = leaf;
    }
}

fn observe_leaf(lua: &mut Lua) -> String {
    lua.exec(
        r#"
        local ok, a, b, c = pcall(leaffn)
        _out = tostring(ok) .. '|' .. tostring(a) .. '|' .. tostring(b) .. '|' .. tostring(c)
        "#,
    )
    .expect("leaf observation script");
    lua.global::<String>("_out").expect("leaf observation")
}

fn observe_pairs(lua: &mut Lua, table: &str) -> String {
    let script = format!(
        "local ok,a,b,c=pcall(pairs,{table}); \
         _out=tostring(ok)..'|'..tostring(ok and a==next)..'|'..type(b)..'|'..type(c)"
    );
    lua.exec(&script).expect("pairs observation script");
    lua.global::<String>("_out").expect("pairs observation")
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HostOp {
    Replace(u8),
    SetLeaf(bool),
    Stamp(u8),
    Call,
}

fn arb_host_op() -> impl Strategy<Value = HostOp> {
    prop_oneof![
        (0u8..4).prop_map(HostOp::Replace),
        any::<bool>().prop_map(HostOp::SetLeaf),
        (0u8..4).prop_map(HostOp::Stamp),
        Just(HostOp::Call),
    ]
}

fn apply_host_op(lua: &mut Lua, op: &HostOp) {
    match *op {
        HostOp::Replace(choice) => {
            let func = match choice {
                0 => leaf_probe,
                1 => leaf_alt_a,
                2 => leaf_alt_b,
                _ => leaf_empty,
            };
            set_host_function(lua, "leaffn", func, None);
        }
        HostOp::SetLeaf(leaf) => set_host_function(lua, "leaffn", leaf_probe, Some(leaf)),
        HostOp::Stamp(mode) => mutate_stamp(lua, "leaffn", mode),
        HostOp::Call => {}
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_host_dispatch_fast_matches_hooked_slow(ops in prop::collection::vec(arb_host_op(), 0..24)) {
        let mut fast = new_probe_state(false);
        let mut slow = new_probe_state(true);
        for op in &ops {
            apply_host_op(&mut fast, op);
            apply_host_op(&mut slow, op);
        }
        apply_host_op(&mut fast, &HostOp::Call);
        apply_host_op(&mut slow, &HostOp::Call);
        let fast_out = observe_leaf(&mut fast);
        let slow_out = observe_leaf(&mut slow);
        prop_assert_eq!(fast_out, slow_out);
    }

    #[test]
    fn prop_taint_stamp_fast_matches_hooked_slow(
        targets in prop::collection::vec((any::<bool>(), 0u8..4, any::<bool>()), 0..20)
    ) {
        let mut fast = new_probe_state(false);
        let mut slow = new_probe_state(true);
        for (is_pairs, mode, secured) in targets {
            let name = if is_pairs { "pairs" } else { "leaffn" };
            mutate_stamp(&mut fast, name, mode);
            mutate_stamp(&mut slow, name, mode);
            let table = if secured { "secured" } else { "plain" };
            let fast_pairs = observe_pairs(&mut fast, table);
            let slow_pairs = observe_pairs(&mut slow, table);
            prop_assert_eq!(fast_pairs, slow_pairs);
            let fast_leaf = observe_leaf(&mut fast);
            let slow_leaf = observe_leaf(&mut slow);
            prop_assert_eq!(fast_leaf, slow_leaf);
        }
    }

    #[test]
    fn prop_tfor_leaf_fast_matches_hooked_slow(
        stamps in prop::collection::vec(0u8..4, 0..12),
        caller_tainted in any::<bool>(),
    ) {
        let mut fast = new_probe_state(false);
        let mut slow = new_probe_state(true);
        for mode in stamps {
            mutate_stamp(&mut fast, "iterfn", mode);
            mutate_stamp(&mut slow, "iterfn", mode);
            let setup = format!(
                r#"
                local function run()
                    local out = {{}}
                    for k, v in iterfn, 0, 0 do
                        out[#out + 1] = tostring(k) .. ':' .. tostring(v)
                    end
                    return table.concat(out, ',')
                end
                if {caller_tainted} then
                    debug.setobjecttaint(run, 'CallerOwner')
                end
                _out = run()
                "#
            );
            fast.exec(&setup).expect("fast tfor script");
            slow.exec(&setup).expect("slow tfor script");
            let fast_out = fast.global::<String>("_out").expect("fast tfor output");
            let slow_out = slow.global::<String>("_out").expect("slow tfor output");
            prop_assert_eq!(fast_out, slow_out);
        }
    }

    #[test]
    fn prop_env_read_fast_matches_hooked_slow(ops in prop::collection::vec((any::<bool>(), any::<bool>()), 0..12)) {
        let mut fast = new_probe_state(false);
        let mut slow = new_probe_state(true);
        for (warm, change) in ops {
            let change_lua = if change { "true" } else { "false" };
            let warm_lua = if warm { "p({})" } else { "" };
            let script = format!(
                r#"
                marker = 'old'
                do
                    local f, p = nil, pairs
                    local t = setmetatable({{}}, {{ __index = function()
                        if {change_lua} then
                            debug.setfenv(f, {{ marker = 'new' }})
                        end
                        return {{}}
                    end }})
                    f = function()
                        {warm_lua}
                        p(t.missing)
                        return marker
                    end
                    _out = tostring(f())
                end
                "#
            );
            fast.exec(&script).expect("fast env script");
            slow.exec(&script).expect("slow env script");
            let fast_out = fast.global::<String>("_out").expect("fast env output");
            let slow_out = slow.global::<String>("_out").expect("slow env output");
            prop_assert_eq!(fast_out, slow_out);
        }
    }
}

#[derive(Clone, Debug)]
enum StringOp {
    Intern(usize),
    Remove(usize),
    Retain(u8),
    Subslice(usize, usize),
    Flip,
}

fn string_contents() -> Vec<Vec<u8>> {
    vec![
        b"abcdefghijklmnopqrstuvwxyz0123456789ABCD".to_vec(),
        b"a".to_vec(),
        b"ab".to_vec(),
        b"hello".to_vec(),
        b"world".to_vec(),
        b"short-key".to_vec(),
        b"another-short".to_vec(),
        b"0123456789abcdef0123456789abcdef-long".to_vec(),
        b"a moderately long string for probing".to_vec(),
        b"0123456789abcdef0123456789abcdef".to_vec(),
        b"xyz".to_vec(),
        b"reusable".to_vec(),
    ]
}

fn arb_string_op(pool_len: usize) -> impl Strategy<Value = StringOp> {
    let source_len = 40usize;
    prop_oneof![
        (0..pool_len).prop_map(StringOp::Intern),
        (0..pool_len).prop_map(StringOp::Remove),
        any::<u8>().prop_map(StringOp::Retain),
        (0..=source_len, 0..=source_len).prop_map(|(a, b)| StringOp::Subslice(a.min(b), a.max(b))),
        Just(StringOp::Flip),
    ]
}

fn record_interned(
    table: &StringTable,
    model: &mut BTreeMap<Vec<u8>, GcRef<LuaString>>,
    retired: &[GcRef<LuaString>],
    arena: &Arena<LuaString>,
    content: &[u8],
    handle: GcRef<LuaString>,
) {
    assert_eq!(
        arena.get(handle).expect("interned string is live").data(),
        content
    );
    if let Some(expected) = model.get(content) {
        assert_eq!(handle, *expected, "duplicate interned handle");
    } else {
        assert!(
            !retired.contains(&handle),
            "rejected handle returned for new content"
        );
        assert!(
            !model.values().any(|existing| *existing == handle),
            "handle reused for a different live content"
        );
        model.insert(content.to_vec(), handle);
    }
    assert_eq!(table.count(), model.len());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_string_identity_matches_reference_under_mutation(
        ops in {
            let pool_len = string_contents().len();
            prop::collection::vec(arb_string_op(pool_len), 0..40)
        }
    ) {
        let pool = string_contents();
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let mut model: BTreeMap<Vec<u8>, GcRef<LuaString>> = BTreeMap::new();
        let mut retired: Vec<GcRef<LuaString>> = Vec::new();
        let mut white = Color::White0;

        for op in ops {
            match op {
                StringOp::Intern(index) => {
                    let content = &pool[index];
                    let handle = table.intern(content, &mut arena, white);
                    record_interned(&table, &mut model, &retired, &arena, content, handle);
                }
                StringOp::Remove(index) => {
                    let content = &pool[index];
                    if let Some(handle) = model.remove(content) {
                        table.remove(handle, &arena);
                        arena.free(handle).expect("remove frees live handle");
                        retired.push(handle);
                    }
                    assert_eq!(table.count(), model.len());
                }
                StringOp::Retain(salt) => {
                    let snapshot = model.clone();
                    let keep = |content: &[u8]| {
                        ((lua_hash(content) as u8).wrapping_add(salt) % 3) != 0
                    };
                    table.retain(|handle| {
                        snapshot
                            .iter()
                            .find(|(_, mapped)| **mapped == handle)
                            .is_some_and(|(content, _)| keep(content))
                    });
                    let mut kept = BTreeMap::new();
                    for (content, handle) in model {
                        if keep(&content) {
                            kept.insert(content, handle);
                        } else {
                            retired.push(handle);
                        }
                    }
                    model = kept;
                    assert_eq!(table.count(), model.len());
                }
                StringOp::Subslice(start, end) => {
                    let source_content = &pool[0];
                    let source = if let Some(handle) = model.get(source_content) {
                        *handle
                    } else {
                        let handle = table.intern(source_content, &mut arena, white);
                        record_interned(
                            &table,
                            &mut model,
                            &retired,
                            &arena,
                            source_content,
                            handle,
                        );
                        handle
                    };
                    let slice_content = &source_content[start..end];
                    let handle = table
                        .intern_subslice(source, start, end, &mut arena, white)
                        .expect("valid subslice");
                    record_interned(
                        &table,
                        &mut model,
                        &retired,
                        &arena,
                        slice_content,
                        handle,
                    );
                }
                StringOp::Flip => {
                    white = white.other_white();
                    table.on_white_flip();
                    assert_eq!(table.count(), model.len());
                }
            }
        }

        for content in &pool {
            let handle = table.intern(content, &mut arena, white);
            record_interned(&table, &mut model, &retired, &arena, content, handle);
        }
    }
}
