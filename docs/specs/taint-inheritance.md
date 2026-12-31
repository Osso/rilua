# Taint of the running code

## Contract

- A call frame has the stamp of its function. A function without a stamp has the taint of the frame that calls it. This holds for Lua and native functions, metamethods, iterators, tail calls and calls through `pcall` and `xpcall`.
- A store tags the table slot with the taint of the running function, so a store of an unstamped function that tainted code calls is tagged. A store of a secure function clears the tag.
- A read of a tagged slot replaces the taint of the frame, except a stamp.
- After a return, a caller without a stamp has the taint that the called function had at its end: its stamp, or a tag that it read. A caller with a stamp gets its own back. The host below the first function takes none.
- After an error that `pcall`, `xpcall` or the reader of `load` catches, the same rule applies to the taint of the failed function, or of the `xpcall` handler. The handler runs above the failed function and has its taint. A host that drops failed frames calls `LuaState::adopt_failed_taint` first.
- A coroutine runs with the taint of the code that resumes it now, also on a later resume. Its frames with a stamp keep the stamp. After a return, a yield or an error the resumer has the taint that the coroutine left, unless the resumer has a stamp.
- `call_with_stack_taint`, `securecall` and each entry of `secureexecuterange` are scopes: the caller has its former taint after them, also after an error. The first two suspend the taint of all frames, so the called function inherits nothing.
- A `__gc` finalizer and a debug hook leave no taint with the function that runs at that moment (simulator design; the client: UNKNOWN).
- A host that clears or replaces the taint of one frame uses `CallInfo::set_taint`. Functions called from that frame then have the new taint.
- `TaintName` is a shared text: calls and stores pass it on without a copy.

## Basis

Clean-room answers of wow-ui-sim. 81: the order "stamp, tag of the value, source of the caller" (Retail: instructions VERIFIED, runtime rule INFERRED). 593: the coroutine rules and a later tag that replaces an earlier one (INFERRED; Retail, PTR, Forever and Mists). 625, the same clients: native return processing restores no former source to a caller without one, and a protected-call failure restores no snapshot (VERIFIED); that such a caller keeps the source of the called function (INFERRED).

`src/stdlib/taint.rs` has the tests.
