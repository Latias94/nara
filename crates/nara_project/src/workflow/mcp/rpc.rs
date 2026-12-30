use std::io::{self, BufRead, Write};

use serde::Serialize;
use serde_json::{Value, json};

use super::{
    BackgroundOpManager,
    tools::{Tool, ToolOutput},
};

const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_ID_BYTES: usize = 256;
const MAX_RESPONSE_BYTES: usize = 262_144;

/// Reads one message while retaining at most one bounded request and recovering at the next LF.
pub(super) fn read_line(input: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<Option<bool>> {
    line.clear();
    let mut fits = true;
    loop {
        let buffer = input.fill_buf()?;
        if buffer.is_empty() {
            return Ok((!line.is_empty() || !fits).then_some(fits));
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let end = newline.unwrap_or(buffer.len());
        fits &= line.len() + end <= MAX_REQUEST_BYTES;
        if fits {
            line.extend_from_slice(&buffer[..end]);
        }
        input.consume(end + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(fits));
        }
    }
}

pub(super) struct Call {
    pub(super) id: Option<Value>,
    pub(super) method: String,
    pub(super) params: Option<Value>,
}

impl Call {
    // Charge allocation capacity, including the backing array and a conservative
    // per-entry tree node allowance for sparsely populated JSON objects.
    pub(super) fn retained_bytes(&self) -> usize {
        fn heap(value: &Value) -> usize {
            match value {
                Value::String(s) => s.capacity(),
                Value::Array(a) => {
                    a.capacity() * size_of::<Value>() + a.iter().map(heap).sum::<usize>()
                }
                Value::Object(o) => o
                    .iter()
                    .map(|(key, value)| 1024 + key.capacity() + heap(value))
                    .sum(),
                _ => 0,
            }
        }
        size_of::<Self>()
            + self.method.capacity()
            + self.id.iter().chain(&self.params).map(heap).sum::<usize>()
    }

    pub(super) fn parse(message: Value) -> Result<Self, RpcError> {
        let invalid = || RpcError::new(-32600, "Invalid request");
        let Value::Object(mut message) = message else {
            return Err(invalid());
        };
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(invalid());
        }
        let Some(Value::String(method)) = message.remove("method") else {
            return Err(invalid());
        };
        let id = message.remove("id");
        if id.as_ref().is_some_and(|id| match id {
            Value::String(text) => text.len() > MAX_ID_BYTES,
            Value::Number(_) => false,
            _ => true,
        }) {
            return Err(invalid());
        }
        Ok(Self {
            id,
            method,
            params: message.remove("params"),
        })
    }
}

pub(super) struct RpcError {
    code: i32,
    message: &'static str,
}

impl RpcError {
    pub(super) const fn new(code: i32, message: &'static str) -> Self {
        Self { code, message }
    }
}

#[derive(Serialize)]
struct Reply<'a, T> {
    jsonrpc: &'static str,
    id: &'a Value,
    result: T,
}

pub(super) fn send_result(output: &mut impl Write, id: &Value, result: &Value) -> io::Result<()> {
    let encoded = Encoded::json(&Reply {
        jsonrpc: "2.0",
        id,
        result,
    })?;
    // A 256-byte ID can occupy 1538 JSON bytes after escaping. Preserve the
    // full schema and annotations by trimming optional prose only when needed.
    const TOOL_LIST_WIRE_LIMIT: usize = 16 * 1024;
    if encoded.total_bytes + 1 >= TOOL_LIST_WIRE_LIMIT
        && let Some(tools) = result["tools"].as_array()
    {
        let mut tools = tools.clone();
        for tool in &mut tools {
            if let Some(fields) = tool.as_object_mut() {
                fields.remove("description");
            }
        }
        let compact = Encoded::json(&Reply {
            jsonrpc: "2.0",
            id,
            result: json!({"tools":tools}),
        })?;
        if compact.total_bytes + 1 < TOOL_LIST_WIRE_LIMIT {
            return compact.send(output);
        }
        return send_error(
            output,
            id,
            RpcError::new(-32000, "Tool list exceeds the wire limit"),
        );
    }
    if encoded.fits() {
        encoded.send(output)
    } else {
        let error = json!({
            "jsonrpc": "2.0", "id": id,
            "error": {
                "code": -32000, "message": "Response exceeds the MCP size limit",
                "data": {
                    "truncated": true, "total_bytes": encoded.total_bytes,
                    "hint": "Use the corresponding nara CLI command to read the full result."
                },
            },
        });
        Encoded::json(&error)?.send(output)
    }
}

pub(super) fn send_error(output: &mut impl Write, id: &Value, error: RpcError) -> io::Result<()> {
    Encoded::json(&json!({
        "jsonrpc": "2.0", "id": id, "error": { "code": error.code, "message": error.message },
    }))?
    .send(output)
}

