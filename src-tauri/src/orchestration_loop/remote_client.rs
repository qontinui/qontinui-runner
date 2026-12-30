//! HTTP clients for communicating with target runners and the supervisor.

use serde::Deserialize;
use std::time::Duration;

/// Client for interacting with a target runner's HTTP API.
pub struct RunnerClient {
    client: reqwest::Client,
    base_url: String,
}

/// Client for interacting with the supervisor's HTTP API.
pub struct SupervisorClient {
    client: reqwest::Client,
    base_url: String,
}

#[derive(Deserialize)]
struct ApiResponse<T> {
    pub success: bool,
    pub data: Option<T>,
    pub error: Option<String>,
}

impl RunnerClient {
    pub fn new(port: u16) -> Self {
        // The base URL is always the loopback runner, so an `HTTP_PROXY` in
        // the environment must not route these requests away from it.
        let client = qontinui_runner_lib::outbound_net::client_builder()
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .build()
            .expect("Failed to create HTTP client");

        Self {
            client,
            base_url: format!("http://127.0.0.1:{}", port),
        }
    }

    /// Check if the runner's API is responding.
    pub async fn is_healthy(&self) -> bool {
        self.client
            .get(format!("{}/health", self.base_url))
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// Start a workflow and return its task_run_id.
    pub async fn start_workflow(&self, workflow_id: &str) -> Result<String, String> {
        self.start_workflow_with_overrides(workflow_id, &serde_json::json!({}))
            .await
    }

    /// Start a workflow with config overrides and return its task_run_id.
    /// Overrides are applied to the LoopConfig before execution (e.g. model, max_iterations).
    pub async fn start_workflow_with_overrides(
        &self,
        workflow_id: &str,
        overrides: &serde_json::Value,
    ) -> Result<String, String> {
        let url = format!("{}/unified-workflows/{}/run", self.base_url, workflow_id);

        let mut body = serde_json::json!({
            "force_fresh_start": true,
        });
        if let Some(obj) = overrides.as_object() {
            if !obj.is_empty() {
                body["overrides"] = overrides.clone();
            }
        }

        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Failed to start workflow: {}", e))?;

        let resp_body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse start response: {}", e))?;

        // Handle ApiResponse wrapper
        let data = if resp_body.get("success").is_some() {
            resp_body.get("data").cloned().unwrap_or(resp_body.clone())
        } else {
            resp_body
        };

        data.get("task_run_id")
            .or_else(|| data.get("id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| format!("No task_run_id in response: {}", data))
    }

    /// Poll a task run until it completes. Returns the workflow state.
    pub async fn poll_until_complete(
        &self,
        task_run_id: &str,
        stop_rx: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<serde_json::Value, String> {
        let poll_interval = Duration::from_secs(5);
        let mut stale_count = 0u32;

        loop {
            // Check stop signal
            if *stop_rx.borrow() {
                return Err("Loop stopped".to_string());
            }

            // Check workflow state
            let url = format!("{}/task-runs/{}/workflow-state", self.base_url, task_run_id);
            if let Ok(resp) = self.client.get(&url).send().await {
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    let data = if body.get("success").is_some() {
                        body.get("data").cloned().unwrap_or(body.clone())
                    } else {
                        body
                    };

                    if data.get("is_complete").and_then(|v| v.as_bool()) == Some(true) {
                        return Ok(data);
                    }

                    stale_count += 1;

                    // Fallback: check task run status directly after many stale polls
                    if stale_count > 10 {
                        if let Ok(status) = self.get_task_run_status(task_run_id).await {
                            if matches!(
                                status.as_str(),
                                "completed" | "complete" | "failed" | "stopped"
                            ) {
                                let mut result = data;
                                result["is_complete"] = serde_json::Value::Bool(true);
                                return Ok(result);
                            }
                        }
                        stale_count = 0;
                    }
                }
            }

            tokio::time::sleep(poll_interval).await;
        }
    }

    /// Get the status field of a task run.
    async fn get_task_run_status(&self, task_run_id: &str) -> Result<String, String> {
        let url = format!("{}/task-runs/{}", self.base_url, task_run_id);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Failed to get task run: {}", e))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse task run: {}", e))?;

        let data = if body.get("success").is_some() {
            body.get("data").cloned().unwrap_or(body.clone())
        } else {
            body
        };

        data.get("status")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "No status field".to_string())
    }

