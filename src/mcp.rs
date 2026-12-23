//! Stdio [MCP](https://modelcontextprotocol.io) server for the existing CLI.
//!
//! One JSON object per line. `Content-Length` framing is also accepted.
//! stdout is protocol only; logs stay off this channel.

use std::io::{BufRead, Write};
use std::process::{Command, Stdio};

use anyhow::Result;
use serde_json::{json, Value};

const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const TABS: &[&str] = &[
    "controls",
    "clean",
    "system-cleanup",
    "project-purge",
    "apps",
    "startup",
    "optimize",
    "analyze",
    "status",
    "charging",
    "network",
    "network:applications",
    "storage",
];

pub fn serve(mut run: impl FnMut(&[String]) -> Result<String, String>) -> Result<()> {
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut output = std::io::stdout().lock();
    while let Some(message) = next_message(&mut input)? {
        if let Some(response) = respond(&message, &mut run) {
            writeln!(output, "{response}")?;
            output.flush()?;
        }
    }
    Ok(())
}

fn next_message(reader: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if line.trim().is_empty() {
            continue;
        }
        if !line.to_ascii_lowercase().starts_with("content-length:") {
            return Ok(Some(line.trim().to_owned()));
        }
        let len: usize = line
            .split_once(':')
            .and_then(|(_, n)| n.trim().parse().ok())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "bad length"))?;
        if len > MAX_MESSAGE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "message exceeds maximum length",
            ));
        }
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated Content-Length headers",
                ));
            }
            if line.trim().is_empty() {
                break;
            }
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
    }
}

fn respond(message: &str, run: &mut impl FnMut(&[String]) -> Result<String, String>) -> Option<String> {
    let msg: Value = match serde_json::from_str(message) {
        Ok(v) => v,
        Err(_) => {
            return Some(rpc_error(Value::Null, -32700, "Parse error"));
        }
    };
    if !msg.is_object() {
        return Some(rpc_error(Value::Null, -32600, "Invalid Request"));
    }
    let id = msg.get("id").cloned()?;
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return Some(rpc_error(id, -32600, "Invalid Request"));
    };
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    Some(match method {
        "initialize" => rpc_ok(
            id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "lumina-pro", "version": env!("CARGO_PKG_VERSION") }
            }),
        ),
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": tools() })),
        "tools/call" => match call_tool(&params, run) {
            Ok(text) => rpc_ok(id, tool_result(&text, false)),
            Err(err) => rpc_ok(id, tool_result(&err, true)),
        },
        _ => rpc_error(id, -32601, "Method not found"),
    })
}

fn tools() -> Value {
    json!([
        tool("status", "List monitors and the active audio output.", json!({})),
        tool("get_brightness", "Read brightness. Optional monitor id or index.", json!({
            "monitor": { "type": "string" }
        })),
        tool("set_brightness", "Set brightness to 0..=100. Optional monitor id or index.", json!({
            "percent": { "type": "integer", "minimum": 0, "maximum": 100 },
            "monitor": { "type": "string" }
        })),
        tool("get_volume", "Read master volume, mute state, and the active device.", json!({})),
        tool("set_volume", "Set master volume to 0..=100.", json!({
            "percent": { "type": "integer", "minimum": 0, "maximum": 100 }
        })),
        tool("set_mute", "Mute, unmute, or toggle the active output.", json!({
            "action": { "type": "string", "enum": ["mute", "unmute", "toggle"] }
        })),
        tool("list_drives", "List fixed drives and free space.", json!({})),
        tool("scan_cleanup", "Scan cleanup categories. Does not delete anything.", json!({})),
        tool("open_tab", "Focus Lumina Pro on a GUI tab.", json!({
            "tab": { "type": "string", "enum": TABS }
        }))
    ])
}

fn tool(name: &str, description: &str, properties: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties }
    })
}

fn call_tool(params: &Value, run: &mut impl FnMut(&[String]) -> Result<String, String>) -> Result<String, String> {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = match params.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(obj @ Value::Object(_)) => obj.clone(),
        Some(_) => return Err("arguments must be an object".into()),
    };
    if name == "open_tab" {
        return open_tab(required_str(&args, "tab")?.as_str());
    }
    let flags = tool_flags(name, &args)?;
    run(&flags)
}

fn tool_flags(name: &str, args: &Value) -> Result<Vec<String>, String> {
    let mut flags = Vec::new();
    match name {
        "status" => flags.push("--status".into()),
        "get_brightness" => {
            flags.push("--get".into());
            push_monitor(&mut flags, args)?;
        }
        "set_brightness" => {
            flags.push("--set".into());
            flags.push(percent(args)?.to_string());
            push_monitor(&mut flags, args)?;
        }
        "get_volume" => flags.push("--volume-get".into()),
        "set_volume" => {
            flags.push("--volume-set".into());
            flags.push(percent(args)?.to_string());
        }
        "set_mute" => match required_str(args, "action")?.as_str() {
            "mute" => flags.push("--mute".into()),
            "unmute" => flags.push("--unmute".into()),
            "toggle" => flags.push("--toggle-mute".into()),
            other => return Err(format!("action must be mute, unmute, or toggle, not {other}")),
        },
        "list_drives" => flags.push("--drives".into()),
        "scan_cleanup" => flags.push("--clean-scan".into()),
        other => return Err(format!("Unknown tool: {other}")),
    }
    Ok(flags)
}

