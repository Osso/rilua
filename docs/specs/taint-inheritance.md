# Taint of the running code

## Contract

- A call frame has the stamp of its function. A function without a stamp has the taint of the frame that calls it. This holds for Lua and native functions, metamethods, iterators, tail calls and calls through `pcall` and `xpcall`.
- A store tags the table slot with the taint of the running function, so a store of an unstamped function that tainted code calls is tagged. A store of a secure function clears the tag.
- A read of a tagged slot replaces an inherited taint. It does not replace a taint that the frame has of its own.
- After a return or an error, the caller has its former taint. The handler of `xpcall` runs above the failed function and has its taint.
- A new coroutine starts with the taint of its first resumer. Later resumes do not change the taint of its frames.
- `call_with_stack_taint` and `securecall` suspend the taint of all frames, so the called function inherits nothing.
- A host that clears or replaces the taint of one frame uses `CallInfo::set_taint`. Functions called from that frame then have the new taint.
- `TaintName` is a shared text: calls and stores pass it on without a copy.

## Basis

The order "stamp, tag of the value, source of the caller" comes from clean-room answer 81 of wow-ui-sim (Retail: instructions VERIFIED, runtime rule INFERRED). The coroutine rule is a best guess: native behaviour UNKNOWN.

Not modelled: in the client, a taint that a called function acquires from a tag stays after its return until native code restores the source (INFERRED from answer 81).

`src/stdlib/taint.rs` has the tests.
