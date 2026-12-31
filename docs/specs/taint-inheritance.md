# Taint of the running code

## Contract

- A call frame has the stamp of its function. A function without a stamp has the taint of the frame that calls it. This holds for Lua and native functions, metamethods, iterators, tail calls and calls through `pcall` and `xpcall`.
- A store tags the table slot with the taint of the running function, so a store of an unstamped function that tainted code calls is tagged. A store of a secure function clears the tag.
- A read of a tagged slot replaces the taint of the frame, except a stamp.
- After a return, the caller has the taint that the called function took from a tag. When the called function or the caller has a stamp, the caller keeps its former taint. The host below the first function takes none.
- After an error that `pcall` or `xpcall` catches, the caller has its former taint. The handler of `xpcall` runs above the failed function and has its taint.
- A coroutine runs with the taint of the code that resumes it now, also on a later resume. Its frames with a stamp keep the stamp. After a return, a yield or an error the resumer has the taint that the coroutine left, unless the resumer has a stamp.
- `call_with_stack_taint` and `securecall` suspend the taint of all frames, so the called function inherits nothing. The caller then has its former taint.
- A host that clears or replaces the taint of one frame uses `CallInfo::set_taint`. Functions called from that frame then have the new taint.
- `TaintName` is a shared text: calls and stores pass it on without a copy.

## Basis

Clean-room answers of wow-ui-sim. 81: the order "stamp, tag of the value, source of the caller" (Retail: instructions VERIFIED, runtime rule INFERRED). 593: the taint after a return, the coroutine rules and a later tag that replaces an earlier one (INFERRED; Retail, PTR, Forever and Mists).

UNKNOWN: whether the stamp of a called function stays with a caller without a stamp, and the taint after a caught `pcall` error. Best guess: the caller has its former taint.

`src/stdlib/taint.rs` has the tests.
