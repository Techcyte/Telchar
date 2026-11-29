//! Performs bounded WebSocket upgrades, subprotocol checks, message I/O, and keepalive handling.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use tungstenite::handshake::server::{Request, Response};
use tungstenite::http::{HeaderValue, StatusCode};
use tungstenite::protocol::{Message, WebSocket};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CallbackHttpLimits {
    maximum_header_bytes: usize,
    maximum_message_bytes: usize,
}

impl CallbackHttpLimits {
    pub fn new(maximum_header_bytes: usize, maximum_message_bytes: usize) -> Self {
        Self {
            maximum_header_bytes,
            maximum_message_bytes,
        }
    }
}

pub struct CallbackSocket<S> {
    inner: WebSocket<HeaderLimitedStream<S>>,
    trace_context: telchar_telemetry::TraceContext,
    maximum_message_bytes: usize,
    keepalive: Option<Keepalive>,
}

struct Keepalive {
    _interval: Duration,
    deadline: Instant,
    issued_sequence: u64,
    acknowledged_sequence: u64,
}

pub fn accept_connection<S: Read + Write>(
    stream: S,
    limits: CallbackHttpLimits,
) -> io::Result<Option<CallbackSocket<S>>> {
    #[allow(clippy::result_large_err)]
    fn validate_upgrade(
        request: &Request,
        mut response: Response,
    ) -> Result<Response, tungstenite::handshake::server::ErrorResponse> {
        if request.method() != "GET"
            || request.uri().path().is_empty()
            || request.uri().query().is_some()
            || request.headers().get("sec-websocket-protocol")
                != Some(&HeaderValue::from_static("telchar-nomad-transfer-v1"))
        {
            let mut error = tungstenite::handshake::server::ErrorResponse::new(Some(
                "WebSocket request rejected".to_owned(),
            ));
            *error.status_mut() = StatusCode::BAD_REQUEST;
            return Err(error);
        }
        response.headers_mut().insert(
            "sec-websocket-protocol",
            HeaderValue::from_static("telchar-nomad-transfer-v1"),
        );
        response.headers_mut().insert(
            super::transfer_codec::CAPABILITY_HEADER,
            HeaderValue::from_static(super::transfer_codec::CAPABILITY),
        );
        Ok(response)
    }
    let trace_context = std::sync::Mutex::new(telchar_telemetry::TraceContext::default());
    #[allow(clippy::result_large_err)]
    let capture_upgrade = |request: &Request, response: Response| {
        let parsed = telchar_telemetry::TraceContext::new(
            request
                .headers()
                .get("traceparent")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
            request
                .headers()
                .get("tracestate")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
        )
        .map_err(|_| {
            let mut error = tungstenite::handshake::server::ErrorResponse::new(Some(
                "WebSocket request rejected".to_owned(),
            ));
            *error.status_mut() = StatusCode::BAD_REQUEST;
            error
        })?;
        *trace_context.lock().expect("trace context lock holds") = parsed;
        validate_upgrade(request, response)
    };
    let mut stream = HeaderLimitedStream::new(stream, limits.maximum_header_bytes);
    let mut header = Vec::new();
    while !stream.header_complete {
        let mut byte = [0];
        if stream.read(&mut byte)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Incomplete callback HTTP headers",
            ));
        }
        header.push(byte[0]);
    }
    use tungstenite::handshake::machine::TryParse;
    if let Ok(Some((_, request))) = Request::try_parse(&header)
        && request.uri().path() == "/healthz"
        && request.uri().query().is_none()
        && !request.headers().contains_key("upgrade")
    {
        stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")?;
        stream.flush()?;
        return Ok(None);
    }
    stream.replay = io::Cursor::new(header);
    match tungstenite::accept_hdr(&mut stream, capture_upgrade) {
        Ok(socket) => {
            socket.into_inner();
        }
        Err(error) => {
            let protocol_failure = matches!(
                error,
                tungstenite::HandshakeError::Failure(tungstenite::Error::Protocol(_))
            );
            let error = match error {
                tungstenite::HandshakeError::Failure(error) => io::Error::new(
                    io::ErrorKind::InvalidData,
                    super::diagnostics::failure("Nomad WebSocket handshake failed", error),
                ),
                tungstenite::HandshakeError::Interrupted(_) => io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Nomad WebSocket handshake interrupted before completion",
                ),
            };
            if protocol_failure && stream.header_complete {
                stream.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )?;
                stream.flush()?;
            }
            return Err(error);
        }
    }
    let inner =
        tungstenite::WebSocket::from_raw_socket(stream, tungstenite::protocol::Role::Server, None);
    Ok(Some(CallbackSocket {
        inner,
        trace_context: trace_context
            .into_inner()
            .expect("trace context lock holds"),
        maximum_message_bytes: limits.maximum_message_bytes,
        keepalive: None,
    }))
}

impl<S: Read + Write> CallbackSocket<S> {
    pub fn trace_context(&self) -> &telchar_telemetry::TraceContext {
        &self.trace_context
    }

