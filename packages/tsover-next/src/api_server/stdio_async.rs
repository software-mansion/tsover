//! The asynchronous API: JSON-RPC 2.0 in both directions, many requests in
//! flight.
//!
//! Messages are forwarded as raw bytes; only their top-level keys are read
//! (see [`wire::envelope`]). A client request that needs tsover is answered on
//! its own thread, which talks to the server (and to the client, for its file
//! system callbacks) with request IDs of its own, `"tsover:N"`. The client's
//! IDs and the server's callback IDs are passed through untouched, except a
//! client ID that is itself a string starting with `tsover:`, which is
//! replaced on the way to the server and restored in the answer.

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use serde_json::{json, Value};

use super::core::{Core, Payload, Route, RpcError, Upstream};
use super::wire;

const OWN_ID_PREFIX: &str = "\"tsover:";

type Pending = Mutex<HashMap<String, Sender<Result<Value, RpcError>>>>;

struct Shared {
    core: Core,
    client_out: Mutex<Box<dyn Write + Send>>,
    /// `None` once the client has gone and every request it made is
    /// answered, so the server sees the end of its input.
    server_in: Mutex<Option<ChildStdin>>,
    next_id: AtomicU64,
    /// tsover's own requests to the server, by raw ID.
    pending: Pending,
    /// tsover's own calls to the client's callbacks, by raw ID.
    client_calls: Pending,
    /// Client IDs replaced on the way to the server, by the raw replacement.
    renamed: Mutex<HashMap<String, Value>>,
    /// The methods of client requests forwarded to the server, by the raw ID
    /// the server answers with: what its answer is to the client depends on
    /// the method.
    methods: Mutex<HashMap<String, String>>,
    /// Methods and params of the `readFile` and `realpath` callbacks in
    /// flight, by the server's request ID.
    reads: Mutex<HashMap<String, (String, Value)>>,
    /// The server's callbacks forwarded to the client and not answered yet,
    /// by raw ID. Its lock also orders forwarding against the client going
    /// away, after which the server's calls are refused.
    callbacks: Mutex<HashSet<String>>,
    /// The server has exited.
    closed: AtomicBool,
    /// The client's input has ended.
    client_closed: AtomicBool,
    /// Why the client's input could not be read, if it could not.
    client_error: Mutex<Option<io::Error>>,
    /// Client requests tsover is answering, and a signal when one is done.
    active: Mutex<usize>,
    done: Condvar,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether a raw JSON-RPC ID is a string in tsover's namespace.
fn in_own_namespace(raw: &str) -> bool {
    if !raw.contains('\\') {
        return raw.starts_with(OWN_ID_PREFIX);
    }
    raw.starts_with('"')
        && serde_json::from_str::<String>(raw).is_ok_and(|id| id.starts_with("tsover:"))
}

/// Whether a raw JSON-RPC request ID is one the stock server accepts: a
/// string, or an integer it can hold.
fn is_valid_id(raw: &str) -> bool {
    raw.starts_with('"') || raw.parse::<i64>().is_ok()
}

/// The result or error a JSON-RPC response carries.
fn outcome(body: &[u8]) -> Result<Value, RpcError> {
    let message: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    match message.get("error") {
        Some(error) if !error.is_null() => Err(RpcError {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_string(),
        }),
        _ => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
    }
}

impl Shared {
    fn to_client(&self, body: &[u8]) -> io::Result<()> {
        wire::write_frame(&mut *lock(&self.client_out), body)
    }

    /// Sends an answer to a request of `method` to the client, as the client
    /// sees it.
    fn answer_client(&self, method: &str, body: &[u8]) -> io::Result<()> {
        self.to_client(&self.core.client_frame(method, body))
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

    fn respond(&self, method: &str, id: &Value, result: Result<Payload, RpcError>) {
        let message = match result {
            Ok(payload) => json!({ "jsonrpc": "2.0", "id": id, "result": payload.into_json() }),
            Err(error) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": error.code, "message": error.message },
            }),
        };
        let body = serde_json::to_vec(&message).expect("JSON values serialize");
        let _ = self.answer_client(method, &body);
    }

