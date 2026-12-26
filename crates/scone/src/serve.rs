//! Self-hostable HTTP API (spec §8): the same core calls the CLI and MCP
//! make — no privileged path. Every request authenticates with a Bearer
//! key bound to exactly one space (per-key scoping; memory/bugs.md P-1),
//! and bounds mirror the MCP surface (P-4).

// Handlers return axum's Response in the error position — the idiomatic
// axum shape. The large-Err perf hint is irrelevant on an HTTP edge.
#![allow(clippy::result_large_err)]

use std::sync::{Arc, Mutex};

use axum::extract::{Path as AxPath, Query, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use scone_core::{Engine, IngestOutcome, RecallOpts, SpaceReceipt, auth};

const MAX_CONTENT: usize = 100_000;
const MAX_QUERY: usize = 1_000;

#[derive(Clone, Debug)]
pub struct SpaceKey {
    pub key: String,
    pub space: String,
    /// What the key may do; `Role::Full` when a config row names none.
    pub role: Role,
}

/// What a key may do. Reads are open to every role, because a key already
/// cannot see outside its space; the decisions of review (approve, decline,
/// exclude, include) belong to review and full; every other write belongs
/// to write and full. The same four words and the same rule as the Python
/// engine's `SCONE_API_KEYS` `key:space:role`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Role {
    Read,
    Write,
    Review,
    #[default]
    Full,
}

impl Role {
    pub fn parse(name: &str) -> Result<Role, String> {
        match name {
            "read" => Ok(Role::Read),
            "write" => Ok(Role::Write),
            "review" => Ok(Role::Review),
            "full" => Ok(Role::Full),
            other => Err(format!(
                "key role must be one of read, write, review, full; got {other:?}"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Role::Read => "read",
            Role::Write => "write",
            Role::Review => "review",
            Role::Full => "full",
        }
    }

    /// Whether this role may send `method` to `path`.
    pub fn permits(self, method: &Method, path: &str) -> bool {
        if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) || self == Role::Full {
            return true;
        }
        if is_space_delete(method, path) {
            return false; // a whole space goes only on the full role's word
        }
        if is_decision(path) {
            self == Role::Review
        } else {
            self == Role::Write
        }
    }
}

fn is_space_delete(method: &Method, path: &str) -> bool {
    *method == Method::DELETE && path.starts_with("/v1/spaces/")
}

/// The routes that decide a claim's fate, on either engine.
fn is_decision(path: &str) -> bool {
    let path = path.trim_end_matches('/');
    path.starts_with("/v1/facts/decide")
        || ["/approve", "/decline", "/exclude", "/include"]
            .iter()
            .any(|suffix| path.ends_with(suffix))
}

/// The `[[server.keys]]` rows of config.toml: `key`, `space` and an
/// optional `role` (full when absent). A row missing its key or space, an
/// unknown role, or a key listed twice refuses to serve instead of being
/// skipped.
pub fn keys_from_config(server: &toml::Value) -> Result<Vec<SpaceKey>, String> {
    let Some(rows) = server.get("keys").and_then(|k| k.as_array()) else {
        return Ok(Vec::new());
    };
    let mut keys: Vec<SpaceKey> = Vec::with_capacity(rows.len());
    for row in rows {
        let field = |name: &str| {
            row.get(name)
                .and_then(|v| v.as_str())
                .map(str::to_owned)
                .ok_or_else(|| format!("[[server.keys]] entry needs a string {name}"))
        };
        let key = field("key")?;
        let space = field("space")?;
        let role = match row.get("role") {
            None => Role::Full,
            Some(v) => Role::parse(v.as_str().ok_or("key role must be a string")?)?,
        };
        if keys.iter().any(|k| k.key == key) {
            return Err("a key is listed twice in [[server.keys]]".to_owned());
        }
        keys.push(SpaceKey { key, space, role });
    }
    Ok(keys)
}

#[derive(Clone)]
pub struct ServeConfig {
    pub keys: Vec<SpaceKey>,
}

#[derive(Clone)]
struct AppState {
    engine: Arc<Mutex<Engine>>,
    config: Arc<ServeConfig>,
}

/// The console page, with a placeholder where the session key goes.
const CONSOLE_HTML: &str = include_str!("console.html");
const PLAYGROUND_HTML: &str = include_str!("playground.html");

/// Serve the console at `/` on top of the same API the CLI and agents
/// use. The key is baked into the page rather than the URL so it stays
/// out of browser history and out of anything the user might paste.
pub fn console_router(engine: Engine, config: ServeConfig, key: &str) -> Router {
    let page = CONSOLE_HTML.replace("__SCONE_TOKEN__", key);
    let playground = PLAYGROUND_HTML.replace("__SCONE_TOKEN__", key);
    let root = page.clone();
    let mut router = router_with_playground(engine, config, playground).route(
        "/",
        get(move || {
            let page = root.clone();
            async move { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], page) }
        }),
    );
    // The concept pages are public: the same bundle with no key put into
    // it, so anyone may read them and the configured key never leaves the
    // console. Each address is named, so a mistyped path never turns into a
    // page; they are pages, not API, and stay outside the frozen /v1 surface.
    for path in LEARN_PAGES {
        router = router.route(
            path,
            get(move || async move {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    PLAYGROUND_HTML,
                )
            }),
        );
    }
    router
}

