//! Unix-socket control-plane client (spec §1): every read command, `tools`,
//! and `call` become clients of a running `figmog serve` process (the
//! repository's background owner) over its socket, instead of opening the
//! store directly —
//! always-fresh answers, no single-writer lock contention, and (for `call
//! figmog_sync`) a pull that reaches the *owning* process rather than
//! failing against a store `serve` already holds locked. The writers
//! `pull` and `import-variables` run as serve operations through
//! [`write_over`] (NWS-2963): one request, an operation-id notification,
//! then the answer once the write committed and was published.
//!
//! Socket routing only applies when the project is knowable at all: `--db`
//! bypasses it (an arbitrary store path has no owner to speak of), so
//! callers in `super::dispatch` only reach this module when
//! `cli.db.is_none()`. A command looks for the repository's background
//! owner first ([`crate::owner`], NWS-2953: discovery in the mirror root,
//! then the handshake) — the same process from every worktree — and then
//! for an in-process serve's `<local root>/serve.sock`.
//!
//! Every function here returns `None` (not `Some(Err(..))`) for "no serve
//! reachable at this root" — a plain connection failure — so the caller
//! falls back to a direct store open exactly as if the socket didn't
//! exist. Once a connection succeeds, `Some(Ok(_))`/`Some(Err(_))` is
//! authoritative: the call reached serve and the caller must not also
//! attempt a direct open (spec §1: "Socket reachable ⇒ the command becomes
//! a client of serve").

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use crate::deep_json::OwnedValue;
use crate::owner::{self, OwnerPaths, Probe};
use crate::project::Layout;

/// Where a command looks for a running serve: the repository's background
/// owner (NWS-2953), found through its discovery record in the mirror
/// root, and then an in-process serve's `<local root>/serve.sock`
/// (`--figmog-root`, test setups).
#[derive(Clone, Debug)]
pub(super) struct Route {
    mirror_root: PathBuf,
    local_root: PathBuf,
    /// Whether the shared background owner is tried first.
    owner: bool,
}

impl Route {
    pub(super) fn new(layout: &Layout) -> Self {
        Self {
            mirror_root: layout.mirror_root.clone(),
            local_root: layout.local_root.clone(),
            owner: true,
        }
    }

    /// This route without the shared background owner: only an
    /// in-process serve's `<local root>/serve.sock`. For a mirror the owner
    /// never serves (one still in this checkout's old location), and for a
    /// per-file request naming no file this worktree can resolve (the
    /// owner serves every worktree's files, so it has no default to fall
    /// back on) — an in-process serve still answers either.
    pub(super) fn local_only(&self) -> Self {
        Self {
            owner: false,
            ..self.clone()
        }
    }
}

/// An open connection to a serve (handshaken, for the owner).
pub(crate) struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    /// Whether this is the shared background owner (a "not accepted" from
    /// it may be followed by a new owner) rather than an in-process serve's
    /// local socket (whose "not accepted" means that very process is
    /// exiting and will never answer a retry, NWS-2963).
    owner: bool,
}

impl Client {
    /// A connection to an in-process serve's local socket.
    fn new(stream: UnixStream) -> std::io::Result<Self> {
        Ok(Self {
            writer: stream.try_clone()?,
            reader: BufReader::new(stream),
            owner: false,
        })
    }
}

/// Why a call over the socket failed.
enum Failure {
    /// The owner is shutting down and did not accept the request (nothing
    /// was started): reconnect and retry.
    NotAccepted,
    Error(String),
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Failure::Error(message)
    }
}

/// How often a command reconnects after "not accepted" answers before it
/// gives up.
const MAX_RECONNECTS: u32 = 5;

/// `<root>/serve.sock` — must match [`crate::serve::socket_path`] exactly.
fn socket_path(root: &std::path::Path) -> PathBuf {
    root.join("serve.sock")
}

