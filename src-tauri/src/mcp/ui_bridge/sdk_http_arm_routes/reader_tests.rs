//! The reader, the forwarder check and the matcher on fixtures.

use super::checks::forwarder_problems;
use super::entry_points::{EntryPoint, ENTRY_POINTS, SDK_CLIENT};
use super::reader::read_source;
use super::site::Outcome;
use super::syntax::fn_defs;
use super::SdkRoute;
use super::{http_call, prefilter, sdk_route_for};
use std::collections::BTreeMap;

/// Every shape the reader reads, and the ones it must refuse. Labelled as
/// `sdk_client.rs`, the file `append_tab_id_query` is a wrapper in.
const SHAPES: &str = r#"
use crate::mcp::sdk_client::{dispatch_app_request as dar, sdk_request};
#[cfg(test)]
use crate::mcp::sdk_client::dispatch_app_request as test_only_alias;
pub async fn sdk_request(state: &Arc<ApiState>, method: Method, path: &str, body: Option<Value>) -> R {
    state.app_dispatcher.dispatch_active_http(&state.sdk_connection, method, path, body).await
}
async fn literal(State(state): State<S>) -> J {
    // dispatch_app_request(&state, "inAComment", json!({}), Method::GET, "/commented", None)
    let _ = "dispatch_app_request(&state, \"inAString\", x, Method::GET, \"/s\", None)";
    dispatch_app_request(&state, "literalAction", json!({}), Method::POST, "/control/literal", Some(body)).await
}
async fn formatted(Path(id): Path<String>) -> J {
    dispatch_app_request_typed(
        &state,
        "formattedAction",
        json!({ "id": id }),
        reqwest::Method::GET,
        &format!("/control/element/{}/state", id),
        None,
    )
    .await
}
async fn let_bound(Path(id): Path<String>) -> J {
    let mut path = format!("/control/element/{id}/history");
    if !qs.is_empty() {
        path = format!("{}?{}", path, qs.join("&"));
    }
    path.push_str("?limit=1");
    path += "?x=1";
    dispatch_app_request(&state, "letAction", json!({}), Method::GET, &path, None).await
}
async fn branched() -> J {
    let path = if let Some(r) = query.get("recency") {
        format!("/control/snapshot?recency={}", r)
    } else {
        "/control/snapshot".to_string()
    };
    sdk_request(&state, Method::GET, &path, None).await
}
async fn matched(kind: Kind) -> J {
    let path = match kind {
        Kind::A => "/control/a",
        Kind::B => String::from("/control/b"),
    };
    sdk_request(&state, Method::GET, path, None).await
}
async fn by_id() -> J {
    dispatch_app_request_by_id(&state, app_id, "byIdAction", json!({}), Method::DELETE, "/annotations/x", None).await
}
async fn tab_wrapped(Path(id): Path<String>) -> J {
    let path = append_tab_id_query(&format!("/control/element/{}/action", id), tab);
    dispatch_app_request(&state, "executeElementAction", json!({}), Method::POST, &path, None).await
}
async fn unlisted_wrapper(Path(id): Path<String>) -> J {
    let path = rewrite_path(&format!("/control/element/{}/action", id), tab);
    dispatch_app_request(&state, "executeElementAction", json!({}), Method::POST, &path, None).await
}
async fn media(d: &AppDispatcher, c: &Conn) -> J {
    sdk_media_override_dispatch(d, c, "mediaOverride", Method::POST, payloads).await
}
async fn trait_transport(sdk_conn: &dyn SdkTransport) -> J {
    sdk_conn.sdk_request(reqwest::Method::GET, "/control/snapshot", None).await
}
async fn by_registry(dispatcher: &AppDispatcher) -> J {
    relay.dispatch("app", "snap", json!({})).await;
    dispatcher.dispatch(app_id, "getControlSnapshot", Method::GET, "/control/snapshot", payload).await
}
async fn ws_only() -> J {
    try_ws_dispatch(&state, "getControlSnapshot", json!({})).await
}
async fn in_macro() -> J {
    tokio::join!(sdk_request(&state, Method::GET, "/control/joined", None), other())
}
async fn in_unparseable_macro() -> J {
    tokio::select! { r = sdk_request(&state, Method::GET, "/control/selected", None) => r, }
}
async fn as_value() -> J {
    let f = dispatch_app_request;
    f(&state, "x", json!({}), Method::GET, "/control/x", None).await
}
async fn method_param(method: Method) -> J {
    dispatcher.dispatch_active(conn, "a", method, "/control/x", payloads).await
}
async fn computed_path() -> J {
    let path = compute();
    sdk_request(&state, Method::GET, &path, None).await
}
async fn half_branch() -> J {
    let path = if q { "/control/a".to_string() } else { other() };
    sdk_request(&state, Method::GET, &path, None).await
}
async fn rewritten() -> J {
    let mut path = "/control/a".to_string();
    path = other();
    sdk_request(&state, Method::GET, &path, None).await
}
async fn inner_shadow_does_not_leak() -> J {
    let path = "/control/outer".to_string();
    {
        let path = other();
        let _ = path;
    }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn inner_shadow_at_the_site() -> J {
    let path = "/control/outer";
    if q {
        let path = other();
        sdk_request(&state, Method::GET, path, None).await;
    }
}
async fn shadowed_mutation_is_not_ours() -> J {
    let mut path = "/control/outer".to_string();
    {
        let mut path = String::new();
        path.push_str("/elsewhere");
    }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn written(id: &str) -> J {
    let mut path = String::from("/control/a");
    write!(path, "/{}", id).unwrap();
    sdk_request(&state, Method::GET, &path, None).await
}
async fn lent_mutably() -> J {
    let mut path = "/control/a".to_string();
    extend_path(&mut path);
    sdk_request(&state, Method::GET, &path, None).await
}
async fn segment_pushed() -> J {
    let mut path = "/control/a".to_string();
    path.push_str("/b");
    sdk_request(&state, Method::GET, &path, None).await
}
async fn param_shadowed_by_if_let(path: &str) -> J {
    if let Some(path) = other() {
        sdk_request(&state, Method::GET, path, None).await;
    }
}
async fn closure_param(path: &str) -> J {
    run(|path| sdk_request(&state, Method::GET, path, None))
}
async fn ufcs(d: &AppDispatcher) -> J {
    AppDispatcher::dispatch(d, app_id, "getControlSnapshot", Method::GET, "/control/snapshot", payload).await
}
async fn other_types_associated_fn(n: Node) -> J {
    Self::dispatch(n, pattern, params, adapter).await
}
async fn qself(d: &AppDispatcher) -> J {
    <AppDispatcher as Dispatch>::dispatch_active(d, conn, "a", Method::GET, "/control/x", p).await
}
async fn reassigned_under_if_let_shadow(over: Option<String>) -> J {
    let base = "/control/a";
    let mut path = base.to_string();
    if let Some(base) = over {
        path = base.to_string();
    }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn reassigned_under_block_local_shadow(q: bool) -> J {
    let base = "/control/a";
    let mut path = base.to_string();
    if q {
        let base = other();
        path = base;
    }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn reassigned_from_unshadowed_local(q: bool) -> J {
    let base = "/control/a";
    let mut path = "/control/b".to_string();
    if q {
        path = base.to_string();
    }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn write_str_on_it() -> J {
    let mut path = "/control/a".to_string();
    path.write_str("/b").unwrap();
    sdk_request(&state, Method::GET, &path, None).await
}
async fn only_read_by_methods(q: bool) -> J {
    let mut path = "/control/a".to_string();
    if path.ends_with("/a") && !path.is_empty() && q {
        path = "/control/b".to_string();
    }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn named_argument() -> J {
    let p = "/control/local";
    sdk_request(&state, Method::GET, &format!("{p}?x=1", p = "/control/named"), None).await
}
async fn captured_argument() -> J {
    let p = "/control/local";
    sdk_request(&state, Method::GET, &format!("{p}?x=1"), None).await
}
async fn indexed_argument() -> J {
    sdk_request(&state, Method::GET, &format!("{1}?q={0}", "x", "/control/indexed"), None).await
}
async fn spec_on_leading_path(p: &str) -> J {
    sdk_request(&state, Method::GET, &format!("{:?}?x=1", p), None).await
}
async fn spec_on_trailing_query() -> J {
    sdk_request(&state, Method::GET, &format!("/control/snapshot{:?}", "?a=1"), None).await
}
async fn adjacent_placeholders(a: &str, b: &str) -> J {
    sdk_request(&state, Method::GET, &format!("/control/{}{}", a, b), None).await
}
async fn placeholder_glued_to_text(a: &str) -> J {
    sdk_request(&state, Method::GET, &format!("/control/{}.json", a), None).await
}
async fn trailing_query(q: &str) -> J {
    let qs = if q.is_empty() { String::new() } else { format!("?q={}", q) };
    sdk_request(&state, Method::GET, &format!("/control/snapshot{}", qs), None).await
}
async fn trailing_query_literal() -> J {
    sdk_request(&state, Method::GET, &format!("/control/snap{}", "?a=1"), None).await
}
async fn trailing_not_a_query() -> J {
    let tail = other();
    sdk_request(&state, Method::GET, &format!("/control/snapshot{}", tail), None).await
}
async fn module_qualified_free(state: S) -> J {
    super::sdk_request(&state, Method::GET, "/control/x", None).await
}
async fn crate_qualified_free(state: S) -> J {
    crate::mcp::sdk_client::sdk_request(&state, Method::GET, "/control/y", None).await
}
async fn trailing_ampersand_is_not_a_query() -> J {
    sdk_request(&state, Method::GET, &format!("/control/snapshot{}", "&a=1"), None).await
}
async fn leading_placeholder_then_ampersand() -> J {
    sdk_request(&state, Method::GET, &format!("{}&a=1", "/control/a"), None).await
}
async fn appended_ampersand_without_question() -> J {
    let mut path = "/control/a".to_string();
    path.push_str("&b=2");
    sdk_request(&state, Method::GET, &path, None).await
}
async fn add_assigned_ampersand_without_question() -> J {
    let mut path = String::from("/control/a");
    path += "&b=2";
    sdk_request(&state, Method::GET, &path, None).await
}
async fn reassigned_then_continued_query(qs: Vec<String>) -> J {
    let mut path = "/control/a?v=1".to_string();
    if !qs.is_empty() {
        path = format!("/control/a?{}", qs.join("&"));
    }
    path.push_str("&limit=1");
    sdk_request(&state, Method::GET, &path, None).await
}
async fn appended_ampersand_after_question() -> J {
    let mut path = "/control/a?x=1".to_string();
    path.push_str("&b=2");
    sdk_request(&state, Method::GET, &path, None).await
}
async fn query_local_continued_without_question() -> J {
    let mut qs = String::new();
    qs.push_str("&a=1");
    sdk_request(&state, Method::GET, &format!("/control/snapshot{}", qs), None).await
}
async fn destructured_tuple() -> J {
    let mut path = "/control/a".to_string();
    let n;
    (path, n) = ("/control/b".to_string(), 1);
    sdk_request(&state, Method::GET, &path, None).await
}
async fn let_ref_mut() -> J {
    let mut path = "/control/a".to_string();
    let ref mut r = path;
    r.push_str("/b");
    sdk_request(&state, Method::GET, &path, None).await
}
async fn match_ref_mut() -> J {
    let mut path = "/control/a".to_string();
    match path {
        ref mut r => r.push_str("/b"),
    }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn method_entry_as_value(d: &AppDispatcher) -> J {
    let f = AppDispatcher::dispatch_active;
    f(d, conn, "a", Method::GET, "/control/x", p).await
}
async fn method_entry_mapped(ts: Vec<T>) -> J {
    ts.iter().map(Self::sdk_request).collect()
}
async fn method_entry_parenthesized(d: &AppDispatcher) -> J {
    (AppDispatcher::dispatch)(d, app_id, "a", Method::GET, "/control/x", p).await
}
async fn whole_segment_query(q: &str) -> J {
    let qs = if q.is_empty() { String::new() } else { format!("?q={}", q) };
    sdk_request(&state, Method::GET, &format!("/control/element/{}", qs), None).await
}
async fn whole_segment_empty() -> J {
    sdk_request(&state, Method::GET, &format!("/control/element/{}/state", String::new()), None).await
}
async fn whole_segment_slash() -> J {
    sdk_request(&state, Method::GET, &format!("/control/element/{}", "a/b"), None).await
}
async fn trailing_shape_with_empty_segment() -> J {
    sdk_request(&state, Method::GET, &format!("/control/element/{}/state{}", "", "?a=1"), None).await
}
async fn precision_star(id: &str) -> J {
    sdk_request(&state, Method::GET, &format!("/control/element/{:.*}/state{}", 2, "", id), None).await
}
async fn amp_mut_index() -> J {
    let mut path = "/control/a".to_string();
    grow(&mut path[..]);
    sdk_request(&state, Method::GET, &path, None).await
}
async fn index_method() -> J {
    let mut path = "/control/a".to_string();
    path[..].make_ascii_lowercase();
    sdk_request(&state, Method::GET, &path, None).await
}
async fn deref_method() -> J {
    let mut path = "/control/a".to_string();
    (*path).make_ascii_uppercase();
    sdk_request(&state, Method::GET, &path, None).await
}
async fn assigned_through_deref() -> J {
    let mut path = "/control/a".to_string();
    *path = "/control/b".to_string();
    sdk_request(&state, Method::GET, &path, None).await
}
async fn add_assigned_through_deref() -> J {
    let mut path = "/control/a".to_string();
    *path += "/b";
    sdk_request(&state, Method::GET, &path, None).await
}
async fn map_keyed_by_it(stats: S) -> J {
    let mut path = "/control/a".to_string();
    *stats.entry(path.clone()).or_default() = now;
    sdk_request(&state, Method::GET, &path, None).await
}
async fn if_let_ref_mut() -> J {
    let mut path = "/control/a".to_string();
    if let ref mut r = path { r.push_str("/b"); }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn while_let_ref_mut() -> J {
    let mut path = "/control/a".to_string();
    while let ref mut r = path { r.push_str("/b"); break; }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn user_macro_argument() -> J {
    let mut path = "/control/a".to_string();
    append_segment!(path, "b");
    sdk_request(&state, Method::GET, &path, None).await
}
async fn user_macro_named_argument() -> J {
    let mut path = "/control/a".to_string();
    append_segment!(target = path, "b");
    sdk_request(&state, Method::GET, &path, None).await
}
async fn reading_macro_argument() -> J {
    let mut path = "/control/a".to_string();
    tracing::debug!("{}", path);
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_push_str(tick: I) -> J {
    let mut path = "/control/a".to_string();
    tokio::select! { _ = tick.tick() => { path.push_str("/b"); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_ref_mut(tick: I) -> J {
    let mut path = "/control/a".to_string();
    tokio::select! { _ = tick.tick() => { let ref mut r = path; r.push_str("/b"); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_destructuring(tick: I) -> J {
    let mut path = "/control/a".to_string();
    let n;
    tokio::select! { _ = tick.tick() => { (path, n) = ("/control/b".to_string(), 1); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_write(tick: I, id: &str) -> J {
    let mut path = String::from("/control/snapshot");
    tokio::select! { _ = tick.tick() => { write!(path, "/{}", id).ok(); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_assign(tick: I) -> J {
    let mut path = "/control/a".to_string();
    tokio::select! { _ = tick.tick() => { path = other(); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_add_assign(tick: I) -> J {
    let mut path = "/control/a".to_string();
    tokio::select! { _ = tick.tick() => { path += "/b"; } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_amp_mut(tick: I) -> J {
    let mut path = "/control/a".to_string();
    tokio::select! { _ = tick.tick() => { grow(&mut path); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_amp_mut_deref(tick: I) -> J {
    let mut path = "/control/a".to_string();
    tokio::select! { _ = tick.tick() => { grow(&mut *path); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_index_method(tick: I) -> J {
    let mut path = "/control/a".to_string();
    tokio::select! { _ = tick.tick() => { path[..].make_ascii_lowercase(); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_deref_method(tick: I) -> J {
    let mut path = "/control/a".to_string();
    tokio::select! { _ = tick.tick() => { (*path).make_ascii_uppercase(); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_call_on_it(tick: I) -> J {
    let mut path = "/control/a";
    tokio::select! { _ = tick.tick() => { describe(path).ok(); } }
    sdk_request(&state, Method::GET, &path, None).await
}
async fn select_match_arm_named_like_it(rx: R) -> J {
    let mut path = "/control/a".to_string();
    tokio::select! { v = rx.recv() => match v { path => drop(path) } }
    sdk_request(&state, Method::GET, &path, None).await
}
#[cfg(test)]
mod tests {
    async fn t() { sdk_request(&state, Method::GET, "/test-only", None).await; }
}
#[test]
fn a_test() { sdk_request(&state, Method::GET, "/test-fn", None); }
#[tokio::test]
async fn a_tokio_test() { sdk_request(&state, Method::GET, "/tokio-test", None).await; }
#[cfg(all(test, feature = "x"))]
fn all_test() { sdk_request(&state, Method::GET, "/all-test", None); }
#[cfg(any(test, feature = "x"))]
fn any_test() { sdk_request(&state, Method::GET, "/control/any-test", None); }
"#;

fn outcome_text(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Forwarder => "forwarder".to_string(),
        Outcome::Unreadable(_) => "unreadable".to_string(),
        Outcome::Sends(sends) => sends
            .iter()
            .map(|x| {
                format!(
                    "{} {} {}",
                    x.method,
                    x.path,
                    x.action.as_deref().unwrap_or("-")
                )
            })
            .collect::<Vec<_>>()
            .join(" | "),
    }
}

#[test]
fn reader_reads_each_path_shape() {
    let read = read_source(SDK_CLIENT, SHAPES).expect("the fixture parses");
    let got: Vec<(&str, &str, String)> = read
        .sites
        .iter()
        .map(|s| (s.func.as_str(), s.callee, outcome_text(&s.outcome)))
        .collect();
    let sends =
        |func: &'static str, callee: &'static str, what: &str| (func, callee, what.to_string());
    let want: Vec<(&str, &str, String)> = vec![
        // `dispatch_app_request as dar`: calls through `dar` are not read.
        sends("", "dispatch_app_request", "unreadable"),
        sends("sdk_request", "dispatch_active_http", "forwarder"),
        sends(
            "literal",
            "dispatch_app_request",
            "POST /control/literal literalAction",
        ),
        sends(
            "formatted",
            "dispatch_app_request_typed",
            "GET /control/element/{}/state formattedAction",
        ),
        sends(
            "let_bound",
            "dispatch_app_request",
            "GET /control/element/{}/history letAction",
        ),
        sends("branched", "sdk_request", "GET /control/snapshot -"),
        sends(
            "matched",
            "sdk_request",
            "GET /control/a - | GET /control/b -",
        ),
        sends(
            "by_id",
            "dispatch_app_request_by_id",
            "DELETE /annotations/x byIdAction",
        ),
        sends(
            "tab_wrapped",
            "dispatch_app_request",
            "POST /control/element/{}/action executeElementAction",
        ),
        sends("unlisted_wrapper", "dispatch_app_request", "unreadable"),
        sends(
            "media",
            "sdk_media_override_dispatch",
            "POST /control/media/override mediaOverride",
        ),
        sends("trait_transport", "sdk_request", "GET /control/snapshot -"),
        sends(
            "by_registry",
            "dispatch",
            "GET /control/snapshot getControlSnapshot",
        ),
        sends("in_macro", "sdk_request", "GET /control/joined -"),
        sends("in_unparseable_macro", "sdk_request", "unreadable"),
        sends("as_value", "dispatch_app_request", "unreadable"),
        sends("method_param", "dispatch_active", "forwarder"),
        sends("computed_path", "sdk_request", "unreadable"),
        sends("half_branch", "sdk_request", "unreadable"),
        sends("rewritten", "sdk_request", "unreadable"),
        sends(
            "inner_shadow_does_not_leak",
            "sdk_request",
            "GET /control/outer -",
        ),
        sends("inner_shadow_at_the_site", "sdk_request", "unreadable"),
        sends(
            "shadowed_mutation_is_not_ours",
            "sdk_request",
            "GET /control/outer -",
        ),
        sends("written", "sdk_request", "unreadable"),
        sends("lent_mutably", "sdk_request", "unreadable"),
        sends("segment_pushed", "sdk_request", "unreadable"),
        sends("param_shadowed_by_if_let", "sdk_request", "unreadable"),
        sends("closure_param", "sdk_request", "unreadable"),
        sends("ufcs", "dispatch", "unreadable"),
        sends("qself", "dispatch_active", "unreadable"),
        sends(
            "reassigned_under_if_let_shadow",
            "sdk_request",
            "unreadable",
        ),
        sends(
            "reassigned_under_block_local_shadow",
            "sdk_request",
            "unreadable",
        ),
        sends(
            "reassigned_from_unshadowed_local",
            "sdk_request",
            "GET /control/a - | GET /control/b -",
        ),
        sends("write_str_on_it", "sdk_request", "unreadable"),
        sends(
            "only_read_by_methods",
            "sdk_request",
            "GET /control/a - | GET /control/b -",
        ),
        sends("named_argument", "sdk_request", "GET /control/named -"),
        sends("captured_argument", "sdk_request", "GET /control/local -"),
        sends("indexed_argument", "sdk_request", "GET /control/indexed -"),
        sends("spec_on_leading_path", "sdk_request", "unreadable"),
        sends("spec_on_trailing_query", "sdk_request", "unreadable"),
        sends("adjacent_placeholders", "sdk_request", "unreadable"),
        sends("placeholder_glued_to_text", "sdk_request", "unreadable"),
        sends("trailing_query", "sdk_request", "GET /control/snapshot -"),
        sends(
            "trailing_query_literal",
            "sdk_request",
            "GET /control/snap -",
        ),
        sends("trailing_not_a_query", "sdk_request", "unreadable"),
        sends("module_qualified_free", "sdk_request", "GET /control/x -"),
        sends("crate_qualified_free", "sdk_request", "GET /control/y -"),
        sends(
            "trailing_ampersand_is_not_a_query",
            "sdk_request",
            "unreadable",
        ),
        sends(
            "leading_placeholder_then_ampersand",
            "sdk_request",
            "unreadable",
        ),
        sends(
            "appended_ampersand_without_question",
            "sdk_request",
            "unreadable",
        ),
        sends(
            "add_assigned_ampersand_without_question",
            "sdk_request",
            "unreadable",
        ),
        sends(
            "reassigned_then_continued_query",
            "sdk_request",
            "unreadable",
        ),
        sends(
            "appended_ampersand_after_question",
            "sdk_request",
            "GET /control/a -",
        ),
        sends(
            "query_local_continued_without_question",
            "sdk_request",
            "unreadable",
        ),
        sends("destructured_tuple", "sdk_request", "unreadable"),
        sends("let_ref_mut", "sdk_request", "unreadable"),
        sends("match_ref_mut", "sdk_request", "unreadable"),
        sends("method_entry_as_value", "dispatch_active", "unreadable"),
        sends("method_entry_mapped", "sdk_request", "unreadable"),
        sends("method_entry_parenthesized", "dispatch", "unreadable"),
        sends("whole_segment_query", "sdk_request", "unreadable"),
        sends("whole_segment_empty", "sdk_request", "unreadable"),
        sends("whole_segment_slash", "sdk_request", "unreadable"),
        sends(
            "trailing_shape_with_empty_segment",
            "sdk_request",
            "unreadable",
        ),
        sends("precision_star", "sdk_request", "unreadable"),
        sends("amp_mut_index", "sdk_request", "unreadable"),
        sends("index_method", "sdk_request", "unreadable"),
        sends("deref_method", "sdk_request", "unreadable"),
        sends("assigned_through_deref", "sdk_request", "unreadable"),
        sends("add_assigned_through_deref", "sdk_request", "unreadable"),
        sends("map_keyed_by_it", "sdk_request", "GET /control/a -"),
        sends("if_let_ref_mut", "sdk_request", "unreadable"),
        sends("while_let_ref_mut", "sdk_request", "unreadable"),
        sends("user_macro_argument", "sdk_request", "unreadable"),
        sends("user_macro_named_argument", "sdk_request", "unreadable"),
        sends("reading_macro_argument", "sdk_request", "GET /control/a -"),
        sends("select_push_str", "sdk_request", "unreadable"),
        sends("select_ref_mut", "sdk_request", "unreadable"),
        sends("select_destructuring", "sdk_request", "unreadable"),
        sends("select_write", "sdk_request", "unreadable"),
        sends("select_assign", "sdk_request", "unreadable"),
        sends("select_add_assign", "sdk_request", "unreadable"),
        sends("select_amp_mut", "sdk_request", "unreadable"),
        sends("select_amp_mut_deref", "sdk_request", "unreadable"),
        sends("select_index_method", "sdk_request", "unreadable"),
        sends("select_deref_method", "sdk_request", "unreadable"),
        sends("select_call_on_it", "sdk_request", "GET /control/a -"),
        sends(
            "select_match_arm_named_like_it",
            "sdk_request",
            "GET /control/a -",
        ),
        sends("any_test", "sdk_request", "GET /control/any-test -"),
    ];
    assert_eq!(got, want);
    assert_eq!(read.ws_only.len(), 1, "{:?}", read.ws_only);
    // The same wrapper call in a file that does not define it is not that wrapper.
    let elsewhere = read_source("mcp/other.rs", SHAPES).expect("the fixture parses");
    let tab = elsewhere
        .sites
        .iter()
        .find(|s| s.func == "tab_wrapped")
        .expect("the site is read");
    assert!(matches!(tab.outcome, Outcome::Unreadable(_)), "{tab:?}");
}

/// Forwarding entry points, one right and three wrong ways.
const FORWARDERS: &str = r#"
pub async fn sdk_request(state: &S, method: Method, path: &str, body: Option<Value>) -> R {
    state.app_dispatcher.dispatch_active_http(&state.sdk_connection, method, path, body.unwrap_or(Value::Null)).await
}
pub async fn dispatch_app_request(state: &S, ws_payload: Value, action: &str, http_method: Method, http_path: &str, http_body: Option<Value>) -> R {
    dispatch_active_tagged(&state.c, &state.d, action, ws_payload, http_method, http_path, http_body).await
}
async fn sdk_media_override_dispatch(dispatcher: &D, sdk_connection: &C, action: &str, method: Method, payloads: P) -> V {
    dispatcher.dispatch_active(sdk_connection, action, method, "/control/media/other", payloads).await
}
async fn stray(state: &S, path: &str) -> R {
    sdk_request(state, Method::GET, path, None).await
}
"#;

#[test]
fn forwarders_are_checked_exactly() {
    let sites = read_source(SDK_CLIENT, FORWARDERS)
        .expect("the fixture parses")
        .sites;
    let defs = BTreeMap::from([(
        SDK_CLIENT.to_string(),
        fn_defs(FORWARDERS).expect("the fixture parses"),
    )]);
    let in_scope = [
        "sdk_request",
        "dispatch_app_request",
        "sdk_media_override_dispatch",
        "dispatch_active",
        "dispatch_active_http",
    ];
    let entry_points: Vec<EntryPoint> = ENTRY_POINTS
        .iter()
        .filter(|e| in_scope.contains(&e.callee))
        .copied()
        .collect();
    let problems = forwarder_problems(&sites, &defs, &entry_points);
    let expect = [
        // its action is parameter 2, ENTRY_POINTS says 1
        ("dispatch_app_request", "action"),
        // its fixed path is not the one ENTRY_POINTS states
        ("sdk_media_override_dispatch", "path"),
        // forwards without being an entry point
        ("stray", "not in ENTRY_POINTS"),
    ];
    assert_eq!(problems.len(), expect.len(), "{problems:#?}");
    for (func, says) in expect {
        assert!(
            problems
                .iter()
                .any(|p| p.contains(func) && p.contains(says)),
            "no problem names {func} / {says}: {problems:#?}"
        );
    }
}

#[test]
fn matching_is_find_routes() {
    let route = |method: &str, path: &str, handler: &str| SdkRoute {
        method: method.to_string(),
        path: path.to_string(),
        handler: Some(handler.to_string()),
    };
    let routes = vec![
        route("GET", "/control/element/:id/state", "getElementState"),
        route("GET", "/control/element/snapshot/state", "shadowed"),
        route("GET", "/control/element/:id", "getElement"),
        route("POST", "/control/find", "find"),
    ];
    let hit = |m: &str, p: &str| sdk_route_for(&routes, m, p).and_then(|r| r.handler.clone());
    // A placeholder matches a `:param`; a literal runner segment matches one
    // too, and the first entry in table order wins.
    assert_eq!(
        hit("GET", "/control/element/{}/state").as_deref(),
        Some("getElementState")
    );
    assert_eq!(
        hit("GET", "/control/element/snapshot/state").as_deref(),
        Some("getElementState")
    );
    // A `:param` takes only a non-empty segment (`findRoute`'s `([^/]+)`).
    assert_eq!(hit("GET", "/control/element/"), None);
    assert_eq!(hit("GET", "/control/element//state"), None);
    // Segment count, method and literal segments must all agree.
    assert_eq!(hit("GET", "/control/element/{}/state/extra"), None);
    assert_eq!(hit("GET", "/control/find"), None);
    assert_eq!(hit("POST", "/control/finder"), None);
    // A runner placeholder never matches an SDK literal segment.
    let literal_only = vec![route("GET", "/control/element/snapshot", "snap")];
    assert!(sdk_route_for(&literal_only, "GET", "/control/element/{}").is_none());
    // `http_call` drops the query and canonicalises every placeholder spelling.
    assert_eq!(
        http_call("GET", "/control/element/{id}/state?properties=a", None).path,
        "/control/element/{}/state"
    );
}

/// The prefilter admits a file for every spelling of an entry point, a
/// method one named as a value included, and not for the bare word.
#[test]
fn prefilter_admits_every_spelling() {
    let names = prefilter();
    for src in [
        "let f = AppDispatcher::dispatch;",
        "xs.iter().map(AppDispatcher::dispatch)",
        "(AppDispatcher::dispatch)(d, app, \"a\", Method::GET, \"/x\", p)",
        "d.dispatch(app, \"a\", Method::GET, \"/x\", p)",
        "<D as Tr>::dispatch_active_http(d, c, Method::GET, \"/x\", b)",
        "use crate::mcp::sdk_client::dispatch_app_request as dar;",
        "super::sdk_request(&s, Method::GET, \"/x\", None)",
        "t.sdk_request(Method::GET, \"/x\", None)",
        "sdk_media_override_dispatch(d, c, \"a\", m, p)",
        "try_ws_dispatch(&s, \"a\", p)",
    ] {
        assert!(names.is_match(src), "the prefilter skips `{src}`");
    }
    for src in [
        "fn dispatcher() {}",
        "// dispatch the event",
        "let dispatch = 1;",
    ] {
        assert!(!names.is_match(src), "the prefilter admits `{src}`");
    }
}
