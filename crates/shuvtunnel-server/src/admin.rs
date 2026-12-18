//! `/api/admin/*` on this server, behind the `ADMIN_TOKEN` bearer secret (404 without it):
//!
//! - `POST /api/admin/import[?force=1]`: imports an export file (a restore), refusing any record the server could
//!   not have written itself (`migration::check`)
//! - `POST /api/admin/export`: every record, in the same format, streamed a page at a time
//! - `POST /api/admin/stats`: tunnel, alarm and job counts, this machine's counters, and every machine's bridges
//! - `POST /api/admin/tunnel/<id>/lease`: rotates the attach token, sets a server-enforced lease TTL, closes stale
//!   bridges, and returns `{ id, hostname, token, leaseExpiresAt, certificateReady, certificate }`
//! - `POST /api/admin/tunnel/<id>/revoke`: revokes the lease, rotates `token_hash` to an unreturned value, and
//!   immediately disconnects all active bridges and open visitor streams

use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use hyper::{Response, StatusCode};
use serde_json::json;

use crate::http::{Admin, App, Body, json_response, percent_decode, response};
use crate::migration::{self, ExportFile};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LeaseRequest {
    ttl_ms: u64,
}

pub struct TokenAdmin {
    pub token_hash: String,
}

impl Admin for TokenAdmin {
    fn authorized(&self, token: &str) -> bool {
        !token.is_empty() && crate::crypto::token_matches(token, &self.token_hash)
    }

    fn handle(
        &self,
        app: Arc<App>,
        path: String,
        body: Bytes,
    ) -> BoxFuture<'static, Response<Body>> {
        async move {
            let service = &app.service;
            let (path, query) = path.split_once('?').unwrap_or((&path, ""));
            match path {
                "import" => {
                    let file: ExportFile = match serde_json::from_slice(&body) {
                        Ok(file) => file,
                        Err(error) => {
                            return json_response(
                                StatusCode::BAD_REQUEST,
                                &json!({ "error": error.to_string() }),
                            );
                        }
                    };
                    let force = query.split('&').any(|pair| pair == "force=1");
                    match migration::import(
                        &service.store,
                        &service.clock,
                        &service.domain.to_ascii_lowercase(),
                        file,
                        force,
                    )
                    .await
                    {
                        Ok(summary) => {
                            for id in &summary.ids {
                                service.invalidate(id).await;
                            }
                            json_response(StatusCode::OK, &summary)
                        }
                        Err(error) => json_response(
                            StatusCode::BAD_REQUEST,
                            &json!({ "error": format!("{error:#}") }),
                        ),
                    }
                }
                "export" => {
                    // Streamed as it is read, so neither PlanetScale's result limit nor Cloudflare's 100 s wait
                    // for a response applies to the whole table.
                    let chunks = migration::export(
                        service.store.clone(),
                        service.clock.clone(),
                        migration::EXPORT_PAGE,
                    );
                    let mut response = Response::new(crate::http::streamed(chunks));
                    response.headers_mut().insert(
                        hyper::header::CONTENT_TYPE,
                        hyper::header::HeaderValue::from_static("application/json"),
                    );
                    response
                }
                "stats" => match service.store.counts().await {
                    Ok(mut counts) => {
                        // This machine's counters (top level, as before, and under `machine`).
                        let stats = &app.stats;
                        counts["bridges_attached"] = service.bridge_count().into();
                        counts["tunnel_connections"] =
                            stats.tunnel_connections.load(Ordering::Relaxed).into();
                        if let Some(cluster) = service.cluster() {
                            counts["machine"] = json!({
                                "id": cluster.machine_id,
                                "region": cluster.region,
                                "address": cluster.address(),
                                "bridges_attached": service.bridge_count(),
                                "tunnel_connections": stats.tunnel_connections.load(Ordering::Relaxed),
                                "forwarded_out": stats.forwarded_out.load(Ordering::Relaxed),
                                "forwarded_in": stats.forwarded_in.load(Ordering::Relaxed),
                                "forward_failures": stats.forward_failures.load(Ordering::Relaxed),
                                // Grows with open connections and bridges only; anything else is a leak.
                                "tasks": tokio::runtime::Handle::current().metrics().num_alive_tasks(),
                                // Open file descriptors: sockets, the database pool, and a few files.
                                "fds": crate::net::open_fds(),
                            });
                            // Every machine and link, from the mesh.
                            counts["cluster"] = cluster.view();
                        }
                        json_response(StatusCode::OK, &counts)
                    }
                    Err(error) => json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &json!({ "error": format!("{error:#}") }),
                    ),
                },
                other => {
                    if let Some(rest) = other.strip_prefix("tunnel/") {
                        if let Some(raw_id) = rest.strip_suffix("/lease")
                            && !raw_id.is_empty()
                            && !raw_id.contains('/')
                        {
                            let id = percent_decode(raw_id);
                            let request: LeaseRequest =
                                match serde_json::from_slice::<LeaseRequest>(&body) {
                                Ok(request) if request.ttl_ms > 0 => request,
                                Ok(_) => {
                                    return json_response(
                                        StatusCode::BAD_REQUEST,
                                        &json!({ "error": "ttlMs must be greater than 0" }),
                                    );
                                }
                                Err(error) => {
                                    return json_response(
                                        StatusCode::BAD_REQUEST,
                                        &json!({ "error": error.to_string() }),
                                    );
                                }
                            };
                            return match service.lease_tunnel(&id, request.ttl_ms).await {
                                Ok(Some(grant)) => json_response(StatusCode::OK, &grant),
                                Ok(None) => json_response(
                                    StatusCode::NOT_FOUND,
                                    &json!({
                                        "_tag": "TunnelNotFoundError",
                                        "tunnelID": id,
                                        "message": "Tunnel not found"
                                    }),
                                ),
                                Err(error) => json_response(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    &json!({ "error": format!("{error:#}") }),
                                ),
                            };
                        }
                        if let Some(raw_id) = rest.strip_suffix("/revoke")
                            && !raw_id.is_empty()
                            && !raw_id.contains('/')
                        {
                            let id = percent_decode(raw_id);
                            return match service.revoke_lease(&id).await {
                                Ok(Some(revoked)) => json_response(StatusCode::OK, &revoked),
                                Ok(None) => json_response(
                                    StatusCode::NOT_FOUND,
                                    &json!({
                                        "_tag": "TunnelNotFoundError",
                                        "tunnelID": id,
                                        "message": "Tunnel not found"
                                    }),
                                ),
                                Err(error) => json_response(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    &json!({ "error": format!("{error:#}") }),
                                ),
                            };
                        }
                    }
                    response(StatusCode::NOT_FOUND)
                }
            }
        }
        .boxed()
    }
}
