//! What the proxy knows about a request: who made it and what it reads.
//!
//! Each fact is set on the invocation's trace span as soon as it is known, so a
//! request that later panics or hangs still carries it: Cloudflare shows the
//! span's attributes on the trace and on a Workers Issue. The caller and the
//! backend are also kept for the 5xx log line, which is never sampled.

use std::cell::OnceCell;
use wasm_bindgen::prelude::*;

// `worker` 0.9 has this as `worker::observability`; multistore-cf-workers 0.8
// holds the proxy on 0.7. The methods are `catch`, so that a call that throws
// costs the telemetry and not the request.
#[wasm_bindgen(module = "cloudflare:workers")]
extern "C" {
    type Tracing;
    #[wasm_bindgen(thread_local_v2, js_name = tracing)]
    static TRACING: Tracing;
    #[wasm_bindgen(method, catch, js_name = getActiveSpan)]
    fn get_active_span(this: &Tracing) -> Result<Option<Span>, JsValue>;

    type Span;
    #[wasm_bindgen(method, catch, js_name = setAttribute)]
    fn set_attribute(this: &Span, key: &str, value: &str) -> Result<JsValue, JsValue>;
}

/// The verified identity behind a signed request.
pub struct Caller {
    /// The principal the signature verified as.
    pub user_id: String,
    /// The access key ID it was signed with, which the `credentials issued`
    /// log line ties to an API key or platform subject.
    pub session_id: String,
}

/// The data connection a product resolved to.
pub struct Backend {
    pub connection_id: String,
    pub provider: String,
}

pub struct RequestContext {
    span: Option<Span>,
    caller: OnceCell<Caller>,
    backend: OnceCell<Backend>,
}

impl RequestContext {
    /// Call once, before the handler's first `await`. Futures of different
    /// requests are polled from one shared microtask, so a later lookup of the
    /// active span can find another request's.
    pub fn start(trace_id: &str) -> Self {
        let context = Self {
            span: TRACING
                .with(|tracing| tracing.get_active_span())
                .ok()
                .flatten(),
            caller: OnceCell::new(),
            backend: OnceCell::new(),
        };
        context.set("source.trace_id", trace_id);
        context
    }

    fn set(&self, key: &str, value: &str) {
        if let Some(span) = &self.span {
            let _ = span.set_attribute(key, value);
        }
    }

    /// The account and product the request addresses, as the client named them.
    pub fn set_target(&self, account: Option<&str>, product: Option<&str>) {
        if let Some(account) = account {
            self.set("account.id", account);
        }
        if let Some(product) = product {
            self.set("product.id", product);
        }
    }

    /// Only for an identity whose signature has been verified. A CopyObject
    /// resolves two buckets with one identity; the first call counts.
    pub fn set_caller(&self, caller: Caller) {
        self.caller.get_or_init(|| {
            self.set("user.id", &caller.user_id);
            self.set("session.id", &caller.session_id);
            caller
        });
    }

    /// A CopyObject resolves its destination, the product in the URL, before
    /// its source; the first call counts.
    pub fn set_backend(&self, backend: Backend) {
        self.backend.get_or_init(|| {
            self.set("backend.connection_id", &backend.connection_id);
            self.set("backend.type", &backend.provider);
            backend
        });
    }

    /// `None` for an anonymous request or one refused before `get_bucket`.
    pub fn caller(&self) -> Option<&Caller> {
        self.caller.get()
    }

    /// `None` until the product's data connection has been fetched.
    pub fn backend(&self) -> Option<&Backend> {
        self.backend.get()
    }
}
