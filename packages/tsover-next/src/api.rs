//! The stock compiler's API (`tsc --api --async`), as a child process.
//!
//! `tsc --api` is new in TypeScript 7 and is not a stable protocol, so the
//! compiler's version is checked before the first request. The server can call
//! back into this process for file system operations (`--callbacks`), which is
//! how build mode hands the compiler rewritten text it reads from "disk".

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::rpc;
use crate::upstream::Upstream;

/// The compiler versions this code was written against: `major.minor`.
const SUPPORTED: (u32, u32) = (7, 1);

/// Set to anything but `0` to use an unsupported compiler anyway.
pub const SKIP_VERSION_CHECK: &str = "TSOVER_SKIP_VERSION_CHECK";

const VERSION_CACHE: &str = ".tsover-compiler-version";

/// Answers the server's file system callbacks.
pub trait Callbacks {
    /// Returns the callback's result, e.g. `{"kind": "useOS"}`.
    fn call(&mut self, method: &str, params: &Value) -> Value;
}

/// Lets every operation fall through to the server's own file system.
pub struct UseOs;

impl Callbacks for UseOs {
    fn call(&mut self, _method: &str, _params: &Value) -> Value {
        json!({ "kind": "useOS" })
    }
}

/// The file system callbacks through which the compiler looks at the disk
/// to make a program: everything a program's files rest on.
pub const LOOKUPS: &[&str] = &[
    "readFile",
    "fileExists",
    "directoryExists",
    "getAccessibleEntries",
    "realpath",
    "stat",
];

/// One look the compiler took at the disk: the callback and its path.
pub type Lookup = (String, String);

/// What a look at the disk sees, as text.
pub type Observe = fn(&str, &Path) -> String;

pub struct Api {
    child: Arc<Mutex<Child>>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    /// The compiler's [`LOOKUPS`] so far, with what each saw first, while
    /// they are recorded.
    lookups: Option<(Observe, BTreeMap<Lookup, String>)>,
    /// Requests sent ahead ([`Api::send`]) and not yet received, by id,
    /// with their method and their answers once they came while another
    /// was awaited.
    ahead: HashMap<u64, (String, Option<Result<Value, String>>)>,
}

/// A request sent ahead of its answer ([`Api::send`]).
#[must_use = "a request sent ahead is received"]
pub struct Pending {
    id: u64,
    method: String,
}

/// Parses `Version 7.1.2` (the output of `tsc --version`).
fn parse_version(text: &str) -> Option<(u32, u32, String)> {
    let version = text
        .split_whitespace()
        .find(|word| word.chars().next().is_some_and(|ch| ch.is_ascii_digit()))?;
    let mut parts = version.split(['.', '-']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor, version.to_string()))
}

/// Says whether the caller has been asked to stop, e.g. a watcher that got
/// SIGTERM. Checked while waiting for the compiler.
pub type Cancelled = fn() -> bool;

/// For callers that are never asked to stop while starting.
pub fn never() -> bool {
    false
}

/// The error for work given up because the caller was asked to stop.
const STOPPED: &str = "stopped before the compiler answered";

/// The compiler's version, cached in the lib overlay (which is keyed by the
/// compiler's identity, so a different compiler gets a different cache).
/// Asking a compiler that is slow to start gives up once `cancelled` says so.
pub fn compiler_version(upstream: &Upstream, cancelled: Cancelled) -> Result<String, String> {
    let cache = upstream.lib_dir.join(VERSION_CACHE);
    if let Ok(text) = fs::read_to_string(&cache) {
        if parse_version(&text).is_some() {
            return Ok(text.trim().to_string());
        }
    }
    let text = version_output(upstream, cancelled)?;
    let (_, _, version) = parse_version(&text).ok_or_else(|| {
        format!(
            "cannot tell the version of {} (it printed {:?})",
            upstream.exe.display(),
            text.trim()
        )
    })?;
    let _ = fs::write(&cache, &version);
    Ok(version)
}

/// What `tsc --version` prints, waiting for it in small steps so that being
/// asked to stop ends the wait (and the process) at once.
fn version_output(upstream: &Upstream, cancelled: Cancelled) -> Result<String, String> {
    let cannot_run = |error: io::Error| format!("cannot run {}: {error}", upstream.exe.display());
    let mut child = Command::new(&upstream.exe)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(cannot_run)?;
    loop {
        if child.try_wait().map_err(cannot_run)?.is_some() {
            break;
        }
        if cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(STOPPED.to_string());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut text = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        let _ = stdout.read_to_string(&mut text);
    }
    Ok(text)
}

