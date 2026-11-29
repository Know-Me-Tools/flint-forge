//! `GET /<schema>/<table>` list-query handling: PostgREST-style filter/embed
//! parsing, range-header pagination, and the `Content-Range` response.
//!
//! Split out of `rest/mod.rs` to keep files under the 500-line limit.

use axum::{
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use forge_domain::is_safe_identifier;
use forge_identity::RlsContext;
use serde_json::Value;
use std::collections::HashMap;
use tracing::instrument;

use fdb_query::embed::{
    parse_embed_select, render_inner_guards, render_projection, resolve_embeds,
    route_embedded_param,
};
use fdb_query::{Order, QueryParam};

use crate::compilers::embed_schema::embed_schema_from_model;
use crate::compilers::filters::{cast_hints_for, parse_filter_tree, render_where_with_hints};

use super::{bad_request, internal_error, RestState};

/// Default page size when no `Range` header is supplied (PostgREST-style cap).
pub(super) const DEFAULT_LIMIT: i64 = 1000;

/// `GET /<schema>/<table>` — list rows under the caller's RLS context.
///
/// Query params are PostgREST-style filters (`?col=eq.value`) except for the
/// reserved keys in [`RESERVED_PARAMS`]. Pagination is driven by the `Range`
/// header (`rows=<start>-<end>`); a `Content-Range` header echoes the served
/// window and total. RLS is enforced by `executor.execute_raw`, which
/// `acquire(rls)`s a connection and issues the `SET LOCAL` GUCs before this
/// statement runs — the caller's `RlsContext` is threaded from the bearer
/// token verified upstream by `require_rls` (`fdb-gateway`).
///
/// SECURITY: schema, table, and every filter column pass through
/// [`is_safe_identifier`]; all values are bound as `$n`. No user-supplied
/// string is interpolated into SQL.
#[instrument(skip(state, rls, params, headers), fields(schema = %schema, table = %table))]
pub(super) async fn handle_list(
    state: RestState,
    rls: RlsContext,
    schema: String,
    table: String,
    params: HashMap<String, String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    if !is_safe_identifier(&schema) || !is_safe_identifier(&table) {
        return bad_request("invalid schema or table identifier");
    }

    // Resource embedding: parse the `select=` grammar (embeds + scalar columns) and
    // route embed-scoped params (`?child.col=…`, `order=child.col.dir`) onto the
    // matching embed. Non-embed params fall through to top-level filters.
    let embed_schema = embed_schema_from_model(&state.model);
    let hints = cast_hints_for(&state.model, &schema, &table);
    let inner = match build_inner_query(&schema, &table, &params, &embed_schema, &hints) {
        Ok(inner) => inner,
        Err(msg) => return bad_request(&msg),
    };

    let order = match top_level_order(&state, &schema, &table, inner.order.as_deref()) {
        Ok(order) => order,
        Err(message) => return bad_request(&message),
    };
    let (offset, limit) = parse_range(&headers);
    // LIMIT/OFFSET placeholders follow every bound param already threaded.
    // No explicit cast: Postgres infers `int8` for a bare `LIMIT $n OFFSET
    // $n` parameter on its own. Bind as `QueryParam::BigInt`, not `Text` — an
    // explicit `::bigint` cast here would make Postgres infer the
    // placeholder's type as `int8`, and `Text`'s client-side `ToSql::accepts`
    // does not include `INT8`, which fails to serialize before the query
    // ever reaches the server (discovered running this change's own
    // live-Postgres gate test — see `QueryParam::BigInt`'s doc comment).
    let limit_idx = inner.binds.len() + 1;
    let offset_idx = inner.binds.len() + 2;

    let sql = format!(
        "SELECT COALESCE(json_agg(t), '[]'::json) AS rows, \
                (SELECT count(*) FROM {schema}.{table}) AS total \
         FROM ({inner_sql} \
               {order} LIMIT ${limit_idx} OFFSET ${offset_idx}) t",
        inner_sql = inner.sql,
    );

    let mut binds = inner.binds;
    binds.push(QueryParam::BigInt(limit));
    binds.push(QueryParam::BigInt(offset));

    match state.executor.execute_raw(&sql, binds, &rls).await {
        Ok(rows) => match rows.into_iter().next() {
            Some(row) => list_response(&row, offset, limit),
            None => list_response(&serde_json::Map::new(), offset, limit),
        },
        Err(e) => {
            tracing::error!(error = %e, "handle_list query error");
            internal_error()
        }
    }
}

fn top_level_order(
    state: &RestState,
    schema: &str,
    table: &str,
    order: Option<&str>,
) -> Result<String, String> {
    let Some(raw) = order else {
        return Ok("ORDER BY 1".into());
    };
    let table = state
        .model
        .tables
        .iter()
        .find(|item| item.schema == schema && item.name == table)
        .ok_or("order requires a reflected table")?;
    for term in raw.split(',') {
        let column = term.trim().split('.').next().unwrap_or_default();
        if !table.columns.iter().any(|field| field.name == column) {
            return Err("order must name known columns on the requested table".into());
        }
    }
    Order::parse(raw)
        .map(|order| order.to_sql())
        .map_err(|error| error.to_string())
}

/// The inner `SELECT … FROM … WHERE …` (before the json_agg wrapper / ORDER / LIMIT),
/// with all bound params threaded in `$1..$n` textual order.
pub(super) struct InnerQuery {
    pub(super) sql: String,
    pub(super) binds: Vec<QueryParam>,
    order: Option<String>,
}

/// Build the inner list query, honoring PostgREST resource embedding.
///
/// Param order matches SQL text: projection embed params (SELECT clause) → WHERE
/// filter params → `!inner`/filter-by-embed EXISTS guard params. LIMIT/OFFSET are
/// appended by the caller after these.
///
/// When `select=` names no embeds, this is behaviorally identical to the previous
/// `SELECT * FROM <schema>.<table> <where>` (no alias, no subselects).
pub(super) fn build_inner_query(
    schema: &str,
    table: &str,
    params: &HashMap<String, String>,
    embed_schema: &fdb_query::embed::EmbedSchema,
    hints: &fdb_query::CastHints,
) -> Result<InnerQuery, String> {
    // Parse the select= grammar; route embed-scoped params onto their embeds.
    let mut embed_select = match params.get("select") {
        Some(raw) => parse_embed_select(raw).map_err(|e| e.to_string())?,
        None => parse_embed_select("").map_err(|e| e.to_string())?,
    };
    let mut order = None;
    for (key, value) in params {
        if key == "select" {
            continue;
        }
        let routed =
            route_embedded_param(&mut embed_select, key, value).map_err(|e| e.to_string())?;
        if key == "order" && !routed {
            order = Some(value.clone());
        }
    }

    // Top-level filters: every non-reserved, non-embed-routed param.
    let filter_tree =
        parse_filter_tree_excluding_embeds(params, &embed_select).map_err(|e| e.to_string())?;

    // No embeds → the simple, previously-shipped shape (no parent alias).
    if embed_select.embeds.is_empty() {
        let where_clause = render_where_with_hints(&filter_tree, 1, hints)?;
        let sql = format!("SELECT * FROM {schema}.{table} {}", where_clause.sql);
        return Ok(InnerQuery {
            sql,
            binds: where_clause.binds,
            order,
        });
    }

    // Embedded path: alias the parent so correlation predicates can reference it.
    let parent_alias = table.to_owned();
    let resolved = resolve_embeds(&embed_select, table, &parent_alias, embed_schema)
        .map_err(|e| e.to_string())?;

    // 1) Projection: `<alias>.*` plus embed subselects. Params start at $1.
    let base = fdb_query::Select::default(); // renders "*"
    let (embed_items_sql, proj_params, after_proj) =
        render_projection(&base, &resolved, 1).map_err(|e| e.to_string())?;
    // render_projection prepends the base ("*"); qualify it to the parent alias.
    let projection = embed_items_sql.replacen('*', &format!("{parent_alias}.*"), 1);

    // 2) Top-level WHERE, params continue after the projection params. `hints`
    // is the PARENT table's; embed-scoped child filters inside the projection
    // are cast separately by `render_projection`, which qualifies each embed's
    // own hints with its correlation alias (`fdb-query`'s `embed::render`).
    //
    // The `!inner` guards rendered at (3) are cast the same way, and do NOT
    // need hints threaded in from here: `render_inner_exists` builds its
    // predicate via `child_where`, which applies the embed's own
    // `ResolvedEmbed::cast_hints` (populated per child table by
    // `embed_schema_from_model`) qualified to the child alias. So
    // `?select=*,orders!inner(*)&orders.total=gt.100` binds `total` cast to its
    // reflected column type, not as bare text.
    let where_clause = render_where_with_hints(&filter_tree, after_proj, hints)?;
    let after_where = after_proj + where_clause.binds.len();

    // 3) !inner / filter-by-embed EXISTS guards, params continue after WHERE.
    let (guard_preds, guard_params, _) =
        render_inner_guards(&resolved, after_where).map_err(|e| e.to_string())?;

    // Assemble WHERE: filter clause AND guards.
    let mut where_terms: Vec<String> = Vec::new();
    if !where_clause.sql.is_empty() {
        // where_clause.sql includes the leading "WHERE "; strip it for composition.
        where_terms.push(where_clause.sql.trim_start_matches("WHERE ").to_owned());
    }
    where_terms.extend(guard_preds);
    let where_sql = if where_terms.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_terms.join(" AND "))
    };

    let sql = format!("SELECT {projection} FROM {schema}.{table} {parent_alias} {where_sql}");

    let mut binds = proj_params;
    binds.extend(where_clause.binds);
    binds.extend(guard_params);
    Ok(InnerQuery { sql, binds, order })
}