fn push_monitor(flags: &mut Vec<String>, args: &Value) -> Result<(), String> {
    if let Some(monitor) = optional_str(args, "monitor")? {
        if monitor.starts_with('-') || monitor.chars().any(char::is_control) {
            return Err("monitor must be a monitor ID or index, not a flag".into());
        }
        flags.push("--monitor".into());
        flags.push(monitor);
    }
    Ok(())
}

fn open_tab(tab: &str) -> Result<String, String> {
    if !TABS.contains(&tab) {
        return Err(format!("Unknown tab '{tab}'. Use one of: {}", TABS.join(", ")));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("--tab")
        .arg(tab)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().map_err(|e| e.to_string())?;
    Ok(format!("Opened the {tab} tab."))
}

fn percent(args: &Value) -> Result<u8, String> {
    let value = args.get("percent").ok_or("percent is required")?;
    let n = if let Some(u) = value.as_u64() {
        u
    } else if let Some(f) = value.as_f64() {
        if !f.is_finite() || !(0.0..=100.0).contains(&f) || f.fract() != 0.0 {
            return Err("percent must be an integer 0..=100".into());
        }
        f as u64
    } else {
        return Err("percent must be an integer 0..=100".into());
    };
    u8::try_from(n)
        .ok()
        .filter(|n| *n <= 100)
        .ok_or_else(|| "percent must be 0..=100".into())
}

fn required_str(args: &Value, key: &str) -> Result<String, String> {
    optional_str(args, key)?.ok_or_else(|| format!("{key} is required"))
}

fn optional_str(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(format!("{key} cannot be empty"))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        _ => Err(format!("{key} must be a string")),
    }
}

fn tool_result(text: &str, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error
    })
}

fn rpc_ok(id: Value, result: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string()
}

fn rpc_error(id: Value, code: i32, message: &str) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, arguments: Value) -> String {
        let mut seen = Vec::new();
        let response = respond(
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            })
            .to_string(),
            &mut |flags: &[String]| {
                seen = flags.to_vec();
                Ok("ran".into())
            },
        )
        .unwrap();
        assert!(
            response.contains(&format!("\"{}\"", seen.join(" "))) || response.contains("ran") || response.contains("isError"),
            "{response} flags={seen:?}"
        );
        format!("{response}\n{}", seen.join(" "))
    }

    #[test]
    fn initialize_lists_tools_and_calls_the_cli() {
        let init = respond(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
            &mut |_| unreachable!(),
        )
        .unwrap();
        assert!(init.contains("lumina-pro"));
        assert!(init.contains("2024-11-05"));

        assert!(respond(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, &mut |_| unreachable!()).is_none());

        let list = respond(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#, &mut |_| unreachable!()).unwrap();
        assert!(list.contains("set_brightness"));
        assert!(list.contains("open_tab"));

        let ran = call("set_brightness", json!({"percent": 40, "monitor": "0"}));
        assert!(ran.contains("--set 40 --monitor 0"), "{ran}");

        let bad = call("set_mute", json!({"action": "loud"}));
        assert!(bad.contains("\"isError\":true"), "{bad}");
    }

    #[test]
    fn content_length_frame_and_unknown_tab() {
        let framed = "Content-Length: 8\r\n\r\n{\"id\":1}\n";
        let message = next_message(&mut framed.as_bytes()).unwrap().unwrap();
        assert_eq!(message, "{\"id\":1}");
        let err = open_tab("nope").unwrap_err();
        assert!(err.contains("Unknown tab"));
    }

    #[test]
    fn rejects_negative_fractional_percent_and_flag_injection_and_bad_frames() {
        // Negative or fractional percent must NEVER silently clamp to 0 or truncate.
        for bad_pct in [json!(-5), json!(-0.5), json!(40.5), json!(101), json!("40")] {
            let res = call("set_brightness", json!({"percent": bad_pct}));
            assert!(res.contains("\"isError\":true"), "expected error for {bad_pct}: {res}");
        }

        // Exact integer float 40.0 is accepted cleanly.
        let ok_float = call("set_brightness", json!({"percent": 40.0}));
        assert!(ok_float.contains("--set 40"), "{ok_float}");

        // Monitor cannot smuggle CLI flags or control chars.
        for bad_mon in ["--clean-all", "-h", "0\n--clean-all"] {
            let res = call("get_brightness", json!({"monitor": bad_mon}));
            assert!(
                res.contains("\"isError\":true"),
                "expected flag rejection for {bad_mon}: {res}"
            );
        }

        // Empty string reports accurate error instead of "must be a string".
        let empty = call("set_mute", json!({"action": "   "}));
        assert!(empty.contains("cannot be empty"), "{empty}");

        // Non-object arguments are rejected.
        let bad_args = respond(
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": { "name": "status", "arguments": ["bad"] }
            })
            .to_string(),
            &mut |_| unreachable!(),
        )
        .unwrap();
        assert!(bad_args.contains("\"isError\":true"), "{bad_args}");

        // Non-object JSON and missing method return JSON-RPC -32600 Invalid Request.
        let non_obj = respond("[1,2]", &mut |_| unreachable!()).unwrap();
        assert!(non_obj.contains("-32600"), "{non_obj}");
        let no_method = respond(r#"{"jsonrpc":"2.0","id":3}"#, &mut |_| unreachable!()).unwrap();
        assert!(no_method.contains("-32600"), "{no_method}");

        // Oversized and truncated Content-Length frames fail cleanly without OOM or silent empty message.
        let huge = "Content-Length: 999999999\r\n\r\n";
        assert!(next_message(&mut huge.as_bytes()).is_err());
        let truncated = "Content-Length: 5\r\n";
        assert!(next_message(&mut truncated.as_bytes()).is_err());
    }
}
