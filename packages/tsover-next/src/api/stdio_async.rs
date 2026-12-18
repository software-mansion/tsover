//! The asynchronous API: JSON-RPC 2.0 in both directions, many requests in
//! flight.
//!
//! Messages are forwarded as raw bytes; only their top-level keys are read
//! (see [`wire::envelope`]). A client request that needs tsover is answered on
//! its own thread, which talks to the server with request IDs of its own
//! (`"tsover:N"`), so the client's IDs and the server's callback IDs are never
//! touched.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};

use super::core::{Core, Payload, Route, RpcError, Upstream};
use super::wire;

const OWN_ID_PREFIX: &str = "\"tsover:";

struct Shared {
    core: Core,
    client_out: Mutex<Box<dyn Write + Send>>,
    /// `None` once the client has gone, so the server sees the end of its input.
    server_in: Mutex<Option<ChildStdin>>,
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, Sender<Result<Value, RpcError>>>>,
    /// Paths of `readFile` callbacks in flight, by the server's request ID.
    reads: Mutex<HashMap<String, Value>>,
    closed: Mutex<bool>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    fn to_client(&self, body: &[u8]) -> io::Result<()> {
        wire::write_frame(&mut *lock(&self.client_out), body)
    }

    fn to_server(&self, body: &[u8]) -> io::Result<()> {
        match &mut *lock(&self.server_in) {
            Some(server_in) => wire::write_frame(server_in, body),
            None => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the client has gone",
            )),
        }
    }

    fn respond(&self, id: &Value, result: Result<Payload, RpcError>) {
        let message = match result {
            Ok(payload) => json!({ "jsonrpc": "2.0", "id": id, "result": payload.into_json() }),
            Err(error) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": error.code, "message": error.message },
            }),
        };
        let body = serde_json::to_vec(&message).expect("JSON values serialize");
        let _ = self.to_client(&body);
    }
}

