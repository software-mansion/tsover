use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

mod transform;

fn handle(request: &Value) -> Result<Value, (i32, &'static str)> {
    let params = &request["params"];
    match request["method"].as_str() {
        Some("initialize") => {
            if params["positionEncodings"]
                .as_array()
                .is_some_and(|encodings| !encodings.iter().any(|e| e == "utf-8"))
            {
                return Err((-32602, "tsover requires UTF-8 positions"));
            }
            Ok(json!({
                "protocolVersion": 1,
                "positionEncoding": "utf-8",
                "diagnosticSource": "tsover"
            }))
        }
        // No per-project state. The host selects files from contentMappers.extensions.
        Some("openProject") => Ok(json!({})),
        Some("closeProject") => Ok(Value::Null),
        Some("transform") => {
            let source = params["content"]
                .as_str()
                .ok_or((-32602, "Expected content"))?;
            let file = params["fileName"]
                .as_str()
                .ok_or((-32602, "Expected fileName"))?;
            Ok(transform::map(file, source))
        }
        _ => Err((-32601, "Method not found")),
    }
}

// TypeScript uses JSON-RPC with LSP framing. Content-Length counts bytes.
fn serve(mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
    let mut line = String::new();
    let mut body = Vec::new();
    loop {
        let mut length = None;
        loop {
            line.clear();
            if input.read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line.trim().is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("Content-Length")
            {
                length = value.trim().parse().ok();
            }
        }
        let length = length
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Missing Content-Length"))?;
        body.resize(length, 0);
        input.read_exact(&mut body)?;
        let request: Value = serde_json::from_slice(&body)?;
        let Some(id) = request.get("id") else {
            continue;
        };
        let response = match handle(&request) {
            Ok(result) => json!({"jsonrpc":"2.0", "id":id, "result":result}),
            Err((code, message)) => {
                json!({"jsonrpc":"2.0", "id":id, "error":{"code":code,"message":message}})
            }
        };
        let bytes = serde_json::to_vec(&response)?;
        write!(output, "Content-Length: {}\r\n\r\n", bytes.len())?;
        output.write_all(&bytes)?;
        output.flush()?;
    }
}

fn main() -> io::Result<()> {
    serve(io::stdin().lock(), io::stdout().lock())
}
