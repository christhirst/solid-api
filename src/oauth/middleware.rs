use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use http::{Request, Response};
use tonic::Status;
use tonic::body::Body;
use tower::{Layer, Service};

use crate::models::PlatformRole;
use crate::oauth::rbac::{AuthContext, required_permission_for_path};
use crate::oauth::validator::OAuthValidator;
use crate::store::Store;

#[derive(Clone)]
struct OAuthState {
    validator: Arc<OAuthValidator>,
    store: Store,
    auto_provision_users: bool,
    default_role: PlatformRole,
}

/// Tower [`Layer`] enforcing OAuth 2.0 / OIDC Bearer authentication and RBAC on gRPC requests.
#[derive(Clone)]
pub struct OAuthLayer {
    state: Option<Arc<OAuthState>>,
}

impl OAuthLayer {
    /// Creates a no-op passthrough layer when OAuth is disabled.
    pub fn disabled() -> Self {
        Self { state: None }
    }

    /// Creates an active OAuth authentication & RBAC layer.
    pub fn enabled(
        validator: Arc<OAuthValidator>,
        store: Store,
        auto_provision_users: bool,
        default_role: PlatformRole,
    ) -> Self {
        Self {
            state: Some(Arc::new(OAuthState {
                validator,
                store,
                auto_provision_users,
                default_role,
            })),
        }
    }
}

impl<S> Layer<S> for OAuthLayer {
    type Service = OAuthService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        OAuthService {
            inner,
            state: self.state.clone(),
        }
    }
}

/// Tower [`Service`] wrapper injected by [`OAuthLayer`].
#[derive(Clone)]
pub struct OAuthService<S> {
    inner: S,
    state: Option<Arc<OAuthState>>,
}

impl<S> Service<Request<Body>> for OAuthService<S>
where
    S: Service<Request<Body>, Response = Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<Body>) -> Self::Future {
        let Some(state) = self.state.clone() else {
            return Box::pin(self.inner.call(req));
        };

        // Swap out the ready inner service so `poll_ready` invariants hold across async awaits.
        let clone = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, clone);

        Box::pin(async move {
            let auth_header = match req.headers().get(http::header::AUTHORIZATION) {
                Some(val) => match val.to_str() {
                    Ok(s) => Some(s),
                    Err(_) => {
                        return Ok(Status::unauthenticated(
                            "Invalid non-ASCII Authorization header",
                        )
                        .into_http::<Body>());
                    }
                },
                None => None,
            };

            let token = match state.validator.validate_bearer_header(auth_header).await {
                Ok(t) => t,
                Err(err) => return Ok(Status::from(err).into_http::<Body>()),
            };

            let access = match state
                .store
                .sync_oauth_user(&token, state.auto_provision_users, state.default_role)
                .await
            {
                Ok(ctx) => ctx,
                Err(err) => return Ok(Status::from(err).into_http::<Body>()),
            };

            let auth_ctx = AuthContext { token, access };
            let required = required_permission_for_path(req.uri().path());
            if let Err(err) = auth_ctx.check_permission(required) {
                tracing::warn!(
                    sub = %auth_ctx.access.sub,
                    username = %auth_ctx.access.username,
                    role = %auth_ctx.access.platform_role,
                    path = %req.uri().path(),
                    "gRPC request denied by RBAC"
                );
                return Ok(Status::from(err).into_http::<Body>());
            }

            req.extensions_mut().insert(auth_ctx);
            inner.call(req).await
        })
    }
}
