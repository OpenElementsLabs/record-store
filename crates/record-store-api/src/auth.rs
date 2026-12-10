use std::sync::Arc;

use axum::{
    Json,
    extract::{Extension, Request},
    http::{Method, header},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use record_store_auth::CredentialManager;
use serde::Serialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// The authenticated management identity, returned to clients after sign-in.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct SessionResponse {
    role: ManagementRole,
    /// Coarse permissions the role grants.
    ///
    /// Clients use these to hide actions that would be refused. They are a
    /// usability aid only: the API enforces every permission independently.
    permissions: RolePermissions,
}

/// What a management role is allowed to do.
#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct RolePermissions {
    manage_buckets: bool,
    manage_objects: bool,
    manage_service_accounts: bool,
    manage_policies: bool,
    manage_webhooks: bool,
    read_audit: bool,
    manage_cluster: bool,
    manage_storage: bool,
    /// Whether this role may create and withdraw share and embed links.
    ///
    /// Separate from `manage_objects` because the two are different authorities:
    /// one changes what Record Store stores, the other decides who outside Record Store can read
    /// it. A role can reasonably have either without the other.
    manage_sharing: bool,
}

impl RolePermissions {
    pub(crate) const fn of(role: ManagementRole) -> Self {
        match role {
            ManagementRole::SystemAdministrator => Self {
                manage_buckets: true,
                manage_objects: true,
                manage_service_accounts: true,
                manage_policies: true,
                manage_webhooks: true,
                read_audit: true,
                manage_cluster: true,
                manage_storage: true,
                manage_sharing: true,
            },
            ManagementRole::StorageAdministrator => Self {
                manage_buckets: true,
                manage_objects: true,
                manage_service_accounts: false,
                manage_policies: false,
                manage_webhooks: false,
                read_audit: false,
                manage_cluster: false,
                manage_storage: true,
                manage_sharing: true,
            },
            ManagementRole::Auditor => Self {
                manage_buckets: false,
                manage_objects: false,
                manage_service_accounts: false,
                manage_policies: false,
                manage_webhooks: false,
                read_audit: true,
                manage_cluster: false,
                manage_storage: false,
                manage_sharing: false,
            },
        }
    }
}

/// Coarse management roles kept separate from S3 policy actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagementRole {
    /// Full credential, policy, storage, and audit administration.
    SystemAdministrator,
    /// Bucket, object, quota, repair, and integrity administration.
    StorageAdministrator,
    /// Read-only access to operational metadata and the audit trail.
    Auditor,
}

#[derive(Clone)]
pub(crate) struct ManagementToken {
    digest: [u8; 32],
    role: ManagementRole,
}

/// Dedicated bearer-token authentication for the native management plane.
#[derive(Clone)]
pub struct ManagementAuth {
    tokens: Arc<[ManagementToken]>,
    legacy_root: Option<Arc<CredentialManager>>,
}

/// Authentication dedicated to the Prometheus scrape endpoint.
///
/// Metrics are closed when no token is configured. The scrape credential has
/// no authority on management routes.
#[derive(Clone)]
pub struct MetricsAuth {
    digest: Option<[u8; 32]>,
}

impl MetricsAuth {
    /// Creates an enabled metrics authenticator from one bearer token.
    #[must_use]
    pub fn bearer_token(token: &[u8]) -> Self {
        Self {
            digest: Some(Sha256::digest(token).into()),
        }
    }

    pub(crate) const fn disabled() -> Self {
        Self { digest: None }
    }

    pub(crate) fn authenticate(&self, request: &Request) -> bool {
        let Some(expected) = self.digest else {
            return false;
        };
        let Some(token) = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
        else {
            return false;
        };
        let actual: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        bool::from(expected.ct_eq(&actual))
    }
}

impl ManagementAuth {
    /// Creates a token set. At least the system-administrator token is expected
    /// for a production deployment; optional role tokens can be omitted.
    #[must_use]
    pub fn bearer_tokens(
        system_administrator: &[u8],
        storage_administrator: Option<&[u8]>,
        auditor: Option<&[u8]>,
    ) -> Self {
        let mut tokens = vec![ManagementToken::new(
            system_administrator,
            ManagementRole::SystemAdministrator,
        )];
        if let Some(token) = storage_administrator {
            tokens.push(ManagementToken::new(
                token,
                ManagementRole::StorageAdministrator,
            ));
        }
        if let Some(token) = auditor {
            tokens.push(ManagementToken::new(token, ManagementRole::Auditor));
        }
        Self {
            tokens: tokens.into(),
            legacy_root: None,
        }
    }

