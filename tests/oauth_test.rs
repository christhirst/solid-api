use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use jsonwebtoken::jwk::{Jwk, JwkSet};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde_json::{Value, json};
use solid_api::config::OAuthConfig;
use solid_api::grpc::build_grpc_router;
use solid_api::grpc::pb::connection_service_client::ConnectionServiceClient;
use solid_api::grpc::pb::dashboard_service_client::DashboardServiceClient;
use solid_api::grpc::pb::database_service_client::DatabaseServiceClient;
use solid_api::grpc::pb::registry_service_client::RegistryServiceClient;
use solid_api::grpc::pb::user_provisioning_service_client::UserProvisioningServiceClient;
use solid_api::grpc::pb::workflow_service_client::WorkflowServiceClient;
use solid_api::grpc::pb::*;
use solid_api::models::{PlatformRole, ProvisionUserRequest};
use solid_api::oauth::{OAuthLayer, OAuthValidator};
use solid_api::store::Store;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request, transport::Channel};

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time after epoch")
        .as_secs()
}

struct SigningIdentity {
    kid: String,
    encoding_key: EncodingKey,
    jwk: Jwk,
}

impl SigningIdentity {
    fn generate_es256(kid: &str) -> Self {
        let _ = jsonwebtoken::crypto::aws_lc::DEFAULT_PROVIDER.install_default();
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .expect("generate P-256 keypair");
        let encoding_key = EncodingKey::from_ec_der(pkcs8.as_ref());
        let mut jwk =
            Jwk::from_encoding_key(&encoding_key, Algorithm::ES256).expect("jwk from ec key");
        jwk.common.key_id = Some(kid.to_string());
        jwk.common.public_key_use = Some(jsonwebtoken::jwk::PublicKeyUse::Signature);
        Self {
            kid: kid.to_string(),
            encoding_key,
            jwk,
        }
    }

    fn sign(&self, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(self.kid.clone());
        encode(&header, claims, &self.encoding_key).expect("sign JWT")
    }
}

#[derive(Clone)]
struct MockOidcState {
    issuer: String,
    jwks_uri: String,
    jwks: Arc<RwLock<JwkSet>>,
    jwks_hits: Arc<AtomicUsize>,
    discovery_hits: Arc<AtomicUsize>,
}

struct MockOidcServer {
    issuer: String,
    jwks: Arc<RwLock<JwkSet>>,
    jwks_hits: Arc<AtomicUsize>,
    discovery_hits: Arc<AtomicUsize>,
}

impl MockOidcServer {
    async fn start(initial_jwks: Vec<Jwk>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock OIDC");
        let addr = listener.local_addr().expect("mock OIDC addr");
        let issuer = format!("http://{addr}");
        let jwks_uri = format!("{issuer}/jwks");
        let jwks = Arc::new(RwLock::new(JwkSet { keys: initial_jwks }));
        let jwks_hits = Arc::new(AtomicUsize::new(0));
        let discovery_hits = Arc::new(AtomicUsize::new(0));

        let state = MockOidcState {
            issuer: issuer.clone(),
            jwks_uri,
            jwks: jwks.clone(),
            jwks_hits: jwks_hits.clone(),
            discovery_hits: discovery_hits.clone(),
        };

        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(|State(st): State<MockOidcState>| async move {
                    st.discovery_hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "issuer": st.issuer,
                        "jwks_uri": st.jwks_uri,
                    }))
                }),
            )
            .route(
                "/jwks",
                get(|State(st): State<MockOidcState>| async move {
                    st.jwks_hits.fetch_add(1, Ordering::SeqCst);
                    let set = st.jwks.read().await.clone();
                    Json(set)
                }),
            )
            .with_state(state);

        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            issuer,
            jwks,
            jwks_hits,
            discovery_hits,
        }
    }
}

struct TestClients {
    users: UserProvisioningServiceClient<Channel>,
    dashboards: DashboardServiceClient<Channel>,
    workflows: WorkflowServiceClient<Channel>,
    connections: ConnectionServiceClient<Channel>,
    registry: RegistryServiceClient<Channel>,
    database: DatabaseServiceClient<Channel>,
}