    pub fn inner_mut(&mut self) -> &mut S {
        &mut self.inner.get_mut().inner
    }

    pub fn into_inner(self) -> S {
        self.inner.into_inner().inner
    }

    pub fn set_maximum_message_bytes(&mut self, maximum_message_bytes: usize) {
        self.maximum_message_bytes = maximum_message_bytes;
    }

    pub fn configure_keepalive(&mut self, interval: Duration, deadline: Instant) {
        self.keepalive = Some(Keepalive {
            _interval: interval,
            deadline,
            issued_sequence: 0,
            acknowledged_sequence: 0,
        });
    }

    pub fn read_binary(&mut self) -> io::Result<Vec<u8>> {
        loop {
            let message = match self.inner.read() {
                Ok(message) => message,
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    self.send_keepalive_ping()?;
                    continue;
                }
                Err(error) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        super::diagnostics::failure("Nomad WebSocket read failed", error),
                    ));
                }
            };
            match message {
                Message::Binary(bytes) if bytes.len() <= self.maximum_message_bytes => {
                    return Ok(bytes.to_vec());
                }
                Message::Ping(payload) => {
                    self.inner.send(Message::Pong(payload)).map_err(|error| {
                        super::diagnostics::failure("Nomad WebSocket write failed", error)
                    })?
                }
                Message::Pong(payload) => {
                    let keepalive = self.keepalive.as_mut().ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected Nomad WebSocket pong",
                        )
                    })?;
                    let sequence =
                        u64::from_be_bytes(payload.as_ref().try_into().map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Nomad WebSocket pong is invalid",
                            )
                        })?);
                    if sequence <= keepalive.acknowledged_sequence
                        || sequence > keepalive.issued_sequence
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Nomad WebSocket pong is invalid",
                        ));
                    }
                    keepalive.acknowledged_sequence = sequence;
                }
                Message::Close(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Nomad WebSocket closed",
                    ));
                }
                Message::Binary(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Nomad WebSocket message exceeds limit",
                    ));
                }
                Message::Text(_) | Message::Frame(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Nomad WebSocket message is invalid",
                    ));
                }
            }
        }
    }

    fn send_keepalive_ping(&mut self) -> io::Result<()> {
        let keepalive = self.keepalive.as_mut().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "Nomad WebSocket transfer timed out",
            )
        })?;
        if Instant::now() >= keepalive.deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Nomad WebSocket keepalive timed out",
            ));
        }
        keepalive.issued_sequence = keepalive
            .issued_sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Nomad WebSocket keepalive sequence overflow"))?;
        let payload = keepalive.issued_sequence.to_be_bytes().to_vec();
        self.inner
            .send(Message::Ping(payload.clone().into()))
            .map_err(|error| {
                super::diagnostics::failure("Nomad WebSocket keepalive failed", error)
            })?;
        Ok(())
    }

    pub fn write_binary(&mut self, message: Vec<u8>) -> io::Result<()> {
        if message.len() > self.maximum_message_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Nomad WebSocket message exceeds limit",
            ));
        }
        self.inner
            .send(Message::Binary(message.into()))
            .map_err(|error| super::diagnostics::failure("Nomad WebSocket write failed", error))
    }
}

struct HeaderLimitedStream<S> {
    inner: S,
    replay: io::Cursor<Vec<u8>>,
    maximum_header_bytes: usize,
    header_bytes: usize,
    header_complete: bool,
    suffix: [u8; 4],
    suffix_length: usize,
}

impl<S> HeaderLimitedStream<S> {
    fn new(inner: S, maximum_header_bytes: usize) -> Self {
        Self {
            inner,
            replay: io::Cursor::new(Vec::new()),
            maximum_header_bytes,
            header_bytes: 0,
            header_complete: false,
            suffix: [0; 4],
            suffix_length: 0,
        }
    }
}

impl<S: Read> Read for HeaderLimitedStream<S> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.replay.position() < self.replay.get_ref().len() as u64 {
            return self.replay.read(output);
        }
        if self.header_complete {
            return self.inner.read(output);
        }
        if self.header_bytes >= self.maximum_header_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Nomad WebSocket headers exceed limit",
            ));
        }
        let maximum = output
            .len()
            .min(self.maximum_header_bytes - self.header_bytes)
            .min(1024);
        let length = self.inner.read(&mut output[..maximum])?;
        for byte in &output[..length] {
            if self.suffix_length < self.suffix.len() {
                self.suffix[self.suffix_length] = *byte;
                self.suffix_length += 1;
            } else {
                self.suffix.rotate_left(1);
                self.suffix[3] = *byte;
            }
            if self.suffix_length == 4 && self.suffix == *b"\r\n\r\n" {
                self.header_complete = true;
            }
        }
        self.header_bytes += length;
        Ok(length)
    }
}

impl<S: Write> Write for HeaderLimitedStream<S> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        self.inner.write(input)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