/// Fails unless the compiler speaks the API version this code was written for.
pub fn check_version(upstream: &Upstream, cancelled: Cancelled) -> Result<(), String> {
    if std::env::var_os(SKIP_VERSION_CHECK).is_some_and(|value| value != "0") {
        return Ok(());
    }
    let version = compiler_version(upstream, cancelled)?;
    match parse_version(&version) {
        Some((major, minor, _)) if (major, minor) == SUPPORTED => Ok(()),
        _ => Err(format!(
            "this version of tsover supports TypeScript {}.{}.x, but found TypeScript {version} ({}). \
             Its compiler API may have changed. Set {SKIP_VERSION_CHECK}=1 to try anyway.",
            SUPPORTED.0,
            SUPPORTED.1,
            upstream.exe.display(),
        )),
    }
}

impl Api {
    /// Starts the API server. `callbacks` names the file system operations
    /// the server should delegate to this process.
    pub fn spawn(
        upstream: &Upstream,
        cwd: &Path,
        callbacks: &[&str],
        cancelled: Cancelled,
    ) -> Result<Self, String> {
        check_version(upstream, cancelled)?;
        let mut command = Command::new(&upstream.exe);
        command.arg("--api").arg("--async").arg("--cwd").arg(cwd);
        if !callbacks.is_empty() {
            command.arg(format!("--callbacks={}", callbacks.join(",")));
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| format!("cannot start {}: {error}", upstream.exe.display()))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            return Err("cannot talk to the compiler: no pipes".to_string());
        };
        Ok(Self {
            child: Arc::new(Mutex::new(child)),
            stdin,
            stdout: BufReader::new(stdout),
            next_id: 0,
            lookups: None,
            ahead: HashMap::new(),
        })
    }

    /// Records the compiler's [`LOOKUPS`] from now on, for a server started
    /// with those callbacks, with what `observe` sees of each as the
    /// compiler asks.
    pub fn record_lookups(&mut self, observe: Observe) {
        self.lookups = Some((observe, BTreeMap::new()));
    }

    /// Records a look at the disk that tsover takes itself on the program's
    /// behalf, such as looking for a config that is not there, as one of the
    /// compiler's [`LOOKUPS`], while they are recorded.
    pub fn note_lookup(&mut self, method: &str, path: &Path) {
        if let Some((observe, lookups)) = &mut self.lookups {
            let text = path.to_string_lossy().replace('\\', "/");
            lookups
                .entry((method.to_string(), text))
                .or_insert_with(|| observe(method, path));
        }
    }

    /// Every lookup recorded since [`Api::record_lookups`], with what it
    /// saw, and no more recording. `None` when nothing was recorded, or was
    /// taken before: what the server knows already, it does not look up
    /// again.
    pub fn take_lookups(&mut self) -> Option<BTreeMap<Lookup, String>> {
        self.lookups.take().map(|(_, lookups)| lookups)
    }

    fn child(&self) -> MutexGuard<'_, Child> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A handle that ends the compiler process from another thread, which
    /// makes a request that is waiting for it fail at once.
    pub fn stopper(&self) -> Stopper {
        Stopper(Arc::clone(&self.child))
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.request_with(method, params, &mut UseOs)
    }

    /// Sends a request and waits for its answer, serving the server's
    /// callbacks in the meantime.
    pub fn request_with(
        &mut self,
        method: &str,
        params: Value,
        callbacks: &mut dyn Callbacks,
    ) -> Result<Value, String> {
        let id = self.write_request(method, params)?;
        self.answer(id, method, callbacks)
    }

    /// Sends a request without waiting for its answer, so that the server
    /// works on it while it works on the requests that follow, until it
    /// is received ([`Api::receive`]). The server's callbacks meanwhile
    /// are answered as [`Api::request`]'s are.
    pub fn send(&mut self, method: &str, params: Value) -> Result<Pending, String> {
        let id = self.write_request(method, params)?;
        self.ahead.insert(id, (method.to_string(), None));
        Ok(Pending {
            id,
            method: method.to_string(),
        })
    }

    /// The answer to a request sent ahead.
    pub fn receive(&mut self, pending: Pending) -> Result<Value, String> {
        match self.ahead.remove(&pending.id) {
            Some((_, Some(answer))) => answer,
            _ => self.answer(pending.id, &pending.method, &mut UseOs),
        }
    }

    fn write_request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        rpc::write_message(&mut self.stdin, &message).map_err(|error| self.died(method, error))?;
        Ok(id)
    }

    /// Waits for the answer to request `id`, serving the server's callbacks
    /// and keeping the answers to requests sent ahead that come first.
    fn answer(
        &mut self,
        id: u64,
        method: &str,
        callbacks: &mut dyn Callbacks,
    ) -> Result<Value, String> {
        loop {
            let reply = match rpc::read_message(&mut self.stdout) {
                Ok(Some(reply)) => reply,
                Ok(None) => return Err(self.died(method, io::ErrorKind::UnexpectedEof.into())),
                Err(error) => return Err(self.died(method, error)),
            };
            if let Some(callback) = reply.get("method").and_then(Value::as_str) {
                if let Some(callback_id) = reply.get("id") {
                    let params = reply.get("params").cloned().unwrap_or(Value::Null);
                    if let (Some((observe, lookups)), Some(path)) =
                        (&mut self.lookups, params.as_str())
                    {
                        if LOOKUPS.contains(&callback) {
                            lookups
                                .entry((callback.to_string(), path.to_string()))
                                .or_insert_with(|| observe(callback, Path::new(path)));
                        }
                    }
                    let result = callbacks.call(callback, &params);
                    let answer = json!({ "jsonrpc": "2.0", "id": callback_id, "result": result });
                    rpc::write_message(&mut self.stdin, &answer)
                        .map_err(|error| self.died(method, error))?;
                }
                continue;
            }
            let Some(answered) = reply.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if answered == id {
                return Self::result(method, reply);
            }
            if let Some((method, slot)) = self.ahead.get_mut(&answered) {
                *slot = Some(Self::result(method, reply));
            }
        }
    }

    /// The result of `reply`, the answer to `method`.
    fn result(method: &str, mut reply: Value) -> Result<Value, String> {
        if let Some(error) = reply.get("error") {
            let text = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(format!(
                "the compiler API failed to answer {method}: {text}"
            ));
        }
        Ok(reply
            .get_mut("result")
            .map(Value::take)
            .unwrap_or(Value::Null))
    }

    /// Describes a lost connection, including how the server exited if it did.
    fn died(&mut self, method: &str, error: io::Error) -> String {
        // The lock is let go before waiting, which locks again.
        let exited = self.child().try_wait();
        let status = match exited {
            Ok(Some(status)) => Some(status),
            Ok(None) => {
                // Give an exiting process a moment to be reaped.
                std::thread::sleep(std::time::Duration::from_millis(50));
                self.child().try_wait().ok().flatten()
            }
            Err(_) => None,
        };
        match status {
            Some(status) => {
                format!("the compiler process exited ({status}) while answering {method}")
            }
            None => {
                format!("lost the connection to the compiler while answering {method}: {error}")
            }
        }
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let mut child = self.child();
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Ends the compiler process of an [`Api`]; see [`Api::stopper`].
#[derive(Clone)]
pub struct Stopper(Arc<Mutex<Child>>);

impl Stopper {
    pub fn stop(&self) {
        let mut child = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = child.kill();
    }
}

/// The error for an answer that does not have the shape the protocol
/// promises. Taking it for an empty result would report success for work
/// that was never done.
pub fn malformed(method: &str) -> String {
    format!("the compiler API gave a malformed answer to {method}")
}

/// The answer to `method` as an object.
pub fn object<'a>(method: &str, value: &'a Value) -> Result<&'a Map<String, Value>, String> {
    value.as_object().ok_or_else(|| malformed(method))
}

