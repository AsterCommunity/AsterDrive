//! API 中间件：`auth`。

use actix_web::{
    Error, HttpMessage,
    dev::{Service, ServiceRequest, ServiceResponse, Transform, forward_ready},
    web,
};
use aster_forge_auth::browser::BrowserAuth;
use aster_forge_auth::tokens::Restriction;
use aster_forge_middleware::browser::BrowserHeaders;
use futures::future::{LocalBoxFuture, Ready, ok};
use std::rc::Rc;

use crate::errors::AsterError;
use crate::runtime::PrimaryAppState;
use crate::services::auth::local::{self, AuthCredential};

/// Forge browser-session authentication middleware: resolves the live session through
/// `BrowserSessions::authenticate` (cookie first, then `Authorization: Bearer`, with Forge's
/// source and CSRF checks on cookie requests) and injects the route-facing claims, snapshot and
/// transport kind.
pub struct JwtAuth;

impl<S, B> Transform<S, ServiceRequest> for JwtAuth
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type InitError = ();
    type Transform = JwtAuthMiddleware<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ok(JwtAuthMiddleware {
            service: Rc::new(service),
        })
    }
}

/// The [`JwtAuth`] transform's actual service.
pub struct JwtAuthMiddleware<S> {
    service: Rc<S>,
}

fn password_change_session_allowed(req: &ServiceRequest) -> bool {
    let path = req.path();
    matches!(
        (req.method().as_str(), path),
        ("GET", "/api/v1/auth/me")
            | ("PUT", "/api/v1/auth/password")
            | ("POST", "/api/v1/auth/logout")
            | ("POST", "/api/v1/auth/access-review/finish")
    )
}

impl<S, B> Service<ServiceRequest> for JwtAuthMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let svc = self.service.clone();

        Box::pin(async move {
            let state = req
                .app_data::<web::Data<PrimaryAppState>>()
                .ok_or_else(|| AsterError::internal_error("PrimaryAppState not found"))?;
            let headers = BrowserHeaders::from_actix(req.request())
                .map_err(|_| AsterError::internal_error("the request has no resolved origin"))?;
            let browser = state.account_kernel().browser(state.runtime_config());
            let (live, credential) = match browser
                .authenticate(&headers.request())
                .await
                .map_err(AsterError::from)?
            {
                BrowserAuth::Cookie(live) => (live, AuthCredential::Cookie),
                BrowserAuth::Bearer(live) => (live, AuthCredential::Bearer),
                BrowserAuth::Anonymous => {
                    // A malformed or expired `Bearer` token is a supplied invalid token, not an
                    // anonymous request; keep the old error distinction for API clients.
                    let bearer_supplied = headers.request().authorization.is_some_and(|value| {
                        value
                            .strip_prefix("Bearer ")
                            .is_some_and(|token| !token.trim().is_empty())
                    });
                    if bearer_supplied {
                        return Err(AsterError::auth_token_invalid("invalid token").into());
                    }
                    return Err(AsterError::auth_token_missing("missing token").into());
                }
                BrowserAuth::Refused(refusal) => {
                    return Err(local::refusal_error(refusal).into());
                }
            };
            let (claims, snapshot) = local::authenticate_live(state.get_ref(), &live).await?;
            if claims.password_change && !password_change_session_allowed(&req) {
                let message = match live.restriction() {
                    Restriction::MustChangePassword => "password change required",
                    Restriction::ReviewAccess | Restriction::None => {
                        "finish the account review before continuing"
                    }
                };
                return Err(local::restriction_error(live.restriction(), message).into());
            }
            tracing::Span::current().record("user_id", claims.user_id);
            req.extensions_mut().insert(claims);
            req.extensions_mut().insert(snapshot);
            req.extensions_mut().insert(credential);
            svc.call(req).await
        })
    }
}
