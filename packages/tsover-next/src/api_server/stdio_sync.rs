//! The synchronous API: MessagePack tuples, one request at a time.
//!
//! While the server works on a request it may call back into the client
//! (file system callbacks), and while the client answers a callback it may
//! send requests of its own. Both nest, so the proxy runs the same loop
//! recursively: a request is forwarded, then server messages are relayed
//! until the response with the request's method arrives.

use std::borrow::Cow;
use std::cell::RefCell;
use std::io::{self, BufReader, Read, Write};
use std::process::ChildStdin;

use serde_json::Value;

use super::core::{returns_source_file, Core, Payload, Route, RpcError, Upstream};
use super::wire::{
    self, Tuple, MSG_CALL, MSG_CALL_ERROR, MSG_CALL_RESPONSE, MSG_ERROR, MSG_REQUEST, MSG_RESPONSE,
};

struct Proxy {
    core: Core,
    client_in: RefCell<BufReader<Box<dyn Read + Send>>>,
    client_out: RefCell<Box<dyn Write + Send>>,
    server_in: RefCell<ChildStdin>,
    server_out: RefCell<BufReader<std::process::ChildStdout>>,
    /// An I/O failure seen while answering through [`Upstream::call`], which
    /// can only report protocol errors.
    broken: RefCell<Option<io::Error>>,
}

fn closed(side: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!("the {side} closed the connection"),
    )
}

impl Proxy {
    fn read_client(&self) -> io::Result<Option<Tuple>> {
        wire::read_tuple(&mut *self.client_in.borrow_mut())
    }

    fn write_client(&self, kind: u8, method: &str, payload: &[u8]) -> io::Result<()> {
        wire::write_tuple(&mut *self.client_out.borrow_mut(), kind, method, payload)
    }

    fn write_server(&self, kind: u8, method: &str, payload: &[u8]) -> io::Result<()> {
        wire::write_tuple(&mut *self.server_in.borrow_mut(), kind, method, payload)
    }

    /// Relays server messages until the response to `method` arrives.
    fn await_response(&self, method: &str) -> io::Result<Tuple> {
        loop {
            let tuple = wire::read_tuple(&mut *self.server_out.borrow_mut())?
                .ok_or_else(|| closed("compiler"))?;
            match tuple.kind {
                MSG_RESPONSE | MSG_ERROR if tuple.method == method => return Ok(tuple),
                MSG_CALL => self.relay_call(tuple)?,
                MSG_RESPONSE | MSG_ERROR => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "the compiler answered {} while tsover waited for {method}",
                            tuple.method
                        ),
                    ))
                }
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected message type {other} from the compiler"),
                    ))
                }
            }
        }
    }

    /// Hands a callback to the client and its answer back to the server,
    /// serving any requests the client makes meanwhile.
    fn relay_call(&self, call: Tuple) -> io::Result<()> {
        let params = self.core.callback_view(&call.method, &call.payload);
        let mut answer = self.ask_client(&call.method, &params)?;
        let reads = matches!(call.method.as_str(), "readFile" | "realpath");
        if answer.kind == MSG_CALL_RESPONSE && reads {
            if let (Ok(path), Ok(mut response)) = (
                serde_json::from_slice::<Value>(&call.payload),
                serde_json::from_slice::<Value>(&answer.payload),
            ) {
                if self
                    .core
                    .callback_answer(&call.method, &path, &mut response)
                {
                    answer.payload = serde_json::to_vec(&response).expect("JSON values serialize");
                }
                if call.method == "readFile" {
                    self.core.observe_read_file(&path, &response);
                }
            }
        }
        self.write_server(answer.kind, &answer.method, &answer.payload)
    }

    /// Calls one of the client's callbacks and waits for its answer, serving
    /// any requests the client makes meanwhile.
    fn ask_client(&self, method: &str, payload: &[u8]) -> io::Result<Tuple> {
        self.write_client(MSG_CALL, method, payload)?;
        loop {
            let tuple = self.read_client()?.ok_or_else(|| closed("client"))?;
            match tuple.kind {
                MSG_CALL_RESPONSE | MSG_CALL_ERROR if tuple.method == method => return Ok(tuple),
                MSG_REQUEST => self.serve(tuple)?,
                other => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected message type {other} from the client during {method}"),
                    ))
                }
            }
        }
    }

    /// Answers one client request.
    fn serve(&self, request: Tuple) -> io::Result<()> {
        let payload = self.core.server_view(&request.method, &request.payload);
        let params: Option<Value> = serde_json::from_slice(&payload).ok();
        let route = match &params {
            Some(params) => self.core.route(&request.method, params),
            None => Route::Pass,
        };
        match route {
            Route::Pass => {
                self.write_server(MSG_REQUEST, &request.method, &payload)?;
                let response = self.await_response(&request.method)?;
                let answer = match response.kind {
                    MSG_RESPONSE if !returns_source_file(&request.method) => {
                        self.core.client_view(&request.method, &response.payload)
                    }
                    _ => Cow::Borrowed(response.payload.as_slice()),
                };
                self.write_client(response.kind, &response.method, &answer)
            }
            Route::Handle => {
                let result = self
                    .core
                    .handle(self, &request.method, params.unwrap_or(Value::Null));
                if let Some(error) = self.broken.borrow_mut().take() {
                    return Err(error);
                }
                match result {
                    Ok(Payload::Binary(bytes)) => {
                        self.write_client(MSG_RESPONSE, &request.method, &bytes)
                    }
                    Ok(Payload::Json(value)) => {
                        let bytes = if returns_source_file(&request.method) {
                            match &value {
                                Value::Null => Vec::new(),
                                other => other
                                    .get("data")
                                    .and_then(Value::as_str)
                                    .and_then(wire::base64_decode)
                                    .unwrap_or_default(),
                            }
                        } else {
                            let bytes = serde_json::to_vec(&value).expect("JSON values serialize");
                            self.core.client_view(&request.method, &bytes).into_owned()
                        };
                        self.write_client(MSG_RESPONSE, &request.method, &bytes)
                    }
                    Err(error) => {
                        self.write_client(MSG_ERROR, &request.method, error.message.as_bytes())
                    }
                }
            }
        }
    }
}

