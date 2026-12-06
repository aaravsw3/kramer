//! A minimal, synchronous Chrome DevTools Protocol client.
//!
//! One websocket to the browser endpoint, one flattened session for the page.
//! kramer reads page state through `Runtime.evaluate` (and deliberately never
//! calls `Runtime.enable`, which pages can detect). The only events it uses
//! are the Network domain's, for TikTok's repost requests (`watch`): their
//! reply bodies say whether TikTok really did it. Everything else that is
//! not the reply being waited for is discarded, so the client stays a strict
//! request/response loop with no threads.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, ErrorKind};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

/// Upper bound for ordinary commands; evaluations add their own budget.
const CALL_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub enum Error {
    /// The browser closed the connection (window closed, browser quit).
    Closed,
    /// The attached tab is gone (closed by the user) while the browser runs.
    TabClosed,
    Io(io::Error),
    /// No reply in time for the named method.
    Timeout(String),
    /// Chrome rejected a command (`{"error": ...}` reply) or replied oddly.
    Protocol(String),
    /// Evaluated JavaScript threw.
    Js(String),
}

impl Error {
    /// The page navigated or reloaded underneath us; the isolated world must
    /// be recreated and the call retried.
    pub fn is_context_loss(&self) -> bool {
        match self {
            Error::Protocol(m) => m.contains("context"),
            Error::Js(m) => m.contains("__kramer"),
            _ => false,
        }
    }