/// The public concept pages the packaged workspace renders.
pub const LEARN_PAGES: [&str; 11] = [
    "/learn",
    "/learn/quickstart",
    "/learn/how-it-works",
    "/learn/graph-memory",
    "/learn/sources",
    "/learn/search",
    "/learn/review",
    "/learn/profiles",
    "/learn/conversations",
    "/learn/spaces",
    "/learn/api",
];

pub fn router(engine: Engine, config: ServeConfig) -> Router {
    router_with_playground(engine, config, PLAYGROUND_HTML.to_owned())
}

fn router_with_playground(engine: Engine, config: ServeConfig, playground: String) -> Router {
    let state = AppState {
        engine: Arc::new(Mutex::new(engine)),
        config: Arc::new(config),
    };
    let workspace_page = get(move || {
        let page = playground.clone();
        async move { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], page) }
    });
    Router::new()
        // Every named page is the same bundle: the console decides what to
        // show from the address. Both sides of this merge added routes, so
        // this is the union. The source page is ours; the two conversation
        // addresses came from the workspace merge.
        .route("/playground", workspace_page.clone())
        .route("/memory", workspace_page.clone())
        .route("/memory/sources/{id}", workspace_page.clone())
        .route("/conversations", workspace_page.clone())
        .route("/conversations/{session_id}", workspace_page)
        .route("/v1/graph", get(get_graph))
        .route("/v1/metrics", get(get_metrics))
        .route("/v1/capabilities", get(get_capabilities))
        .route("/v1/events", get(get_events).post(post_event))
        .route("/v1/episodes/{id}", get(get_episode))
        .route("/v1/episodes", post(post_episode))
        .route("/v1/sources", get(get_sources))
        .route("/v1/recall", get(get_recall))
        .route("/v1/facts", get(get_facts))
        .route("/v1/facts/{id}/approve", post(post_fact_approve))
        .route("/v1/facts/{id}/decline", post(post_fact_decline))
        .route("/v1/facts/{id}/close", post(post_fact_close))
        .route("/v1/facts/{id}/exclude", post(post_fact_exclude))
        .route("/v1/facts/{id}/include", post(post_fact_include))
        .route("/v1/profile", get(get_profile))
        .route("/v1/scopes", get(get_scopes))
        .route("/v1/status", get(get_status))
        .route("/v1/spaces/{name}/impact", get(get_space_impact))
        .route("/v1/spaces/{name}", delete(delete_space))
        .route("/v1/tags", get(get_tags))
        .route_layer(middleware::from_fn_with_state(state.clone(), role_gate))
        .with_state(state)
}