    /// Sends a request with an ID of tsover's own and waits for its answer.
    /// `gone` says the other side has gone, after which `pending` is no
    /// longer answered.
    fn request(
        &self,
        pending: &Pending,
        gone: &AtomicBool,
        send: impl FnOnce(&[u8]) -> io::Result<()>,
        method: &str,
        params: &Value,
    ) -> Result<Value, RpcError> {
        let id = format!("tsover:{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        let (sender, receiver) = channel();
        {
            let mut pending = lock(pending);
            if gone.load(Ordering::Acquire) {
                return Err(RpcError::new(format!(
                    "tsover: no answer to {method}: the other side has gone"
                )));
            }
            pending.insert(format!("\"{id}\""), sender);
        }
        let body = serde_json::to_vec(
            &json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
        )
        .expect("JSON values serialize");
        if let Err(error) = send(&body) {
            lock(pending).remove(&format!("\"{id}\""));
            return Err(RpcError::new(format!(
                "tsover: cannot send {method}: {error}"
            )));
        }
        receiver
            .recv()
            .unwrap_or_else(|_| Err(RpcError::new(format!("tsover: no answer to {method}"))))
    }

    /// Counts a client request tsover answers until `finished` runs.
    fn start_request(&self) {
        *lock(&self.active) += 1;
    }

    fn finished(&self) {
        *lock(&self.active) -= 1;
        self.done.notify_all();
    }

    /// Refuses a callback of the server's: nobody will answer it, and the
    /// server must not wait for it.
    fn refuse_callback(&self, id: &str) {
        let id: Value = serde_json::from_str(id).unwrap_or(Value::Null);
        let refusal = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32603, "message": "tsover: the client has gone" },
        });
        let _ = self.to_server(&serde_json::to_vec(&refusal).expect("JSON values serialize"));
    }

    /// The client has gone: wakes every thread waiting for one of its
    /// answers, and refuses the server's callbacks it will never answer.
    fn client_gone(&self) {
        let outstanding: Vec<String> = {
            let mut calls = lock(&self.client_calls);
            let mut callbacks = lock(&self.callbacks);
            self.client_closed.store(true, Ordering::Release);
            calls.clear();
            callbacks.drain().collect()
        };
        for id in outstanding {
            self.refuse_callback(&id);
        }
    }

    /// Waits until tsover has answered every client request it accepted.
    fn drain(&self) {
        let mut active = lock(&self.active);
        while *active > 0 {
            active = self
                .done
                .wait(active)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

impl Upstream for Shared {
    fn call(&self, method: &str, params: &Value) -> Result<Payload, RpcError> {
        let send = |body: &[u8]| self.to_server(body);
        self.request(&self.pending, &self.closed, send, method, params)
            .map(Payload::Json)
    }

    fn call_client(&self, method: &str, params: &Value) -> Result<Value, RpcError> {
        let send = |body: &[u8]| self.to_client(body);
        self.request(
            &self.client_calls,
            &self.client_closed,
            send,
            method,
            params,
        )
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
            Some(id) if !envelope.has_method && in_own_namespace(id) => {
                if let Some(sender) = lock(&shared.pending).remove(id) {
                    let _ = sender.send(outcome(&body));
                    continue;
                }
                let original = lock(&shared.renamed).remove(id);
                let method = lock(&shared.methods).remove(id).unwrap_or_default();
                match original {
                    Some(original) => {
                        let mut message: Value =
                            serde_json::from_slice(&body).unwrap_or(Value::Null);
                        message["id"] = original;
                        shared.answer_client(
                            &method,
                            &serde_json::to_vec(&message).expect("JSON values serialize"),
                        )?;
                    }
                    None => shared.answer_client(&method, &body)?,
                }
            }
            Some(id) if envelope.has_method => {
                let mut callbacks = lock(&shared.callbacks);
                if shared.client_closed.load(Ordering::Acquire) {
                    drop(callbacks);
                    shared.refuse_callback(id);
                    continue;
                }
                // A callback. Remember what a readFile or realpath asks for,
                // to learn the contents the client supplies and to answer the
                // server as it asked.
                let reads = |name: &[u8]| body.windows(name.len()).any(|window| window == name);
                if reads(b"\"readFile\"") || reads(b"\"realpath\"") {
                    if let Ok(message) = serde_json::from_slice::<Value>(&body) {
                        let method = message.get("method").and_then(Value::as_str);
                        if let Some(method @ ("readFile" | "realpath")) = method {
                            let path = message.get("params").cloned().unwrap_or(Value::Null);
                            lock(&shared.reads).insert(id.clone(), (method.to_string(), path));
                        }
                    }
                }
                callbacks.insert(id.clone());
                shared.to_client(&shared.core.callback_frame(&body))?;
            }
            Some(id) => {
                let method = lock(&shared.methods).remove(id).unwrap_or_default();
                shared.answer_client(&method, &body)?
            }
            None => shared.to_client(&body)?,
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

/// A client request: forwarded, or answered by a worker.
fn serve(shared: &Arc<Shared>, workers: &Workers, id: &str, body: Vec<u8>) -> io::Result<()> {
    let Ok(mut message) = serde_json::from_slice::<Value>(&body) else {
        return shared.to_server(&body);
    };
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match shared.core.route(&method, &params) {
        Route::Pass if in_own_namespace(id) => {
            // The answer must not be taken for one of tsover's own.
            let alias = format!(
                "tsover:client:{}",
                shared.next_id.fetch_add(1, Ordering::Relaxed)
            );
            let original = std::mem::replace(&mut message["id"], json!(alias));
            lock(&shared.renamed).insert(format!("\"{alias}\""), original);
            lock(&shared.methods).insert(format!("\"{alias}\""), method);
            shared.to_server(&serde_json::to_vec(&message).expect("JSON values serialize"))
        }
        Route::Pass => {
            lock(&shared.methods).insert(id.to_string(), method);
            shared.to_server(&body)
        }
        Route::Handle => {
            let shared = shared.clone();
            let id = match message.get("id").cloned().unwrap_or(Value::Null) {
                // The stock server answers an empty string ID as 0.
                Value::String(text) if text.is_empty() => json!(0),
                id => id,
            };
            shared.start_request();
            workers.run(Box::new(move || {
                let result = shared.core.handle(&*shared, &method, params);
                shared.respond(&method, &id, result);
                shared.finished();
            }));
            Ok(())
        }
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
            // A request with a null ID is not answered, by the server either.
            (Some(id), true) if id == "null" => {
                shared.to_server(&shared.core.server_frame(&body))?
            }
            (Some(id), true) if !is_valid_id(id) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid request ID {id}: it must be an integer or a string"),
                ))
            }
            (Some(id), true) => {
                let body = shared.core.server_frame(&body).into_owned();
                serve(shared, &workers, id, body)?
            }
            // The client's answer to a callback.
            (Some(id), false) => {
                if let Some(sender) = lock(&shared.client_calls).remove(id) {
                    let _ = sender.send(outcome(&body));
                    continue;
                }
                lock(&shared.callbacks).remove(id);
                let read = lock(&shared.reads).remove(id);
                let Some((method, path)) = read else {
                    shared.to_server(&body)?;
                    continue;
                };
                let Ok(mut message) = serde_json::from_slice::<Value>(&body) else {
                    shared.to_server(&body)?;
                    continue;
                };
                let Some(result) = message.get_mut("result") else {
                    shared.to_server(&body)?;
                    continue;
                };
                let changed = shared.core.callback_answer(&method, &path, result);
                if method == "readFile" {
                    shared.core.observe_read_file(&path, result);
                }
                match changed {
                    true => shared
                        .to_server(&serde_json::to_vec(&message).expect("JSON values serialize"))?,
                    false => shared.to_server(&body)?,
                }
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
        client_calls: Mutex::new(HashMap::new()),
        renamed: Mutex::new(HashMap::new()),
        methods: Mutex::new(HashMap::new()),
        reads: Mutex::new(HashMap::new()),
        callbacks: Mutex::new(HashSet::new()),
        closed: AtomicBool::new(false),
        client_closed: AtomicBool::new(false),
        client_error: Mutex::new(None),
        active: Mutex::new(0),
        done: Condvar::new(),
    });

    // The client is read on its own thread. When it goes away, the requests
    // it made are still answered; then the server's input is closed and the
    // server exits. When the server exits, so does tsover, even if the client
    // is still connected. Input the client could not have meant (a broken
    // frame, an ID the server rejects) ends the session as an error.
    {
        let shared = shared.clone();
        thread::spawn(move || {
            if let Err(error) = pump_client(&shared, client_in) {
                if error.kind() != io::ErrorKind::BrokenPipe {
                    *lock(&shared.client_error) = Some(error);
                }
            }
            shared.client_gone();
            shared.drain();
            lock(&shared.server_in).take();
        });
    }

    let result = pump_server(&shared, server_out);
    {
        // Wake every thread still waiting for the server.
        let mut pending = lock(&shared.pending);
        shared.closed.store(true, Ordering::Release);
        pending.clear();
    }
    let _ = lock(&shared.client_out).flush();
    result?;
    let client_error = lock(&shared.client_error).take();
    client_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_ids_are_integers_or_strings() {
        for valid in ["0", "-1", "7", r#""""#, r#""a""#] {
            assert!(is_valid_id(valid), "{valid}");
        }
        for invalid in ["true", "{}", "[]", "3.5", "1e3", "99999999999999999999"] {
            assert!(!is_valid_id(invalid), "{invalid}");
        }
    }

    #[test]
    fn own_ids_are_told_apart_by_their_value() {
        assert!(in_own_namespace(r#""tsover:3""#));
        assert!(in_own_namespace(r#""tsover:3""#));
        assert!(!in_own_namespace(r#""tsover""#));
        assert!(!in_own_namespace("3"));
        assert!(!in_own_namespace(r#""\"tsover:3""#));
    }
}
