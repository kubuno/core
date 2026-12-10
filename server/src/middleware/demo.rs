//! Demo mode: no external connection may be configured from a public demo.
//!
//! A public demo instance (`server.demo_mode = true`, env `KV__SERVER__DEMO_MODE`)
//! lets anyone create an account. Nothing a tester does there must reach a real
//! third party: no OAuth / LDAP identity provider, no outgoing mail relay, no
//! remote database, no remote storage mount, no module downloaded from outside.
//!
//! The rule is enforced HERE, server side, in one layer in front of the whole
//! router (the module proxy included for core-owned paths), so a route added
//! later in an admin sub-router is covered only if it matches [`is_blocked`].
//! The list is a deny-list on purpose: the demo still needs to read these
//! screens (an administrator should see them, greyed out).
//!
//! Modules receive the same switch as `KUBUNO_DEMO_MODE=1` and enforce their own
//! connectors; this layer never inspects module routes.

use axum::{
    body::Body,
    extract::Request,
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::state::AppState;

/// Message returned with every demo refusal (the UI shows it as is).
pub const DEMO_DISABLED_MESSAGE: &str = "Disabled in the demo";

/// Environment variable handed to every module process when demo mode is on.
pub const MODULE_ENV: &str = "KUBUNO_DEMO_MODE";

/// `true` when `method` + `path` is an operation the demo forbids.
///
/// `path` is the full request path (`/api/v1/admin/...`, `/internal/...`).
pub fn is_blocked(method: &Method, path: &str) -> bool {
    let read = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    let under = |prefix: &str| {
        path == prefix || path.strip_prefix(prefix).is_some_and(|r| r.starts_with('/'))
    };

    // Third-party identity: the redirect/callback pair of "sign in with ...".
    if under("/api/v1/auth/oauth") {
        return true;
    }
    // Linked accounts (signing in to another instance from this one).
    if path == "/api/v1/linked-account/login" && !read {
        return true;
    }
    // Marketplace: even listing reaches a remote catalogue.
    if under("/api/v1/admin/marketplace") {
        return true;
    }
    // Everything below is readable (to show the screens) but not writable or
    // triggerable.
    if read {
        return false;
    }
    const ADMIN_WRITE_BLOCKED: &[&str] = &[
        "/api/v1/admin/oauth-providers",   // OAuth / OIDC providers (and their test)
        "/api/v1/admin/ldap",              // LDAP / AD directories (test, sync)
        "/api/v1/admin/mail",              // outgoing relay settings + test
        "/api/v1/admin/network",           // TLS certificates, ACME (outbound CA calls)
        "/api/v1/admin/database",          // core database switch / migration / connections
        "/api/v1/admin/data-migration",    // import from another server
        "/api/v1/admin/subscription",      // support key registration
        "/api/v1/admin/backup",            // backup / restore (remote targets)
        "/api/v1/admin/domains",           // DNS verification lookups
    ];
    if ADMIN_WRITE_BLOCKED.iter().any(|p| under(p)) {
        return true;
    }
    // Per-module database (`/admin/modules/:id/database[/...]`).
    if let Some(rest) = path.strip_prefix("/api/v1/admin/modules/") {
        if rest.split('/').nth(1) == Some("database") {
            return true;
        }
    }
    // Remote storage mounts (SMB / WebDAV / SFTP / S3 ...) driven by modules
    // through the internal API.
    if under("/internal/storage/mounts") || under("/internal/storage/smb-shares") {
        return true;
    }
    false
}

/// Layer: answers `403` with a stable code when the demo forbids the request.
/// A no-op when demo mode is off.
pub async fn demo_guard(state: AppState, req: Request<Body>, next: Next) -> Response {
    if state.settings.server.demo_mode && is_blocked(req.method(), req.uri().path()) {
        tracing::info!(
            method = %req.method(),
            path = %req.uri().path(),
            "Demo mode: request refused"
        );
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "error": "DEMO_DISABLED",
                "message": DEMO_DISABLED_MESSAGE,
            })),
        )
            .into_response();
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_connections_are_refused() {
        for (m, p) in [
            (Method::POST, "/api/v1/admin/oauth-providers"),
            (Method::PATCH, "/api/v1/admin/oauth-providers/abc"),
            (Method::POST, "/api/v1/admin/oauth-providers/abc/test"),
            (Method::POST, "/api/v1/admin/ldap/directories/1/sync"),
            (Method::PATCH, "/api/v1/admin/mail/settings"),
            (Method::POST, "/api/v1/admin/mail/test"),
            (Method::POST, "/api/v1/admin/network/acme/request"),
            (Method::GET, "/api/v1/admin/marketplace"),
            (Method::POST, "/api/v1/admin/marketplace/mail/install"),
            (Method::POST, "/api/v1/admin/database/connections"),
            (Method::POST, "/api/v1/admin/modules/mail/database/test"),
            (Method::POST, "/api/v1/admin/data-migration/probe"),
            (Method::GET, "/api/v1/auth/oauth/github"),
            (Method::POST, "/api/v1/linked-account/login"),
            (Method::POST, "/internal/storage/mounts/u1"),
            (Method::POST, "/internal/storage/mounts/u1/m1/test"),
            (Method::POST, "/internal/storage/smb-shares/u1"),
        ] {
            assert!(is_blocked(&m, p), "{m} {p} should be refused");
        }
    }

    #[test]
    fn ordinary_routes_stay_open() {
        for (m, p) in [
            (Method::GET, "/api/v1/admin/oauth-providers"),
            (Method::GET, "/api/v1/admin/mail/settings"),
            (Method::GET, "/api/v1/admin/users"),
            (Method::POST, "/api/v1/admin/users"),
            (Method::PATCH, "/api/v1/admin/modules/mail"),
            (Method::GET, "/api/v1/admin/modules/mail/database"),
            (Method::POST, "/api/v1/mail/accounts"),
            (Method::GET, "/internal/storage/mounts/u1"),
            (Method::POST, "/api/v1/auth/login"),
            (Method::GET, "/api/v1/auth/providers"),
            (Method::GET, "/api/v1/config"),
            // A prefix match must not catch a sibling name.
            (Method::POST, "/api/v1/admin/mailbox"),
        ] {
            assert!(!is_blocked(&m, p), "{m} {p} should stay open");
        }
    }
}