pub(super) const fn response_cap(focused: bool) -> usize {
    if focused { 16 * 1024 } else { 4 * 1024 }
}

pub(super) fn causal_call(tool: Tool, args: &Value) -> bool {
    tool == Tool::Observe && !args["filter"]["causal"].is_null()
}
pub(super) fn call_cap(focused: bool, causal: bool) -> usize {
    if focused && causal {
        8191
    } else {
        response_cap(focused)
    }
}
/// Measure the escaped text with the actual request ID and LF. Only retain a report
/// after projection. A generic pagination summary would erase the requested decision.
pub(super) fn fit_causal(
    id: &Value,
    result: &mut ToolOutput,
    ops: &BackgroundOpManager,
    cap: usize,
) {
    use nara_dev_protocol::session_rpc::{project_causal, shrink_causal};
    if !result.ok {
        return;
    }
    project_causal(&mut result.value["data"]);
    if fits_tool(id, result, cap) {
        return;
    }
    let revision = ops.next_revision();
    if let Some(report) = ops.store_report(&result.value, &revision) {
        result.value["report_id"] = json!(report);
        result.value["revision"] = json!(revision);
        result.value["next_cursor"] = json!(0);
    }
    result.value["truncated"] = json!(true);
    while !fits_tool(id, result, cap) {
        if !shrink_causal(&mut result.value["data"]) {
            let fields = result.value.as_object_mut().unwrap();
            if fields.remove("report_id").is_some() {
                fields.remove("revision");
                fields.remove("next_cursor");
                continue;
            }
            *result = ToolOutput::error(
                "budget_too_small",
                "Causal decision exceeds response budget",
            );
            break;
        }
    }
}

pub(super) fn send_tool(
    output: &mut impl Write,
    id: &Value,
    tool: Tool,
    result: &ToolOutput,
    ops: &BackgroundOpManager,
    cap: usize,
) -> io::Result<()> {
    let payload = serde_json::to_string(&result.value)?;
    let reply = encode_tool(id, result.ok, &payload)?;
    if reply.total_bytes < cap {
        return reply.send(output);
    }
    let revision = ops.next_revision();
    let report_id = ops.store_report(&result.value, &revision);
    let mut summary = json!({
        "ok": result.ok, "truncated": true, "total_bytes": payload.len(),
        "report_id": report_id, "revision": revision, "next_cursor": 0,
        "summary": result.summary(tool), "diagnostics": result.preview(),
        "hint": "Use nara_read with report_id and cursor to paginate.",
    });
    if report_id.is_none() {
        summary["hint"] = json!("Report exceeds the session report storage limit.");
    }
    let reduced = encode_tool(id, result.ok, &serde_json::to_string(&summary)?)?;
    if reduced.total_bytes < cap {
        return reduced.send(output);
    }
    summary["diagnostics"] = json!([]);
    summary["summary"] = json!(tool.name());
    encode_tool(id, result.ok, &serde_json::to_string(&summary)?)?.send(output)
}

pub(super) fn fits_tool(id: &Value, result: &ToolOutput, cap: usize) -> bool {
    serde_json::to_string(&result.value)
        .and_then(|text| serde_json::to_vec(&tool_reply(id, result.ok, &text)))
        .is_ok_and(|wire| wire.len() < cap)
}

pub(super) fn fit_report_page(id: &Value, result: &mut ToolOutput, cap: usize) {
    while !fits_tool(id, result, cap) {
        let Some(chunk) = result.value["chunk"]
            .as_str()
            .filter(|chunk| !chunk.is_empty())
        else {
            break;
        };
        let prefix = &chunk[..chunk.floor_char_boundary(chunk.len() / 2)];
        let next_cursor = result.value["cursor"].as_u64().unwrap_or(0) + prefix.len() as u64;
        result.value["chunk"] = json!(prefix);
        result.value["next_cursor"] = json!(next_cursor);
        result.value["has_more"] = json!(true);
    }
}

fn encode_tool(id: &Value, ok: bool, text: &str) -> io::Result<Encoded> {
    Encoded::json(&tool_reply(id, ok, text))
}

fn tool_reply<'a>(id: &'a Value, ok: bool, text: &'a str) -> Reply<'a, impl Serialize + 'a> {
    #[derive(Serialize)]
    struct Content<'a> {
        r#type: &'static str,
        text: &'a str,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct ResultBody<'a> {
        content: [Content<'a>; 1],
        is_error: bool,
    }

    Reply {
        jsonrpc: "2.0",
        id,
        result: ResultBody {
            content: [Content {
                r#type: "text",
                text,
            }],
            is_error: !ok,
        },
    }
}