/// Build the top-level filter tree from params, skipping reserved keys and any
/// param that was routed onto an embed (dotted `child.col` / `order=child…`).
fn parse_filter_tree_excluding_embeds(
    params: &HashMap<String, String>,
    embed_select: &fdb_query::embed::EmbedSelect,
) -> Result<fdb_query::FilterTree, crate::compilers::filters::FilterError> {
    // A param is embed-routed when its key's head segment names one of the embeds.
    let embed_names: std::collections::HashSet<&str> = embed_select
        .embeds
        .iter()
        .map(|e| e.alias.as_deref().unwrap_or(&e.target))
        .collect();
    let top: HashMap<String, String> = params
        .iter()
        .filter(|(k, _)| {
            if k.as_str() == "order" {
                return false; // order handled within the query builder / embeds
            }
            match k.split_once('.') {
                Some((head, _)) => !embed_names.contains(head),
                None => true,
            }
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    parse_filter_tree(&top)
}

/// Parse a `Range: rows=<start>-<end>` header into `(offset, limit)`.
///
/// Missing/malformed headers fall back to `(0, DEFAULT_LIMIT)`. An open-ended
/// range (`rows=10-`) uses the default limit from `start`.
pub(super) fn parse_range(headers: &HeaderMap) -> (i64, i64) {
    let default = (0_i64, DEFAULT_LIMIT);
    let Some(val) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) else {
        return default;
    };
    let Some(spec) = val.trim().strip_prefix("rows=") else {
        return default;
    };
    let Some((start_s, end_s)) = spec.split_once('-') else {
        return default;
    };
    let Ok(start) = start_s.trim().parse::<i64>() else {
        return default;
    };
    if start < 0 {
        return default;
    }
    match end_s.trim().parse::<i64>() {
        Ok(end) if end >= start => (start, end - start + 1),
        _ => (start, DEFAULT_LIMIT),
    }
}

/// Build the `200 OK` list response with a `Content-Range` header.
fn list_response(
    row: &serde_json::Map<String, Value>,
    offset: i64,
    limit: i64,
) -> axum::response::Response {
    let rows: Value = row.get("rows").cloned().unwrap_or(Value::Array(vec![]));
    let total: i64 = row.get("total").and_then(Value::as_i64).unwrap_or(0);

    let count = rows.as_array().map_or(0, Vec::len) as i64;
    let start = offset;
    // `end` is the index of the last returned row (inclusive); -1 when empty.
    let end = if count == 0 { start } else { start + count - 1 };
    let content_range = format!("rows {start}-{end}/{total}");
    let _ = limit; // limit shaped the query; the window is described by count.

    (
        StatusCode::OK,
        [(header::CONTENT_RANGE, content_range)],
        Json(rows),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::{build_inner_query, embed_schema_from_model};
    use crate::model::{Column, DatabaseModel, ForeignKey, Table};
    use std::collections::HashMap;

    fn col(name: &str) -> Column {
        Column {
            name: name.into(),
            pg_type: "text".into(),
            nullable: true,
            default: None,
        }
    }

    /// customers 1—* orders (orders.customer_id -> customers.id).
    fn embed_model() -> DatabaseModel {
        DatabaseModel {
            tables: vec![
                Table {
                    schema: "public".into(),
                    name: "customers".into(),
                    columns: vec![col("id"), col("name")],
                    pk: vec!["id".into()],
                    fk: vec![],
                    rls_enabled: true,
                    rls_forced: true,
                    api_granted: false,
                    policy_count: 1,
                    vault_key: None,
                },
                Table {
                    schema: "public".into(),
                    name: "orders".into(),
                    columns: vec![col("id"), col("customer_id"), col("total")],
                    pk: vec!["id".into()],
                    fk: vec![ForeignKey {
                        from_col: "customer_id".into(),
                        to_schema: "public".into(),
                        to_table: "customers".into(),
                        to_col: "id".into(),
                    }],
                    rls_enabled: true,
                    rls_forced: true,
                    api_granted: false,
                    policy_count: 1,
                    vault_key: None,
                },
            ],
            functions: vec![],
            views: vec![],
            version: 1,
        }
    }

    fn params(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn no_embed_path_is_unchanged_simple_select() {
        let m = embed_model();
        let es = embed_schema_from_model(&m);
        let inner = build_inner_query(
            "public",
            "orders",
            &params(&[("total", "gte.100")]),
            &es,
            &fdb_query::CastHints::none(),
        )
        .expect("inner");
        assert_eq!(inner.sql, "SELECT * FROM public.orders WHERE total >= $1");
        assert_eq!(inner.binds.len(), 1);
    }

    #[test]
    fn embed_to_many_renders_correlated_subselect_aliased_parent() {
        let m = embed_model();
        let es = embed_schema_from_model(&m);
        // customers embedding their orders
        let inner = build_inner_query(
            "public",
            "customers",
            &params(&[("select", "*,orders(*)")]),
            &es,
            &fdb_query::CastHints::none(),
        )
        .expect("inner");
        // Parent star qualified to the alias; embed rendered as a subselect; aliased FROM.
        assert!(inner.sql.contains("customers.*"), "sql: {}", inner.sql);
        assert!(
            inner.sql.contains("FROM public.customers customers"),
            "sql: {}",
            inner.sql
        );
        assert!(
            inner.sql.contains("json_agg"),
            "to-many embed uses json_agg: {}",
            inner.sql
        );
    }

    #[test]
    fn embed_scoped_filter_is_bound_and_routed() {
        let m = embed_model();
        let es = embed_schema_from_model(&m);
        // Filter the embedded orders by total; value must be bound, not interpolated.
        let inner = build_inner_query(
            "public",
            "customers",
            &params(&[("select", "*,orders(*)"), ("orders.total", "gt.50")]),
            &es,
            &fdb_query::CastHints::none(),
        )
        .expect("inner");
        assert!(
            !inner.sql.contains("50"),
            "embed filter value must be bound: {}",
            inner.sql
        );
        assert!(!inner.binds.is_empty(), "embed filter contributes a bind");
    }

    #[test]
    fn unsafe_relation_in_embed_path_is_rejected() {
        let m = embed_model();
        let es = embed_schema_from_model(&m);
        // An unsafe parent table must be rejected by resolve_embeds validation.
        let r = build_inner_query(
            "public",
            "customers; DROP",
            &params(&[("select", "*,orders(*)")]),
            &es,
            &fdb_query::CastHints::none(),
        );
        assert!(r.is_err(), "unsafe parent table must error");
    }

    fn range_header(val: &str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert(axum::http::header::RANGE, val.parse().unwrap());
        h
    }

    #[test]
    fn parse_range_reads_closed_range() {
        use super::parse_range;
        // rows=0-9 → offset 0, limit 10
        assert_eq!(parse_range(&range_header("rows=0-9")), (0, 10));
        // rows=10-19 → offset 10, limit 10
        assert_eq!(parse_range(&range_header("rows=10-19")), (10, 10));
    }

    #[test]
    fn parse_range_defaults_when_absent_or_malformed() {
        use super::{parse_range, DEFAULT_LIMIT};
        use axum::http::HeaderMap;
        assert_eq!(parse_range(&HeaderMap::new()), (0, DEFAULT_LIMIT));
        assert_eq!(parse_range(&range_header("items=0-9")), (0, DEFAULT_LIMIT));
        assert_eq!(parse_range(&range_header("rows=abc")), (0, DEFAULT_LIMIT));
        // negative start is rejected
        assert_eq!(parse_range(&range_header("rows=-5-9")), (0, DEFAULT_LIMIT));
    }

    #[test]
    fn parse_range_open_ended_uses_default_limit() {
        use super::{parse_range, DEFAULT_LIMIT};
        // rows=20- → offset 20, default limit
        assert_eq!(parse_range(&range_header("rows=20-")), (20, DEFAULT_LIMIT));
    }
}
