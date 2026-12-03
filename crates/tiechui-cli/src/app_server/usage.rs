//! `usage/*`: host-scoped token, cache efficiency, and estimated cost snapshots.

use std::sync::Arc;

use serde_json::Value;
use tiechui_protocol::usage::UsageQueryParams;

use super::{Reply, Server, internal, parse, value};

pub(super) fn handles(method: &str) -> bool {
    matches!(method, "usage/snapshot" | "usage/refresh")
}

pub(super) async fn handle(server: &Arc<Server>, method: &str, params: Value) -> Reply {
    let query: UsageQueryParams = parse(params)?;
    let usage = server.usage.clone();
    let refresh = method == "usage/refresh";
    let snapshot = tokio::task::spawn_blocking(move || {
        if refresh {
            usage.refresh(query)
        } else {
            usage.snapshot(query)
        }
    })
    .await
    .map_err(internal)?;
    value(snapshot)
}