    /// Trigger reflection on a completed task run.
    /// Returns the reflection task_run_id, or None if already running.
    pub async fn trigger_reflection(&self, task_run_id: &str) -> Result<Option<String>, String> {
        let url = format!("{}/reflection/trigger/{}", self.base_url, task_run_id);
        let resp = self
            .client
            .post(&url)
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(|e| format!("Failed to trigger reflection: {}", e))?;

        if resp.status().as_u16() == 409 {
            // Already running — find the existing reflection
            return self.find_reflection_for(task_run_id).await;
        }

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse reflection response: {}", e))?;

        let data = if body.get("success").is_some() {
            body.get("data").cloned().unwrap_or(body.clone())
        } else {
            body
        };

        let id = data
            .get("task_run_id")
            .or_else(|| data.get("id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        Ok(id)
    }

    /// Find an auto-triggered reflection for a source task run.
    async fn find_reflection_for(
        &self,
        source_task_run_id: &str,
    ) -> Result<Option<String>, String> {
        let url = format!("{}/task-runs", self.base_url);
        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Failed to list task runs: {}", e))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse task runs: {}", e))?;

        let data = if body.get("success").is_some() {
            body.get("data").cloned().unwrap_or(body.clone())
        } else {
            body
        };

        if let Some(runs) = data.as_array() {
            for run in runs {
                let is_reflection = run
                    .get("is_reflection")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let source = run
                    .get("reflection_source_task_run_id")
                    .and_then(|v| v.as_str());

                if is_reflection && source == Some(source_task_run_id) {
                    return Ok(run
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()));
                }
            }
        }