/// Connect to the running serve on `route`, if any. A background owner
/// that is shutting down is waited out (it may be followed by a new one);
/// `None` means none is running. An owner that refuses the handshake (a
/// different figmog build) is an error, never a silent direct open.
pub(super) fn connect(route: &Route) -> Option<Result<Client, String>> {
    if route.owner
        && let Some(paths) = OwnerPaths::existing(&route.mirror_root)
    {
        match owner::probe_after_close(&paths, None, owner::START_TIMEOUT) {
            Ok(Probe::Ready(conn)) => {
                return Some(Ok(Client {
                    reader: conn.reader,
                    writer: conn.writer,
                    owner: true,
                }));
            }
            Ok(Probe::Absent | Probe::Closing) => {}
            Err(error) => return Some(Err(error)),
        }
    }
    let stream = UnixStream::connect(socket_path(&route.local_root)).ok()?;
    Some(Client::new(stream).map_err(|e| e.to_string()))
}

/// Run `call` on a connection, reconnecting for each "not accepted" answer.
/// `None`: no serve is running (any more).
fn with_client<T>(
    route: &Route,
    mut call: impl FnMut(Client) -> Result<T, Failure>,
) -> Option<Result<T, String>> {
    for _ in 0..MAX_RECONNECTS {
        let client = match connect(route)? {
            Ok(client) => client,
            Err(error) => return Some(Err(error)),
        };
        match call(client) {
            Ok(value) => return Some(Ok(value)),
            Err(Failure::NotAccepted) => continue,
            Err(Failure::Error(error)) => return Some(Err(error)),
        }
    }
    Some(Err(
        "the background figmog kept refusing new requests while shutting down; retry".into(),
    ))
}

/// A running serve answers a `tools/call` against its own already-open
/// store near-instantly; anything slower means something's wrong (a
/// wedged process, a huge query) and the CLI should time out rather than
/// hang indefinitely.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(30);

/// Send one `tools/call` for `tool`/`args` to the running serve and
/// translate the response into the same `Result<Value, String>` shape
/// every direct-mode command already returns (spec §1: "same JSON on
/// stdout, same error shapes"). See this module's doc comment for the
/// `None` vs `Some` contract.
pub(super) fn try_call(route: &Route, tool: &str, args: Value) -> Option<Result<Value, String>> {
    let args = OwnedValue(args);
    let serialized = match crate::deep_json::to_string(&args.0) {
        Ok(serialized) => serialized,
        Err(error) => return Some(Err(error.to_string())),
    };
    with_client(route, |client| {
        let args = crate::deep_json::from_str(&serialized).map_err(|e| e.to_string())?;
        call_over(client, tool, args)
    })
}

/// Like [`try_call`], but for `tools/list` — used by `figmog tools`'s own
/// socket routing to report the exact merged registry the running serve
/// would expose (its own upstream connection, not this invocation's
/// `--upstream`/`--no-upstream` flags — see this module's doc comment:
/// once the socket is reachable, the command is answered by serve's own
/// state).
pub(super) fn try_tools_list(route: &Route) -> Option<Result<Vec<Value>, String>> {
    with_client(route, tools_list_over)
}

/// Build the `figmog tools` row shape (`{name, source, cacheable}`) from a
/// raw `tools/list` result — shared by the socket path above and, in
/// principle, any future caller that already has a tool-def array in hand.
pub(super) fn tools_rows(tools: &[Value]) -> Value {
    let rows: Vec<Value> = tools
        .iter()
        .map(|t| {
            let name = t["name"].as_str().unwrap_or_default();
            json!({
                "name": name,
                "source": if crate::proxy::is_local_tool(name) { "local" } else { "upstream" },
                "cacheable": false,
            })
        })
        .collect();
    Value::Array(rows)
}

