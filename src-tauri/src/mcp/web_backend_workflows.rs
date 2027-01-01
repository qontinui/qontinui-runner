//! Web Backend Workflow Client
//!
//! Keeps the runner's workflows and the signed-in account's workflows on
//! qontinui-web in step. A workflow has ONE id, the same in both places.
//!
//! * The startup sync reads every workflow of the account and stores each under
//!   web's id ([`PgDb::apply_web_workflow`] decides which copy wins).
//! * An edit made here is marked `sync_pending` in the statement that writes it
//!   and is unmarked only when web has answered with success. A push that fails
//!   leaves the mark, and the next startup sync tries again.
//! * Before an edit overwrites a web copy that holds a change not seen here,
//!   that copy is kept as a version and the overwrite is logged.
//! * A delete is made on web first, so a deleted workflow does not come back.

use std::sync::Arc;

use chrono::{DateTime, FixedOffset};
use serde_json::{Map, Value};
use tracing::{debug, info, warn};

use crate::api_config::get_api_base_url;
use crate::auth::AuthManager;
use crate::database::pg::workflows::{content_differs, WebWorkflowApplied};
use crate::database::pg::{parse_workflow_id, PgDb};
use crate::str_utils::truncate_str;
use crate::unified_workflows::{UnifiedWorkflow, FIELDS_WITHOUT_A_COLUMN};

const WORKFLOWS_PATH: &str = "/api/v1/unified-workflows";

/// Web's largest page (`limit` is refused above it).
const PAGE_SIZE: usize = 200;

/// Held while a workflow is being sent, deleted, or read from web and stored.
///
/// Without it two pushes of one workflow could land on web out of order, a push
/// could create a workflow on web again while it is being deleted, and a sync
/// that listed a workflow could store it again after its delete.
static WEB_EXCHANGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Whether this runner can act for an account on web.
#[derive(Clone)]
pub enum SignIn {
    /// Nobody is signed in, or the sign-in carries no user token for web.
    SignedOut,
    /// The stored sign-in exists but cannot be read, so neither "signed in" nor
    /// "signed out" is known.
    Unreadable,
    SignedIn(String),
}

/// Why a request to web did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebWorkflowError {
    SignedOut,
    CredentialUnreadable,
    /// The id is not a workflow id, so nothing was asked.
    InvalidId(String),
    /// No answer arrived.
    Network(String),
    /// Web answered with this HTTP status.
    Status {
        status: u16,
        body: String,
    },
    /// Web answered with success but the body is not what it should be.
    Parse(String),
}

impl std::fmt::Display for WebWorkflowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignedOut => write!(f, "not signed in"),
            Self::CredentialUnreadable => write!(f, "the stored sign-in could not be read"),
            Self::InvalidId(e) => f.write_str(e),
            Self::Network(e) => write!(f, "web could not be reached: {e}"),
            Self::Status { status, body } if body.is_empty() => {
                write!(f, "web answered {status}")
            }
            Self::Status { status, body } => write!(f, "web answered {status}: {body}"),
            Self::Parse(e) => write!(f, "web's answer could not be read: {e}"),
        }
    }
}

enum Credential {
    Stored(AuthManager),
    #[cfg(test)]
    Fixed(SignIn),
}

/// Client for communicating with the web backend's workflow API.
pub struct WebBackendWorkflowClient {
    credential: Credential,
    base_url: Option<String>,
    http: reqwest::Client,
}

impl Default for WebBackendWorkflowClient {
    fn default() -> Self {
        Self::new()
    }
}

impl WebBackendWorkflowClient {
    pub fn new() -> Self {
        Self::with(Credential::Stored(AuthManager::new()), None)
    }

    fn with(credential: Credential, base_url: Option<String>) -> Self {
        Self {
            credential,
            base_url,
            http: qontinui_runner_lib::outbound_net::client_builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()
                .unwrap_or_else(|_| qontinui_runner_lib::outbound_net::client()),
        }
    }

    /// A client for a test server, signed in with `bearer`.
    #[cfg(test)]
    pub(crate) fn for_test(base_url: &str, bearer: &str) -> Self {
        Self::for_test_as(base_url, SignIn::SignedIn(bearer.to_string()))
    }

    #[cfg(test)]
    pub(crate) fn for_test_as(base_url: &str, sign_in: SignIn) -> Self {
        Self::with(Credential::Fixed(sign_in), Some(base_url.to_string()))
    }

    /// Web's workflow routes accept only the user's Cognito token, never the
    /// device JWT.
    async fn sign_in(&self) -> SignIn {
        let auth = match &self.credential {
            Credential::Stored(auth) => auth,
            #[cfg(test)]
            Credential::Fixed(sign_in) => return sign_in.clone(),
        };
        // First: an unreadable store also reports "no session", which must not
        // be taken for signed out.
        if auth.is_store_present_but_unreadable() {
            return SignIn::Unreadable;
        }
        if !auth.is_interactively_signed_in() {
            return SignIn::SignedOut;
        }
        match crate::commands::setup_wizard::cognito_bearer_from(auth).await {
            Some(bearer) => SignIn::SignedIn(bearer),
            None if auth.is_store_present_but_unreadable() => SignIn::Unreadable,
            None => SignIn::SignedOut,
        }
    }

    /// Send one request and return the body of a success, as text.
    async fn send(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Option<&Value>,
    ) -> Result<String, WebWorkflowError> {
        let bearer = match self.sign_in().await {
            SignIn::SignedIn(bearer) => bearer,
            SignIn::SignedOut => return Err(WebWorkflowError::SignedOut),
            SignIn::Unreadable => return Err(WebWorkflowError::CredentialUnreadable),
        };
        let base_url = self.base_url.clone().unwrap_or_else(get_api_base_url);
        let mut request = self
            .http
            .request(
                method,
                format!("{base_url}{WORKFLOWS_PATH}{path_and_query}"),
            )
            .bearer_auth(bearer);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request
            .send()
            .await
            .map_err(|e| WebWorkflowError::Network(e.to_string()))?;
        let status = response.status();
        let text = response.text().await;
        if !status.is_success() {
            return Err(WebWorkflowError::Status {
                status: status.as_u16(),
                body: truncate_str(text.unwrap_or_default().trim(), 300).to_string(),
            });
        }
        text.map_err(|e| WebWorkflowError::Network(e.to_string()))
    }

    /// Fetch a single workflow from the web backend.
    pub async fn fetch_workflow(&self, id: &str) -> Result<UnifiedWorkflow, WebWorkflowError> {
        parse_web_workflow(self.fetch_json(id).await?).map_err(WebWorkflowError::Parse)
    }

    /// Fetch a single workflow as web sends it. `id` can come from a request's
    /// path: one with `../` in it would take the user's bearer to another route.
    async fn fetch_json(&self, id: &str) -> Result<Value, WebWorkflowError> {
        let id = parse_workflow_id(id).map_err(WebWorkflowError::InvalidId)?;
        let body = self
            .send(reqwest::Method::GET, &format!("/{id}"), None)
            .await?;
        serde_json::from_str(&body).map_err(|e| WebWorkflowError::Parse(e.to_string()))
    }

    /// Fetch every workflow of the account, page by page. An item that cannot
    /// be read is skipped with a warning; the others are returned.
    pub async fn fetch_all_workflows(&self) -> Result<Vec<UnifiedWorkflow>, WebWorkflowError> {
        let mut workflows = Vec::new();
        let mut offset = 0usize;
        loop {
            let body = self
                .send(
                    reqwest::Method::GET,
                    &format!("?limit={PAGE_SIZE}&offset={offset}"),
                    None,
                )
                .await?;
            let mut page: Value =
                serde_json::from_str(&body).map_err(|e| WebWorkflowError::Parse(e.to_string()))?;
            let has_more = page
                .pointer("/pagination/has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let Some(Value::Array(items)) = page.get_mut("items").map(Value::take) else {
                return Err(WebWorkflowError::Parse(
                    "the workflow list has no `items`".to_string(),
                ));
            };
            let received = items.len();
            for item in items {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("(no id)")
                    .to_string();
                match parse_web_workflow(item) {
                    Ok(workflow) => workflows.push(workflow),
                    Err(e) => warn!("Skipping workflow {id} from web, it could not be read: {e}"),
                }
            }
            if !has_more || received == 0 {
                return Ok(workflows);
            }
            offset += received;
        }
    }