#[derive(Default)]
struct Encoded {
    bytes: Vec<u8>,
    total_bytes: usize,
}

impl Encoded {
    fn json(value: &impl Serialize) -> io::Result<Self> {
        let mut encoded = Self::default();
        serde_json::to_writer(&mut encoded, value)?;
        Ok(encoded)
    }

    fn fits(&self) -> bool {
        self.total_bytes < MAX_RESPONSE_BYTES
    }

    fn send(self, output: &mut impl Write) -> io::Result<()> {
        if !self.fits() {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "MCP response exceeds the byte limit",
            ));
        }
        output.write_all(&self.bytes)?;
        output.write_all(b"\n")?;
        output.flush()
    }
}

impl Write for Encoded {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.total_bytes = self.total_bytes.saturating_add(buffer.len());
        let remaining = (MAX_RESPONSE_BYTES - 1).saturating_sub(self.bytes.len());
        self.bytes
            .extend_from_slice(&buffer[..remaining.min(buffer.len())]);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn fit_perf(id: &Value, result: &mut ToolOutput, cap: usize) {
    use nara_dev_protocol::session_rpc::{project_perf, shrink_perf};
    if result.ok {
        project_perf(&mut result.value["data"]);
    }
    while !fits_tool(id, result, cap) {
        if !result.ok {
            break;
        }
        result.value["truncated"] = json!(true);
        let data = &mut result.value["data"];
        // Match NetObserveSnapshot::compact_summary without a networking dependency.
        if let Some(network) = data.get_mut("network").and_then(Value::as_object_mut)
            && (network.contains_key("peers")
                || network.contains_key("components")
                || network.contains_key("total_replay_steps"))
        {
            network.retain(|k, _| {
                matches!(
                    k.as_str(),
                    "mode"
                        | "health"
                        | "local_tick"
                        | "settled_tick"
                        | "rollback_count"
                        | "max_rollback_depth"
                        | "desync_count"
                        | "rtt_ms"
                        | "packet_loss_pct"
                        | "peer_count"
                )
            });
            continue;
        }
        if shrink_perf(data) {
            continue;
        }
        if let Some(o) = data.as_object_mut()
            && let Some(key) = o
                .keys()
                .filter(|k| k.as_str() != "profiler")
                .min_by_key(|k| k.as_str() == "network")
                .cloned()
        {
            o.remove(&key);
            continue;
        }
        if let Some(o) = data.get_mut("profiler").and_then(Value::as_object_mut)
            && o.remove("sample").is_some()
        {
            continue;
        }
        *result = ToolOutput::error(
            "budget_too_small",
            "Profiler summary exceeds response budget",
        );
        break;
    }
}

#[cfg(test)]
#[test]
fn mcp_perf_default_and_focused_wire() {
    use nara_dev_protocol::session_rpc::{PerfObservation, PerfQuery, project_perf};
    use nara_telemetry::*;
    let capture = PerfCapture {
        frames: vec![
            FrameSample {
                cpu_work_ns: Measurement::Measured(18_000_000),
                ..Default::default()
            };
            240
        ],
        ..Default::default()
    };
    for cap in [4096, 16384] {
        let mut p = PerfObservation::from_capture(&capture, &PerfQuery::default()).unwrap();
        p.spans = vec![SpanRecord::default(); 128];
        let mut result = ToolOutput {
            execution: None,
            ok: true,
            value: json!({"data":{"profiler":p,"secret":"untrusted"},"stamp":{"session_epoch":88}}),
        };
        project_perf(&mut result.value["data"]);
        let id = json!("\\\"雪".repeat(50));
        fit_perf(&id, &mut result, cap);
        assert_eq!(
            result.value["data"]["profiler"]["report"]["verdict"],
            "exceeded"
        );
        assert!(result.value["data"]["secret"].is_null());
        let mut wire = Vec::new();
        encode_tool(&id, result.ok, &result.value.to_string())
            .unwrap()
            .send(&mut wire)
            .unwrap();
        assert_eq!(wire.last(), Some(&10));
        assert!(wire.len() <= cap);
    }
}

#[test]
fn tools_list_wire_budget_with_escaped_id() {
    use super::{McpOptions, tools::Tool};
    let tools = Tool::ALL.map(|tool| tool.definition(&McpOptions::default()));
    let mut wire = Vec::new();
    send_result(
        &mut wire,
        &json!("\u{1}".repeat(256)),
        &json!({"tools":tools}),
    )
    .unwrap();
    let response: Value = serde_json::from_slice(&wire).unwrap();
    assert_eq!(response["result"]["tools"], json!(tools));
    assert!(wire.len() <= 16 * 1024 - 4096, "{} bytes", wire.len());
}
