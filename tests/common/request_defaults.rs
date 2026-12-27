//! Defaults for Actix test requests before the production client-address middleware.
//!
//! `TestRequest` carries neither a peer address nor a `Host` header unless a test sets them, while
//! `ClientAddressMiddleware` refuses both: a missing peer returns 500 and a missing HTTP/1.1
//! `Host` returns 400. The middleware here fills only the gaps, so tests that set a peer or a
//! `Host` keep their values and still exercise the production middleware unchanged.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use actix_web::{
    Error,
    body::{BoxBody, MessageBody},
    dev::{ServiceRequest, ServiceResponse},
    http::header::{self, HeaderValue},
    middleware::Next,
};

/// The loopback peer a test request uses when it does not set `peer_addr`.
pub const TEST_PEER_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345);
/// The `Host` header a test request uses when it does not set one; matches Actix's default
/// `ConnectionInfo` host and the browser origin used by integration tests.
pub const TEST_HOST: &str = "localhost:8080";

/// Middleware that supplies the loopback peer and `Host` defaults of integration-test requests.
pub async fn test_request_defaults(
    mut req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, Error> {
    if req.peer_addr().is_none() {
        req.head_mut().peer_addr = Some(TEST_PEER_ADDR);
    }
    if !req.headers().contains_key(header::HOST) {
        req.headers_mut()
            .insert(header::HOST, HeaderValue::from_static(TEST_HOST));
    }
    next.call(req)
        .await
        .map(ServiceResponse::map_into_boxed_body)
}
