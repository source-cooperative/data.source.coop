//! Sends access log records (ADR-024) to the `product_requests` Pipelines
//! stream, inside `wait_until` so a response never waits for them.
//!
//! Capture is on only where the Worker has a [`BINDING`] binding.

use std::cell::Cell;
use std::future::Future;
use std::rc::Rc;

use js_sys::{Promise, Reflect};
use multistore::error::ProxyError;
use multistore::middleware::{CompletedRequest, DispatchContext, Middleware, Next};
use multistore::route_handler::HandlerAction;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use worker::{Context, Env};

use crate::access_log::{Network, Record, Request};

const BINDING: &str = "PRODUCT_REQUESTS";

/// Records in one `send`. A batch delete makes up to 1,000, and Pipelines
/// refuses a request over 5 MB; 500 stay under it even when every text column
/// is full and escaped.
const MAX_BATCH: usize = 500;

/// Least time between two warnings about failed sends, per isolate. A stream
/// that is down fails every request, over a thousand a second.
const WARN_EVERY_MS: f64 = 60_000.0;

// Declared as a method so that it compiles to `stream.send(records)`. Fetching
// `send` and calling it through `Function.call` fails on a binding that is an
// RPC stub, which takes `send.call` for the name of a remote method.
#[wasm_bindgen]
extern "C" {
    #[derive(Clone)]
    type Stream;

    #[wasm_bindgen(method, catch)]
    fn send(this: &Stream, records: &JsValue) -> Result<JsValue, JsValue>;
}

/// The multistore middleware that logs its request once a backend answered it.
pub struct AccessLog {
    stream: Stream,
    ctx: Rc<Context>,
    request: Request,
    start_ms: f64,
}

impl AccessLog {
    /// `None` when the Worker has no stream binding, so a deployment without
    /// one does none of this work.
    pub fn new(env: &Env, ctx: Rc<Context>, request: impl FnOnce(f64) -> Request) -> Option<Self> {
        let stream = Reflect::get(env, &BINDING.into()).ok()?;
        if stream.is_undefined() || stream.is_null() {
            return None;
        }
        let start_ms = js_sys::Date::now();
        Some(Self {
            stream: stream.unchecked_into(),
            ctx,
            request: request(start_ms),
            start_ms,
        })
    }
}

impl Middleware for AccessLog {
    async fn handle<'a>(
        &'a self,
        ctx: DispatchContext<'a>,
        next: Next<'a>,
    ) -> Result<HandlerAction, ProxyError> {
        next.run(ctx).await
    }

    fn after_dispatch(&self, completed: &CompletedRequest<'_>) -> impl Future<Output = ()> + '_ {
        let total_time = (js_sys::Date::now() - self.start_ms).max(0.0) as u64;
        let records = self.request.records(completed, total_time);
        if !records.is_empty() {
            let stream = self.stream.clone();
            self.ctx.wait_until(async move {
                for batch in records.chunks(MAX_BATCH) {
                    if let Err(e) = send(&stream, batch).await {
                        warn(&e);
                    }
                }
            });
        }
        async {}
    }
}

async fn send(stream: &Stream, records: &[Record]) -> Result<(), JsValue> {
    let json = serde_json::to_string(records).map_err(|e| JsValue::from(e.to_string()))?;
    let records = js_sys::JSON::parse(&json)?;
    // `resolve` rather than a cast: a binding may return its own thenable.
    let sent = Promise::resolve(&stream.send(&records)?);
    JsFuture::from(sent).await.map(|_| ())
}

fn warn(error: &JsValue) {
    thread_local! {
        static LAST: Cell<f64> = const { Cell::new(f64::NEG_INFINITY) };
    }
    let now = js_sys::Date::now();
    if LAST.with(|last| {
        now - last.get() >= WARN_EVERY_MS && {
            last.set(now);
            true
        }
    }) {
        tracing::warn!("failed to send access log records: {error:?}");
    }
}

/// Read `request.cf`. Every field is optional: `wrangler dev` and some clients
/// lack them.
pub fn network(req: &web_sys::Request) -> Network {
    let cf = Reflect::get(req, &"cf".into()).unwrap_or_default();
    let get = |name: &str| Reflect::get(&cf, &name.into()).unwrap_or_default();
    let string = |name: &str| get(name).as_string().unwrap_or_default();
    let number = |name: &str| get(name).as_f64();
    Network {
        asn: number("asn").map(|n| n as u32),
        as_organization: string("asOrganization"),
        region: string("region"),
        city: string("city"),
        postal_code: string("postalCode"),
        // Cloudflare sends these two as strings.
        latitude: string("latitude").parse().ok(),
        longitude: string("longitude").parse().ok(),
        timezone: string("timezone"),
        colo: string("colo"),
        http_protocol: string("httpProtocol"),
        tls_version: string("tlsVersion"),
        // HTTP/3 connections have only the QUIC figure.
        client_rtt_ms: number("clientTcpRtt")
            .or_else(|| number("clientQuicRtt"))
            .map(|n| n as u32),
    }
}