/// Authenticated discovery of implemented operations, without a memory read.
async fn get_capabilities(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    let space_name = match space_for(&headers, &state.config) {
        Ok(space) => space,
        Err(response) => return response,
    };
    // Capability discovery must not open a space or emit a memory event;
    // it only asks whether the key's space was deleted, since a deleted
    // space answers 404 on every route.
    let gone = match state.engine.lock() {
        Ok(engine) => engine.space_deleted(&space_name),
        Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "engine lock poisoned"),
    };
    match gone {
        Ok(Some(when)) => {
            return err(
                StatusCode::NOT_FOUND,
                format!("space {space_name:?} was deleted at {when}"),
            );
        }
        Ok(None) => {}
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
    Json(serde_json::json!({
        "schema_version": 1,
        "implementation": "rust",
        "features": {
            "recall": true, "recall.lanes": true, "recall.phrases": true, "recall.diversity": true, "recall.cutoff": true, "facts.read": true, "facts.review": true,
            "facts.close": true, "facts.exclude": true, "facts.include": true,
            "events.read": true, "metrics.read": true, "scopes.read": true,
            "status.read": true, "episodes.list": true, "episodes.read": true, "profile.read": true
        }
    }))
    .into_response()
}

/// Error body every failure path shares — no silent shapes.
fn err(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

/// Resolve the Bearer key to its space, or 401. The space name travels
/// back through auth::resolve (I5) on every request.
fn space_for(headers: &axum::http::HeaderMap, config: &ServeConfig) -> Result<String, Response> {
    let presented =
        bearer(headers).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "missing Bearer key"))?;
    config
        .keys
        .iter()
        .find(|k| k.key == presented)
        .map(|k| k.space.clone())
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "unknown key"))
}

fn bearer(headers: &axum::http::HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// Refuse, before any handler runs, a known key whose role does not allow
/// this request. An unknown or missing key passes through to the handler's
/// 401; reads are never gated here.
async fn role_gate(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if let Some(key) =
        bearer(request.headers()).and_then(|k| state.config.keys.iter().find(|s| s.key == k))
    {
        let path = request.uri().path();
        if !key.role.permits(request.method(), path) {
            let verb = if is_space_delete(request.method(), path) {
                "delete a space"
            } else if is_decision(path) {
                "decide"
            } else {
                "write"
            };
            return err(
                StatusCode::FORBIDDEN,
                format!("key role {} cannot {verb}", key.role.name()),
            );
        }
    }
    next.run(request).await
}

fn with_engine<T>(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    f: impl FnOnce(&mut Engine, &auth::ScopedSpace) -> scone_core::Result<T>,
) -> Result<T, Response> {
    let space_name = space_for(headers, &state.config)?;
    let mut engine = state
        .engine
        .lock()
        .map_err(|_| err(StatusCode::INTERNAL_SERVER_ERROR, "engine lock poisoned"))?;
    // A deleted space is not found; anything else here is the server's fault.
    let space = auth::resolve(&mut engine, &space_name, true)
        .map_err(|e| err(status_for(&e), e.to_string()))?;
    f(&mut engine, &space).map_err(|e| err(status_for(&e), e.to_string()))
}

/// A caller's mistake is not a server failure. Reporting a missing
/// fact or an empty query as 500 tells every client to retry
/// something that will never succeed.
fn status_for(e: &scone_core::SconeError) -> StatusCode {
    use scone_core::SconeError::*;
    match e {
        NotFound(_) => StatusCode::NOT_FOUND,
        InvalidInput(_) => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Unknown fields are refused rather than ignored: a client that sends
/// a field we silently drop believes it stored something it did not.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EpisodeBody {
    content: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    metadata: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    tags: Vec<String>,
    /// Where this came from, kept as provenance.
    #[serde(default)]
    source: Option<String>,
    /// When it happened. Facts distilled from it inherit this, so
    /// backfilling history over the API dates correctly.
    #[serde(default)]
    created_at: Option<String>,
}

async fn post_episode(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    // Taken as a Result so a malformed body still answers in the JSON
    // error shape every other failure uses, instead of plain text.
    body: Result<Json<EpisodeBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => {
            return err(StatusCode::UNPROCESSABLE_ENTITY, rejection.body_text());
        }
    };
    if body.content.is_empty() || body.content.len() > MAX_CONTENT {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("content must be 1..={MAX_CONTENT} bytes"),
        );
    }
    if body.tags.len() > 10 {
        return err(StatusCode::UNPROCESSABLE_ENTITY, "at most 10 tags");
    }
    if body.metadata.len() > 32
        || body
            .metadata
            .iter()
            .any(|(k, v)| k.is_empty() || k.len() > 64 || v.len() > 256)
    {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "metadata exceeds 32 keys, 64-byte keys or 256-byte values",
        );
    }
    match with_engine(&state, &headers, |engine, space| {
        let outcome = engine.import_episode_outcome(
            space,
            body.kind.as_deref().unwrap_or("note"),
            &body.content,
            body.source.as_deref(),
            body.created_at.as_deref(),
        )?;
        let episode_id = match &outcome {
            IngestOutcome::Ingested { episode_id, .. }
            | IngestOutcome::Deduplicated { episode_id } => *episode_id,
        };
        if !body.metadata.is_empty() {
            engine.set_episode_metadata(space, episode_id, &body.metadata)?;
        }
        if !body.tags.is_empty() {
            let refs: Vec<&str> = body.tags.iter().map(String::as_str).collect();
            engine.tag_episode(space, episode_id, &refs)?;
        }
        Ok(outcome)
    }) {
        Ok(IngestOutcome::Ingested { episode_id, chunks }) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "episode_id": episode_id, "chunks": chunks, "deduplicated": false
            })),
        )
            .into_response(),
        Ok(IngestOutcome::Deduplicated { episode_id }) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "episode_id": episode_id, "deduplicated": true
            })),
        )
            .into_response(),
        Err(response) => response,
    }
}