    /// Worth retrying on the next poll (mid-navigation hiccups); `Closed`
    /// and socket errors are not.
    pub fn is_transient(&self) -> bool {
        matches!(self, Error::Protocol(_) | Error::Js(_) | Error::Timeout(_))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Closed => f.write_str("browser closed"),
            Error::TabClosed => f.write_str("TikTok tab closed"),
            Error::Io(e) => write!(f, "devtools socket: {e}"),
            Error::Timeout(m) => write!(f, "no reply to {m} in time"),
            Error::Protocol(m) => write!(f, "devtools: {m}"),
            Error::Js(m) => write!(f, "page script: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    /// A browser that quits drops the socket without a close frame; on
    /// Windows that surfaces as "aborted"/"reset" rather than EOF.
    fn from(e: io::Error) -> Self {
        match e.kind() {
            ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionReset
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof => Error::Closed,
            _ => Error::Io(e),
        }
    }
}

impl From<tungstenite::Error> for Error {
    fn from(e: tungstenite::Error) -> Self {
        match e {
            tungstenite::Error::ConnectionClosed
            | tungstenite::Error::AlreadyClosed
            | tungstenite::Error::Protocol(
                tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
            ) => Error::Closed,
            tungstenite::Error::Io(e) => e.into(),
            other => Error::Protocol(other.to_string()),
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

pub struct Cdp {
    ws: WebSocket<TcpStream>,
    next_id: u64,
    session: Option<String>,
    /// Read timeout currently set on the socket, to skip redundant syscalls.
    read_timeout: Option<Duration>,
    /// URL substring of the requests to track (`watch`).
    watch: Option<String>,
    /// Tracked requests in flight: request id -> URL.
    in_flight: HashMap<String, String>,
    /// Tracked requests that completed or failed, oldest first.
    done: Vec<Request>,
}

/// A tracked network request that finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub id: String,
    pub url: String,
    /// The response arrived in full (else the request failed outright).
    pub ok: bool,
}

impl Cdp {
    /// Connects to the browser-level endpoint (`/devtools/browser/<id>`).
    pub fn connect(port: u16, ws_path: &str) -> Result<Self> {
        let stream = TcpStream::connect(("127.0.0.1", port))?;
        // Every command is a tiny frame we wait on; Nagle would only add latency.
        stream.set_nodelay(true)?;
        let url = format!("ws://127.0.0.1:{port}{ws_path}");
        let (ws, _) = tungstenite::client(url.as_str(), stream)
            .map_err(|e| Error::Protocol(format!("handshake: {e}")))?;
        Ok(Self {
            ws,
            next_id: 1,
            session: None,
            read_timeout: None,
            watch: None,
            in_flight: HashMap::new(),
            done: Vec::new(),
        })
    }

    /// Tracks the page's requests whose URL contains `url_part`; needs
    /// `Network.enable` on the session. Collect them with `take_requests`.
    pub fn watch(&mut self, url_part: &str) {
        self.watch = Some(url_part.to_owned());
    }

    /// Tracked requests finished since the last call, after reading every
    /// event already waiting on the socket.
    pub fn take_requests(&mut self) -> Result<Vec<Request>> {
        while let Some(msg) = self.read(Instant::now() + Duration::from_millis(1))? {
            self.on_event(&msg);
        }
        Ok(std::mem::take(&mut self.done))
    }

    /// Body of a finished tracked request.
    pub fn response_body(&mut self, request_id: &str) -> Result<String> {
        let reply = self.call(
            "Network.getResponseBody",
            json!({ "requestId": request_id }),
        )?;
        Ok(reply["body"].as_str().unwrap_or_default().to_owned())
    }

    fn on_event(&mut self, msg: &Value) {
        let Some(watch) = &self.watch else { return };
        let params = &msg["params"];
        let request_id = params["requestId"].as_str().unwrap_or_default();
        match msg["method"].as_str() {
            Some("Network.requestWillBeSent") => {
                let url = params["request"]["url"].as_str().unwrap_or_default();
                if url.contains(watch.as_str()) {
                    self.in_flight.insert(request_id.to_owned(), url.to_owned());
                }
            }
            Some(m @ ("Network.loadingFinished" | "Network.loadingFailed")) => {
                if let Some(url) = self.in_flight.remove(request_id) {
                    self.done.push(Request {
                        id: request_id.to_owned(),
                        url,
                        ok: m == "Network.loadingFinished",
                    });
                }
            }
            _ => {}
        }
    }

    /// Routes subsequent page-level commands to this flattened target session.
    pub fn set_session(&mut self, session: String) {
        self.session = Some(session);
    }

    /// Page-level command (sent on the attached session).
    pub fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send(method, params, true)?;
        self.ws.flush()?;
        self.reply(id, method, Instant::now() + CALL_TIMEOUT)
    }

    /// Browser-level command (no session).
    pub fn browser_call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send(method, params, false)?;
        self.ws.flush()?;
        self.reply(id, method, Instant::now() + CALL_TIMEOUT)
    }

    /// Pipelines page-level commands in one flush, then collects every reply.
    /// Used for input sequences (move, press, release) that must not
    /// interleave with anything else.
    pub fn call_batch(&mut self, calls: &[(&str, Value)]) -> Result<()> {
        let mut ids = Vec::with_capacity(calls.len());
        for (method, params) in calls {
            ids.push((self.send(method, params.clone(), true)?, *method));
        }
        self.ws.flush()?;
        let deadline = Instant::now() + CALL_TIMEOUT;
        for (id, method) in ids {
            self.reply(id, method, deadline)?;
        }
        Ok(())
    }

    /// Evaluates `expression` in execution context `ctx`, awaiting a returned
    /// promise for up to `budget`, and returns the JSON value it resolves to.
    pub fn evaluate(&mut self, ctx: i64, expression: &str, budget: Duration) -> Result<Value> {
        let params = json!({
            "expression": expression,
            "contextId": ctx,
            "returnByValue": true,
            "awaitPromise": true,
        });
        let id = self.send("Runtime.evaluate", params, true)?;
        self.ws.flush()?;
        let mut reply = self.reply(
            id,
            "Runtime.evaluate",
            Instant::now() + budget + CALL_TIMEOUT,
        )?;
        if let Some(ex) = reply.get("exceptionDetails") {
            return Err(Error::Js(js_error_text(ex)));
        }
        Ok(reply
            .get_mut("result")
            .and_then(|r| r.get_mut("value"))
            .map(Value::take)
            .unwrap_or(Value::Null))
    }

    fn send(&mut self, method: &str, params: Value, on_session: bool) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if on_session && let Some(session) = &self.session {
            msg["sessionId"] = Value::String(session.clone());
        }
        self.ws.write(Message::text(msg.to_string()))?;
        Ok(id)
    }

    fn reply(&mut self, id: u64, method: &str, deadline: Instant) -> Result<Value> {
        loop {
            let Some(mut msg) = self.read(deadline)? else {
                return Err(Error::Timeout(method.to_owned()));
            };
            if msg.get("id").and_then(Value::as_u64) != Some(id) {
                self.on_event(&msg); // an event (a stale reply is ignored there)
                continue;
            }
            if let Some(err) = msg.get("error") {
                let text = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                // Chrome's reply once the attached target is gone; retrying
                // can never succeed.
                if text.contains("Session with given id not found")
                    || text.contains("No target with given id")
                {
                    return Err(Error::TabClosed);
                }
                return Err(Error::Protocol(format!("{method}: {text}")));
            }
            return Ok(msg
                .get_mut("result")
                .map(Value::take)
                .unwrap_or(Value::Null));
        }
    }

    /// Next text frame as JSON, or `None` once `deadline` passes.
    fn read(&mut self, deadline: Instant) -> Result<Option<Value>> {
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            // Rounded up to whole milliseconds so the syscall is skipped for
            // back-to-back reads with the same budget.
            let timeout = Some(Duration::from_millis(left.as_millis().max(1) as u64));
            if timeout != self.read_timeout {
                self.ws.get_ref().set_read_timeout(timeout)?;
                self.read_timeout = timeout;
            }
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    return serde_json::from_str(text.as_str())
                        .map(Some)
                        .map_err(|e| Error::Protocol(format!("bad JSON from browser: {e}")));
                }
                Ok(Message::Close(_)) => return Err(Error::Closed),
                Ok(_) => {} // ping/pong/binary: tungstenite answers pings itself
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn js_error_text(ex: &Value) -> String {
    ex.get("exception")
        .and_then(|e| e.get("description"))
        .and_then(Value::as_str)
        .or_else(|| ex.get("text").and_then(Value::as_str))
        .unwrap_or("unknown exception")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_error_prefers_exception_description() {
        let ex = json!({"text": "Uncaught", "exception": {"description": "ReferenceError: __kramer is not defined"}});
        assert_eq!(
            js_error_text(&ex),
            "ReferenceError: __kramer is not defined"
        );
        assert_eq!(js_error_text(&json!({"text": "Uncaught"})), "Uncaught");
        assert_eq!(js_error_text(&json!({})), "unknown exception");
    }

    #[test]
    fn error_classification() {
        assert!(
            Error::Protocol("Runtime.evaluate: Cannot find context with specified id".into())
                .is_context_loss()
        );
        assert!(
            Error::Protocol("Runtime.evaluate: Execution context was destroyed.".into())
                .is_context_loss()
        );
        assert!(Error::Js("ReferenceError: __kramer is not defined".into()).is_context_loss());
        assert!(!Error::Js("TypeError: x is null".into()).is_context_loss());
        assert!(!Error::Closed.is_transient());
        assert!(!Error::Io(io::Error::other("reset")).is_transient());
        for kind in [
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::UnexpectedEof,
        ] {
            assert!(
                matches!(Error::from(io::Error::from(kind)), Error::Closed),
                "{kind:?}"
            );
            let ws = tungstenite::Error::Io(io::Error::from(kind));
            assert!(
                matches!(Error::from(ws), Error::Closed),
                "{kind:?} via websocket"
            );
        }
        assert!(matches!(Error::from(io::Error::other("x")), Error::Io(_)));
        assert!(Error::Timeout("Runtime.evaluate".into()).is_transient());
        assert!(matches!(
            Error::from(tungstenite::Error::ConnectionClosed),
            Error::Closed
        ));
    }
}