    /// Create a workflow on web under the id in `body`.
    async fn create_workflow(&self, body: &Value) -> Result<String, WebWorkflowError> {
        self.send(reqwest::Method::POST, "", Some(body)).await
    }

    /// Merge `body` into the workflow web holds under `id`.
    async fn update_workflow(&self, id: &str, body: &Value) -> Result<String, WebWorkflowError> {
        self.send(reqwest::Method::PUT, &format!("/{id}"), Some(body))
            .await
    }

    /// Delete a workflow from the web backend.
    async fn delete_workflow(&self, id: &str) -> Result<(), WebWorkflowError> {
        self.send(reqwest::Method::DELETE, &format!("/{id}"), None)
            .await
            .map(|_| ())
    }
}

/// The camelCase spelling of a snake_case key, or `modified_at` for
/// `updated_at` (the one canonical key that is not camelCase).
fn canonical_key(key: &str) -> Option<String> {
    if key == "updated_at" {
        return Some("modified_at".to_string());
    }
    if key == "modified_at" || !key.contains('_') {
        return None;
    }
    let mut canonical = String::with_capacity(key.len());
    let mut upper = false;
    for c in key.chars() {
        if c == '_' {
            upper = true;
        } else if upper {
            canonical.extend(c.to_uppercase());
            upper = false;
        } else {
            canonical.push(c);
        }
    }
    Some(canonical)
}

/// Drop each legacy key whose canonical spelling is present (serde refuses the
/// pair as a duplicate field), then drop nulls, so a null reads as "not set".
fn normalize_object(map: &mut Map<String, Value>) {
    let legacy: Vec<String> = map
        .keys()
        .filter(|key| canonical_key(key).is_some_and(|canonical| map.contains_key(&canonical)))
        .cloned()
        .collect();
    for key in legacy {
        map.remove(&key);
    }
    map.retain(|_, value| !value.is_null());
}

/// Make a workflow object readable as a [`UnifiedWorkflow`]. Covers the object
/// itself, its stages and its health-check URLs; a step's own fields are the
/// step's business and are left exactly as they are.
pub(crate) fn normalize_workflow_json(value: &mut Value) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    normalize_object(map);
    for key in ["stages", "healthCheckUrls", "health_check_urls"] {
        if let Some(Value::Array(items)) = map.get_mut(key) {
            for item in items.iter_mut().filter_map(Value::as_object_mut) {
                normalize_object(item);
            }
        }
    }
}

/// Read one workflow as web sends it.
fn parse_web_workflow(mut value: Value) -> Result<UnifiedWorkflow, String> {
    normalize_workflow_json(&mut value);
    let workflow: UnifiedWorkflow = serde_json::from_value(value).map_err(|e| e.to_string())?;
    uuid::Uuid::parse_str(&workflow.id).map_err(|e| format!("id '{}': {e}", workflow.id))?;
    DateTime::parse_from_rfc3339(&workflow.updated_at)
        .map_err(|e| format!("modified_at '{}': {e}", workflow.updated_at))?;
    Ok(workflow)
}

/// The body that sends `workflow` to web.
///
/// Web merges the body into what it holds, key by key. So a field this runner
/// has no column for is left out, which keeps web's value; and a field the type
/// omits because it is empty is written out, which clears web's value.
fn push_body(workflow: &UnifiedWorkflow) -> Result<Value, String> {
    const NULL_WHEN_EMPTY: [&str; 15] = [
        "maxIterations",
        "timeoutSeconds",
        "provider",
        "model",
        "promptTemplate",
        "dependencyGraph",
        "costAnnotations",
        "acceptanceCriteria",
        "qualityReport",
        "rollbackPolicy",
        "workflowArchitecture",
        "flowControlJson",
        "phaseTimeoutsJson",
        "htnUiBridgeUrl",
        "htnStateMachinePath",
    ];
    const LIST_WHEN_EMPTY: [&str; 5] = [
        "contextIds",
        "disabledContextIds",
        "healthCheckUrls",
        "stages",
        "toolTags",
    ];
    const MAP_WHEN_EMPTY: [&str; 2] = ["modelOverrides", "constraintOverrides"];

    let mut body = serde_json::to_value(workflow).map_err(|e| e.to_string())?;
    let map = body
        .as_object_mut()
        .ok_or_else(|| "a workflow did not serialize to an object".to_string())?;
    for key in FIELDS_WITHOUT_A_COLUMN {
        map.remove(key);
    }
    for key in NULL_WHEN_EMPTY {
        map.entry(key).or_insert(Value::Null);
    }
    for key in LIST_WHEN_EMPTY {
        map.entry(key).or_insert_with(|| serde_json::json!([]));
    }
    for key in MAP_WHEN_EMPTY {
        map.entry(key).or_insert_with(|| serde_json::json!({}));
    }
    map.entry("logSourceSelection")
        .or_insert_with(|| serde_json::json!("default"));
    // `generatedByTaskRunId` stays absent when it is not known here: web may
    // know the task run this database does not hold.
    Ok(body)
}

/// Sync all workflows from the web backend to the local database, then send the
/// edits web does not have yet. Called on startup.
pub async fn sync_workflows_from_backend(db: &PgDb) -> Result<usize, String> {
    sync_with(db, &WebBackendWorkflowClient::new()).await
}

async fn sync_with(db: &PgDb, client: &WebBackendWorkflowClient) -> Result<usize, String> {
    let count = {
        let _exchange = WEB_EXCHANGE.lock().await;
        let workflows = match client.fetch_all_workflows().await {
            Ok(workflows) => workflows,
            Err(e) => {
                warn!("Could not sync workflows from backend: {e}");
                return Err(e.to_string());
            }
        };
        info!(
            "Syncing {} workflows from web backend to local cache",
            workflows.len()
        );
        for workflow in &workflows {
            match db.apply_web_workflow(workflow).await {
                Ok(applied) => debug!("Workflow {} from web: {applied:?}", workflow.id),
                Err(e) => warn!("Failed to store workflow {} from web: {e}", workflow.id),
            }
        }
        workflows.len()
    };

    match db.get_pending_sync_workflows().await {
        Ok(pending) => {
            if !pending.is_empty() {
                info!("Pushing {} pending workflows to web backend", pending.len());
            }
            for workflow in &pending {
                push_workflow(db, client, &workflow.id).await;
            }
        }
        Err(e) => warn!("Could not get pending workflows: {e}"),
    }

    info!("Workflow sync complete: {count} workflows from backend");
    Ok(count)
}

/// Read one workflow from web and store it here under web's id.
pub async fn fetch_and_store_workflow(
    db: &PgDb,
    client: &WebBackendWorkflowClient,
    id: &str,
) -> Result<UnifiedWorkflow, WebWorkflowError> {
    let _exchange = WEB_EXCHANGE.lock().await;
    let workflow = client.fetch_workflow(id).await?;
    match db.apply_web_workflow(&workflow).await {
        Ok(WebWorkflowApplied::Inserted) => {
            info!("Stored workflow '{}' from web", workflow.name);
        }
        Ok(applied) => debug!("Workflow {id} from web: {applied:?}"),
        Err(e) => warn!("Failed to store workflow {id} from web: {e}"),
    }
    Ok(workflow)
}

/// What became of an attempt to send one workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushOutcome {
    /// The workflow is gone, or web already has it.
    NothingToSend,
    /// Web has the copy this runner holds.
    Pushed,
    /// Web does not have the latest edit; the workflow is still marked.
    StillPending,
}

/// Send an edit in the background, after the handler that made it answered.
pub async fn push_workflow_in_background(db: Arc<PgDb>, id: String) {
    push_workflow(&db, &WebBackendWorkflowClient::new(), &id).await;
}

