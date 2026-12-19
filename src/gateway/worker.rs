use std::{path::PathBuf, time::Duration};

use rand::{TryRng, rngs::SysRng};
use serde_json::Value;
use thiserror::Error;
use tokio::{net::UnixStream, sync::Semaphore, time::timeout};

use crate::protocol::{self, MAX_FRAME_BYTES, ProtocolError, Request};

#[derive(Debug, Error)]
pub enum WorkerError {
    #[error("worker unavailable: {0}")]
    Unavailable(String),
    #[error("worker protocol error: {0}")]
    Protocol(String),
    #[error("worker error ({code}): {message}")]
    Remote { code: String, message: String },
}

impl WorkerError {
    pub(super) fn details(&self) -> (&str, &str) {
        match self {
            Self::Unavailable(message) => ("unavailable", message),
            Self::Protocol(message) => ("protocol", message),
            Self::Remote { code, message } => (code, message),
        }
    }
}

impl From<ProtocolError> for WorkerError {
    fn from(error: ProtocolError) -> Self {
        match error {
            ProtocolError::Io(_) => Self::Unavailable("worker I/O failed".into()),
            ProtocolError::Invalid {
                code: protocol::ErrorCode::BadRequest,
                ..
            } => Self::Protocol("invalid worker response".into()),
            _ => Self::Protocol(error.code().message().into()),
        }
    }
}

pub struct WorkerClient {
    path: PathBuf,
    slots: Semaphore,
    pub(super) timeout: Duration,
    #[cfg(test)]
    pub(crate) connector: Option<Box<dyn Fn() -> std::io::Result<UnixStream> + Send + Sync>>,
}

impl WorkerClient {
    pub fn new(path: PathBuf, timeout: Duration) -> Self {
        Self {
            path,
            slots: Semaphore::new(protocol::MAX_CONNECTIONS),
            timeout,
            #[cfg(test)]
            connector: None,
        }
    }

    pub(crate) async fn connect(&self) -> std::io::Result<UnixStream> {
        #[cfg(test)]
        if let Some(connect) = &self.connector {
            return connect();
        }
        UnixStream::connect(&self.path).await
    }

    pub async fn call(&self, op: &str, args: Value) -> Result<Value, WorkerError> {
        timeout(self.timeout, self.exchange(op, args))
            .await
            .map_err(|_| WorkerError::Unavailable("worker timed out".into()))?
    }

    async fn exchange(&self, op: &str, args: Value) -> Result<Value, WorkerError> {
        // Queue a burst at the gateway within the call deadline, before opening
        // any sockets. The worker independently enforces the same hard limit.
        let _slot = self
            .slots
            .acquire()
            .await
            .map_err(|_| WorkerError::Unavailable("worker client closed".into()))?;
        let mut bytes = [0; 16];
        SysRng
            .try_fill_bytes(&mut bytes)
            .map_err(|_| WorkerError::Unavailable("request ID generation failed".into()))?;
        let request = Request {
            v: protocol::VERSION,
            id: format!("{:032x}", u128::from_be_bytes(bytes)),
            op: op.into(),
            args,
        };
        let frame = protocol::encode(&request)?;
        let mut stream = self
            .connect()
            .await
            .map_err(|_| WorkerError::Unavailable("worker connection failed".into()))?;
        protocol::write_frame(&mut stream, &frame).await?;
        let frame = protocol::read_frame(&mut stream, MAX_FRAME_BYTES).await?;
        let response = protocol::decode_response(&frame)?;
        if response.id.as_ref() != Some(&request.id) {
            return Err(WorkerError::Protocol("response ID mismatch".into()));
        }
        if let Some(error) = response.error {
            // A compromised worker must not smuggle paths or secrets into diagnostics.
            return Err(WorkerError::Remote {
                code: error.code.as_str().into(),
                message: error.code.message().into(),
            });
        }
        response
            .result
            .ok_or_else(|| WorkerError::Protocol("missing result".into()))
    }
}