        Ok(None)
    }

    /// Count new reflection fixes for a task run.
    pub async fn count_reflection_fixes(
        &self,
        reflection_task_run_id: &str,
    ) -> Result<u32, String> {
        let url = format!(
            "{}/task-runs/{}/reflection-fixes",
            self.base_url, reflection_task_run_id
        );

        if let Ok(resp) = self.client.get(&url).send().await {
            if let Ok(body) = resp.json::<serde_json::Value>().await {
                let data = if body.get("success").is_some() {
                    body.get("data").cloned().unwrap_or(body.clone())
                } else {
                    body
                };

                if let Some(arr) = data.as_array() {
                    return Ok(arr.len() as u32);
                }
            }
        }

        // Fallback: check output
        let url = format!(
            "{}/task-runs/{}/output?tail_chars=5000",
            self.base_url, reflection_task_run_id
        );
        if let Ok(resp) = self.client.get(&url).send().await {
            if let Ok(text) = resp.text().await {
                let count = text
                    .lines()
                    .filter(|l| {
                        let lower = l.to_lowercase();
                        lower.contains("fixed") || lower.contains("fix applied")
                    })
                    .count();
                return Ok(count as u32);
            }
        }

        Ok(0)
    }

    /// Generate a workflow from a description. Returns (workflow_id, task_run_id).
    pub async fn generate_workflow(
        &self,
        description: &str,
        context: Option<&str>,
        context_ids: Option<&[String]>,
    ) -> Result<(String, String), String> {
        let url = format!("{}/unified-workflows/generate-async", self.base_url);

        let mut body = serde_json::json!({
            "description": description,
            "max_fix_iterations": 3,
        });

        if let Some(ctx) = context {
            body["inline_context"] = serde_json::Value::String(ctx.to_string());
        }
        if let Some(ids) = context_ids {
            body["context_ids"] = serde_json::json!(ids);
        }

        let resp = self
            .client
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("Failed to start workflow generation: {}", e))?;

        let resp_body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse generate response: {}", e))?;

        let data = if resp_body.get("success").is_some() {
            resp_body.get("data").cloned().unwrap_or(resp_body.clone())
        } else {
            resp_body
        };

        let task_run_id = data
            .get("task_run_id")
            .or_else(|| data.get("id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| format!("No task_run_id in generate response: {}", data))?;

        // Poll until the meta-workflow completes
        let stop_rx_dummy = tokio::sync::watch::channel(false).1;
        let result = self
            .poll_until_complete(&task_run_id, &stop_rx_dummy)
            .await?;

        // Fetch result-data which contains the generated_workflow_id
        let result_url = format!("{}/task-runs/{}/result-data", self.base_url, task_run_id);
        let result_resp = self
            .client
            .get(&result_url)
            .send()
            .await
            .map_err(|e| format!("Failed to fetch result-data: {}", e))?;

        let result_body: serde_json::Value = result_resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse result-data: {}", e))?;

        let result_data = if result_body.get("success").is_some() {
            result_body
                .get("data")
                .cloned()
                .unwrap_or(result_body.clone())
        } else {
            result_body
        };

        let workflow_id = result_data
            .get("generated_workflow_id")
            .or_else(|| result_data.get("workflow_id"))
            .or_else(|| result.get("generated_workflow_id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| format!("No generated_workflow_id in result-data: {}", result_data))?;

        Ok((workflow_id, task_run_id))
    }

    /// Get the full list of reflection fixes for a task run.
    pub async fn get_reflection_fixes(
        &self,
        task_run_id: &str,
    ) -> Result<Vec<serde_json::Value>, String> {
        let url = format!(
            "{}/task-runs/{}/reflection-fixes",
            self.base_url, task_run_id
        );

        let resp = self
            .client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Failed to get reflection fixes: {}", e))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse reflection fixes: {}", e))?;

        let data = if body.get("success").is_some() {
            body.get("data").cloned().unwrap_or(body.clone())
        } else {
            body
        };

        Ok(data.as_array().cloned().unwrap_or_default())
    }

    /// Wait for the fixer workflow associated with a source task run to complete.
    /// Returns Ok(true) if fixer completed, Ok(false) if timed out or no fixer found,
    /// or Err("Loop stopped") if the stop signal is received.
    pub async fn wait_for_fixer_complete(
        &self,
        source_task_run_id: &str,
        timeout_secs: u64,
        stop_rx: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<bool, String> {
        let deadline = std::time::Duration::from_secs(timeout_secs);
        let poll = std::time::Duration::from_secs(5);
        let start = std::time::Instant::now();

        // Short initial delay (5s) to let the fixer be created, but abort on stop signal.
        let mut stop_rx_clone = stop_rx.clone();
        tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
            _ = stop_rx_clone.changed() => {
                if *stop_rx.borrow() {
                    return Err("Loop stopped".to_string());
                }
            }
        }

        loop {
            if *stop_rx.borrow() {
                return Err("Loop stopped".to_string());
            }

            if start.elapsed() > deadline {
                return Ok(false);
            }

            // Query task runs to find a fixer for this source
            let url = format!(
                "{}/task-runs?parent_task_run_id={}&limit=50",
                self.base_url, source_task_run_id
            );
            if let Ok(resp) = self.client.get(&url).send().await {
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    let data = if body.get("success").is_some() {
                        body.get("data").cloned().unwrap_or(body.clone())
                    } else {
                        body
                    };

                    if let Some(runs) = data.as_array() {
                        for run in runs {
                            let is_fixer = run
                                .get("is_fixer")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            if !is_fixer {
                                continue;
                            }
                            let status = run
                                .get("status")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown");
                            if matches!(status, "completed" | "complete" | "failed" | "stopped") {
                                return Ok(true);
                            }
                            // Fixer exists but still running — keep waiting
                        }
                    }
                }
            }

            let mut stop_rx_clone2 = stop_rx.clone();
            tokio::select! {
                _ = tokio::time::sleep(poll) => {}
                _ = stop_rx_clone2.changed() => {
                    if *stop_rx.borrow() {
                        return Err("Loop stopped".to_string());
                    }
                }
            }
        }
    }

    /// Get the status of a task run (public version).
    pub async fn get_task_run_status_pub(&self, task_run_id: &str) -> Result<String, String> {
        self.get_task_run_status(task_run_id).await
    }

    /// Get page health diagnostic from UI Bridge.
    pub async fn get_page_health(&self) -> Result<serde_json::Value, String> {
        let url = format!("{}/ui-bridge/control/page-health", self.base_url);
        let resp = self
            .client
            .post(&url)
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(|e| format!("Failed to get page health: {}", e))?;
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse page health: {}", e))?;
        let data = if body.get("success").is_some() {
            body.get("data").cloned().unwrap_or(body.clone())
        } else {
            body
        };
        Ok(data)
    }

    /// Get a DOM snapshot from UI Bridge.
    pub async fn get_ui_snapshot(&self) -> Result<serde_json::Value, String> {
        let url = format!("{}/ui-bridge/control/snapshot", self.base_url);
        let resp = self
            .client
            .post(&url)
            .json(&serde_json::json!({}))
            .send()
            .await
            .map_err(|e| format!("Failed to get UI snapshot: {}", e))?;
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| format!("Failed to parse UI snapshot: {}", e))?;
        let data = if body.get("success").is_some() {
            body.get("data").cloned().unwrap_or(body.clone())
        } else {
            body
        };
        Ok(data)
    }

    /// Run assertions against the current UI state via UI Bridge.
    ///
    /// `POST /ui-bridge/control/assert` takes ONE assertion per request — a
    /// `StructuredAssertRequest` body (`query`, `queryType`, `assertion`,
    /// `expected`, `attribute`) — so each configured assertion is posted on its
    /// own, as `DiagnosePhaseConfig::assertions` documents. Coord finding
    /// 0181f3d4: this used to post `{"assertions": [...]}` in one request,
    /// which the route rejects at deserialization, so every configured
    /// assertion read as failed.
    ///
    /// Returns one result per assertion, in order. A transport error, a non-2xx
    /// status or an unparseable body becomes that assertion's
    /// `{"passed": false, "error": …, "assertion": <the request>}` entry, so a
    /// refused assertion is reported as refused rather than as a failed check.
    pub async fn run_assertions(
        &self,
        assertions: &[serde_json::Value],
    ) -> Result<Vec<serde_json::Value>, String> {
        let url = format!("{}/ui-bridge/control/assert", self.base_url);
        let mut results = Vec::with_capacity(assertions.len());
        for assertion in assertions {
            results.push(self.run_one_assertion(&url, assertion).await);
        }
        Ok(results)
    }

    async fn run_one_assertion(
        &self,
        url: &str,
        assertion: &serde_json::Value,
    ) -> serde_json::Value {
        let resp = match self.client.post(url).json(assertion).send().await {
            Ok(resp) => resp,
            Err(e) => return assertion_error(assertion, format!("Failed to run assertion: {}", e)),
        };
        let status = resp.status();
        let text = match resp.text().await {
            Ok(text) => text,
            Err(e) => {
                return assertion_error(
                    assertion,
                    format!("Failed to read assertion response (HTTP {}): {}", status, e),
                )
            }
        };
        assertion_result_from_response(assertion, status.as_u16(), &text)
    }

    /// Wait for the runner to become healthy.
    /// Returns false if the timeout elapses or the stop signal is received.
    pub async fn wait_for_healthy(
        &self,
        timeout_secs: u64,
        stop_rx: &tokio::sync::watch::Receiver<bool>,
    ) -> bool {
        let deadline = Duration::from_secs(timeout_secs);
        let poll = Duration::from_secs(2);
        let start = std::time::Instant::now();

        loop {
            if *stop_rx.borrow() {
                return false;
            }

            if start.elapsed() > deadline {
                return false;
            }

            if self.is_healthy().await {
                return true;
            }

            let mut stop_rx_clone = stop_rx.clone();
            tokio::select! {
                _ = tokio::time::sleep(poll) => {}
                _ = stop_rx_clone.changed() => {
                    if *stop_rx.borrow() {
                        return false;
                    }
                }
            }
        }
    }
}

