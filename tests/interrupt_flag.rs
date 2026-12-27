//! The interrupt flag belongs to the whole process: a Lua loop in a parallel test can take it.
//! So this program has one test only.
use rilua::{Lua, LuaResult, clear_interrupted, set_interrupted};

#[test]
fn the_flag_stops_one_run_and_can_be_cleared() -> LuaResult<()> {
    let mut lua = Lua::new()?;
    clear_interrupted();

    set_interrupted();
    let result = lua.exec("ran = true");
    assert!(
        matches!(&result, Err(error) if error.to_string().contains("interrupted!")),
        "{result:?}"
    );
    lua.exec("assert(ran == nil)")?;

    set_interrupted();
    clear_interrupted();
    lua.exec("ran = true")
}