#[derive(serde::Deserialize)]
struct RecallQuery {
    q: String,
    limit: Option<usize>,
    as_of: Option<String>,
    /// Comma-separated tag filter (AND semantics).
    tags: Option<String>,
    /// Comma-separated lanes to run: vector, text, or both (the default).
    lanes: Option<String>,
    /// A weight from 0 to 1 that keeps near-copies from taking several places.
    diversity: Option<f64>,
    /// Use the attached reranker, if any (the default); false for this call only.
    rerank: Option<bool>,
    /// End the answer where the vector scores fall away. Vector lane only,
    /// no reranker; the question is then not decomposed.
    cutoff: Option<bool>,
    session_turns: Option<usize>,
}

/// Every value given for `name`, in order: a parameter that repeats, such
/// as one phrase per `require`.
fn repeated(raw: Option<&str>, name: &str) -> Vec<String> {
    form_urlencoded::parse(raw.unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .collect()
}

/// A comma-separated list, trimmed, with empty entries dropped.
fn comma_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_owned)
        .collect()
}

async fn get_recall(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(query): Query<RecallQuery>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Response {
    if query.q.trim().is_empty() || query.q.len() > MAX_QUERY {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("q must be 1..={MAX_QUERY} chars"),
        );
    }
    let cutoff = query.cutoff.unwrap_or(false);
    let opts = RecallOpts {
        limit: query.limit.unwrap_or(10).clamp(1, 50),
        budget_bytes: None,
        as_of: query.as_of.clone(),
        expand_neighbors: false,
        // The cut was measured on the question as asked.
        decompose: !cutoff,
        tags: query
            .tags
            .as_deref()
            .map(|t| t.split(',').map(|x| x.trim().to_owned()).collect())
            .unwrap_or_default(),
        lanes: query
            .lanes
            .as_deref()
            .map(comma_list)
            .unwrap_or_else(|| scone_core::LANES.map(String::from).to_vec()),
        require: repeated(raw.as_deref(), "require"),
        exclude: repeated(raw.as_deref(), "exclude"),
        diversity: query.diversity,
        rerank: query.rerank.unwrap_or(true),
        cutoff,
        session_turns: query.session_turns.unwrap_or(0),
        ..Default::default()
    };
    match with_engine(&state, &headers, |engine, space| {
        let pack = engine.recall(space, &query.q, &opts)?;
        let event_id = engine.record_recall_evidence(space, &query.q, &pack)?;
        Ok((pack, event_id))
    }) {
        Ok((pack, event_id)) => {
            let mut body = serde_json::json!({
            "event_id":event_id,
            "facts": pack.facts.iter().map(|f| serde_json::json!({
                "fact_id": f.fact_id, "subject": f.subject, "predicate": f.predicate,
                "object": f.object, "confidence": f.confidence,
                "valid_from": f.valid_from, "valid_until": f.valid_until,
                "status": f.status,
            })).collect::<Vec<_>>(),
            "items": pack.items.iter().map(|i| serde_json::json!({
                "episode_id": i.episode_id, "chunk_id":i.chunk_id, "text": i.text, "score": i.score,
                "similarity": i.similarity, "source": i.source, "created_at": i.created_at,
            })).collect::<Vec<_>>(),
            "degraded": pack.degraded,
            "lanes": pack.lanes,
            "returned_bytes": pack.returned_bytes,
            "space_bytes": pack.space_bytes,
            "context_reduction": pack.context_reduction(),
            });
            if let Some(trace) = &pack.phrases {
                body["phrases"] = trace.json();
            }
            if let Some(trace) = &pack.diversity {
                body["diversity"] = trace.json();
            }
            if let Some(trace) = &pack.cutoff {
                body["cutoff"] = trace.json();
            }
            if let Some(trace) = &pack.session_turns {
                body["session_turns"] = trace.json();
            }
            Json(body).into_response()
        }
        Err(response) => response,
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EventBody {
    kind: String,
    payload: serde_json::Value,
}
async fn post_event(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    body: Result<Json<EventBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(body) = match body {
        Ok(b) => b,
        Err(e) => return err(StatusCode::UNPROCESSABLE_ENTITY, e.body_text()),
    };
    if body.kind != "agent" {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "only connector-reported agent events may be posted",
        );
    }
    match with_engine(&state, &headers, |engine, space| {
        engine.record_agent_event(space, body.payload)
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => e,
    }
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EvidenceQuery {
    after_id: Option<i64>,
    limit: Option<usize>,
    kind: Option<String>,
}
async fn get_events(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<EvidenceQuery>,
) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        engine.evidence_events(space, q.after_id, q.limit.unwrap_or(100), q.kind.as_deref())
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => e,
    }
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphQuery {
    limit: Option<usize>,
}
async fn get_graph(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<GraphQuery>,
) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        engine.evidence_graph(space, q.limit.unwrap_or(200))
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => e,
    }
}
async fn get_episode(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(id): AxPath<i64>,
) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        engine.evidence_episode(space, id)
    }) {
        Ok(v) => Json(v).into_response(),
        Err(e) => e,
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceQuery {
    before: Option<i64>,
    limit: Option<usize>,
    kind: Option<String>,
}

async fn get_sources(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    query: Result<Query<SourceQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    // Authenticate before returning query diagnostics. The key always selects scope.
    if let Err(response) = space_for(&headers, &state.config) {
        return response;
    }
    let Query(query) = match query {
        Ok(query) => query,
        Err(_) => {
            return err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid source page query",
            );
        }
    };
    match with_engine(&state, &headers, |engine, space| {
        engine.source_page(
            space,
            query.before,
            query.limit.unwrap_or(25),
            query.kind.as_deref(),
        )
    }) {
        Ok(value) => Json(value).into_response(),
        Err(error) => error,
    }
}