impl TestClients {
    async fn connect(channel: Channel) -> Self {
        Self {
            users: UserProvisioningServiceClient::new(channel.clone()),
            dashboards: DashboardServiceClient::new(channel.clone()),
            workflows: WorkflowServiceClient::new(channel.clone()),
            connections: ConnectionServiceClient::new(channel.clone()),
            registry: RegistryServiceClient::new(channel.clone()),
            database: DatabaseServiceClient::new(channel),
        }
    }
}

async fn start_grpc_server(store: Store, oauth_cfg: Option<OAuthConfig>) -> TestClients {
    let oauth_layer = match oauth_cfg {
        Some(cfg) => {
            let default_role = cfg.parse_default_role().expect("valid default_role");
            let auto_provision = cfg.auto_provision_users;
            let validator = Arc::new(OAuthValidator::new(cfg).expect("valid OAuthValidator"));
            validator.warm_up().await;
            OAuthLayer::enabled(validator, store.clone(), auto_provision, default_role)
        }
        None => OAuthLayer::disabled(),
    };

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind gRPC test listener");
    let addr = listener.local_addr().expect("gRPC test addr");

    let router = build_grpc_router(store, oauth_layer);
    tokio::spawn(async move {
        let _ = router
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await;
    });

    let endpoint = format!("http://{addr}");
    let channel = Channel::from_shared(endpoint)
        .expect("valid endpoint")
        .connect()
        .await
        .expect("connect gRPC channel");
    TestClients::connect(channel).await
}

fn bearer_req<T>(msg: T, token: &str) -> Request<T> {
    let mut req = Request::new(msg);
    let val = format!("Bearer {token}")
        .parse()
        .expect("valid authorization header");
    req.metadata_mut().insert("authorization", val);
    req
}

fn base_oauth_config(issuer: &str) -> OAuthConfig {
    let mut role_map = HashMap::new();
    role_map.insert("solidflow-admins".to_string(), "admin".to_string());

    OAuthConfig {
        enabled: Some(true),
        issuer_url: Some(issuer.to_string()),
        audiences: vec!["solid-api".to_string()],
        validate_audience: true,
        role_map,
        ..Default::default()
    }
}