/// Send the workflow `id` to web if it holds an edit web does not have.
pub async fn push_workflow(db: &PgDb, client: &WebBackendWorkflowClient, id: &str) -> PushOutcome {
    let _exchange = WEB_EXCHANGE.lock().await;
    try_push(db, client, id).await.unwrap_or_else(|e| {
        warn!("Workflow {id} was not sent to web and stays marked for the next sync: {e}");
        PushOutcome::StillPending
    })
}

async fn try_push(
    db: &PgDb,
    client: &WebBackendWorkflowClient,
    id: &str,
) -> Result<PushOutcome, String> {
    let Some(workflow) = db.get_pending_workflow(id).await? else {
        return Ok(PushOutcome::NothingToSend);
    };
    match client.fetch_json(id).await {
        Ok(on_web) => {
            keep_unseen_web_copy(db, &workflow, on_web).await?;
            match client.update_workflow(id, &push_body(&workflow)?).await {
                Ok(answer) => return record_push(db, &workflow, &answer).await,
                Err(WebWorkflowError::Status { status: 404, .. }) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(WebWorkflowError::Status { status: 404, .. }) => {}
        Err(e) => return Err(e.to_string()),
    }
    // Web does not hold it. Read it again: on a database shared with web, a
    // delete made there takes this row too.
    let Some(workflow) = db.get_pending_workflow(id).await? else {
        return Ok(PushOutcome::NothingToSend);
    };
    match client.create_workflow(&push_body(&workflow)?).await {
        Ok(answer) => {
            info!(
                "Web did not hold workflow '{}' ({id}); it was created there",
                workflow.name
            );
            record_push(db, &workflow, &answer).await
        }
        Err(WebWorkflowError::Status { status: 409, .. }) => {
            Err("its id is already used on web by another account's workflow".to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Keep the copy web holds as a version when sending `edited` would overwrite a
/// change in it that was never seen here.
async fn keep_unseen_web_copy(
    db: &PgDb,
    edited: &UnifiedWorkflow,
    on_web: Value,
) -> Result<(), String> {
    let json = match parse_web_workflow(on_web.clone()) {
        Ok(copy) => {
            let seen = DateTime::parse_from_rfc3339(&copy.updated_at)
                .is_ok_and(|at| db.has_seen_web_copy(&edited.id, &at));
            if seen || !content_differs(edited, &copy) {
                return Ok(());
            }
            serde_json::to_string(&copy).map_err(|e| e.to_string())?
        }
        // Not readable as a workflow here, but still the user's.
        Err(_) => on_web.to_string(),
    };
    if let Some(version) = db.keep_overwritten_web_copy(&edited.id, &json).await? {
        warn!(
            "Workflow '{}' ({}) holds a change on web that was not seen here, and the edit made \
             here replaces it. Web's copy is kept as version {version}.",
            edited.name, edited.id
        );
    }
    Ok(())
}

/// Unmark a workflow web accepted, unless it was edited again meanwhile.
async fn record_push(
    db: &PgDb,
    pushed: &UnifiedWorkflow,
    answer: &str,
) -> Result<PushOutcome, String> {
    // Only the time is read, so an answer this build cannot parse as a workflow
    // is still a success.
    let answered_at: Option<DateTime<FixedOffset>> = serde_json::from_str::<Value>(answer)
        .ok()
        .and_then(|v| DateTime::parse_from_rfc3339(v.get("modified_at")?.as_str()?).ok());
    let web_modified_at = match answered_at {
        Some(at) => at,
        None => DateTime::parse_from_rfc3339(&pushed.updated_at)
            .map_err(|e| format!("invalid updated_at '{}': {e}", pushed.updated_at))?,
    };
    if db
        .mark_workflow_pushed(&pushed.id, &pushed.updated_at, &web_modified_at)
        .await?
    {
        info!("Synced workflow '{}' to web backend", pushed.name);
        Ok(PushOutcome::Pushed)
    } else {
        info!(
            "Workflow '{}' was edited again while it was being sent; the new edit is still marked",
            pushed.name
        );
        Ok(PushOutcome::StillPending)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    NotFound,
}

/// Why a workflow was not deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteError {
    /// Web did not agree, or could not be asked. Nothing was deleted.
    Refused(String),
    /// The local database failed.
    Local(String),
}

impl std::fmt::Display for DeleteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(e) | Self::Local(e) => write!(f, "{e}"),
        }
    }
}

/// [`delete_workflow_everywhere`] for a request handler. It runs to its end
/// when the caller stops waiting, so a delete web carried out is not left
/// undone here.
pub async fn delete_workflow_detached(
    db: Arc<PgDb>,
    id: String,
) -> Result<DeleteOutcome, DeleteError> {
    tokio::spawn(async move {
        delete_workflow_everywhere(&db, &WebBackendWorkflowClient::new(), &id).await
    })
    .await
    .unwrap_or_else(|e| {
        Err(DeleteError::Local(format!(
            "the delete did not finish: {e}"
        )))
    })
}

/// Delete a workflow on web and here.
///
/// Signed in, web goes first and its answer is waited for: a workflow deleted
/// only here would come back with the next sync. Signed out, there is only the
/// local copy.
pub async fn delete_workflow_everywhere(
    db: &PgDb,
    client: &WebBackendWorkflowClient,
    id: &str,
) -> Result<DeleteOutcome, DeleteError> {
    let _exchange = WEB_EXCHANGE.lock().await;
    let Some(workflow) = db
        .get_unified_workflow(id)
        .await
        .map_err(DeleteError::Local)?
    else {
        return Ok(DeleteOutcome::NotFound);
    };

    let deleted_on_web = match client.delete_workflow(id).await {
        Ok(()) | Err(WebWorkflowError::Status { status: 404, .. }) => true,
        Err(WebWorkflowError::SignedOut) => false,
        Err(e) => {
            warn!("Workflow {id} was not deleted: {e}");
            let reason = match e {
                WebWorkflowError::CredentialUnreadable => {
                    "your stored sign-in could not be read, so web could not be asked. \
                     Sign in again."
                        .to_string()
                }
                WebWorkflowError::Status { status: 401, .. } => {
                    "web did not accept your sign-in. Sign in again, or sign out to delete only \
                     this copy."
                        .to_string()
                }
                other => other.to_string(),
            };
            return Err(DeleteError::Refused(format!(
                "Workflow '{}' was not deleted: {reason}",
                workflow.name
            )));
        }
    };

    record_delete_feedback(db, &workflow).await;

    let deleted_here = match db.delete_unified_workflow(id).await {
        Ok(deleted) => deleted,
        Err(e) => {
            if deleted_on_web {
                if let Err(e) = db.unmark_deleted_workflow(id).await {
                    warn!("Workflow {id} is deleted on web but may be sent there again: {e}");
                }
            }
            return Err(DeleteError::Local(e));
        }
    };
    Ok(if deleted_here || deleted_on_web {
        DeleteOutcome::Deleted
    } else {
        DeleteOutcome::NotFound
    })
}

/// A user deleting a generated workflow is feedback on the generation.
async fn record_delete_feedback(db: &PgDb, workflow: &UnifiedWorkflow) {
    let Some(task_run_id) = &workflow.generated_by_task_run_id else {
        return;
    };
    info!(
        "Workflow '{}' (generated by task run '{}') is being deleted — \
         this is a post-generation feedback event indicating the user \
         rejected the generated workflow",
        workflow.name, task_run_id
    );
    if let Err(e) = db
        .record_generation_feedback(
            &workflow.id,
            Some(task_run_id),
            "delete",
            None,
            None,
            None,
            None,
            None,
            None,
            Some(&workflow.category),
            Some(&workflow.description),
        )
        .await
    {
        warn!("Failed to record delete feedback: {e}");
    }
}

#[cfg(test)]
mod tests {
    //! Every test runs against a database of its own and a local server that
    //! answers the way web's workflow routes do.

    use super::*;
    use crate::unified_workflows::{CreateUnifiedWorkflowRequest, UpdateUnifiedWorkflowRequest};
    use axum::extract::{Path, Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::Mutex;

    const BEARER: &str = "cognito-user-token";
    const ID_A: &str = "11111111-1111-4111-8111-111111111111";
    const ID_B: &str = "22222222-2222-4222-8222-222222222222";
    const ID_C: &str = "33333333-3333-4333-8333-333333333333";
    /// Later than anything a test writes, and earlier than anything.
    const FUTURE: &str = "2999-01-01T00:00:00.123456+00:00";
    const PAST: &str = "2020-01-01T00:00:00.123456+00:00";

    /// Runs inside web's PUT, or its GET of a workflow it does not hold, before
    /// it answers.
    type DuringRequest = Box<dyn Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

    #[derive(Default)]
    struct WebState {
        workflows: Mutex<Vec<Value>>,
        /// `METHOD id` of every request, in order.
        requests: Mutex<Vec<String>>,
        bearers: Mutex<Vec<String>>,
        /// Answer this method with this status instead of doing the work.
        fail: Mutex<HashMap<&'static str, u16>>,
        page_cap: Mutex<Option<usize>>,
        during_put: Mutex<Option<Arc<DuringRequest>>>,
        during_missing_get: Mutex<Option<Arc<DuringRequest>>>,
    }

    impl WebState {
        fn record(&self, method: &'static str, id: &str, headers: &HeaderMap) -> Option<Response> {
            self.requests.lock().unwrap().push(format!("{method} {id}"));
            let bearer = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_string();
            self.bearers.lock().unwrap().push(bearer);
            let status = *self.fail.lock().unwrap().get(method)?;
            Some((StatusCode::from_u16(status).unwrap(), "refused by the test").into_response())
        }
        fn held(&self, id: &str) -> Option<Value> {
            let held = self.workflows.lock().unwrap();
            held.iter().find(|w| w["id"] == id).cloned()
        }
        fn put(&self, workflow: Value) {
            let mut held = self.workflows.lock().unwrap();
            held.retain(|w| w["id"] != workflow["id"]);
            held.push(workflow);
        }
        fn fail(&self, method: &'static str, status: u16) {
            self.fail.lock().unwrap().insert(method, status);
        }
        fn writes(&self) -> Vec<String> {
            let all = self.requests.lock().unwrap();
            all.iter()
                .filter(|r| !r.starts_with("GET"))
                .cloned()
                .collect()
        }
    }

    fn now() -> String {
        chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
    }

    async fn list(
        State(web): State<Arc<WebState>>,
        Query(query): Query<HashMap<String, usize>>,
        headers: HeaderMap,
    ) -> Response {
        if let Some(refused) = web.record("GET", "", &headers) {
            return refused;
        }
        let held = web.workflows.lock().unwrap().clone();
        let limit = query["limit"].min(web.page_cap.lock().unwrap().unwrap_or(usize::MAX));
        let offset = query["offset"];
        let items: Vec<Value> = held.iter().skip(offset).take(limit).cloned().collect();
        Json(json!({
            "items": items,
            "pagination": {
                "total": held.len(), "limit": limit, "offset": offset,
                "has_more": offset + limit < held.len(),
            },
        }))
        .into_response()
    }

    async fn create(
        State(web): State<Arc<WebState>>,
        headers: HeaderMap,
        Json(mut body): Json<Value>,
    ) -> Response {
        let id = body["id"].as_str().unwrap_or_default().to_string();
        if let Some(refused) = web.record("POST", &id, &headers) {
            return refused;
        }
        body["modified_at"] = json!(now());
        web.put(body.clone());
        (StatusCode::CREATED, Json(body)).into_response()
    }

    async fn read(
        State(web): State<Arc<WebState>>,
        Path(id): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        if let Some(refused) = web.record("GET", &id, &headers) {
            return refused;
        }
        if let Some(workflow) = web.held(&id) {
            return Json(workflow).into_response();
        }
        let during = web.during_missing_get.lock().unwrap().clone();
        if let Some(during) = during {
            during().await;
        }
        StatusCode::NOT_FOUND.into_response()
    }

    async fn update(
        State(web): State<Arc<WebState>>,
        Path(id): Path<String>,
        headers: HeaderMap,
        Json(patch): Json<Value>,
    ) -> Response {
        if let Some(refused) = web.record("PUT", &id, &headers) {
            return refused;
        }
        let Some(mut merged) = web.held(&id) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        for (key, value) in patch.as_object().unwrap() {
            merged[key] = value.clone();
        }
        merged["modified_at"] = json!(now());
        web.put(merged.clone());
        let during = web.during_put.lock().unwrap().clone();
        if let Some(during) = during {
            during().await;
        }
        Json(merged).into_response()
    }

    async fn delete(
        State(web): State<Arc<WebState>>,
        Path(id): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        if let Some(refused) = web.record("DELETE", &id, &headers) {
            return refused;
        }
        if web.held(&id).is_none() {
            return StatusCode::NOT_FOUND.into_response();
        }
        web.workflows.lock().unwrap().retain(|w| w["id"] != *id);
        StatusCode::NO_CONTENT.into_response()
    }

    async fn serve(web: Arc<WebState>) -> String {
        let app = Router::new()
            .route(WORKFLOWS_PATH, get(list).post(create))
            .route(
                &format!("{WORKFLOWS_PATH}/{{id}}"),
                get(read).put(update).delete(delete),
            )
            .with_state(web);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        base
    }

    /// A test database, web, and a client signed in to it.
    async fn setup() -> (Arc<PgDb>, Arc<WebState>, WebBackendWorkflowClient) {
        let web = Arc::new(WebState::default());
        let base = serve(web.clone()).await;
        let client = WebBackendWorkflowClient::for_test(&base, BEARER);
        (PgDb::new_for_test().await, web, client)
    }

    /// A signed-in client whose web does not answer.
    async fn unreachable_client() -> WebBackendWorkflowClient {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        WebBackendWorkflowClient::for_test(&base, BEARER)
    }

    /// A workflow the way web's list answers it: both spellings of the creation
    /// time and of the owner, and null where nothing is set.
    fn web_workflow(id: &str, name: &str, modified_at: &str) -> Value {
        json!({
            "id": id,
            "name": name,
            "description": "from web",
            "category": "general",
            "tags": ["t"],
            "setupSteps": [{"type": "shell_command", "id": "s1", "command": "true", "note": null}],
            "verificationSteps": [], "agenticSteps": [], "completionSteps": [],
            "maxIterations": 7,
            "timeoutSeconds": null,
            "provider": "claude", "model": "opus", "promptTemplate": "do it",
            "skipAiSummary": false,
            "logWatchEnabled": true, "healthCheckEnabled": true, "healthCheckUrls": [],
            "preflightCheckEnabled": true, "logSourceSelection": "default",
            "contextIds": [], "disabledContextIds": [], "autoIncludeContexts": true,
            "enableSweep": false, "maxSweepIterations": 5,
            "generatedByTaskRunId": null,
            "stages": null, "stopOnFailure": false, "approvalGate": false,
            "reflectionMode": true,
            "constraintOverrides": null, "modelOverrides": null,
            "createdByUserId": ID_C, "projectId": null,
            "createdAt": PAST, "modified_at": modified_at,
            "created_by_user_id": ID_C, "project_id": null, "created_at": PAST,
        })
    }

    fn request(name: &str) -> CreateUnifiedWorkflowRequest {
        serde_json::from_value(json!({
            "name": name,
            "setup_steps": [{"type": "shell_command", "command": "echo local"}],
        }))
        .unwrap()
    }

    fn edit(fields: Value) -> UpdateUnifiedWorkflowRequest {
        serde_json::from_value(fields).unwrap()
    }

    async fn pending(db: &PgDb, id: &str) -> bool {
        db.get_pending_workflow(id).await.unwrap().is_some()
    }

    async fn local(db: &PgDb, id: &str) -> UnifiedWorkflow {
        db.get_unified_workflow(id).await.unwrap().unwrap()
    }

    async fn local_ids(db: &PgDb) -> Vec<String> {
        let mut ids: Vec<String> = db
            .list_unified_workflows()
            .await
            .unwrap()
            .into_iter()
            .map(|w| w.id)
            .collect();
        ids.sort();
        ids
    }

    async fn sql(db: &PgDb, statement: &str) {
        let conn = db.pool().get().await.unwrap();
        conn.batch_execute(statement).await.unwrap();
    }

    // ---- ids and parsing ---------------------------------------------------

    #[tokio::test]
    async fn two_syncs_leave_one_row_under_the_web_id() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        web.put(web_workflow(ID_B, "b", PAST));

        assert_eq!(sync_with(&db, &client).await.unwrap(), 2);
        assert_eq!(local_ids(&db).await, [ID_A, ID_B]);
        assert_eq!(sync_with(&db, &client).await.unwrap(), 2);
        assert_eq!(local_ids(&db).await, [ID_A, ID_B]);
        assert_eq!(
            web.writes(),
            Vec::<String>::new(),
            "a sync that changed nothing here pushes nothing"
        );
        let stored = local(&db, ID_A).await;
        assert_eq!(
            stored.setup_steps[0],
            json!({"type": "shell_command", "id": "s1", "command": "true", "note": null}),
            "a null inside a step is the step's own and is kept"
        );
    }

    #[tokio::test]
    async fn one_malformed_item_does_not_lose_the_others() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        let mut broken = web_workflow(ID_B, "b", PAST);
        broken["tags"] = json!("not a list");
        web.put(broken);
        web.put(web_workflow("not-a-uuid", "bad id", PAST));
        web.put(web_workflow(ID_C, "bad time", "yesterday"));
        let last = "44444444-4444-4444-8444-444444444444";
        web.put(web_workflow(last, "d", PAST));

        assert_eq!(sync_with(&db, &client).await.unwrap(), 2);
        assert_eq!(local_ids(&db).await, [ID_A, last]);
    }

    #[test]
    fn null_overrides_and_both_spellings_parse() {
        let mut value = web_workflow(ID_A, "a", PAST);
        value["updated_at"] = json!("1999-01-01T00:00:00+00:00");
        value["max_iterations"] = json!(99);
        value["maxIterations"] = Value::Null;
        value["stages"] = json!([{
            "id": "s", "name": "stage", "modelOverrides": null, "model_overrides": null,
            "agenticSteps": [{"type": "prompt", "content": null}],
        }]);
        value["healthCheckUrls"] =
            json!([{"name": "n", "url": "http://x", "expectedStatus": null, "isCritical": null}]);

        let parsed = parse_web_workflow(value).unwrap();
        assert!(parsed.model_overrides.is_empty());
        assert!(parsed.constraint_overrides.is_empty());
        assert_eq!(parsed.updated_at, PAST);
        assert_eq!(
            parsed.max_iterations, None,
            "a cleared canonical key is not refilled from its legacy spelling"
        );
        assert_eq!(parsed.health_check_urls[0].expected_status, 200);
        assert_eq!(
            parsed.stages[0].agentic_steps[0],
            json!({"type": "prompt", "content": null})
        );
    }

    #[tokio::test]
    async fn the_second_page_is_fetched() {
        let (db, web, client) = setup().await;
        *web.page_cap.lock().unwrap() = Some(2);
        for id in [ID_A, ID_B, ID_C] {
            web.put(web_workflow(id, id, PAST));
        }
        assert_eq!(sync_with(&db, &client).await.unwrap(), 3);
        assert_eq!(local_ids(&db).await, [ID_A, ID_B, ID_C]);
    }

    // ---- which copy wins ---------------------------------------------------

    #[tokio::test]
    async fn fields_cleared_on_web_are_cleared_here() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        let before = local(&db, ID_A).await;
        assert_eq!(before.max_iterations, Some(7));
        assert_eq!(before.model.as_deref(), Some("opus"));

        let mut cleared = web_workflow(ID_A, "a", FUTURE);
        for key in ["maxIterations", "provider", "model", "promptTemplate"] {
            cleared[key] = Value::Null;
        }
        web.put(cleared);
        sync_with(&db, &client).await.unwrap();

        let after = local(&db, ID_A).await;
        assert_eq!(after.max_iterations, None);
        assert_eq!(after.provider, None);
        assert_eq!(after.model, None);
        assert_eq!(after.prompt_template, None);
        assert_eq!(after.setup_steps, before.setup_steps);
        assert!(!pending(&db, ID_A).await);
    }

    #[tokio::test]
    async fn a_pending_row_is_not_overwritten_by_a_newer_web_copy() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        web.fail("PUT", 503);
        db.update_unified_workflow(ID_A, &edit(json!({"name": "edited here"})))
            .await
            .unwrap();
        web.put(web_workflow(ID_A, "edited on web", FUTURE));

        assert_eq!(
            db.apply_web_workflow(&client.fetch_workflow(ID_A).await.unwrap())
                .await
                .unwrap(),
            WebWorkflowApplied::KeptPending
        );
        assert!(db.get_workflow_versions(ID_A).await.unwrap().is_empty());
        sync_with(&db, &client).await.unwrap();
        assert_eq!(local(&db, ID_A).await.name, "edited here");
        assert!(pending(&db, ID_A).await, "it still has to be sent");
    }

    #[tokio::test]
    async fn an_edit_from_before_this_release_survives_and_is_sent() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        db.create_unified_workflow_with_id(ID_A, &request("edited here"), false)
            .await
            .unwrap();
        assert!(!pending(&db, ID_A).await, "older builds never set the mark");

        sync_with(&db, &client).await.unwrap();
        assert_eq!(local(&db, ID_A).await.name, "edited here");
        assert_eq!(web.held(ID_A).unwrap()["name"], "edited here");
        assert!(!pending(&db, ID_A).await);
        assert_eq!(
            overwritten_names(&db).await,
            ["a"],
            "web's copy is not lost either"
        );
    }

    /// The names of the web copies kept before an edit made here replaced them.
    async fn overwritten_names(db: &PgDb) -> Vec<String> {
        db.get_workflow_versions(ID_A)
            .await
            .unwrap()
            .into_iter()
            .filter(|v| v.trigger == "web_overwritten")
            .map(|v| {
                let kept: UnifiedWorkflow = serde_json::from_str(&v.workflow_json).unwrap();
                kept.name
            })
            .collect()
    }

    /// The runner reads web only at its start, so an edit made here can meet a
    /// change made on web since then.
    #[tokio::test]
    async fn a_web_change_not_seen_here_is_kept_before_it_is_overwritten() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        let mut changed = web_workflow(ID_A, "edited on web", "2021-01-01T00:00:00.123456+00:00");
        // Enough keys that two serialisations order them differently.
        changed["constraintOverrides"] =
            json!({"a": true, "b": false, "c": true, "d": false, "e": true, "f": false});
        web.put(changed);
        db.toggle_favorite(ID_A).await.unwrap();

        web.fail("PUT", 503);
        for _ in 0..2 {
            assert_eq!(
                push_workflow(&db, &client, ID_A).await,
                PushOutcome::StillPending
            );
        }
        web.fail.lock().unwrap().clear();
        assert_eq!(push_workflow(&db, &client, ID_A).await, PushOutcome::Pushed);
        assert_eq!(web.held(ID_A).unwrap()["name"], "a");
        assert_eq!(
            overwritten_names(&db).await,
            ["edited on web"],
            "kept once, however often the push is tried"
        );
    }

    #[tokio::test]
    async fn an_edit_on_the_copy_web_holds_keeps_no_version() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        for name in ["first", "second"] {
            db.update_unified_workflow(ID_A, &edit(json!({"name": name})))
                .await
                .unwrap();
            assert_eq!(push_workflow(&db, &client, ID_A).await, PushOutcome::Pushed);
            assert_eq!(web.held(ID_A).unwrap()["name"], name);
        }
        assert!(db.get_workflow_versions(ID_A).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_later_local_row_with_the_same_content_is_not_sent() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        sql(
            &db,
            &format!("UPDATE unified_workflows SET updated_at = NOW() WHERE id = '{ID_A}'"),
        )
        .await;
        sync_with(&db, &client).await.unwrap();
        assert_eq!(web.writes(), Vec::<String>::new());
        assert!(!pending(&db, ID_A).await);
    }

    /// An edit that is being written while web's copy is applied, and the other
    /// way round: whoever comes second sees what the first one wrote.
    #[tokio::test]
    async fn an_edit_and_a_web_copy_do_not_overwrite_each_other() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        web.put(web_workflow(ID_A, "edited on web", FUTURE));
        let newer = client.fetch_workflow(ID_A).await.unwrap();
        let wait = std::time::Duration::from_millis(200);

        let mut conn = db.pool().get().await.unwrap();
        let tx = conn.transaction().await.unwrap();
        tx.batch_execute(&format!(
            "UPDATE unified_workflows SET name = 'being edited', sync_pending = true \
             WHERE id = '{ID_A}'"
        ))
        .await
        .unwrap();
        let other = db.clone();
        let apply = tokio::spawn(async move { other.apply_web_workflow(&newer).await });
        tokio::time::sleep(wait).await;
        assert!(!apply.is_finished(), "it waits for the edit");
        tx.commit().await.unwrap();
        assert_eq!(
            apply.await.unwrap().unwrap(),
            WebWorkflowApplied::KeptPending
        );
        assert_eq!(local(&db, ID_A).await.name, "being edited");

        let tx = conn.transaction().await.unwrap();
        tx.batch_execute(&format!(
            "UPDATE unified_workflows SET description = 'from a newer web copy' \
             WHERE id = '{ID_A}'"
        ))
        .await
        .unwrap();
        let other = db.clone();
        let rename = tokio::spawn(async move {
            other
                .update_unified_workflow(ID_A, &edit(json!({"name": "renamed"})))
                .await
        });
        tokio::time::sleep(wait).await;
        assert!(!rename.is_finished(), "it waits for the web copy");
        tx.commit().await.unwrap();
        let renamed = rename.await.unwrap().unwrap();
        assert_eq!(renamed.name, "renamed");
        assert_eq!(renamed.description, "from a newer web copy");
    }

    /// Every exchange with web waits for the one before it.
    #[tokio::test]
    async fn exchanges_with_web_do_not_overlap() {
        let (db, web, client) = with_a_workflow().await;
        db.toggle_favorite(ID_A).await.unwrap();
        let asked = web.requests.lock().unwrap().len();
        let wait = std::time::Duration::from_millis(100);
        {
            let _exchange = WEB_EXCHANGE.lock().await;
            let fetch = fetch_and_store_workflow(&db, &client, ID_A);
            assert!(tokio::time::timeout(wait, fetch).await.is_err());
            let push = push_workflow(&db, &client, ID_A);
            assert!(tokio::time::timeout(wait, push).await.is_err());
            let delete = delete_workflow_everywhere(&db, &client, ID_A);
            assert!(tokio::time::timeout(wait, delete).await.is_err());
            let sync = sync_with(&db, &client);
            assert!(tokio::time::timeout(wait, sync).await.is_err());
        }
        assert_eq!(web.requests.lock().unwrap().len(), asked);
        assert_eq!(push_workflow(&db, &client, ID_A).await, PushOutcome::Pushed);
    }

    #[tokio::test]
    async fn an_emptied_local_row_does_not_reach_web() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        let mut empty = request("a");
        empty.setup_steps.clear();
        db.create_unified_workflow_with_id(ID_A, &empty, false)
            .await
            .unwrap();

        sync_with(&db, &client).await.unwrap();
        assert_eq!(web.writes(), Vec::<String>::new());
        assert_eq!(local(&db, ID_A).await.setup_steps.len(), 1);
    }

    #[tokio::test]
    async fn a_row_generated_from_a_file_is_neither_replaced_nor_sent() {
        let (db, web, client) = setup().await;
        for (id, column) in [(ID_A, "source_file_path"), (ID_B, "source_yaml")] {
            db.create_unified_workflow_with_id(id, &request("command"), false)
                .await
                .unwrap();
            sql(
                &db,
                &format!("UPDATE unified_workflows SET {column} = 'x' WHERE id = '{id}'"),
            )
            .await;
            web.put(web_workflow(id, "from web", FUTURE));

            assert_eq!(
                db.apply_web_workflow(&client.fetch_workflow(id).await.unwrap())
                    .await
                    .unwrap(),
                WebWorkflowApplied::KeptFromFile
            );
            assert_eq!(local(&db, id).await.name, "command");
            db.toggle_favorite(id).await.unwrap();
            db.update_unified_workflow(id, &edit(json!({"name": "again"})))
                .await
                .unwrap();
            assert!(!pending(&db, id).await);
        }
        // An import from YAML takes over a workflow that was waiting to be sent.
        db.create_unified_workflow_with_id(ID_C, &request("mine"), true)
            .await
            .unwrap();
        db.upsert_workflow_from_yaml(ID_C, "mine", "", "name: mine", None)
            .await
            .unwrap();
        assert!(!pending(&db, ID_C).await);
    }

    #[tokio::test]
    async fn the_first_replacement_keeps_one_readable_version() {
        let (db, web, client) = setup().await;
        db.create_unified_workflow_with_id(ID_A, &request("local copy"), false)
            .await
            .unwrap();
        for (name, at) in [
            ("web 1", FUTURE),
            ("web 2", "2999-01-02T00:00:00.123456+00:00"),
        ] {
            web.put(web_workflow(ID_A, name, at));
            sync_with(&db, &client).await.unwrap();
            assert_eq!(local(&db, ID_A).await.name, name);
        }
        let versions = db.get_workflow_versions(ID_A).await.unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].trigger, "web_sync");
        let kept: UnifiedWorkflow = serde_json::from_str(&versions[0].workflow_json).unwrap();
        assert_eq!(kept.name, "local copy");
        assert_eq!(kept.setup_steps[0]["command"], "echo local");
    }

    #[tokio::test]
    async fn a_favourite_survives_a_sync() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        assert!(db.toggle_favorite(ID_A).await.unwrap());
        assert!(pending(&db, ID_A).await);

        sync_with(&db, &client).await.unwrap();
        assert_eq!(web.held(ID_A).unwrap()["isFavorite"], true);
        sync_with(&db, &client).await.unwrap();
        assert!(local(&db, ID_A).await.is_favorite);

        let mut unset = web.held(ID_A).unwrap();
        unset["isFavorite"] = json!(false);
        unset["modified_at"] = json!(FUTURE);
        web.put(unset);
        sync_with(&db, &client).await.unwrap();
        assert!(
            !local(&db, ID_A).await.is_favorite,
            "web's value is carried here"
        );
    }

    #[tokio::test]
    async fn an_unknown_task_run_is_stored_as_none_by_both_reads() {
        let (db, web, client) = setup().await;
        for id in [ID_A, ID_B] {
            let mut generated = web_workflow(id, id, PAST);
            generated["generatedByTaskRunId"] = json!("run-of-another-machine");
            web.put(generated);
        }
        fetch_and_store_workflow(&db, &client, ID_A).await.unwrap();
        assert_eq!(local(&db, ID_A).await.generated_by_task_run_id, None);
        sync_with(&db, &client).await.unwrap();
        assert_eq!(local_ids(&db).await, [ID_A, ID_B]);
    }

    #[tokio::test]
    async fn an_id_that_is_no_workflow_id_is_not_asked_of_web() {
        let (db, web, client) = setup().await;
        for id in ["../users/me", "", "not-an-id"] {
            let answer = fetch_and_store_workflow(&db, &client, id).await;
            assert!(
                matches!(answer, Err(WebWorkflowError::InvalidId(_))),
                "{id:?}: {answer:?}"
            );
        }
        assert!(web.bearers.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn web_sending_no_task_run_keeps_the_local_one() {
        let (db, web, client) = setup().await;
        sql(
            &db,
            "INSERT INTO task_runs (id, task_name, status) VALUES ('run-1', 'r', 'complete')",
        )
        .await;
        let mut generated = web_workflow(ID_A, "a", PAST);
        generated["generatedByTaskRunId"] = json!("run-1");
        web.put(generated);
        sync_with(&db, &client).await.unwrap();
        assert_eq!(
            local(&db, ID_A).await.generated_by_task_run_id.as_deref(),
            Some("run-1")
        );

        web.put(web_workflow(ID_A, "renamed", FUTURE));
        sync_with(&db, &client).await.unwrap();
        let after = local(&db, ID_A).await;
        assert_eq!(after.name, "renamed");
        assert_eq!(after.generated_by_task_run_id.as_deref(), Some("run-1"));
    }

    // ---- sending -----------------------------------------------------------

    #[tokio::test]
    async fn a_failed_push_stays_marked_and_the_next_one_clears_it() {
        let (db, web, client) = setup().await;
        let made = db
            .create_unified_workflow_with_id(ID_A, &request("mine"), true)
            .await
            .unwrap();
        assert_eq!(
            push_workflow(&db, &unreachable_client().await, ID_A).await,
            PushOutcome::StillPending
        );
        assert!(pending(&db, ID_A).await);
        assert_eq!(
            local(&db, ID_A).await.updated_at,
            made.updated_at,
            "a failed push does not change when the edit was made"
        );
        web.fail("POST", 500);
        assert_eq!(
            push_workflow(&db, &client, ID_A).await,
            PushOutcome::StillPending
        );
        assert!(pending(&db, ID_A).await);

        web.fail.lock().unwrap().clear();
        assert_eq!(push_workflow(&db, &client, ID_A).await, PushOutcome::Pushed);
        assert!(!pending(&db, ID_A).await);
        assert_eq!(web.held(ID_A).unwrap()["name"], "mine");
        assert_eq!(
            push_workflow(&db, &client, ID_A).await,
            PushOutcome::NothingToSend
        );
    }

    #[tokio::test]
    async fn fields_cleared_here_reach_web() {
        let (db, web, client) = setup().await;
        let mut on_web = web_workflow(ID_A, "a", PAST);
        on_web["modelOverrides"] = json!({"agentic": {"model": "opus"}});
        web.put(on_web);
        sync_with(&db, &client).await.unwrap();
        assert_eq!(local(&db, ID_A).await.model_overrides.len(), 1);

        // The update request cannot say "no cap", so the cap is cleared the way
        // an import does it; the edit marks the row.
        sql(
            &db,
            &format!("UPDATE unified_workflows SET max_iterations = NULL WHERE id = '{ID_A}'"),
        )
        .await;
        db.update_unified_workflow(ID_A, &edit(json!({"model_overrides": {}})))
            .await
            .unwrap();
        assert_eq!(push_workflow(&db, &client, ID_A).await, PushOutcome::Pushed);
        let held = web.held(ID_A).unwrap();
        assert_eq!(held["maxIterations"], Value::Null);
        assert_eq!(held["modelOverrides"], json!({}));
    }

    #[tokio::test]
    async fn fields_without_a_column_keep_webs_value() {
        let (db, web, client) = setup().await;
        let mut on_web = web_workflow(ID_A, "a", PAST);
        on_web["useWorktree"] = json!(true);
        on_web["maxFixAttempts"] = json!(9);
        web.put(on_web);
        sync_with(&db, &client).await.unwrap();
        db.update_unified_workflow(ID_A, &edit(json!({"name": "renamed"})))
            .await
            .unwrap();
        assert_eq!(push_workflow(&db, &client, ID_A).await, PushOutcome::Pushed);
        let held = web.held(ID_A).unwrap();
        assert_eq!(held["name"], "renamed");
        assert_eq!(held["useWorktree"], true);
        assert_eq!(held["maxFixAttempts"], 9);
    }

    #[tokio::test]
    async fn an_edit_made_during_a_push_stays_marked() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        db.update_unified_workflow(ID_A, &edit(json!({"name": "first"})))
            .await
            .unwrap();
        let editor = db.clone();
        let during: DuringRequest = Box::new(move || {
            let db = editor.clone();
            Box::pin(async move {
                db.update_unified_workflow(ID_A, &edit(json!({"name": "second"})))
                    .await
                    .unwrap();
            })
        });
        *web.during_put.lock().unwrap() = Some(Arc::new(during));
        assert_eq!(
            push_workflow(&db, &client, ID_A).await,
            PushOutcome::StillPending
        );
        assert!(pending(&db, ID_A).await);
        assert_eq!(local(&db, ID_A).await.name, "second");

        *web.during_put.lock().unwrap() = None;
        assert_eq!(push_workflow(&db, &client, ID_A).await, PushOutcome::Pushed);
        assert_eq!(web.held(ID_A).unwrap()["name"], "second");
    }

    /// Web and the runner on one database: web's own write moves `updated_at`
    /// of the row being pushed to the time it answers with.
    #[tokio::test]
    async fn a_database_shared_with_web_ends_not_marked() {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        db.update_unified_workflow(ID_A, &edit(json!({"name": "edited"})))
            .await
            .unwrap();
        let (shared, state) = (db.clone(), web.clone());
        let during: DuringRequest = Box::new(move || {
            let (db, web) = (shared.clone(), state.clone());
            Box::pin(async move {
                let at = web.held(ID_A).unwrap()["modified_at"].clone();
                let at = at.as_str().unwrap();
                sql(
                    &db,
                    &format!(
                        "UPDATE unified_workflows SET updated_at = '{at}' WHERE id = '{ID_A}'"
                    ),
                )
                .await;
            })
        });
        *web.during_put.lock().unwrap() = Some(Arc::new(during));
        assert_eq!(push_workflow(&db, &client, ID_A).await, PushOutcome::Pushed);
        assert!(!pending(&db, ID_A).await);
    }

    /// Web and the runner on one database: a delete made on web takes the row
    /// that is about to be sent.
    #[tokio::test]
    async fn a_row_deleted_while_web_is_asked_is_not_created_there() {
        let (db, web, client) = setup().await;
        db.create_unified_workflow_with_id(ID_A, &request("mine"), true)
            .await
            .unwrap();
        let shared = db.clone();
        let during: DuringRequest = Box::new(move || {
            let db = shared.clone();
            Box::pin(async move {
                db.delete_unified_workflow(ID_A).await.unwrap();
            })
        });
        *web.during_missing_get.lock().unwrap() = Some(Arc::new(during));
        assert_eq!(
            push_workflow(&db, &client, ID_A).await,
            PushOutcome::NothingToSend
        );
        assert_eq!(web.writes(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_workflow_the_runner_made_for_itself_is_never_sent() {
        let (db, web, client) = setup().await;
        // The door demos, meta-workflows, slash commands and generators use.
        db.create_unified_workflow(&request("demo")).await.unwrap();
        sync_with(&db, &client).await.unwrap();
        assert_eq!(web.writes(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_id_of_another_account_stays_marked() {
        let (db, web, client) = setup().await;
        db.create_unified_workflow_with_id(ID_A, &request("mine"), true)
            .await
            .unwrap();
        web.fail("POST", 409);
        assert!(try_push(&db, &client, ID_A)
            .await
            .unwrap_err()
            .contains("another account"));
        assert!(pending(&db, ID_A).await);
    }

    // ---- sign-in -----------------------------------------------------------

    fn stored_client(auth: AuthManager, base: &str) -> WebBackendWorkflowClient {
        WebBackendWorkflowClient::with(Credential::Stored(auth), Some(base.to_string()))
    }

    fn auth_at(path: &std::path::Path) -> AuthManager {
        AuthManager::with_storage_no_keychain(
            crate::secure_storage::SecureStorage::with_path(path.to_path_buf()).unwrap(),
        )
    }

    fn device_jwt() -> String {
        use base64::Engine;
        let encode = |v: Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string().as_bytes())
        };
        format!(
            "{}.{}.sig",
            encode(json!({"alg": "none"})),
            encode(json!({"sub": "device", "exp": chrono::Utc::now().timestamp() + 3600}))
        )
    }

    #[tokio::test]
    async fn the_client_sends_the_cognito_bearer_not_the_device_jwt() {
        let web = Arc::new(WebState::default());
        let base = serve(web.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let auth = auth_at(&dir.path().join("store"));
        auth.store_tokens(&device_jwt(), "").unwrap();

        // A paired device without a user session: nothing web would accept.
        assert_eq!(
            stored_client(auth.clone(), &base)
                .fetch_all_workflows()
                .await
                .unwrap_err(),
            WebWorkflowError::SignedOut
        );
        assert!(web.requests.lock().unwrap().is_empty());

        auth.store_oauth_tokens(
            BEARER,
            "id-token",
            "refresh-token",
            chrono::Utc::now().timestamp() + 3600,
        )
        .unwrap();
        stored_client(auth, &base)
            .fetch_all_workflows()
            .await
            .unwrap();
        assert_eq!(*web.bearers.lock().unwrap(), [format!("Bearer {BEARER}")]);
    }

    #[tokio::test]
    async fn an_unreadable_sign_in_is_not_signed_out() {
        let (db, web, _) = setup().await;
        let base = serve(web.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store");
        std::fs::write(&path, b"not an encrypted store").unwrap();
        let client = stored_client(auth_at(&path), &base);
        assert_eq!(
            client.fetch_all_workflows().await.unwrap_err(),
            WebWorkflowError::CredentialUnreadable
        );

        db.create_unified_workflow_with_id(ID_A, &request("mine"), false)
            .await
            .unwrap();
        let DeleteError::Refused(reason) = delete_workflow_everywhere(&db, &client, ID_A)
            .await
            .unwrap_err()
        else {
            panic!("expected a refusal");
        };
        assert!(reason.contains("sign-in could not be read"), "{reason}");
        assert_eq!(local_ids(&db).await, [ID_A]);
    }

    // ---- deleting ----------------------------------------------------------

    async fn with_a_workflow() -> (Arc<PgDb>, Arc<WebState>, WebBackendWorkflowClient) {
        let (db, web, client) = setup().await;
        web.put(web_workflow(ID_A, "a", PAST));
        sync_with(&db, &client).await.unwrap();
        (db, web, client)
    }

    #[tokio::test]
    async fn a_delete_reaches_web_and_the_workflow_does_not_come_back() {
        let (db, web, client) = with_a_workflow().await;
        assert_eq!(
            delete_workflow_everywhere(&db, &client, ID_A).await,
            Ok(DeleteOutcome::Deleted)
        );
        assert!(web.held(ID_A).is_none());
        sync_with(&db, &client).await.unwrap();
        assert!(local_ids(&db).await.is_empty());
        assert_eq!(
            delete_workflow_everywhere(&db, &client, ID_A).await,
            Ok(DeleteOutcome::NotFound)
        );
    }

    #[tokio::test]
    async fn a_workflow_web_does_not_hold_is_deleted_here() {
        let (db, web, client) = with_a_workflow().await;
        web.workflows.lock().unwrap().clear();
        assert_eq!(
            delete_workflow_everywhere(&db, &client, ID_A).await,
            Ok(DeleteOutcome::Deleted)
        );
        assert!(local_ids(&db).await.is_empty());
    }

    /// Web has deleted it but this database could not: the row that stays must
    /// not be created on web again, and the delete can be tried again.
    #[tokio::test]
    async fn a_delete_that_fails_here_does_not_bring_the_workflow_back_on_web() {
        let (db, web, client) = with_a_workflow().await;
        db.toggle_favorite(ID_A).await.unwrap();
        sql(
            &db,
            "CREATE FUNCTION refuse_delete() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'refused by the test'; END $$; \
             CREATE TRIGGER refuse_delete BEFORE DELETE ON unified_workflows \
             FOR EACH ROW EXECUTE FUNCTION refuse_delete()",
        )
        .await;
        assert!(matches!(
            delete_workflow_everywhere(&db, &client, ID_A).await,
            Err(DeleteError::Local(_))
        ));
        assert!(web.held(ID_A).is_none());
        assert_eq!(
            push_workflow(&db, &client, ID_A).await,
            PushOutcome::NothingToSend
        );
        assert!(web.held(ID_A).is_none());

        sql(&db, "DROP TRIGGER refuse_delete ON unified_workflows").await;
        assert_eq!(
            delete_workflow_everywhere(&db, &client, ID_A).await,
            Ok(DeleteOutcome::Deleted)
        );
    }

    /// A refused delete is no feedback on the generation.
    #[tokio::test]
    async fn a_refused_delete_records_no_feedback() {
        let (db, web, client) = setup().await;
        sql(
            &db,
            "INSERT INTO task_runs (id, task_name, status) VALUES ('run-1', 'r', 'complete')",
        )
        .await;
        let mut generated = web_workflow(ID_A, "a", PAST);
        generated["generatedByTaskRunId"] = json!("run-1");
        web.put(generated);
        sync_with(&db, &client).await.unwrap();
        web.fail("DELETE", 500);
        delete_workflow_everywhere(&db, &client, ID_A)
            .await
            .unwrap_err();
        let conn = db.pool().get().await.unwrap();
        let recorded = conn
            .query("SELECT 1 FROM workflow_generation_feedback", &[])
            .await
            .unwrap();
        assert!(recorded.is_empty());
    }

    #[tokio::test]
    async fn a_signed_out_delete_is_local() {
        let (db, web, _) = with_a_workflow().await;
        let base = serve(web.clone()).await;
        let client = WebBackendWorkflowClient::for_test_as(&base, SignIn::SignedOut);
        assert_eq!(
            delete_workflow_everywhere(&db, &client, ID_A).await,
            Ok(DeleteOutcome::Deleted)
        );
        assert!(local_ids(&db).await.is_empty());
        assert!(web.held(ID_A).is_some());
        assert_eq!(web.writes(), Vec::<String>::new());
    }

    /// Both doors call [`delete_workflow_everywhere`]; this holds the two ways
    /// of answering its outcome to the same meaning.
    #[tokio::test]
    async fn a_refused_delete_keeps_the_row_and_both_doors_say_why() {
        let (db, web, client) = with_a_workflow().await;
        web.fail("DELETE", 401);
        let expired = delete_workflow_everywhere(&db, &client, ID_A).await;
        web.fail("DELETE", 500);
        let broken = delete_workflow_everywhere(&db, &client, ID_A).await;
        let unreachable = delete_workflow_everywhere(&db, &unreachable_client().await, ID_A).await;

        for (outcome, says) in [
            (
                expired,
                "Sign in again, or sign out to delete only this copy",
            ),
            (broken, "web answered 500"),
            (unreachable, "web could not be reached"),
        ] {
            let (status, body) =
                crate::mcp::unified_workflows::delete_answer(ID_A, outcome.clone()).unwrap_err();
            assert_eq!(status, StatusCode::BAD_GATEWAY);
            let http = body.0.error.unwrap();
            assert!(http.contains(says), "{http}");
            let graphql = crate::graphql::mutation::delete_answer(outcome).unwrap_err();
            assert_eq!(graphql.message, http);
        }
        assert_eq!(local_ids(&db).await, [ID_A]);
        assert!(web.held(ID_A).is_some());

        let gone = Ok(DeleteOutcome::NotFound);
        let (status, _) =
            crate::mcp::unified_workflows::delete_answer(ID_A, gone.clone()).unwrap_err();
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!crate::graphql::mutation::delete_answer(gone).unwrap());
        let done = Ok(DeleteOutcome::Deleted);
        assert!(crate::mcp::unified_workflows::delete_answer(ID_A, done.clone()).is_ok());
        assert!(crate::graphql::mutation::delete_answer(done).unwrap());
    }
}