#[derive(serde::Deserialize)]
struct FactsQuery {
    #[serde(default)]
    all: bool,
    /// One status instead of the ledger: "proposed" lists what awaits a
    /// person. Unset keeps the previous meaning of this route exactly.
    status: Option<String>,
    /// List facts excluded from recall too, each with its reason.
    #[serde(default)]
    excluded: bool,
}

async fn get_facts(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(query): Query<FactsQuery>,
) -> Response {
    // The revision is read with the list, not in a second request: a page
    // that freezes what it renders needs to know what it froze, and two
    // calls can straddle a write.
    match with_engine(&state, &headers, |engine, space| {
        let facts = match query.status.as_deref() {
            Some("proposed") => engine
                .facts_pending(space)?
                .into_iter()
                .map(|f| (f, None))
                .collect(),
            Some(other) => {
                return Err(scone_core::SconeError::InvalidInput(format!(
                    "status must be proposed, got {other:?}"
                )));
            }
            None => engine.facts_ledger(space, query.all, query.excluded)?,
        };
        let revision = engine.space_revision(space)?;
        // Provenance per fact, so a reader can open what a claim came
        // from rather than take it on the server's word.
        let sources = facts
            .iter()
            .map(|(f, _)| engine.fact_sources(f.fact_id))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((facts, revision, sources))
    }) {
        Ok((facts, revision, sources)) => Json(serde_json::json!({
            "facts": facts.iter().zip(sources).map(|((f, excluded_reason), sources)| serde_json::json!({
                "fact_id": f.fact_id, "subject": f.subject, "predicate": f.predicate,
                "object": f.object, "confidence": f.confidence,
                "valid_from": f.valid_from, "valid_until": f.valid_until,
                "status": f.status, "excluded_reason": excluded_reason, "sources": sources,
            })).collect::<Vec<_>>(),
            "revision": revision,
        }))
        .into_response(),
        Err(response) => response,
    }
}