/// A required array field of the answer to `method`.
pub fn array_field<'a>(
    method: &str,
    value: &'a Value,
    key: &str,
) -> Result<&'a Vec<Value>, String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| malformed(method))
}

/// An answer to `method` that is a list, where `null` means an empty one.
pub fn list(method: &str, value: Value) -> Result<Vec<Value>, String> {
    match value {
        Value::Array(items) => Ok(items),
        Value::Null => Ok(Vec::new()),
        _ => Err(malformed(method)),
    }
}

/// A list of diagnostics in the answer to `method`, where `null` or nothing
/// means none. Every entry needs a code, a category and a message: one
/// without them would print as a nameless warning and hide a failure.
pub fn diagnostics(method: &str, value: Option<&Value>) -> Result<Vec<Value>, String> {
    let items = list(method, value.cloned().unwrap_or(Value::Null))?;
    if items.iter().all(is_diagnostic) {
        Ok(items)
    } else {
        Err(malformed(method))
    }
}

fn is_diagnostic(item: &Value) -> bool {
    item.get("code").is_some_and(Value::is_i64)
        && item.get("category").is_some_and(Value::is_i64)
        && item.get("text").is_some_and(Value::is_string)
}

#[cfg(test)]
mod tests {
    use super::{diagnostics, parse_version};
    use serde_json::json;

    #[test]
    fn diagnostics_need_a_code_a_category_and_a_message() {
        let good = json!([{ "code": 2322, "category": 1, "text": "x" }]);
        assert_eq!(diagnostics("build", Some(&good)).unwrap().len(), 1);
        assert!(diagnostics("build", None).unwrap().is_empty());
        assert!(diagnostics("build", Some(&json!(null))).unwrap().is_empty());
        assert!(diagnostics("build", Some(&json!([{}]))).is_err());
        assert!(diagnostics("build", Some(&json!([{ "code": 1, "text": "x" }]))).is_err());
        assert!(diagnostics("build", Some(&json!({}))).is_err());
    }

    #[test]
    fn reads_compiler_versions() {
        assert_eq!(
            parse_version("Version 7.1.2\n"),
            Some((7, 1, "7.1.2".to_string()))
        );
        assert_eq!(
            parse_version("Version 7.2.0-dev.20261201"),
            Some((7, 2, "7.2.0-dev.20261201".to_string()))
        );
        assert_eq!(parse_version("nothing here"), None);
    }
}
