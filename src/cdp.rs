//! A small Chrome `DevTools` Protocol client over one WebSocket.
//!
//! flowtap needs a handful of domains (Target, Page, Runtime, Network, Storage, Fetch, DOM),
//! so it speaks the JSON protocol directly instead of pulling a generated binding. Sessions
//! use flat mode (`Target.attachToTarget {flatten: true}`): one socket, `sessionId` per page.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use crate::error::{Error, Result};

/// A CDP event.
#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

type Pending = Mutex<HashMap<u64, oneshot::Sender<std::result::Result<Value, String>>>>;

struct Inner {
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    events: broadcast::Sender<Event>,
    next: AtomicU64,
    closed: AtomicBool,
}

/// A connection to the browser endpoint.
#[derive(Clone)]
pub struct Cdp {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Cdp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cdp")
            .field("closed", &self.inner.closed.load(Ordering::Relaxed))
            .finish()
    }
}

/// Default time a command may take.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

impl Cdp {
    /// Connect to `ws_url` (the browser's `webSocketDebuggerUrl`).
    pub async fn connect(ws_url: &str) -> Result<Self> {
        let config = WebSocketConfig::default()
            .max_message_size(None)
            .max_frame_size(None);
        let (ws, _) = tokio_tungstenite::connect_async_with_config(ws_url, Some(config), true)
            .await
            .map_err(|e| Error::Browser(format!("DevTools connect failed: {e}")))?;
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let (events, _) = broadcast::channel(4096);
        let inner = Arc::new(Inner {
            out: tx,
            pending: Mutex::new(HashMap::new()),
            events,
            next: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        });
        tokio::spawn(async move {
            while let Some(text) = rx.recv().await {
                if sink.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        let reader = Arc::clone(&inner);
        tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                let text = match msg {
                    Ok(Message::Text(t)) => t.to_string(),
                    Ok(Message::Binary(b)) => String::from_utf8_lossy(&b).into_owned(),
                    Ok(Message::Close(_)) | Err(_) => break,
                    Ok(_) => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = v.get("id").and_then(Value::as_u64) {
                    let tx = reader.pending.lock().await.remove(&id);
                    if let Some(tx) = tx {
                        let res = match v.get("error") {
                            Some(err) => Err(err
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("CDP error")
                                .to_string()),
                            None => Ok(v.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = tx.send(res);
                    }
                } else if let Some(method) = v.get("method").and_then(Value::as_str) {
                    let _ = reader.events.send(Event {
                        method: method.to_string(),
                        params: v.get("params").cloned().unwrap_or(Value::Null),
                        session_id: v
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
            }
            reader.closed.store(true, Ordering::SeqCst);
            let mut pending = reader.pending.lock().await;
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err("DevTools connection closed".into()));
            }
        });
        Ok(Cdp { inner })
    }

    /// Whether the socket closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Subscribe to events (subscribe before issuing the command that causes them).
    #[must_use]
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    /// Send one command and wait for its result.
    pub async fn call(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value> {
        self.call_timeout(method, params, session, DEFAULT_TIMEOUT)
            .await
    }

    /// Send one command with an explicit timeout.
    pub async fn call_timeout(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        if self.is_closed() {
            return Err(Error::Browser("DevTools connection closed".into()));
        }
        let id = self.inner.next.fetch_add(1, Ordering::SeqCst);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = Value::String(s.to_string());
        }
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, tx);
        self.inner
            .out
            .send(msg.to_string())
            .map_err(|_| Error::Browser("DevTools writer stopped".into()))?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => Err(Error::Browser(format!(
                "{method}: {}",
                crate::redact::redact(&e)
            ))),
            Ok(Err(_)) => Err(Error::Browser(format!("{method}: connection dropped"))),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                Err(Error::Browser(format!(
                    "{method}: no answer within {}s",
                    timeout.as_secs()
                )))
            }
        }
    }

    /// Wait for the first event named `method` (on `session`, if given) that passes `pred`.
    pub async fn wait_event(
        rx: &mut broadcast::Receiver<Event>,
        method: &str,
        session: Option<&str>,
        timeout: Duration,
        pred: impl Fn(&Value) -> bool,
    ) -> Result<Value> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(Error::Browser(format!(
                    "no {method} event within {}s",
                    timeout.as_secs()
                )));
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(ev)) => {
                    if ev.method == method
                        && (session.is_none() || ev.session_id.as_deref() == session)
                        && pred(&ev.params)
                    {
                        return Ok(ev.params);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    return Err(Error::Browser("DevTools connection closed".into()));
                }
                Err(_) => {
                    return Err(Error::Browser(format!(
                        "no {method} event within {}s",
                        timeout.as_secs()
                    )));
                }
            }
        }
    }
}

/// The result of `Runtime.evaluate` as a plain value, or the page's exception text.
pub fn evaluate_result(result: &Value) -> Result<Value> {
    if let Some(ex) = result.get("exceptionDetails") {
        let text = ex
            .pointer("/exception/description")
            .or_else(|| ex.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("exception");
        return Err(Error::Browser(format!(
            "page script failed: {}",
            crate::redact::redact(text)
        )));
    }
    Ok(result
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_result_reads_value_and_exception() {
        let ok = json!({"result": {"type": "string", "value": "x"}});
        assert_eq!(evaluate_result(&ok).unwrap(), json!("x"));
        let bad = json!({"result": {}, "exceptionDetails": {"text": "Uncaught", "exception": {"description": "Error: boom"}}});
        assert!(
            evaluate_result(&bad)
                .unwrap_err()
                .to_string()
                .contains("boom")
        );
    }
}
