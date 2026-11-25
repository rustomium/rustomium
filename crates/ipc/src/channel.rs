//! Typed one-way message channels.
//!
//! [`channel`] creates both ends in one OS process ([`Transport`]). The
//! out-of-process transport ([`crate::os`]: OS pipes + shared memory)
//! produces the same [`Sender`]/[`Receiver`] types from a
//! [`LinkEnd`](crate::os::LinkEnd), so code written against them does not
//! care where the other end lives.

use std::fmt;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::os::FrameWriter;
use crate::validate::{Validate, ValidationError};
use crate::wire::{self, DecodeError, EncodeError};

/// A type that can be sent over a channel, i.e. across a process boundary.
pub trait Message: Serialize + DeserializeOwned + Send + 'static {}

impl<T: Serialize + DeserializeOwned + Send + 'static> Message for T {}

/// How messages travel between endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transport {
    /// Messages are moved between threads without serialization. Fastest.
    #[default]
    InProcess,
    /// Messages are encoded and decoded on every send, exactly as they will be
    /// between processes. Use in tests and debug runs to catch messages that
    /// could not cross a real process boundary.
    InProcessSerialized,
}

enum Payload<T> {
    Value(T),
    Bytes(Vec<u8>),
}

/// The sending half of a channel. Cheap to clone.
pub struct Sender<T> {
    inner: SendInner<T>,
}

enum SendInner<T> {
    /// In-process, typed.
    Typed {
        tx: mpsc::Sender<Payload<T>>,
        transport: Transport,
    },
    /// In-process link: always serialized.
    Bytes(mpsc::Sender<Vec<u8>>),
    /// An OS pipe.
    Os(Arc<FrameWriter>),
}

/// The receiving half of a channel.
pub struct Receiver<T> {
    inner: RecvInner<T>,
}

enum RecvInner<T> {
    Typed(mpsc::Receiver<Payload<T>>),
    /// Encoded messages (from an in-process link or a pipe reader thread).
    Bytes(mpsc::Receiver<Vec<u8>>),
}

impl<T> Sender<T> {
    pub(crate) fn from_bytes(tx: mpsc::Sender<Vec<u8>>) -> Self {
        Sender {
            inner: SendInner::Bytes(tx),
        }
    }

    pub(crate) fn from_writer(writer: Arc<FrameWriter>) -> Self {
        Sender {
            inner: SendInner::Os(writer),
        }
    }

    /// Whether messages leave this process (an OS pipe).
    pub fn is_out_of_process(&self) -> bool {
        matches!(self.inner, SendInner::Os(_))
    }
}

impl<T> Receiver<T> {
    pub(crate) fn from_bytes(rx: mpsc::Receiver<Vec<u8>>) -> Self {
        Receiver {
            inner: RecvInner::Bytes(rx),
        }
    }
}

/// Creates a channel using `transport`.
pub fn channel<T: Message>(transport: Transport) -> (Sender<T>, Receiver<T>) {
    let (tx, rx) = mpsc::channel();
    (
        Sender {
            inner: SendInner::Typed { tx, transport },
        },
        Receiver {
            inner: RecvInner::Typed(rx),
        },
    )
}

/// Sending failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// The receiving side is gone (e.g. the process exited or crashed).
    Disconnected,
    /// The message could not be encoded.
    Encode(EncodeError),
}

/// Receiving failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecvError {
    /// All senders are gone and no messages remain.
    Disconnected,
    /// The bytes received were not a valid message.
    Decode(DecodeError),
    /// The message decoded but failed [`Validate::validate`].
    Invalid(ValidationError),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::Disconnected => f.write_str("channel disconnected"),
            SendError::Encode(e) => e.fmt(f),
        }
    }
}

impl fmt::Display for RecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RecvError::Disconnected => f.write_str("channel disconnected"),
            RecvError::Decode(e) => e.fmt(f),
            RecvError::Invalid(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SendError {}
impl std::error::Error for RecvError {}

impl<T: Message> Sender<T> {
    /// Sends `msg`. Never blocks for in-process transports; over an OS pipe
    /// it blocks only while the pipe buffer is full (the receiving side
    /// drains it on a dedicated thread).
    pub fn send(&self, msg: T) -> Result<(), SendError> {
        let mut span = trace_span::<T>("IPC send ");
        match &self.inner {
            SendInner::Typed { tx, transport } => {
                let payload = match transport {
                    Transport::InProcess => Payload::Value(msg),
                    Transport::InProcessSerialized => {
                        Payload::Bytes(wire::encode(&msg).map_err(SendError::Encode)?)
                    }
                };
                tx.send(payload).map_err(|_| SendError::Disconnected)
            }
            SendInner::Bytes(tx) => {
                let bytes = wire::encode(&msg).map_err(SendError::Encode)?;
                span.arg("bytes", bytes.len());
                tx.send(bytes).map_err(|_| SendError::Disconnected)
            }
            SendInner::Os(writer) => {
                let bytes = wire::encode(&msg).map_err(SendError::Encode)?;
                span.arg("bytes", bytes.len());
                writer
                    .write_frame(&bytes)
                    .map_err(|_| SendError::Disconnected)
            }
        }
    }
}

/// The last path segment of `T`'s name (`FromRenderer`), without
/// generic arguments.
fn short_type_name<T>() -> &'static str {
    let full = std::any::type_name::<T>();
    let base = full.split('<').next().unwrap_or(full);
    base.rsplit("::").next().unwrap_or(base)
}