impl Upstream for Shared {
    fn call(&self, method: &str, params: &Value) -> Result<Payload, RpcError> {
        let id = format!("tsover:{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (sender, receiver) = channel();
        {
            if *lock(&self.closed) {
                return Err(RpcError::new("tsover: the compiler has exited"));
            }
            lock(&self.pending).insert(format!("\"{id}\""), sender);
        }
        let body = serde_json::to_vec(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )
        .expect("JSON values serialize");
        if let Err(error) = self.to_server(&body) {
            lock(&self.pending).remove(&format!("\"{id}\""));
            return Err(RpcError::new(format!(
                "tsover: cannot reach the compiler: {error}"
            )));
        }
        match receiver.recv() {
            Ok(result) => result.map(Payload::Json),
            Err(_) => Err(RpcError::new("tsover: the compiler has exited")),
        }
    }
}

/// Reads the server's messages: answers to tsover's own requests go to the
/// thread waiting for them, everything else to the client.
fn pump_server(shared: &Shared, mut server_out: impl BufRead) -> io::Result<()> {
    while let Some(body) = wire::read_frame(&mut server_out)? {
        let Some(envelope) = wire::envelope(&body) else {
            shared.to_client(&body)?;
            continue;
        };
        match &envelope.id {
            Some(id) if !envelope.has_method && id.starts_with(OWN_ID_PREFIX) => {
                let sender = lock(&shared.pending).remove(id);
                if let Some(sender) = sender {
                    let message: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let result = match message.get("error") {
                        Some(error) if !error.is_null() => Err(RpcError {
                            code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                            message: error
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown error")
                                .to_string(),
                        }),
                        _ => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    let _ = sender.send(result);
                }
            }
            Some(id) if envelope.has_method => {
                // A callback. Remember what a readFile asks for, to learn the
                // contents the client supplies.
                if body.windows(10).any(|window| window == b"\"readFile\"") {
                    if let Ok(message) = serde_json::from_slice::<Value>(&body) {
                        if message.get("method").and_then(Value::as_str) == Some("readFile") {
                            let path = message.get("params").cloned().unwrap_or(Value::Null);
                            lock(&shared.reads).insert(id.clone(), path);
                        }
                    }
                }
                shared.to_client(&body)?;
            }
            _ => shared.to_client(&body)?,
        }
    }
    Ok(())
}

type Job = Box<dyn FnOnce() + Send>;

/// Threads for requests tsover answers itself. Each one waits for the server
/// while the client and server keep being read, so they cannot run on the
/// reading threads; reusing them keeps the cost of a translated request close
/// to that of a forwarded one.
struct Workers {
    jobs: Sender<Job>,
    queue: Arc<Mutex<Receiver<Job>>>,
    idle: Arc<AtomicUsize>,
}

impl Workers {
    fn new() -> Self {
        let (jobs, queue) = channel();
        Self {
            jobs,
            queue: Arc::new(Mutex::new(queue)),
            idle: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn run(&self, job: Job) {
        let claimed = self
            .idle
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |idle| {
                idle.checked_sub(1)
            })
            .is_ok();
        if !claimed {
            let queue = self.queue.clone();
            let idle = self.idle.clone();
            thread::spawn(move || loop {
                let job = lock(&queue).recv();
                let Ok(job) = job else { return };
                job();
                idle.fetch_add(1, Ordering::AcqRel);
            });
        }
        let _ = self.jobs.send(job);
    }
}

fn pump_client(shared: &Arc<Shared>, client_in: Box<dyn Read + Send>) -> io::Result<()> {
    let workers = Workers::new();
    let mut client_in = BufReader::new(client_in);
    while let Some(body) = wire::read_frame(&mut client_in)? {
        let Some(envelope) = wire::envelope(&body) else {
            shared.to_server(&body)?;
            continue;
        };
        match (&envelope.id, envelope.has_method) {
            // A request.
            (Some(_), true) => {
                let message: Value = match serde_json::from_slice(&body) {
                    Ok(message) => message,
                    Err(_) => {
                        shared.to_server(&body)?;
                        continue;
                    }
                };
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let params = message.get("params").cloned().unwrap_or(Value::Null);
                match shared.core.route(&method, &params) {
                    Route::Pass => shared.to_server(&body)?,
                    Route::Handle => {
                        let shared = shared.clone();
                        let id = message.get("id").cloned().unwrap_or(Value::Null);
                        workers.run(Box::new(move || {
                            let result = shared.core.handle(&*shared, &method, params);
                            shared.respond(&id, result);
                        }));
                    }
                }
            }
            // The client's answer to a callback.
            (Some(id), false) => {
                let path = lock(&shared.reads).remove(id);
                if let Some(path) = path {
                    if let Ok(message) = serde_json::from_slice::<Value>(&body) {
                        if let Some(result) = message.get("result") {
                            shared.core.observe_read_file(&path, result);
                        }
                    }
                }
                shared.to_server(&body)?;
            }
            _ => shared.to_server(&body)?,
        }
    }
    Ok(())
}

pub fn run(
    core: Core,
    client_in: Box<dyn Read + Send>,
    client_out: Box<dyn Write + Send>,
    server_in: ChildStdin,
    server_out: BufReader<ChildStdout>,
) -> io::Result<()> {
    let shared = Arc::new(Shared {
        core,
        client_out: Mutex::new(client_out),
        server_in: Mutex::new(Some(server_in)),
        next_id: AtomicU64::new(1),
        pending: Mutex::new(HashMap::new()),
        reads: Mutex::new(HashMap::new()),
        closed: Mutex::new(false),
    });

    // The client is read on its own thread. When it goes away, the server's
    // input is closed and the server exits; when the server exits, so does
    // tsover, even if the client is still connected.
    {
        let shared = shared.clone();
        thread::spawn(move || {
            if let Err(error) = pump_client(&shared, client_in) {
                if error.kind() != io::ErrorKind::BrokenPipe {
                    eprintln!("tsover: {error}");
                }
            }
            lock(&shared.server_in).take();
        });
    }

    let result = pump_server(&shared, server_out);
    *lock(&shared.closed) = true;
    // Wake every thread still waiting for the server.
    lock(&shared.pending).clear();
    let _ = lock(&shared.client_out).flush();
    result
}