    pub(crate) fn legacy_root(credentials: Arc<CredentialManager>) -> Self {
        Self {
            tokens: Arc::from([]),
            legacy_root: Some(credentials),
        }
    }

    pub(crate) fn authenticate(&self, request: &Request) -> Option<ManagementPrincipal> {
        let authorization = request
            .headers()
            .get(header::AUTHORIZATION)?
            .to_str()
            .ok()?;
        if let Some(token) = authorization.strip_prefix("Bearer ") {
            let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
            return self.tokens.iter().find_map(|candidate| {
                bool::from(candidate.digest.ct_eq(&digest)).then_some(ManagementPrincipal {
                    role: candidate.role,
                })
            });
        }
        let credentials = self.legacy_root.as_ref()?;
        let encoded = authorization.strip_prefix("Basic ")?;
        let decoded = STANDARD.decode(encoded).ok()?;
        let delimiter = decoded.iter().position(|byte| *byte == b':')?;
        let access = std::str::from_utf8(&decoded[..delimiter]).ok()?;
        credentials
            .verify_root(access, &decoded[delimiter + 1..])
            .then_some(ManagementPrincipal {
                role: ManagementRole::SystemAdministrator,
            })
    }
}

impl ManagementToken {
    pub(crate) fn new(token: &[u8], role: ManagementRole) -> Self {
        Self {
            digest: Sha256::digest(token).into(),
            role,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ManagementPrincipal {
    role: ManagementRole,
}

/// Every route an auditor may call, as registered in [`crate::router`]. All of
/// them are `GET`; an auditor changes nothing.
///
/// Compared with the route template axum matched, never with the request path.
/// A path carries bucket and object names, and those are chosen by whoever
/// stored the data: an object called `object-lock-report.pdf` must not be able
/// to make its content route look like an object-lock route.
const AUDITOR_ROUTES: &[&str] = &[
    "/api/v1/auth/session",
    "/api/v1/system/info",
    // Reading the trail, checking it has not been edited, exporting it, and
    // reading what is retained are the questions an auditor exists to ask.
    "/api/v1/audit/events",
    "/api/v1/audit/chain",
    "/api/v1/audit/export",
    "/api/v1/audit/export/manifest",
    "/api/v1/reports/retention",
    "/api/v1/events",
    "/api/v1/storage/status",
    "/api/v1/storage/usage",
    "/api/v1/storage/inspect",
    "/api/v1/buckets",
    // Which records are retained, and until when: a lock's settings, never the
    // object it protects.
    "/api/v1/buckets/{bucket}/object-lock",
    "/api/v1/buckets/{bucket}/object-lock/{*key}",
    "/api/v1/webhooks",
    "/api/v1/webhook-deliveries",
    "/api/v1/cluster",
    "/api/v1/cluster/health",
    "/api/v1/nodes",
    "/api/v1/nodes/{id}",
    "/api/v1/nodes/{id}/devices",
    "/api/v1/nodes/{node}/devices/{device}",
    "/api/v1/repair/status",
    "/api/v1/rebalance/status",
    // An auditor may see that a capability exists and what it grants, but
    // never its URL: the URL is the capability, and reading one would be an
    // escalation dressed as a report. The `/url` routes are absent on purpose.
    "/api/v1/sharing/settings",
    "/api/v1/shares/{id}",
    "/api/v1/embeds/{id}",
    "/api/v1/buckets/{bucket}/object-shares/{*key}",
    "/api/v1/buckets/{bucket}/object-embeds/{*key}",
];

impl ManagementPrincipal {
    /// Whether this role may call `route` with `method`.
    ///
    /// `route` is the template of the route axum matched, such as
    /// `/api/v1/buckets/{bucket}/object-content/{*key}`. It is static text from
    /// the router, so no bucket or object name can take part in the decision.
    /// `None`, a request no route matched, is refused to every role but the
    /// system administrator.
    pub(crate) fn permits(self, method: &Method, route: Option<&str>) -> bool {
        match (self.role, route) {
            (ManagementRole::SystemAdministrator, _) => true,
            (_, None) => false,
            (ManagementRole::StorageAdministrator, Some(route)) => {
                let cluster_mutation = method != Method::GET
                    && (route.starts_with("/api/v1/cluster")
                        || route.starts_with("/api/v1/nodes")
                        || route.starts_with("/api/v1/rebalance")
                        || route.starts_with("/api/v1/repair"));
                !cluster_mutation
                    && !route.starts_with("/api/v1/service-accounts")
                    && !route.starts_with("/api/v1/policies")
                    && !route.starts_with("/api/v1/audit")
                    && !route.starts_with("/api/v1/webhooks")
                    && !route.starts_with("/api/v1/webhook-deliveries")
            }
            (ManagementRole::Auditor, Some(route)) => {
                method == Method::GET && AUDITOR_ROUTES.contains(&route)
            }
        }
    }

    pub(crate) const fn audit_name(self) -> &'static str {
        match self.role {
            ManagementRole::SystemAdministrator => "management:system-administrator",
            ManagementRole::StorageAdministrator => "management:storage-administrator",
            ManagementRole::Auditor => "management:auditor",
        }
    }
}

/// Returns the identity behind the presented management credential.
///
/// A console calls this immediately after sign-in: a `401` means the credential
/// is not usable, and a success tells it which actions to offer.
pub(crate) async fn auth_session(
    Extension(principal): Extension<ManagementPrincipal>,
) -> Json<SessionResponse> {
    Json(SessionResponse {
        role: principal.role,
        permissions: RolePermissions::of(principal.role),
    })
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;
    use crate::test_support::{
        AUDITOR_TOKEN, STORAGE_TOKEN, SYSTEM_TOKEN, admin, api, call, expect_status, json_body,
        make_bucket, put_object, put_typed_object, signed,
    };

    /// The three roles exist to separate who may change credentials from who may
    /// move data from who may only read the trail. If any role gained another's
    /// authority the separation would be decorative.
    #[test]
    fn each_role_grants_exactly_its_own_authority() {
        let system = RolePermissions::of(ManagementRole::SystemAdministrator);
        assert!(system.manage_service_accounts && system.manage_policies);
        assert!(system.manage_cluster && system.read_audit);

        let storage = RolePermissions::of(ManagementRole::StorageAdministrator);
        assert!(
            storage.manage_buckets && storage.manage_objects && storage.manage_storage,
            "a storage administrator moves data"
        );
        assert!(
            !storage.manage_service_accounts && !storage.manage_policies,
            "but must not change who may reach it"
        );
        assert!(!storage.manage_cluster, "nor reshape the cluster");

        let auditor = RolePermissions::of(ManagementRole::Auditor);
        assert!(auditor.read_audit, "an auditor reads the trail");
        assert!(
            !auditor.manage_buckets
                && !auditor.manage_objects
                && !auditor.manage_service_accounts
                && !auditor.manage_policies
                && !auditor.manage_webhooks
                && !auditor.manage_cluster
                && !auditor.manage_storage,
            "and changes nothing"
        );
    }

    /// The session endpoint is how a console learns what to offer. Reporting the
    /// wrong role would show an operator buttons every click of which is refused.
    #[tokio::test]
    async fn the_session_endpoint_reports_the_presented_roles_authority() {
        let (_directory, api) = api().await;
        for (token, expects_accounts, expects_audit) in [
            (SYSTEM_TOKEN, true, true),
            (STORAGE_TOKEN, false, false),
            (AUDITOR_TOKEN, false, true),
        ] {
            let response = call(&api, signed("GET", "/api/v1/auth/session", token, None)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let body = crate::test_support::json_body(response).await;
            assert_eq!(
                body["permissions"]["manage_service_accounts"], expects_accounts,
                "{body}"
            );
            assert_eq!(body["permissions"]["read_audit"], expects_audit, "{body}");
        }
    }

    /// A credential that was never issued must be refused, and the refusal must
    /// not reveal whether the token merely had the wrong role.
    #[tokio::test]
    async fn an_unknown_credential_is_refused_without_disclosing_why() {
        let (_directory, api) = api().await;
        let response = call(
            &api,
            signed("GET", "/api/v1/auth/session", "not-a-real-token", None),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let body = crate::test_support::json_body(response).await;
        let rendered = body.to_string();
        assert!(
            !rendered.contains("role") && !rendered.contains("permission"),
            "the refusal must not describe what was missing: {rendered}"
        );
    }

    /// A malformed authorization header is a client error, not a crash, and must
    /// be refused the same way an absent one is.
    #[tokio::test]
    async fn a_malformed_authorization_header_is_refused() {
        let (_directory, api) = api().await;
        for header in ["", "Bearer", "Basic abc", "Bearer  ", "Token abc"] {
            let request = axum::http::Request::builder()
                .method("GET")
                .uri("/api/v1/auth/session")
                .header("authorization", header)
                .body(axum::body::Body::empty())
                .expect("request");
            let response = call(&api, request).await;
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "accepted header {header:?}"
            );
        }
    }

    /// A storage administrator may move data but must not be able to mint a
    /// credential, which is the boundary the two roles exist to draw.
    #[tokio::test]
    async fn a_storage_administrator_cannot_mint_credentials() {
        let (_directory, api) = api().await;

        let allowed = call(
            &api,
            signed(
                "POST",
                "/api/v1/buckets",
                STORAGE_TOKEN,
                Some(json!({"name": "photos"})),
            ),
        )
        .await;
        assert_eq!(allowed.status(), StatusCode::CREATED);

        let refused = call(
            &api,
            signed(
                "POST",
                "/api/v1/service-accounts",
                STORAGE_TOKEN,
                Some(json!({"name": "escalated"})),
            ),
        )
        .await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_request_without_any_credential_is_unauthorized() {
        let (_directory, api) = api().await;
        expect_status(
            &api,
            axum::http::Request::builder()
                .method("GET")
                .uri("/api/v1/auth/session")
                .body(axum::body::Body::empty())
                .expect("request"),
            StatusCode::UNAUTHORIZED,
        )
        .await;
    }

    /// Bytes no auditor response may ever contain.
    const CONTENT: &[u8] = b"confidential-object-content";

    /// Sends `GET path` as the auditor and returns the status and decoded body.
    async fn as_auditor(api: &axum::Router, path: &str) -> (StatusCode, serde_json::Value) {
        let response = call(api, signed("GET", path, AUDITOR_TOKEN, None)).await;
        let status = response.status();
        (status, json_body(response).await)
    }

    /// Asserts the role check refused `path` to the auditor, and that nothing of
    /// the object or a capability URL came back with the refusal.
    async fn refused_to_auditor(api: &axum::Router, path: &str) {
        let (status, body) = as_auditor(api, path).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {body}");
        // `FORBIDDEN` is the role check's code; a handler's own refusal carries
        // a different one, so this proves the request never reached a handler.
        assert_eq!(body["error"]["code"], "FORBIDDEN", "{path}: {body}");
        let rendered = body.to_string();
        assert!(
            !rendered.contains("confidential") && !rendered.contains("https://share.example/"),
            "{path} leaked content or a capability: {rendered}"
        );
    }

    /// Every entry in the auditor's table must be a real `GET` route that the
    /// auditor actually reaches. A misspelt template compiles; it would either
    /// silently take a permission away or name a route that does not exist.
    #[tokio::test]
    async fn every_auditor_route_is_a_registered_get_route_it_reaches() {
        let (_directory, api) = api().await;
        make_bucket(&api, "reports").await;
        put_object(&api, "reports", "plain.pdf", CONTENT).await;
        for template in AUDITOR_ROUTES {
            let path = template
                .replace("{bucket}", "reports")
                .replace("{*key}", "plain.pdf")
                .replace("{id}", "unknown")
                .replace("{node}", "unknown")
                .replace("{device}", "unknown");
            let (status, body) = as_auditor(&api, &path).await;
            assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{template}: {body}");
            assert_ne!(
                body["error"]["code"], "ROUTE_NOT_FOUND",
                "{template}: {body}"
            );
            assert_ne!(body["error"]["code"], "FORBIDDEN", "{template}: {body}");
        }
    }

    /// GHSA-r7pg-9xw7-3663. Bucket and object names are chosen by whoever
    /// stores the data. When the role check read the request path, an auditor
    /// could download any object whose bucket or key contained `/object-lock`,
    /// `/object-shares/` or `/object-embeds/`.
    #[tokio::test]
    async fn no_bucket_or_object_name_gives_an_auditor_content_or_a_capability() {
        let (_directory, api) = api().await;
        let objects = [
            ("reports", "plain.pdf"),
            ("reports", "object-lock-report.pdf"),
            ("reports", "archive/object-lock/report.pdf"),
            ("reports", "archive/object-shares/report.pdf"),
            ("reports", "archive/object-embeds/report.pdf"),
            ("object-lock-archive", "plain.pdf"),
            ("object-shares", "plain.pdf"),
            ("object-embeds", "plain.pdf"),
        ];
        for bucket in [
            "reports",
            "object-lock-archive",
            "object-shares",
            "object-embeds",
        ] {
            make_bucket(&api, bucket).await;
        }
        for (bucket, key) in objects {
            // An image, because only a type that is safe inline can be embedded.
            put_typed_object(&api, bucket, key, CONTENT, "image/png").await;
            let share = expect_status(
                &api,
                admin(
                    "POST",
                    &format!("/api/v1/buckets/{bucket}/object-shares/{key}"),
                    Some(json!({"label": "Review"})),
                ),
                StatusCode::CREATED,
            )
            .await;
            let embed = expect_status(
                &api,
                admin(
                    "POST",
                    &format!("/api/v1/buckets/{bucket}/object-embeds/{key}"),
                    Some(json!({"label": "Page", "allowed_origins": ["https://example.com"]})),
                ),
                StatusCode::CREATED,
            )
            .await;

            for path in [
                format!("/api/v1/buckets/{bucket}/object-content/{key}"),
                format!("/api/v1/buckets/{bucket}/object-preview/{key}"),
                format!("/api/v1/buckets/{bucket}/object/{key}"),
                format!("/api/v1/buckets/{bucket}/objects"),
                format!("/api/v1/buckets/{bucket}/object-versions"),
                format!("/api/v1/buckets/{bucket}/proof/{key}"),
                format!(
                    "/api/v1/shares/{}/url",
                    share["share"]["id"].as_str().expect("id")
                ),
                format!(
                    "/api/v1/embeds/{}/url",
                    embed["embed"]["id"].as_str().expect("id")
                ),
            ] {
                refused_to_auditor(&api, &path).await;
            }
        }
    }

    /// The fix must not cost an auditor what it is there to read: the trail, the
    /// retention report, and that a capability exists and what it grants.
    ///
    /// The object-lock routes are not here: on a bucket without Object Lock they
    /// answer with an error of their own, which says nothing about the role.
    /// `every_auditor_route_is_a_registered_get_route_it_reaches` shows the
    /// auditor gets past the role check on them.
    #[tokio::test]
    async fn an_auditor_still_reads_the_trail_retention_and_capability_metadata() {
        let (_directory, api) = api().await;
        make_bucket(&api, "reports").await;
        let key = "archive/object-shares/report.pdf";
        put_object(&api, "reports", key, CONTENT).await;
        let share = expect_status(
            &api,
            admin(
                "POST",
                &format!("/api/v1/buckets/reports/object-shares/{key}"),
                Some(json!({"label": "Review"})),
            ),
            StatusCode::CREATED,
        )
        .await;
        let share_id = share["share"]["id"].as_str().expect("id");

        for path in [
            "/api/v1/reports/retention".to_owned(),
            "/api/v1/audit/export?from=2000-01-01T00:00:00Z&to=2100-01-01T00:00:00Z".to_owned(),
            format!("/api/v1/buckets/reports/object-shares/{key}"),
            format!("/api/v1/shares/{share_id}"),
        ] {
            let (status, body) = as_auditor(&api, &path).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            let rendered = body.to_string();
            assert!(
                !rendered.contains("confidential") && !rendered.contains("https://share.example/"),
                "{path} leaked content or a capability: {rendered}"
            );
        }
    }
}
