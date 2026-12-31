//! The Go tool's tests, ported one for one: `tool.rs` is `tool_test.go`, and so on. A Go
//! test that ran a CLI command calls the library function behind it and checks what that
//! command printed through the value it returns.

mod calls;
mod carry;
mod contract;
mod merge;
mod plan;
mod posting;
mod spend;
mod tool;
mod validate;
mod verify;
