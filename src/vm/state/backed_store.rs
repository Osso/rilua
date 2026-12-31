use super::super::gc::arena::GcRef;
use super::super::table::Table;
use super::super::value::Val;
use super::LuaState;
use crate::LuaResult;

/// Host notice of a Lua assignment `t[key] = value`, after the store.
///
/// The VM calls it when `t` has a host backing (`Table::set_backing`) and a
/// metatable, `key` had no value, and no `__newindex` took the assignment: the
/// stores that a native `__newindex` on the metatable would see. `rawset`, host
/// stores and overwrites do not call it. The slot has its taint already.
pub type BackedStoreHook = fn(&mut LuaState, GcRef<Table>, Val, Val) -> LuaResult<()>;

impl LuaState {
    #[inline]
    pub(crate) fn notify_backed_store(
        &mut self,
        table: GcRef<Table>,
        key: Val,
        value: Val,
    ) -> LuaResult<()> {
        let Some(hook) = self.backed_store_hook else {
            return Ok(());
        };
        let backed = self
            .gc
            .tables
            .get(table)
            .is_some_and(|table| table.backing().is_some());
        if backed {
            hook(self, table, key, value)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{Lua, LuaApiMut, StdLib};

    /// Counts the notices and keeps the last value, in fields of the globals.
    fn record(state: &mut LuaState, table: GcRef<Table>, key: Val, value: Val) -> LuaResult<()> {
        let stored = state.gc.tables.get(table).unwrap();
        assert_eq!(stored.get(key, &state.gc.string_arena), value);
        let globals = Val::Table(state.global);
        let count_key = Val::Str(state.gc.intern_string(b"notices"));
        let Val::Num(count) = state.gettable(globals, count_key)? else {
            panic!("notices is a number");
        };
        state.settable(globals, count_key, Val::Num(count + 1.0))?;
        let last_key = Val::Str(state.gc.intern_string(b"last"));
        state.settable(globals, last_key, value)
    }

    fn fixture() -> Lua {
        let mut lua = Lua::new_with(StdLib::ALL).unwrap();
        lua.exec(
            "notices = 0; backed = setmetatable({}, {__index = {}}); plain = setmetatable({}, {})",
        )
        .unwrap();
        let Val::Table(backed) = lua.get_global_val("backed") else {
            panic!("backed is a table");
        };
        let state = lua.state_mut();
        state
            .gc
            .tables
            .get_mut(backed)
            .unwrap()
            .set_backing(Some((1, 1)));
        state.backed_store_hook = Some(record);
        lua
    }

    #[test]
    fn new_keys_of_a_backed_table_notify_the_host() {
        fixture()
            .exec(
                r#"
                backed.child = 5
                assert(notices == 1 and last == 5 and backed.child == 5)
                backed.child = 6
                assert(notices == 1, "an overwrite is no new key")
                backed.child = nil
                backed.child = 7
                assert(notices == 2 and last == 7)
                backed[1] = 8
                assert(notices == 3 and last == 8)
                plain.child = 1
                rawset(backed, "raw", 1)
                assert(notices == 3)
                "#,
            )
            .unwrap();
    }

    #[test]
    fn a_metamethod_takes_the_store_and_a_chain_ends_in_the_notice() {
        fixture()
            .exec(
                r#"
                local proxy = setmetatable({}, {__newindex = backed})
                proxy.child = 2
                assert(notices == 1 and backed.child == 2 and rawget(proxy, "child") == nil)

                local seen
                getmetatable(backed).__newindex = function(_, key) seen = key end
                backed.other = 3
                assert(notices == 1 and seen == "other" and backed.other == nil)

                setmetatable(backed, {})
                backed.other = 4
                assert(notices == 2 and last == 4)
                "#,
            )
            .unwrap();
    }
}