impl SupervisorClient {
    pub fn new(port: u16) -> Self {
        let client = qontinui_runner_lib::outbound_net::client_builder()
            .timeout(Duration::from_secs(30))
            .build()
            .expect("Failed to create HTTP client");

        Self {
            client,
            base_url: format!("http://127.0.0.1:{}", port),
        }
    }

    /// Restart a runner by ID.
    pub async fn restart_runner(&self, runner_id: &str, rebuild: bool) -> Result<(), String> {
        let url = format!("{}/runners/{}/restart", self.base_url, runner_id);
        let resp = self
            .client
            .post(&url)
            .json(&serde_json::json!({ "rebuild": rebuild, "source": "workflow_loop" }))
            .send()
            .await
            .map_err(|e| format!("Failed to restart runner: {}", e))?;

        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!("Supervisor returned error: {}", body));
        }

        Ok(())
    }
}

/// One assertion's entry for a request that produced no route verdict.
fn assertion_error(assertion: &serde_json::Value, error: String) -> serde_json::Value {
    serde_json::json!({ "passed": false, "error": error, "assertion": assertion })
}

/// Read one `POST /ui-bridge/control/assert` response into that assertion's
/// result: the `data` of a success envelope (an `AssertResult`), else an
/// error entry naming the status and the body the route sent.
fn assertion_result_from_response(
    assertion: &serde_json::Value,
    status: u16,
    body: &str,
) -> serde_json::Value {
    let parsed: Option<serde_json::Value> = serde_json::from_str(body).ok();
    if (200..300).contains(&status) {
        if let Some(data) = parsed
            .as_ref()
            .filter(|b| b.get("success").and_then(|v| v.as_bool()) == Some(true))
            .and_then(|b| b.get("data"))
            .filter(|d| d.is_object())
        {
            return data.clone();
        }
    }
    let detail = parsed
        .as_ref()
        .and_then(|b| b.get("error"))
        .map(|e| {
            e.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| e.to_string())
        })
        .unwrap_or_else(|| body.trim().to_owned());
    assertion_error(
        assertion,
        format!("Assertion request refused (HTTP {}): {}", status, detail),
    )
}

