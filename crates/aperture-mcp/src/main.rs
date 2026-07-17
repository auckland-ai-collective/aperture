//! `aperture-mcp` — a Model Context Protocol server over stdio.
//!
//! Exposes Aperture's record/edit/export operations as MCP tools so an agent
//! can produce polished screen recordings end-to-end. Transport is
//! newline-delimited JSON-RPC 2.0 on stdin/stdout (the MCP stdio transport).

mod tools;

use std::io::{BufRead, Write};

use serde_json::{json, Value};

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "aperture";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_message(&mut out, &error_response(Value::Null, -32700, &format!("parse error: {e}")));
                continue;
            }
        };

        if let Some(response) = handle(&req) {
            write_message(&mut out, &response);
        }
    }
}

/// Handle one JSON-RPC message. Returns `None` for notifications (no id).
fn handle(req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    // Notifications carry no id and get no response.
    let is_notification = id.is_none();

    let result: Result<Value, (i64, String)> = match method {
        "initialize" => Ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION }
        })),
        "notifications/initialized" | "initialized" => return None,
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools::list()),
        "tools/call" => Ok(handle_tool_call(&params)),
        other => Err((-32601, format!("method not found: {other}"))),
    };

    if is_notification {
        return None;
    }
    let id = id.unwrap_or(Value::Null);
    Some(match result {
        Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
        Err((code, msg)) => error_response(id, code, &msg),
    })
}

/// Run a tool and wrap its result in MCP `content` form. Tool errors are
/// reported as `isError` results (not protocol errors) per MCP convention.
fn handle_tool_call(params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(json!({}));

    match tools::call(name, &args) {
        Ok(text) => json!({
            "content": [ { "type": "text", "text": text } ],
            "isError": false
        }),
        Err(e) => json!({
            "content": [ { "type": "text", "text": format!("error: {e:#}") } ],
            "isError": true
        }),
    }
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn write_message(out: &mut impl Write, msg: &Value) {
    let _ = writeln!(out, "{msg}");
    let _ = out.flush();
}