/// Accept a proposal into the ledger. The engine places it exactly as an
/// extracted fact above the gate would have been placed, so what it
/// supersedes and what supersedes it are the engine's decision, not the
/// caller's.
async fn post_fact_approve(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(id): AxPath<i64>,
) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        engine.facts_approve(space, id)
    }) {
        Ok(closed) => Json(serde_json::json!({"approved": id, "closed": closed})).into_response(),
        Err(response) => response,
    }
}

/// Reject a proposal with a reason. It never held, and the reason is kept
/// so a later reader can see why rather than only that it is gone.
async fn post_fact_decline(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(id): AxPath<i64>,
    Json(body): Json<CloseBody>,
) -> Response {
    if body.reason.is_empty() || body.reason.len() > 500 {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "reason must be 1..=500 chars",
        );
    }
    match with_engine(&state, &headers, |engine, space| {
        engine.facts_decline(space, id, &body.reason)
    }) {
        Ok(()) => Json(serde_json::json!({"declined": id, "reason": body.reason})).into_response(),
        Err(response) => response,
    }
}

#[derive(serde::Deserialize)]
struct CloseBody {
    reason: String,
}

/// Keep a fact out of recall, with a reason, without closing it: it still
/// held over its interval, and the ledger keeps it; it is only not used.
async fn post_fact_exclude(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(id): AxPath<i64>,
    Json(body): Json<CloseBody>,
) -> Response {
    if body.reason.trim().is_empty() || body.reason.len() > 500 {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "reason must be 1..=500 chars",
        );
    }
    match with_engine(&state, &headers, |engine, space| {
        engine.facts_exclude(space, id, &body.reason)
    }) {
        Ok(()) => {
            Json(serde_json::json!({"excluded": id, "reason": body.reason.trim()})).into_response()
        }
        Err(response) => response,
    }
}

/// Undo an exclusion; a fact that was not excluded is left as it is.
async fn post_fact_include(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(id): AxPath<i64>,
) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        engine.facts_include(space, id)
    }) {
        Ok(changed) => {
            Json(serde_json::json!({"included": id, "changed": changed})).into_response()
        }
        Err(response) => response,
    }
}

async fn post_fact_close(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(id): AxPath<i64>,
    Json(body): Json<CloseBody>,
) -> Response {
    if body.reason.is_empty() || body.reason.len() > 500 {
        return err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "reason must be 1..=500 chars",
        );
    }
    match with_engine(&state, &headers, |engine, space| {
        engine.facts_close(space, id, &body.reason)
    }) {
        Ok(()) => Json(serde_json::json!({"closed": id, "reason": body.reason})).into_response(),
        Err(response) => response,
    }
}