#[cfg(test)]
mod run_assertions_tests {
    //! Coord finding 0181f3d4: `run_assertions` posted every configured
    //! assertion in one `{"assertions": [...]}` body, which
    //! `POST /ui-bridge/control/assert` rejects at deserialization, so every
    //! diagnose-phase assertion read as failed. These serve a stub route that
    //! deserializes the route's OWN request type, so the shape is checked
    //! against what the real route accepts.

    use super::{assertion_result_from_response, RunnerClient};
    use crate::mcp::ui_bridge::structured_assert::StructuredAssertRequest;
    use axum::{routing::post, Json, Router};
    use serde_json::json;

    async fn serve_stub_assert_route() -> u16 {
        // The stub passes `query == "#ok"` and fails anything else, so the
        // test can tell results apart and see their order.
        let app = Router::new().route(
            "/ui-bridge/control/assert",
            post(|Json(request): Json<StructuredAssertRequest>| async move {
                let passed = request.query == "#ok";
                Json(json!({
                    "success": true,
                    "data": {
                        "passed": passed,
                        "assertion": request.assertion,
                        "query": request.query,
                        "actual": {},
                        "expected": null,
                        "message": "stub",
                    }
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let port = listener.local_addr().expect("a bound address").port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.expect("the stub serves");
        });
        port
    }

    #[tokio::test]
    async fn each_assertion_is_posted_as_its_own_request_the_route_accepts() {
        let port = serve_stub_assert_route().await;
        let assertions = vec![
            json!({ "query": "#ok", "assertion": "exists" }),
            json!({ "query": "#missing", "queryType": "css", "assertion": "exists" }),
            // Not a StructuredAssertRequest: the route refuses it.
            json!({ "type": "visible", "role": "tab" }),
        ];
        let results = RunnerClient::new(port)
            .run_assertions(&assertions)
            .await
            .expect("run_assertions answers");

        assert_eq!(results.len(), 3, "one result per assertion: {results:?}");
        assert_eq!(results[0]["passed"], json!(true), "{results:?}");
        assert_eq!(results[0]["query"], json!("#ok"), "{results:?}");
        assert_eq!(results[1]["passed"], json!(false), "{results:?}");
        assert_eq!(results[1]["query"], json!("#missing"), "{results:?}");
        assert!(
            results[1].get("error").is_none(),
            "a failed check is not a refusal: {results:?}"
        );
        assert_eq!(results[2]["passed"], json!(false), "{results:?}");
        let error = results[2]["error"].as_str().unwrap_or("");
        assert!(
            error.contains("HTTP 422"),
            "a refused assertion names the refusal: {error}"
        );
        assert_eq!(
            results[2]["assertion"], assertions[2],
            "the refused request is echoed"
        );
    }

    #[test]
    fn a_failure_envelope_becomes_an_error_entry_naming_its_message() {
        let assertion = json!({ "query": "x", "assertion": "bogus" });
        let result = assertion_result_from_response(
            &assertion,
            400,
            r#"{"success":false,"data":null,"error":"Invalid assertion 'bogus'"}"#,
        );
        assert_eq!(result["passed"], json!(false));
        assert_eq!(
            result["error"],
            json!("Assertion request refused (HTTP 400): Invalid assertion 'bogus'")
        );
    }

    #[test]
    fn a_success_envelope_yields_its_assert_result() {
        let assertion = json!({ "query": "x", "assertion": "exists" });
        let result = assertion_result_from_response(
            &assertion,
            200,
            r#"{"success":true,"data":{"passed":true,"query":"x"}}"#,
        );
        assert_eq!(result, json!({ "passed": true, "query": "x" }));
    }
}
