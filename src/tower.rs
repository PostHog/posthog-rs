use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use http::Request;
use tower_layer::Layer;
use tower_service::Service;

use crate::RequestContext;

/// Runs a Tower or Axum request inside isolated analytics context.
///
/// Tracing headers are untrusted. An existing RequestContext extension takes priority.
/// Streaming response bodies and spawned tasks need explicit context propagation.
#[derive(Clone, Copy, Debug)]
pub struct PostHogLayer {
    capture_tracing_headers: bool,
}

/// Keeps the bare `PostHogLayer` value working from when the layer was a unit struct.
#[allow(non_upper_case_globals)]
pub const PostHogLayer: PostHogLayer = PostHogLayer::new();

impl PostHogLayer {
    pub const fn new() -> Self {
        Self {
            capture_tracing_headers: true,
        }
    }

    /// Whether to read `X-PostHog-Distinct-Id` and `X-PostHog-Session-Id`
    /// into the request context. Defaults to `true`. With `false`, the layer
    /// still adds request metadata and an application `RequestContext`.
    pub fn capture_tracing_headers(mut self, enabled: bool) -> Self {
        self.capture_tracing_headers = enabled;
        self
    }
}

impl Default for PostHogLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl<S> Layer<S> for PostHogLayer {
    type Service = PostHogService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PostHogService {
            inner,
            capture_tracing_headers: self.capture_tracing_headers,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PostHogService<S> {
    inner: S,
    capture_tracing_headers: bool,
}

impl<S, B> Service<Request<B>> for PostHogService<S>
where
    S: Service<Request<B>> + Clone + Send + 'static,
    S::Future: Send,
    B: Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(context)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        let context = request_context(&request, self.capture_tracing_headers);
        request.extensions_mut().insert(context.clone());
        let replacement = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, replacement);
        Box::pin(context.scope(async move { inner.call(request).await }))
    }
}

fn request_context<B>(request: &Request<B>, capture_tracing_headers: bool) -> RequestContext {
    crate::request_context::from_http_request(
        request.headers(),
        request.method().as_str(),
        Some(request.uri().path()),
        request.extensions().get::<RequestContext>(),
        capture_tracing_headers,
    )
}