fn base_claims(issuer: &str, sub: &str, username: &str, extra: Value) -> Value {
    let now = now_epoch_secs();
    let mut map = json!({
        "iss": issuer,
        "aud": "solid-api",
        "sub": sub,
        "preferred_username": username,
        "name": format!("User {username}"),
        "email": format!("{username}@example.com"),
        "iat": now,
        "exp": now + 300,
    });
    if let (Some(dst), Some(src)) = (map.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    map
}

#[test]
fn test_oauth_config_activation_and_validation() {
    let mut cfg = OAuthConfig::default();
    assert!(!cfg.is_active());

    cfg.issuer_url = Some("https://idp.example.com".into());
    assert!(cfg.is_active());
    // Fail-fast: validate_audience = true with empty audiences
    assert!(cfg.validate().is_err());

    cfg.validate_audience = false;
    assert!(cfg.validate().is_ok());

    cfg.enabled = Some(false);
    assert!(!cfg.is_active());

    cfg.enabled = Some(true);
    cfg.validate_audience = true;
    cfg.audiences = vec!["solid-api".into()];
    assert!(cfg.validate().is_ok());

    let mut bad_url = cfg.clone();
    bad_url.issuer_url = Some("ftp://invalid.example.com".into());
    assert!(bad_url.validate().is_err());

    let mut bad_alg = cfg.clone();
    bad_alg.allowed_algorithms = vec!["NONE".into()];
    assert!(bad_alg.validate().is_err());

    let mut bad_role = cfg.clone();
    bad_role.default_role = "superuser".into();
    assert!(bad_role.validate().is_err());

    let mut bad_ca = cfg;
    bad_ca.ca_cert_path = Some("/nonexistent/ca/bundle.pem".into());
    assert!(bad_ca.validate().is_err());
}

#[tokio::test]
async fn test_oauth_authentication_rejections_and_scopes() {
    let key = SigningIdentity::generate_es256("kid-1");
    let untrusted_key = SigningIdentity::generate_es256("kid-1");
    let oidc = MockOidcServer::start(vec![key.jwk.clone()]).await;

    let mut cfg = base_oauth_config(&oidc.issuer);
    cfg.required_scopes = vec!["solid:access".to_string()];
    cfg.leeway_secs = 5;

    let store = Store::new_in_memory().await.expect("in-memory store");
    let mut clients = start_grpc_server(store, Some(cfg)).await;

    // 1. Missing Authorization header -> Unauthenticated
    let err = clients
        .dashboards
        .list_dashboards(Request::new(ListDashboardsRequest {
            query: String::new(),
            published_only: false,
        }))
        .await
        .expect_err("missing token should fail");
    assert_eq!(err.code(), Code::Unauthenticated);

    // 2. Malformed Authorization header -> Unauthenticated
    let mut bad_hdr = Request::new(ListDashboardsRequest::default());
    bad_hdr
        .metadata_mut()
        .insert("authorization", "Basic dXNlcjpwYXNz".parse().unwrap());
    let err = clients
        .dashboards
        .list_dashboards(bad_hdr)
        .await
        .expect_err("non-Bearer scheme should fail");
    assert_eq!(err.code(), Code::Unauthenticated);

    // 3. Invalid signature (signed with untrusted key sharing same kid) -> Unauthenticated
    let now = now_epoch_secs();
    let bad_sig_tok = untrusted_key.sign(&base_claims(
        &oidc.issuer,
        "sub_1",
        "alice",
        json!({ "scope": "solid:access" }),
    ));
    let err = clients
        .dashboards
        .list_dashboards(bearer_req(ListDashboardsRequest::default(), &bad_sig_tok))
        .await
        .expect_err("invalid signature should fail");
    assert_eq!(err.code(), Code::Unauthenticated);

    // 4. Expired token -> Unauthenticated
    let expired_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_1",
        "alice",
        json!({ "exp": now - 120, "scope": "solid:access" }),
    ));
    let err = clients
        .dashboards
        .list_dashboards(bearer_req(ListDashboardsRequest::default(), &expired_tok))
        .await
        .expect_err("expired token should fail");
    assert_eq!(err.code(), Code::Unauthenticated);

    // 5. Premature nbf -> Unauthenticated
    let future_nbf_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_1",
        "alice",
        json!({ "nbf": now + 300, "scope": "solid:access" }),
    ));
    let err = clients
        .dashboards
        .list_dashboards(bearer_req(
            ListDashboardsRequest::default(),
            &future_nbf_tok,
        ))
        .await
        .expect_err("immature nbf should fail");
    assert_eq!(err.code(), Code::Unauthenticated);

    // 6. Wrong issuer -> Unauthenticated
    let wrong_iss_tok = key.sign(&base_claims(
        "https://evil-idp.example.com",
        "sub_1",
        "alice",
        json!({ "scope": "solid:access" }),
    ));
    let err = clients
        .dashboards
        .list_dashboards(bearer_req(ListDashboardsRequest::default(), &wrong_iss_tok))
        .await
        .expect_err("wrong issuer should fail");
    assert_eq!(err.code(), Code::Unauthenticated);

    // 7. Wrong audience -> Unauthenticated
    let wrong_aud_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_1",
        "alice",
        json!({ "aud": "some-other-api", "scope": "solid:access" }),
    ));
    let err = clients
        .dashboards
        .list_dashboards(bearer_req(ListDashboardsRequest::default(), &wrong_aud_tok))
        .await
        .expect_err("wrong audience should fail");
    assert_eq!(err.code(), Code::Unauthenticated);

    // 8. Algorithm-confusion attack (HS256 disallowed) -> Unauthenticated
    let hs_token = encode(
        &Header::new(Algorithm::HS256),
        &base_claims(
            &oidc.issuer,
            "sub_1",
            "alice",
            json!({ "scope": "solid:access" }),
        ),
        &EncodingKey::from_secret(b"not-a-valid-asymmetric-key"),
    )
    .expect("encode HS256");
    let err = clients
        .dashboards
        .list_dashboards(bearer_req(ListDashboardsRequest::default(), &hs_token))
        .await
        .expect_err("HS256 must be rejected");
    assert_eq!(err.code(), Code::Unauthenticated);

    // 9. Missing required scope -> PermissionDenied
    let no_scope_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_1",
        "alice",
        json!({ "scope": "openid profile" }),
    ));
    let err = clients
        .dashboards
        .list_dashboards(bearer_req(ListDashboardsRequest::default(), &no_scope_tok))
        .await
        .expect_err("missing scope should fail with PermissionDenied");
    assert_eq!(err.code(), Code::PermissionDenied);

    // 10. Valid scope via space-delimited `scope` claim -> Ok
    let valid_scope_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_1",
        "alice",
        json!({ "scope": "openid solid:access" }),
    ));
    assert!(
        clients
            .dashboards
            .list_dashboards(bearer_req(
                ListDashboardsRequest::default(),
                &valid_scope_tok
            ))
            .await
            .is_ok()
    );

    // 11. Valid scope via array `scp` claim -> Ok
    let valid_scp_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_2",
        "bob",
        json!({ "scp": ["openid", "solid:access"] }),
    ));
    assert!(
        clients
            .dashboards
            .list_dashboards(bearer_req(ListDashboardsRequest::default(), &valid_scp_tok))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn test_oauth_user_sync_role_override_and_auto_provision() {
    let key = SigningIdentity::generate_es256("kid-sync");
    let oidc = MockOidcServer::start(vec![key.jwk.clone()]).await;

    // Part A: auto_provision_users = true, nested realm_access.roles + role_map
    let store = Store::new_in_memory().await.expect("in-memory store");
    let mut clients = start_grpc_server(store.clone(), Some(base_oauth_config(&oidc.issuer))).await;

    let creator_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_carol",
        "Carol",
        json!({
            "realm_access": { "roles": ["creator"] },
            "custom_tag": "sync-check"
        }),
    ));

    // Passing empty sub_or_username returns the authenticated caller's own context
    let access = clients
        .users
        .get_effective_access(bearer_req(
            GetUserRequest {
                sub_or_username: String::new(),
            },
            &creator_tok,
        ))
        .await
        .expect("get self effective access")
        .into_inner();
    assert_eq!(access.sub, "sub_carol");
    assert_eq!(access.username, "carol");
    assert_eq!(access.idp_role, "creator");
    assert_eq!(access.platform_role, "creator");
    assert!(!access.is_admin);
    assert!(access.last_jwt_claims_json.contains("sync-check"));

    let initial_profile = store.get_user("sub_carol").await.expect("synced user");
    assert!(initial_profile.last_jwt_header.is_some());

    // Repeat RPC with identical token skips redundant SurrealDB write (`updated_at` stays identical)
    let _ = clients
        .dashboards
        .list_dashboards(bearer_req(ListDashboardsRequest::default(), &creator_tok))
        .await
        .expect("list dashboards");
    let repeat_profile = store.get_user("sub_carol").await.expect("repeat user");
    assert_eq!(repeat_profile.updated_at, initial_profile.updated_at);

    // Admin sets roleOverride = admin in SurrealDB; caller immediately gets admin access
    store
        .update_user_role("sub_carol", PlatformRole::Admin, true)
        .await
        .expect("set roleOverride");
    let list_users = clients
        .users
        .list_users(bearer_req(ListUsersRequest { limit: 10 }, &creator_tok))
        .await
        .expect("admin via roleOverride should list users")
        .into_inner();
    assert_eq!(list_users.users.len(), 1);
    assert_eq!(list_users.users[0].role_override, "admin");
    assert_eq!(list_users.users[0].idp_role, "creator");

    // role_map mapping ("solidflow-admins" -> "admin")
    let mapped_admin_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_mapped",
        "mapped_admin",
        json!({ "groups": ["solidflow-admins"] }),
    ));
    let mapped_access = clients
        .users
        .get_effective_access(bearer_req(
            GetUserRequest {
                sub_or_username: String::new(),
            },
            &mapped_admin_tok,
        ))
        .await
        .expect("mapped admin access")
        .into_inner();
    assert!(mapped_access.is_admin);
    assert_eq!(mapped_access.platform_role, "admin");

    // Part B: auto_provision_users = false
    let store_strict = Store::new_in_memory().await.expect("strict store");
    let mut strict_cfg = base_oauth_config(&oidc.issuer);
    strict_cfg.auto_provision_users = false;
    let mut strict_clients = start_grpc_server(store_strict.clone(), Some(strict_cfg)).await;

    let unknown_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_unknown",
        "unknown",
        json!({}),
    ));
    let err = strict_clients
        .dashboards
        .list_dashboards(bearer_req(ListDashboardsRequest::default(), &unknown_tok))
        .await
        .expect_err("unprovisioned user must be denied when auto_provision_users=false");
    assert_eq!(err.code(), Code::PermissionDenied);

    // Pre-provision the user, then retry -> succeeds
    store_strict
        .provision_user(ProvisionUserRequest {
            sub: Some("sub_unknown".into()),
            username: "unknown".into(),
            name: None,
            email: None,
            role: Some(PlatformRole::User),
            namespace: None,
        })
        .await
        .expect("pre-provision");
    assert!(
        strict_clients
            .dashboards
            .list_dashboards(bearer_req(ListDashboardsRequest::default(), &unknown_tok))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn test_jwks_key_rotation_and_refresh_rate_limiting() {
    let key1 = SigningIdentity::generate_es256("kid-1");
    let key2 = SigningIdentity::generate_es256("kid-2");
    let bogus = SigningIdentity::generate_es256("kid-bogus");
    let oidc = MockOidcServer::start(vec![key1.jwk.clone()]).await;

    let mut cfg = base_oauth_config(&oidc.issuer);
    cfg.jwks_min_refresh_interval_secs = 30;
    cfg.jwks_cache_ttl_secs = 3600;

    let store = Store::new_in_memory().await.expect("store");
    let mut clients = start_grpc_server(store, Some(cfg)).await;
    assert_eq!(oidc.discovery_hits.load(Ordering::SeqCst), 1);
    assert_eq!(oidc.jwks_hits.load(Ordering::SeqCst), 1);

    // Key 1 works without additional JWKS fetches
    let tok1 = key1.sign(&base_claims(&oidc.issuer, "sub_rot", "rotator", json!({})));
    assert!(
        clients
            .dashboards
            .list_dashboards(bearer_req(ListDashboardsRequest::default(), &tok1))
            .await
            .is_ok()
    );
    assert_eq!(oidc.jwks_hits.load(Ordering::SeqCst), 1);

    // Rotate IdP JWKS to publish key2
    {
        let mut set = oidc.jwks.write().await;
        set.keys.push(key2.jwk.clone());
    }

    // Token signed with kid-2 triggers one forced refresh and succeeds
    let tok2 = key2.sign(&base_claims(&oidc.issuer, "sub_rot", "rotator", json!({})));
    assert!(
        clients
            .dashboards
            .list_dashboards(bearer_req(ListDashboardsRequest::default(), &tok2))
            .await
            .is_ok()
    );
    assert_eq!(oidc.jwks_hits.load(Ordering::SeqCst), 2);

    // Repeated unknown kid-bogus calls must be rate-limited (0 extra JWKS fetches within 30s)
    let tok_bogus = bogus.sign(&base_claims(&oidc.issuer, "sub_rot", "rotator", json!({})));
    for _ in 0..5 {
        let err = clients
            .dashboards
            .list_dashboards(bearer_req(ListDashboardsRequest::default(), &tok_bogus))
            .await
            .expect_err("unknown kid must fail");
        assert_eq!(err.code(), Code::Unauthenticated);
    }
    assert_eq!(oidc.jwks_hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn test_oauth_rbac_matrix_and_isolation() {
    let key = SigningIdentity::generate_es256("kid-rbac");
    let oidc = MockOidcServer::start(vec![key.jwk.clone()]).await;

    let store = Store::new_in_memory().await.expect("store");
    let mut clients = start_grpc_server(store, Some(base_oauth_config(&oidc.issuer))).await;

    let viewer_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_viewer",
        "vic",
        json!({ "solidflow_role": "viewer" }),
    ));
    let user_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_user",
        "una",
        json!({ "solidflow_role": "user" }),
    ));
    let creator_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_creator",
        "carl",
        json!({ "solidflow_role": "creator" }),
    ));
    let admin_tok = key.sign(&base_claims(
        &oidc.issuer,
        "sub_admin",
        "ada",
        json!({ "solidflow_role": "admin" }),
    ));

    // --- Admin initializes schema and provisions baseline resources ---
    assert!(
        clients
            .users
            .init_schema(bearer_req(Empty {}, &admin_tok))
            .await
            .is_ok()
    );
    assert!(
        clients
            .database
            .create_database(bearer_req(
                CreateDatabaseRequest {
                    name: "ops_metrics".into(),
                    owner: String::new(),
                    tags: vec!["ops".into()],
                },
                &admin_tok,
            ))
            .await
            .is_ok()
    );

    // --- Creator: workflows, connections, protos, CAs allowed; DB/admin denied ---
    let wf = clients
        .workflows
        .create_workflow(bearer_req(
            CreateWorkflowRequest {
                id: "wf_rbac".into(),
                name: "RBAC Flow".into(),
                owner: String::new(), // defaulted to caller sub
                ..Default::default()
            },
            &creator_tok,
        ))
        .await
        .expect("creator creates workflow")
        .into_inner();
    assert_eq!(wf.owner, "sub_creator");

    assert!(
        clients
            .connections
            .create_connection(bearer_req(
                CreateConnectionRequest {
                    id: "conn_rbac".into(),
                    name: "Secret gRPC".into(),
                    conn_type: "grpc".into(),
                    config_json: r#"{"token":"secret"}"#.into(),
                    ..Default::default()
                },
                &creator_tok,
            ))
            .await
            .is_ok()
    );
    assert!(
        clients
            .connections
            .list_connections(bearer_req(ListConnectionsRequest::default(), &creator_tok))
            .await
            .is_ok()
    );
    assert!(
        clients
            .registry
            .upload_proto(bearer_req(
                UploadProtoRequest {
                    id: "proto_rbac".into(),
                    name: "rbac.proto".into(),
                    content: "syntax = \"proto3\";".into(),
                    ..Default::default()
                },
                &creator_tok,
            ))
            .await
            .is_ok()
    );
    assert!(
        clients
            .registry
            .upload_ca_cert(bearer_req(
                UploadCaCertRequest {
                    id: "ca_rbac".into(),
                    name: "Internal CA".into(),
                    content: "-----BEGIN CERTIFICATE-----\nTEST\n-----END CERTIFICATE-----".into(),
                    ..Default::default()
                },
                &creator_tok,
            ))
            .await
            .is_ok()
    );

    assert_eq!(
        clients
            .database
            .execute_query(bearer_req(
                ExecuteQueryRequest {
                    query: "SELECT * FROM user_profile;".into(),
                    vars_json: String::new(),
                },
                &creator_tok,
            ))
            .await
            .expect_err("creator cannot ExecuteQuery")
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        clients
            .users
            .list_users(bearer_req(ListUsersRequest { limit: 10 }, &creator_tok))
            .await
            .expect_err("creator cannot ListUsers")
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        clients
            .users
            .list_db_users(bearer_req(ListDbUsersRequest {}, &creator_tok))
            .await
            .expect_err("creator cannot ListDbUsers")
            .code(),
        Code::PermissionDenied
    );

    // --- User: dashboards & own groups allowed; workflows, connections, other users denied ---
    assert!(
        clients
            .dashboards
            .create_dashboard(bearer_req(
                CreateDashboardRequest {
                    id: "dash_user".into(),
                    name: "Una Dashboard".into(),
                    slug: "una-dash".into(),
                    ..Default::default()
                },
                &user_tok,
            ))
            .await
            .is_ok()
    );
    assert!(
        clients
            .dashboards
            .save_user_namespace(bearer_req(
                SaveUserNamespaceRequest {
                    sub_or_username: "una".into(),
                    namespace: "una-ns".into(),
                },
                &user_tok,
            ))
            .await
            .is_ok()
    );
    assert_eq!(
        clients
            .dashboards
            .save_user_namespace(bearer_req(
                SaveUserNamespaceRequest {
                    sub_or_username: "sub_creator".into(),
                    namespace: "hijack".into(),
                },
                &user_tok,
            ))
            .await
            .expect_err("user cannot alter another user's namespace")
            .code(),
        Code::PermissionDenied
    );

    assert!(
        clients
            .users
            .create_group(bearer_req(
                CreateGroupRequest {
                    name: "una.team".into(),
                    owner: String::new(),
                    description: "Una's team".into(),
                },
                &user_tok,
            ))
            .await
            .is_ok()
    );
    assert!(
        clients
            .users
            .create_group(bearer_req(
                CreateGroupRequest {
                    name: "carl.team".into(),
                    owner: String::new(),
                    description: "Carl's team".into(),
                },
                &creator_tok,
            ))
            .await
            .is_ok()
    );
    // User cannot delete or modify Carl's group
    assert_eq!(
        clients
            .users
            .delete_group(bearer_req(
                DeleteGroupRequest {
                    name: "carl.team".into(),
                },
                &user_tok,
            ))
            .await
            .expect_err("user cannot delete another user's group")
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        clients
            .users
            .assign_group_member(bearer_req(
                AssignGroupMemberRequest {
                    group_name: "carl.team".into(),
                    username: "una".into(),
                    rights: vec!["manager".into()],
                    assigned_by: String::new(),
                },
                &user_tok,
            ))
            .await
            .expect_err("user cannot assign members to another user's group")
            .code(),
        Code::PermissionDenied
    );

    assert_eq!(
        clients
            .workflows
            .create_workflow(bearer_req(
                CreateWorkflowRequest {
                    id: "wf_user_nope".into(),
                    name: "No".into(),
                    ..Default::default()
                },
                &user_tok,
            ))
            .await
            .expect_err("user cannot create workflows")
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        clients
            .connections
            .list_connections(bearer_req(ListConnectionsRequest::default(), &user_tok))
            .await
            .expect_err("user cannot read connections")
            .code(),
        Code::PermissionDenied
    );

    // --- Viewer: library reads + self profile allowed; all writes, connections & other profiles denied ---
    assert!(
        clients
            .dashboards
            .list_dashboards(bearer_req(ListDashboardsRequest::default(), &viewer_tok))
            .await
            .is_ok()
    );
    assert!(
        clients
            .workflows
            .list_workflows(bearer_req(ListWorkflowsRequest::default(), &viewer_tok))
            .await
            .is_ok()
    );
    assert!(
        clients
            .registry
            .list_protos(bearer_req(ListProtosRequest::default(), &viewer_tok))
            .await
            .is_ok()
    );
    assert!(
        clients
            .users
            .get_user(bearer_req(
                GetUserRequest {
                    sub_or_username: "vic".into(),
                },
                &viewer_tok,
            ))
            .await
            .is_ok()
    );

    assert_eq!(
        clients
            .users
            .get_user(bearer_req(
                GetUserRequest {
                    sub_or_username: "una".into(),
                },
                &viewer_tok,
            ))
            .await
            .expect_err("viewer cannot read another user's profile")
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        clients
            .dashboards
            .create_dashboard(bearer_req(
                CreateDashboardRequest {
                    id: "dash_viewer_nope".into(),
                    name: "Nope".into(),
                    ..Default::default()
                },
                &viewer_tok,
            ))
            .await
            .expect_err("viewer cannot create dashboard")
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        clients
            .connections
            .list_connections(bearer_req(ListConnectionsRequest::default(), &viewer_tok))
            .await
            .expect_err("viewer cannot read connections")
            .code(),
        Code::PermissionDenied
    );

    // --- Admin: full access including ExecuteQuery and managing other users' groups ---
    let query_res = clients
        .database
        .execute_query(bearer_req(
            ExecuteQueryRequest {
                query: "SELECT username, idpRole FROM user_profile ORDER BY username ASC;".into(),
                vars_json: String::new(),
            },
            &admin_tok,
        ))
        .await
        .expect("admin ExecuteQuery")
        .into_inner();
    assert!(query_res.result_json.contains("vic"));

    assert!(
        clients
            .users
            .delete_group(bearer_req(
                DeleteGroupRequest {
                    name: "una.team".into(),
                },
                &admin_tok,
            ))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn test_oauth_disabled_passthrough_mode() {
    let store = Store::new_in_memory().await.expect("store");
    let mut clients = start_grpc_server(store, None).await;

    // Unauthenticated call succeeds when OAuth is disabled
    let init = clients
        .users
        .init_schema(Request::new(Empty {}))
        .await
        .expect("passthrough InitSchema")
        .into_inner();
    assert!(init.success);

    let q = clients
        .database
        .execute_query(Request::new(ExecuteQueryRequest {
            query: "RETURN 42;".into(),
            vars_json: String::new(),
        }))
        .await
        .expect("passthrough ExecuteQuery")
        .into_inner();
    assert!(q.result_json.contains("42"));
}