/// A span for a message of type `T` crossing a channel (`ipc` category).
fn trace_span<T>(what: &'static str) -> rustomium_base::trace::Span {
    if !rustomium_base::trace::enabled() {
        return rustomium_base::trace::Span::none();
    }
    rustomium_base::trace::span_with(rustomium_base::trace::Category::Ipc, || {
        format!("{what}{}", short_type_name::<T>())
    })
}

fn decode_traced<T: Message>(bytes: &[u8]) -> Result<T, wire::DecodeError> {
    let mut span = trace_span::<T>("IPC receive ");
    span.arg("bytes", bytes.len());
    wire::decode(bytes)
}

impl<T: Message> Receiver<T> {
    fn open(payload: Payload<T>) -> Result<T, RecvError> {
        match payload {
            Payload::Value(v) => Ok(v),
            Payload::Bytes(b) => decode_traced(&b).map_err(RecvError::Decode),
        }
    }

    /// Blocks until a message arrives.
    pub fn recv(&self) -> Result<T, RecvError> {
        match &self.inner {
            RecvInner::Typed(rx) => Self::open(rx.recv().map_err(|_| RecvError::Disconnected)?),
            RecvInner::Bytes(rx) => {
                let bytes = rx.recv().map_err(|_| RecvError::Disconnected)?;
                decode_traced(&bytes).map_err(RecvError::Decode)
            }
        }
    }

    /// Returns a message if one is queued, without blocking.
    pub fn try_recv(&self) -> Result<Option<T>, RecvError> {
        let payload = match &self.inner {
            RecvInner::Typed(rx) => rx.try_recv(),
            RecvInner::Bytes(rx) => rx.try_recv().map(Payload::Bytes),
        };
        match payload {
            Ok(payload) => Self::open(payload).map(Some),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err(RecvError::Disconnected),
        }
    }

    /// Waits up to `timeout` for a message. Returns `Ok(None)` on timeout.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Option<T>, RecvError> {
        let payload = match &self.inner {
            RecvInner::Typed(rx) => rx.recv_timeout(timeout),
            RecvInner::Bytes(rx) => rx.recv_timeout(timeout).map(Payload::Bytes),
        };
        match payload {
            Ok(payload) => Self::open(payload).map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RecvError::Disconnected),
        }
    }
}

impl<T: Message + Validate> Receiver<T> {
    /// Like [`Receiver::recv`], but also validates the message. Privileged
    /// processes must use this for messages from sandboxed processes.
    pub fn recv_validated(&self) -> Result<T, RecvError> {
        let msg = self.recv()?;
        msg.validate().map_err(RecvError::Invalid)?;
        Ok(msg)
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        Self {
            inner: match &self.inner {
                SendInner::Typed { tx, transport } => SendInner::Typed {
                    tx: tx.clone(),
                    transport: *transport,
                },
                SendInner::Bytes(tx) => SendInner::Bytes(tx.clone()),
                SendInner::Os(w) => SendInner::Os(w.clone()),
            },
        }
    }
}

impl<T> fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let transport = match &self.inner {
            SendInner::Typed { transport, .. } => format!("{transport:?}"),
            SendInner::Bytes(_) => "Link".into(),
            SendInner::Os(_) => "OutOfProcess".into(),
        };
        f.debug_struct("Sender")
            .field("message", &std::any::type_name::<T>())
            .field("transport", &transport)
            .finish()
    }
}

impl<T> fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Receiver")
            .field("message", &std::any::type_name::<T>())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Resize {
        width: u32,
        height: u32,
    }

    impl Validate for Resize {
        fn validate(&self) -> Result<(), ValidationError> {
            if self.width > 16384 || self.height > 16384 {
                return Err(ValidationError::new("surface too large"));
            }
            Ok(())
        }
    }

    #[test]
    fn both_transports_deliver_in_order() {
        for transport in [Transport::InProcess, Transport::InProcessSerialized] {
            let (tx, rx) = channel(transport);
            tx.send(Resize {
                width: 1,
                height: 2,
            })
            .unwrap();
            tx.send(Resize {
                width: 3,
                height: 4,
            })
            .unwrap();
            assert_eq!(
                rx.recv().unwrap(),
                Resize {
                    width: 1,
                    height: 2
                }
            );
            assert_eq!(
                rx.try_recv().unwrap(),
                Some(Resize {
                    width: 3,
                    height: 4
                })
            );
            assert_eq!(rx.try_recv().unwrap(), None);
        }
    }

    #[test]
    fn validation_rejects_bad_messages() {
        let (tx, rx) = channel(Transport::InProcessSerialized);
        tx.send(Resize {
            width: 100_000,
            height: 1,
        })
        .unwrap();
        assert!(matches!(rx.recv_validated(), Err(RecvError::Invalid(_))));
    }

    #[test]
    fn disconnect_is_reported() {
        let (tx, rx) = channel::<u8>(Transport::InProcess);
        drop(rx);
        assert_eq!(tx.send(1), Err(SendError::Disconnected));

        let (tx, rx) = channel::<u8>(Transport::InProcess);
        drop(tx);
        assert_eq!(rx.recv(), Err(RecvError::Disconnected));
    }
}
