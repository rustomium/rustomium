//! Typed, validated inter-process communication and process-boundary traits.
//!
//! - [`channel`](mod@channel): typed one-way channels; in-process transports and
//!   the out-of-process transport share one API.
//! - [`os`]: the out-of-process transport: OS pipes, shared memory, handle
//!   transfer and child process spawning (phase P3).
//! - [`wire`]: the strict, fuzzed encoding used across processes.
//! - [`validate`]: semantic checks privileged processes run on received messages.
//! - [`process`]: process roles, two-way endpoints and process launchers.

// This crate is one of the few allowed to use `unsafe` (shared memory, OS handles);
// every block needs a `// SAFETY:` comment. All of it lives in `os/{windows,unix}.rs`
// and the copy routines of `os::SharedMemory`.

pub mod channel;
mod depth;
pub mod os;
pub mod process;
pub mod validate;
pub mod wire;

pub use channel::{Message, Receiver, RecvError, SendError, Sender, Transport, channel};
pub use process::{
    ChildControl, ChildExit, ChildMain, ChildProcess, Endpoint, Killer, LaunchError, OUT_OF_MEMORY,
    ProcessKind, ProcessLauncher, ThreadLauncher, duplex,
};
pub use validate::{Validate, ValidationError};