impl Proxy {
    /// Records an I/O failure seen while answering through [`Upstream`].
    fn broke(&self, error: io::Error) -> RpcError {
        let message = error.to_string();
        *self.broken.borrow_mut() = Some(error);
        RpcError::new(message)
    }

    fn check_connection(&self) -> Result<(), RpcError> {
        match self.broken.borrow().is_some() {
            true => Err(RpcError::new("tsover: the connection is broken")),
            false => Ok(()),
        }
    }
}

impl Upstream for Proxy {
    fn call(&self, method: &str, params: &Value) -> Result<Payload, RpcError> {
        self.check_connection()?;
        let payload = serde_json::to_vec(params).expect("JSON values serialize");
        let result = self
            .write_server(MSG_REQUEST, method, &payload)
            .and_then(|()| self.await_response(method));
        match result {
            Ok(tuple) if tuple.kind == MSG_ERROR => {
                Err(RpcError::new(String::from_utf8_lossy(&tuple.payload)))
            }
            Ok(tuple) if returns_source_file(method) => Ok(Payload::Binary(tuple.payload)),
            Ok(tuple) => serde_json::from_slice(&tuple.payload)
                .map(Payload::Json)
                .map_err(|error| {
                    RpcError::new(format!("tsover: unreadable response to {method}: {error}"))
                }),
            Err(error) => Err(self.broke(error)),
        }
    }

    fn call_client(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        self.check_connection()?;
        let payload = serde_json::to_vec(params).expect("JSON values serialize");
        match self.ask_client(method, &payload) {
            Ok(tuple) if tuple.kind == MSG_CALL_ERROR => {
                Err(RpcError::new(String::from_utf8_lossy(&tuple.payload)))
            }
            Ok(tuple) => serde_json::from_slice(&tuple.payload).map_err(|error| {
                RpcError::new(format!("tsover: unreadable answer to {method}: {error}"))
            }),
            Err(error) => Err(self.broke(error)),
        }
    }
}

pub fn run(
    core: Core,
    client_in: Box<dyn Read + Send>,
    client_out: Box<dyn Write + Send>,
    server_in: ChildStdin,
    server_out: BufReader<std::process::ChildStdout>,
) -> io::Result<()> {
    let proxy = Proxy {
        core,
        client_in: RefCell::new(BufReader::new(client_in)),
        client_out: RefCell::new(client_out),
        server_in: RefCell::new(server_in),
        server_out: RefCell::new(server_out),
        broken: RefCell::new(None),
    };
    while let Some(tuple) = proxy.read_client()? {
        if tuple.kind != MSG_REQUEST {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected message type {} from the client", tuple.kind),
            ));
        }
        proxy.serve(tuple)?;
    }
    // The client is gone; closing the server's input ends it.
    drop(proxy);
    Ok(())
}