/// An asset call has one private socket and consumes its chunks as they
/// arrive. The final response confirms the transfer completed.
pub(super) fn try_assets_call(
    route: &Route,
    args: Value,
    mut receive: impl FnMut(&Value) -> Result<(), String>,
) -> Option<Result<(), String>> {
    with_client(route, |client| {
        let tool = crate::serve::ASSET_STREAM;
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": args}});
        // Preparing a batch can require several downloads before the
        // writer gets it, like a routed write that waits for its worker.
        let resp = send_and_recv_with(client, &request, WRITE_TIMEOUT, |notice| {
            if notice["method"] == crate::serve::asset_stream::ASSET_PART {
                receive(&notice["params"])?;
            }
            Ok(())
        })?;
        if interpret_call_response(tool, resp)?["streamed"] != true {
            return Err("serve did not complete the asset stream".to_string().into());
        }
        Ok(())
    })
}

/// How long a routed write may take to report: it may queue behind other
/// writes and pulls of its file, and a pull's fetch alone has a two-minute
/// HTTP budget. Past it, the outcome is unknown.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Run one write operation (`crate::serve::writes`) on the serve at the
/// other end of `client`, waiting on this connection for its answer —
/// `{"operation": id, "result": ...}`, sent once the write committed and
/// was published. A serve-side failure is that failure's error (nothing was
/// applied). If the connection ends first (serve killed or stopped), the
/// write is reported as **outcome unknown**, naming the operation id serve
/// announced when it accepted the write; it is never retried. A write
/// serve explicitly did not accept or start (a serve shutting down or
/// draining with the write still queued, NWS-2953/NWS-2963) is known not
/// applied, and stays reported that way: only the shared background owner's
/// refusal is sent again, on a new connection from `route` (a new owner may
/// have been elected); an in-process serve's refusal is never retried
/// against the same, exiting process, which would leave the retry
/// unanswered. A reconnect that fails after a refusal reports "nothing was
/// applied", never "outcome unknown".
pub(crate) fn write_over(
    route: &Route,
    client: Client,
    tool: &str,
    args: Value,
) -> Result<Value, String> {
    let args = OwnedValue(args);
    let mut params = OwnedValue(json!({"name": tool}));
    params.insert("arguments".into(), args);
    let mut frame = OwnedValue(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call"}));
    frame.insert("params".into(), params);
    let frame = crate::deep_json::to_string(&frame.0).map_err(|e| e.to_string())?;
    if frame.len() >= crate::serve::MAX_WRITE_FRAME_BYTES {
        return Err(format!(
            "this write is too large to send to the running figmog serve ({} bytes; limit {} MiB) — stop it and run the command again to apply it directly",
            frame.len(),
            crate::serve::MAX_WRITE_FRAME_BYTES / (1024 * 1024)
        ));
    }
    const NOT_APPLIED: &str = "figmog serve shut down before accepting this write; nothing was applied — rerun the command";
    let mut client = client;
    for _ in 0..MAX_RECONNECTS {
        let from_owner = client.owner;
        match write_once(client, tool, &frame) {
            Err(Failure::NotAccepted) if from_owner => {}
            Err(Failure::NotAccepted) => return Err(NOT_APPLIED.into()),
            Err(Failure::Error(error)) => return Err(error),
            Ok(value) => return Ok(value),
        }
        client = match connect(route) {
            Some(Ok(client)) => client,
            Some(Err(error)) => return Err(format!("{NOT_APPLIED} ({error})")),
            None => return Err(NOT_APPLIED.into()),
        };
    }
    Err("the background figmog kept refusing new requests while shutting down; nothing was applied — rerun the command".into())
}

/// [`write_over`] on an already-connected stream that is never
/// reconnected (tests drive a serve loop or a fake owner directly).
#[cfg(test)]
pub(crate) fn write_over_stream(
    stream: UnixStream,
    tool: &str,
    args: Value,
) -> Result<Value, String> {
    let route = Route {
        mirror_root: PathBuf::from("/nonexistent/figmog-test-route"),
        local_root: PathBuf::from("/nonexistent/figmog-test-route"),
        owner: true,
    };
    let mut client = Client::new(stream).map_err(|e| e.to_string())?;
    client.owner = true;
    write_over(&route, client, tool, args)
}

/// [`write_over`] exactly as the CLI runs it against an in-process serve:
/// connected through a local-only route at `local_root` (its
/// `serve.sock`), reconnecting through that same route.
#[cfg(test)]
pub(crate) fn write_over_local(
    local_root: &std::path::Path,
    tool: &str,
    args: Value,
) -> Result<Value, String> {
    let route = Route {
        mirror_root: PathBuf::from("/nonexistent/figmog-test-route"),
        local_root: local_root.to_path_buf(),
        owner: false,
    };
    let client = connect(&route).expect("a local serve is listening")?;
    write_over(&route, client, tool, args)
}

fn write_once(client: Client, tool: &str, frame: &str) -> Result<Value, Failure> {
    let Client {
        mut reader,
        mut writer,
        ..
    } = client;
    writer
        .set_write_timeout(Some(SOCKET_TIMEOUT))
        .map_err(|e| e.to_string())?;
    writer
        .set_read_timeout(Some(WRITE_TIMEOUT))
        .map_err(|e| e.to_string())?;
    // A request serve never fully received cannot have been applied.
    if frame.len() > 8 * 1024 * 1024 {
        writeln!(
            writer,
            "{}",
            json!({"jsonrpc":"2.0", "method":crate::serve::WRITE_FRAME_NOTICE})
        )
        .map_err(|e| format!("writing to serve socket: {e}"))?;
    }
    writeln!(writer, "{frame}").map_err(|e| format!("writing to serve socket: {e}"))?;
    writer
        .flush()
        .map_err(|e| format!("writing to serve socket: {e}"))?;

    let id = json!(1);
    let mut operation: Option<String> = None;
    loop {
        let unknown = |cause: String, operation: &Option<String>| match operation {
            Some(op) => format!(
                "outcome unknown: figmog serve did not report operation {op} ({cause}); it may or may not have been applied — inspect the mirror (figmog status) before retrying"
            ),
            None => format!(
                "outcome unknown: figmog serve did not acknowledge or answer this write ({cause}); it may or may not have been applied — inspect the mirror (figmog status) before retrying"
            ),
        };
        let line = match read_frame(&mut reader, WRITE_TIMEOUT) {
            Ok(line) => line,
            Err(e) if e.starts_with("figmog serve did not respond") => {
                return Err(Failure::Error(unknown(
                    format!("no answer within {}s", WRITE_TIMEOUT.as_secs()),
                    &operation,
                )));
            }
            Err(e) => return Err(Failure::Error(unknown(e, &operation))),
        };
        let resp = crate::deep_json::from_str(&line)
            .map_err(|e| unknown(format!("invalid JSON: {e}"), &operation))?;
        if resp.get("method").and_then(Value::as_str)
            == Some(crate::serve::writes::OPERATION_NOTIFICATION)
        {
            operation = resp["params"]["id"].as_str().map(str::to_string);
            continue;
        }
        if is_response_to(&resp, &id) {
            // "Not accepted" means nothing was started, even after an
            // operation id was announced: a serve shutting down answers a
            // write still queued that way (NWS-2963).
            if not_accepted(&resp) {
                return Err(Failure::NotAccepted);
            }
            return Ok(interpret_call_response(tool, resp.into_inner())?);
        }
    }
}

/// Serve answered "not accepted": it started nothing for this request.
fn not_accepted(resp: &Value) -> bool {
    resp["error"]["code"].as_i64() == Some(owner::NOT_ACCEPTED)
}

fn call_over(client: Client, tool: &str, args: OwnedValue) -> Result<Value, Failure> {
    let mut params = OwnedValue(json!({"name": tool}));
    params.insert("arguments".to_string(), args);
    let mut frame = OwnedValue(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call"}));
    frame.insert("params".to_string(), params);
    Ok(interpret_call_response(
        tool,
        send_and_recv(client, &frame)?,
    )?)
}

fn tools_list_over(client: Client) -> Result<Vec<Value>, Failure> {
    let resp = send_and_recv(
        client,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
    )?;
    if let Some(err) = resp.get("error") {
        return Err(Failure::Error(protocol_error_message(err)));
    }
    Ok(resp["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default())
}

/// One newline-delimited JSON-RPC frame out, its response back — the wire
/// mechanics every call in this module shares. `initialize` is
/// deliberately skipped: spec §1 makes it optional for socket clients, and
/// `mcp::dispatch_message` treats every frame independently regardless of
/// handshake state (verified by `serve.rs`'s socket-loop tests), so a bare
/// `tools/call`/`tools/list` is answered exactly as if a handshake had
/// happened first. Skipping it also means serve never sends this client
/// notifications (only connections that sent `initialize` get them), but
/// the reader still tolerates them: frames carrying a `method` (a
/// notification or a server request) and responses for another id are
/// skipped until the response to `frame`'s own id arrives (NWS-2959). A
/// "not accepted" answer from a closing owner is [`Failure::NotAccepted`].
fn send_and_recv(client: Client, frame: &Value) -> Result<Value, Failure> {
    send_and_recv_with(client, frame, SOCKET_TIMEOUT, |_| Ok(()))
}

fn send_and_recv_with(
    client: Client,
    frame: &Value,
    read_timeout: Duration,
    mut receive: impl FnMut(&Value) -> Result<(), String>,
) -> Result<Value, Failure> {
    let Client {
        mut reader,
        mut writer,
        ..
    } = client;
    writer
        .set_read_timeout(Some(read_timeout))
        .map_err(|e| e.to_string())?;
    writer
        .set_write_timeout(Some(SOCKET_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let request = crate::deep_json::to_string(frame).map_err(|e| e.to_string())?;
    writeln!(writer, "{request}").map_err(|e| format!("writing to serve socket: {e}"))?;
    writer
        .flush()
        .map_err(|e| format!("writing to serve socket: {e}"))?;

    let id = frame.get("id").cloned().unwrap_or(Value::Null);
    loop {
        let line = read_frame(&mut reader, read_timeout)?;
        let resp = crate::deep_json::from_str(&line)
            .map_err(|e| format!("serve socket sent invalid JSON: {e}"))?;
        if is_response_to(&resp, &id) {
            if not_accepted(&resp) {
                return Err(Failure::NotAccepted);
            }
            return Ok(resp.into_inner());
        }
        receive(&resp)?;
    }
}

/// Whether `resp` is the response to the request with `id`: a response
/// (no `method`) carrying that id, or an error with a null id (serve could
/// not read the request's id at all, e.g. a parse error).
fn is_response_to(resp: &Value, id: &Value) -> bool {
    if resp.get("method").is_some() {
        return false;
    }
    match resp.get("id") {
        Some(got) if got == id => true,
        Some(Value::Null) | None => resp.get("error").is_some(),
        Some(_) => false,
    }
}

/// One newline-terminated frame from serve, as text.
fn read_frame(reader: &mut BufReader<UnixStream>, timeout: Duration) -> Result<String, String> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).map_err(|e| {
        // Review m2: a timed-out read (the timeout set above) reads as a
        // generic OS error otherwise (`"Resource temporarily unavailable"`
        // or similar, depending on platform) — spell out what actually
        // happened and the escape hatch, rather than leaving the operator
        // to guess.
        if matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) {
            format!(
                "figmog serve did not respond within {}s (is it wedged? try --no-socket)",
                timeout.as_secs()
            )
        } else {
            format!("reading from serve socket: {e}")
        }
    })?;
    if n == 0 {
        return Err("serve socket closed before responding".to_string());
    }
    if !line.ends_with('\n') {
        return Err("serve socket closed during a response".to_string());
    }
    Ok(line)
}

fn protocol_error_message(err: &Value) -> String {
    err.get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error")
        .to_string()
}

/// Pure translation of one `tools/call` JSON-RPC response into the plain
/// `Result<Value, String>` shape every CLI command already produces —
/// split from [`call_over`]'s I/O so it's unit-testable directly against
/// hand-built response `Value`s. Only local single-JSON tools are
/// unwrapped; desktop results and `figmog_images` retain their MCP envelope.
fn interpret_call_response(tool: &str, resp: Value) -> Result<Value, String> {
    let mut resp = crate::deep_json::OwnedValue(resp);
    if let Some(err) = resp.get("error") {
        return Err(protocol_error_message(err));
    }
    let mut result = crate::deep_json::OwnedValue(
        resp.0
            .get_mut("result")
            .map(std::mem::take)
            .unwrap_or(Value::Null),
    );
    if !crate::proxy::is_local_tool(tool) {
        // Socket dispatch reports serve-generated failures as JSON-RPC
        // errors above. Only genuine desktop results reach this branch,
        // including the desktop's own tool-level `isError` responses.
        return Ok(std::mem::take(&mut result.0));
    }
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let text = result["content"][0]["text"].as_str().map(str::to_string);

    if is_error {
        return Err(text.unwrap_or_else(|| "unknown error from serve".to_string()));
    }
    if tool == "figmog_images" {
        return Ok(std::mem::take(&mut result.0));
    }

    match text {
        // Local single-JSON tools answer as `ToolOutput::Json`, i.e. one
        // text block holding figmog's own JSON (see `mcp::ToolOutput`).
        // Parse it back out for the CLI's established local read shape.
        Some(t) => crate::deep_json::from_str(&t)
            .map(crate::deep_json::OwnedValue::into_inner)
            .map_err(|e| format!("serve returned non-JSON tool content: {e}")),
        // Preserve the existing fallback for a local result without text.
        None => Ok(std::mem::take(&mut result.0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpret_call_response_parses_json_tool_content() {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"content": [{"type": "text", "text": "{\"ok\":true}"}], "isError": false},
        });
        assert_eq!(
            interpret_call_response("figmog_status", resp).unwrap(),
            json!({"ok": true})
        );
    }

    #[test]
    fn interpret_call_response_is_error_becomes_err_with_the_message_text() {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"content": [{"type": "text", "text": "no node 99:99 in the mirror"}], "isError": true},
        });
        assert_eq!(
            interpret_call_response("figmog_get", resp).unwrap_err(),
            "no node 99:99 in the mirror"
        );
    }

    #[test]
    fn interpret_call_response_protocol_error_becomes_err() {
        let resp = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {"code": -32601, "message": "method not found"},
        });
        assert_eq!(
            interpret_call_response("get_code", resp).unwrap_err(),
            "method not found"
        );
    }

    #[test]
    fn interpret_call_response_raw_result_with_no_text_content_passes_through() {
        // A proxied (non-figmog_*) tool's result has no single text block
        // (e.g. an image content type) — passed through as-is rather than
        // failed as "non-JSON tool content".
        let raw_result = json!({
            "content": [{"type": "image", "data": "YQ==", "mimeType": "image/png"}],
            "isError": false,
        });
        let resp = json!({"jsonrpc": "2.0", "id": 1, "result": raw_result});
        assert_eq!(
            interpret_call_response("get_screenshot", resp).unwrap(),
            raw_result
        );
    }

    /// A notification (or another id's response) arriving before the reply
    /// is skipped, not printed as the answer (NWS-2959).
    #[test]
    fn send_and_recv_skips_notifications_and_matches_the_reply_by_id() {
        let (client, server) = UnixStream::pair().unwrap();
        let serve = std::thread::spawn(move || {
            let mut reader = BufReader::new(server.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            let mut out = server;
            for frame in [
                json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}),
                json!({"jsonrpc": "2.0", "id": 7, "result": {"other": true}}),
                json!({"jsonrpc": "2.0", "id": request["id"], "result": {"mine": true}}),
            ] {
                writeln!(out, "{frame}").unwrap();
            }
        });
        let resp = send_and_recv(
            Client::new(client).unwrap(),
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .unwrap_or_else(|_| panic!("send_and_recv failed"));
        assert_eq!(resp["result"], json!({"mine": true}));
        serve.join().unwrap();
    }

    /// A write the owner did not accept (it is shutting down) is never
    /// reported as applied or unknown: with no serve left to retry on, the
    /// CLI says nothing was applied (NWS-2953).
    #[test]
    fn a_write_the_owner_did_not_accept_is_retried_or_reported_unapplied() {
        let (client, server) = UnixStream::pair().unwrap();
        let owner = std::thread::spawn(move || {
            let mut reader = BufReader::new(server.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            let mut out = server;
            writeln!(
                out,
                "{}",
                json!({"jsonrpc": "2.0", "id": request["id"],
                       "error": {"code": owner::NOT_ACCEPTED, "message": "not accepted"}})
            )
            .unwrap();
        });
        let error =
            write_over_stream(client, "figmog_internal_pull", json!({"file": "k"})).unwrap_err();
        assert!(
            error.contains("before accepting this write; nothing was applied"),
            "{error}"
        );
        owner.join().unwrap();
    }

    /// After the background owner refused a write, a reconnect that fails
    /// (here: the next owner refuses the handshake) still reports the
    /// write not applied — the refusal proved it — never "outcome unknown"
    /// or a bare connection error (NWS-2953).
    #[test]
    fn a_failed_reconnect_after_an_owner_refusal_reports_not_applied() {
        let dir = tempfile::Builder::new()
            .prefix("fr-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths = OwnerPaths::ensure(dir.path()).unwrap();
        let socket = paths.socket();
        let listener = owner::bind_socket(&socket).unwrap();
        owner::write_discovery(
            &paths,
            &owner::Discovery {
                socket,
                pid: std::process::id(),
                generation: "g".into(),
                version: owner::version().to_string(),
                protocol: owner::PROTOCOL,
            },
        )
        .unwrap();
        let next_owner = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut hello = String::new();
            reader.read_line(&mut hello).unwrap();
            let mut out = stream;
            writeln!(
                out,
                "{}",
                json!({"jsonrpc": "2.0", "id": owner::HELLO_ID,
                       "error": {"code": owner::HANDSHAKE_REFUSED, "message": "refused"}})
            )
            .unwrap();
        });
        let (client, server) = UnixStream::pair().unwrap();
        let first_owner = std::thread::spawn(move || {
            let mut reader = BufReader::new(server.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            let mut out = server;
            writeln!(
                out,
                "{}",
                json!({"jsonrpc": "2.0", "id": request["id"],
                       "error": {"code": owner::NOT_ACCEPTED, "message": "not accepted"}})
            )
            .unwrap();
        });
        let route = Route {
            mirror_root: dir.path().to_path_buf(),
            local_root: PathBuf::from("/nonexistent/figmog-test-route"),
            owner: true,
        };
        let mut client = Client::new(client).unwrap();
        client.owner = true;
        let error =
            write_over(&route, client, "figmog_internal_pull", json!({"file": "k"})).unwrap_err();
        assert!(
            error.contains("nothing was applied")
                && error.contains("refused")
                && !error.contains("outcome unknown"),
            "{error}"
        );
        first_owner.join().unwrap();
        next_owner.join().unwrap();
    }

    #[test]
    fn a_null_id_error_still_answers_the_request() {
        let error = json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}});
        assert!(is_response_to(&error, &json!(1)));
        assert!(!is_response_to(
            &json!({"jsonrpc": "2.0", "id": null, "result": {}}),
            &json!(1)
        ));
        assert!(!is_response_to(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}),
            &json!(1)
        ));
    }

    #[test]
    fn tools_rows_classifies_local_vs_upstream_and_cacheable() {
        let tools = vec![
            json!({"name": "figmog_status"}),
            json!({"name": "get_code"}),
            json!({"name": "set_selection"}),
        ];
        let rows = tools_rows(&tools);
        let rows = rows.as_array().unwrap();
        assert_eq!(
            rows[0],
            json!({"name": "figmog_status", "source": "local", "cacheable": false})
        );
        assert_eq!(
            rows[1],
            json!({"name": "get_code", "source": "upstream", "cacheable": false})
        );
        assert_eq!(
            rows[2],
            json!({"name": "set_selection", "source": "upstream", "cacheable": false})
        );
    }
}