async fn get_profile(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        let profile = engine.profile(space, 8)?;
        // The same provenance GET /v1/facts carries, so a profile claim can
        // be opened at its source rather than taken on the server's word.
        let sources = profile
            .static_facts
            .iter()
            .map(|f| engine.fact_sources(f.fact_id))
            .collect::<Result<Vec<_>, _>>()?;
        Ok((profile, sources))
    }) {
        Ok((profile, sources)) => Json(serde_json::json!({
            "static_facts": profile.static_facts.iter().zip(sources).map(|(f, sources)| serde_json::json!({
                "fact_id": f.fact_id, "subject": f.subject, "predicate": f.predicate,
                "object": f.object, "confidence": f.confidence,
                "valid_from": f.valid_from, "valid_until": f.valid_until,
                "status": f.status, "sources": sources,
            })).collect::<Vec<_>>(),
            "dynamic": profile.dynamic,
            "recent": profile.recent.iter().map(|r| serde_json::json!({
                "episode_id": r.episode_id, "excerpt": r.excerpt, "created_at": r.created_at,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(response) => response,
    }
}

#[derive(serde::Deserialize)]
struct ConfirmQuery {
    confirm: Option<String>,
}

fn own_space(space: &auth::ScopedSpace, name: &str) -> scone_core::Result<()> {
    if space.name() == name {
        Ok(())
    } else {
        // Another name is as unknown as a space that never existed.
        Err(scone_core::SconeError::NotFound(format!(
            "space {name:?} is not this key's"
        )))
    }
}

fn receipt_json(receipt: &SpaceReceipt) -> serde_json::Value {
    serde_json::json!({
        "space": receipt.space, "episodes": receipt.episodes, "chunks": receipt.chunks,
        "facts": receipt.facts, "links": receipt.links, "tombstones": receipt.tombstones,
        "events": receipt.events, "attachments_released": receipt.attachments_released,
        "attachments_kept": receipt.attachments_kept, "deleted_at": receipt.deleted_at,
    })
}

/// What deleting the space would take with it; nothing is removed.
async fn get_space_impact(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(name): AxPath<String>,
) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        own_space(space, &name)?;
        engine.space_impact(space)
    }) {
        Ok(receipt) => Json(receipt_json(&receipt)).into_response(),
        Err(response) => response,
    }
}

/// Remove everything the space holds. `confirm` must repeat the space
/// name; afterwards this key answers 404 on every route.
async fn delete_space(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    AxPath(name): AxPath<String>,
    Query(query): Query<ConfirmQuery>,
) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        own_space(space, &name)?;
        if query.confirm.as_deref() != Some(name.as_str()) {
            return Err(scone_core::SconeError::InvalidInput(
                "confirm must repeat the space name; a whole space is not deleted by accident"
                    .into(),
            ));
        }
        engine.delete_space(space)
    }) {
        Ok(receipt) => {
            let mut body = receipt_json(&receipt);
            body["deleted"] = serde_json::json!(name);
            Json(body).into_response()
        }
        Err(response) => response,
    }
}

async fn get_tags(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    match with_engine(&state, &headers, |engine, space| engine.tags_list(space)) {
        Ok(tags) => Json(serde_json::json!({
            "tags": tags.iter().map(|(name, count)| serde_json::json!({
                "name": name, "count": count,
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(response) => response,
    }
}

#[derive(serde::Deserialize)]
struct MetricsQuery {
    since: Option<String>,
    until: Option<String>,
    limit: Option<usize>,
}

async fn get_metrics(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(query): Query<MetricsQuery>,
) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        engine.metrics(
            space,
            query.since.as_deref(),
            query.until.as_deref(),
            query.limit.unwrap_or(scone_core::metrics::DEFAULT_LIMIT),
        )
    }) {
        Ok(report) => Json(report).into_response(),
        Err(response) => response,
    }
}

async fn get_scopes(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    match with_engine(&state, &headers, |engine, space| engine.scopes(space)) {
        Ok(scopes) => Json(serde_json::json!({ "scopes": scopes })).into_response(),
        Err(response) => response,
    }
}

async fn get_status(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    match with_engine(&state, &headers, |engine, space| {
        let report = engine.status()?;
        let mine = report.spaces.iter().find(|s| s.name == space.name());
        // The backlog is this space's, never the store's: a key names one
        // space, and how much work another space has is not its business.
        let backlog = engine.distill_backlog(space)?;
        Ok(serde_json::json!({
            "space": space.name(),
            "episodes": mine.map(|s| s.episodes).unwrap_or(0),
            "chunks": mine.map(|s| s.chunks).unwrap_or(0),
            "revision": mine.map(|s| s.revision).unwrap_or(0),
            "semantic_lane": if report.llm_id.is_some() { "active" } else { "paused" },
            "pending_distill": backlog.pending,
            "failed_distill": backlog.failed,
            // Which model is configured, so "active" can be read as the
            // configuration it is rather than as proof a worker is running.
            "model": report.llm_id,
        }))
    }) {
        Ok(value) => Json(value).into_response(),
        Err(response) => response,
    }
}
