//! Playwright script execution
//!
//! Contains the run_script function and CDP wrapper generation.

use super::parser::{
    collect_error_context, collect_screenshots, find_trace_file, find_video_files,
    parse_playwright_json,
};
use super::results::{PlaywrightResult, StructuredTestOutput, WorkflowStatus};
use super::script_storage::{
    get_results_dir, get_script, load_script_library, save_script_library,
};
use super::types::DisplayMode;
use crate::executor::file_logger::{FileLogger, PlaywrightLogParams};
use crate::settings;
use crate::str_utils::truncate_str_ellipsis;
use crate::terminal::strip_ansi;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::{info, warn};
use uuid::Uuid;

/// Generate a wrapper script that connects to an existing Chrome browser via CDP
/// instead of launching a new browser instance.
fn generate_cdp_wrapper_script(original_script: &str, _target_url: &str) -> String {
    // We need to transform the script to:
    // 1. Use chromium.connectOverCDP instead of launching a new browser
    // 2. Use the existing page from the connected browser
    // 3. Execute the test logic on that page
    // Note: We intentionally don't navigate - the test runs on whatever page is open

    format!(
        r#"import {{ chromium, test as baseTest, expect }} from '@playwright/test';

// CDP connection wrapper - connects to existing Chrome browser
// Chrome must be started with: chrome.exe --remote-debugging-port=9222

const test = baseTest.extend<{{ cdpPage: import('@playwright/test').Page }}>( {{
  cdpPage: async ({{}}, use) => {{
    // Connect to Chrome running with remote debugging
    const browser = await chromium.connectOverCDP('http://127.0.0.1:9222');

    // Get the first context (usually the main browser window)
    const contexts = browser.contexts();
    if (contexts.length === 0) {{
      throw new Error('No browser contexts found. Make sure Chrome has at least one window open.');
    }}
    const context = contexts[0];

    // Get the first page or create one
    const pages = context.pages();
    const page = pages.length > 0 ? pages[0] : await context.newPage();

    await use(page);

    // Don't close the browser - we want to keep the user's session
  }},
}});

// Re-export expect for use in tests
export {{ expect }};

// Original test adapted to use CDP connection
test('CDP: Test on existing browser', async ({{ cdpPage: page }}) => {{
  // Using the page as-is - no navigation, test runs on whatever page is open
  // This is the whole point of "Open Browser" mode!

  // ========================================
  // Original test logic extracted below:
  // ========================================

{extracted_test_body}
}});
"#,
        extracted_test_body = extract_test_body(original_script)
    )
}

/// Extract the test body from a Playwright script, removing the import and test wrapper
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn extract_test_body(script: &str) -> String {
    // Find the test body between the async ({ page }) => { and the closing });
    // This is a simplified extraction - it looks for common patterns

    let script = script.trim();

    // Try to find the test function body
    if let Some(start) = script.find("async ({ page })") {
        if let Some(arrow_pos) = script[start..].find("=>") {
            let body_start = start + arrow_pos + 2;
            // Find the opening brace
            if let Some(brace_start) = script[body_start..].find('{') {
                let actual_start = body_start + brace_start + 1;
                // Find the matching closing brace (simplified - just find the last });)
                if let Some(end) = script.rfind("});") {
                    let body = &script[actual_start..end];
                    // Indent the body content
                    return body
                        .lines()
                        .map(|line| format!("  {}", line))
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
        }
    }

    // Also try with destructured page in different formats
    if let Some(start) = script.find("async ({") {
        if let Some(arrow_pos) = script[start..].find("=>") {
            let body_start = start + arrow_pos + 2;
            if let Some(brace_start) = script[body_start..].find('{') {
                let actual_start = body_start + brace_start + 1;
                if let Some(end) = script.rfind("});") {
                    let body = &script[actual_start..end];
                    return body
                        .lines()
                        .map(|line| format!("  {}", line))
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
        }
    }

    // Fallback: return original script as a comment with a placeholder
    format!(
        "  // Could not extract test body automatically.\n  // Original script:\n{}",
        script
            .lines()
            .map(|line| format!("  // {}", line))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// The `testDir` of `playwright.config.ts`: Playwright runs no script outside it.
const USER_SCRIPTS_DIR: &str = "playwright-user-scripts";

/// What a flow script's run may take on top of the time limit of its tests, for
/// Playwright's own start and report. It also needs some 15 seconds to close
/// a page that hangs.
const OWN_TIME: Duration = Duration::from_secs(30);

/// How long a flow script's run may take to wind down once its time is up,
/// before it is killed.
const WIND_DOWN: Duration = Duration::from_secs(15);

/// The folder whose `node_modules` holds `@playwright/test`: the nearest one
/// above this executable. A script must lie below that folder, because Node
/// looks for the package from the script's own location.
pub fn find_playwright_dir() -> Result<PathBuf, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("Failed to get executable path: {}", e))?;
    playwright_dir_above(&exe)
}

fn playwright_dir_above(exe: &Path) -> Result<PathBuf, String> {
    exe.ancestors()
        .skip(1)
        .find(|dir| dir.join("node_modules/@playwright/test").exists())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            format!(
                "Could not find @playwright/test: no folder above {} has it in node_modules. \
                 An installed runner carries no Node packages, so this works only in a runner \
                 started from a source checkout, after `pnpm install`.",
                exe.display()
            )
        })
}

/// Execute a Playwright script and return the result
pub fn run_script(
    id: &str,
    target_url_override: Option<String>,
) -> Result<PlaywrightResult, String> {
    let script = get_script(id).ok_or_else(|| format!("Script not found: {}", id))?;

    let runner_dir = find_playwright_dir()?;

    // Create a user-scripts subdirectory in the runner directory for test files
    // This ensures Node.js can find @playwright/test from the test file's location
    let user_scripts_dir = runner_dir.join(USER_SCRIPTS_DIR);
    fs::create_dir_all(&user_scripts_dir)
        .map_err(|e| format!("Failed to create user scripts directory: {}", e))?;

    // Write the script file
    let script_file = user_scripts_dir.join(format!("{}.spec.ts", id));

    // Prepare script content with potential URL override
    let mut content = script.script_content.clone();
    if let Some(url) = target_url_override {
        if content.contains("baseURL:") {
            let re = regex::Regex::new(r#"baseURL:\s*['"`][^'"`]*['"`]"#)
                .map_err(|e| format!("Regex error: {}", e))?;
            content = re
                .replace(&content, format!(r#"baseURL: '{}'"#, url))
                .to_string();
        }
    }

    // For CDP connection mode, wrap the script to connect to existing browser
    if script.display_mode == DisplayMode::ConnectExisting {
        content = generate_cdp_wrapper_script(&content, &script.target_url);
    }

    fs::write(&script_file, &content).map_err(|e| format!("Failed to write script file: {}", e))?;

    // Prepare output directory for this run
    let results_dir = get_results_dir()?;
    let run_id = Uuid::new_v4().to_string();
    let output_dir = results_dir.join(&run_id);
    fs::create_dir_all(&output_dir)
        .map_err(|e| format!("Failed to create output directory: {}", e))?;

    info!(
        "Executing playwright script: {} (browser: {}, display_mode: {:?})",
        script.name, script.browser, script.display_mode
    );

    let start_time = std::time::Instant::now();
    let system = std::env::consts::OS;

    // Build args - just use the filename since playwright.config.ts sets testDir
    let script_filename = format!("{}.spec.ts", id);
    let mut args = vec![
        "playwright".to_string(),
        "test".to_string(),
        script_filename,
        "--reporter=json".to_string(),
        format!("--output={}", output_dir.to_string_lossy()),
        format!("--timeout={}", script.timeout_seconds * 1000),
    ];

    // Add headed flag based on display mode
    match script.display_mode {
        DisplayMode::Headless => {
            // Default behavior, no extra args needed
        }
        DisplayMode::Headed => {
            args.push("--headed".to_string());
        }
        DisplayMode::ConnectExisting => {
            // For CDP connection, we need to use headed mode and connect to existing browser
            // The script content should use connectOverCDP - see generate_cdp_wrapper_script
            args.push("--headed".to_string());
        }
    }

    // Load Playwright settings to pass as environment variables
    let playwright_settings = settings::get_playwright_settings();
    info!("Playwright settings loaded: skip_web_server={}, has_username={}, has_password={}, has_base_url={}",
        playwright_settings.skip_web_server,
        playwright_settings.test_username.is_some(),
        playwright_settings.test_password.is_some(),
        playwright_settings.base_url.is_some()
    );

    let output = if system == "windows" {
        // On Windows, use cmd.exe to ensure npx is found via PATH
        let npx_args = std::iter::once("npx".to_string())
            .chain(args)
            .collect::<Vec<_>>()
            .join(" ");

        info!(
            "Running Playwright via cmd.exe in dir {}: {}",
            runner_dir.display(),
            npx_args
        );

        let mut cmd = crate::process_helpers::cmd_no_window();
        cmd.args(["/c", &npx_args]).current_dir(&runner_dir);

        // Set Playwright environment variables from settings
        if let Some(username) = &playwright_settings.test_username {
            cmd.env("PLAYWRIGHT_TEST_USERNAME", username);
        }
        if let Some(password) = &playwright_settings.test_password {
            cmd.env("PLAYWRIGHT_TEST_PASSWORD", password);
        }
        if let Some(base_url) = &playwright_settings.base_url {
            cmd.env("PLAYWRIGHT_BASE_URL", base_url);
        }
        if playwright_settings.skip_web_server {
            cmd.env("SKIP_WEB_SERVER", "1");
        }

        cmd.output()
            .map_err(|e| format!("Failed to execute playwright via cmd.exe: {}", e))?
    } else {
        info!(
            "Running Playwright in dir {}: npx {}",
            runner_dir.display(),
            args.join(" ")
        );

        let mut cmd = crate::process_helpers::no_window("npx");
        cmd.args(&args).current_dir(&runner_dir);

        // Set Playwright environment variables from settings
        if let Some(username) = &playwright_settings.test_username {
            cmd.env("PLAYWRIGHT_TEST_USERNAME", username);
        }
        if let Some(password) = &playwright_settings.test_password {
            cmd.env("PLAYWRIGHT_TEST_PASSWORD", password);
        }
        if let Some(base_url) = &playwright_settings.base_url {
            cmd.env("PLAYWRIGHT_BASE_URL", base_url);
        }
        if playwright_settings.skip_web_server {
            cmd.env("SKIP_WEB_SERVER", "1");
        }

        cmd.output()
            .map_err(|e| format!("Failed to execute playwright: {}", e))?
    };

    // Clean up the script file after execution
    let _ = fs::remove_file(&script_file);

    let duration_ms = start_time.elapsed().as_millis() as u64;
    let executed_at = chrono::Utc::now().to_rfc3339();

    // Parse JSON output
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    info!("Playwright stdout length: {}", stdout.len());
    if !stderr.is_empty() {
        warn!("Playwright stderr: {}", stderr);
    }

    // Try to parse JSON reporter output
    let (tests_passed, tests_failed, tests_skipped, specs, error) = parse_playwright_json(&stdout);

    let passed = tests_failed == 0 && output.status.success();

    // Collect screenshots from output directory
    let screenshots = collect_screenshots(&output_dir);

    // Build structured output for AI analysis
    // Include both stdout (after JSON) and stderr for complete picture
    let mut console_lines: Vec<String> = Vec::new();

    // Add stderr (contains line reporter output showing step-by-step progress)
    for line in stderr.lines() {
        console_lines.push(line.to_string());
    }

    // Add any non-JSON stdout lines (might have useful info)
    for line in stdout.lines() {
        // Skip JSON lines (they start with { or are part of JSON structure)
        let trimmed = line.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with('{')
            && !trimmed.starts_with('}')
            && !trimmed.starts_with('[')
            && !trimmed.starts_with(']')
            && !trimmed.starts_with('"')
        {
            console_lines.push(line.to_string());
        }
    }

    // Collect page snapshot from error-context.md files
    let page_snapshot = collect_error_context(&output_dir);

    let structured_output = StructuredTestOutput {
        specs,
        console_output: console_lines,
        network_requests: None,
        page_snapshot,
    };

    // Populate workflow_status if this is workflow automation
    let workflow_status = if script.is_workflow_automation || script.workflow_objective.is_some() {
        Some(WorkflowStatus {
            objective: script.workflow_objective.clone(),
            script_passed: passed,
            script_passed_note: Some(
                "Script execution succeeded. This is EXPECTED for workflow automation. \
                 Script success does NOT mean workflow success."
                    .to_string(),
            ),
            objective_verified: None, // Pending verification
            verification_method: Some("pending".to_string()),
            verification_notes: None,
            success_criteria: script.success_criteria.clone(),
            criteria_results: vec![],
            verification_hints: vec![
                "Check the final screenshot to verify the objective was achieved".to_string(),
                "Look at the page snapshot YAML for expected elements".to_string(),
                "Verify there are no error messages or toasts".to_string(),
            ],
        })
    } else {
        None
    };

    let result = PlaywrightResult {
        passed,
        tests_passed,
        tests_failed,
        tests_skipped,
        duration_ms,
        error,
        report_path: output_dir.to_str().map(|s| s.to_string()),
        screenshots,
        video_paths: find_video_files(&output_dir),
        trace_path: find_trace_file(&output_dir),
        executed_at,
        structured_output: Some(structured_output),
        workflow_status,
    };

    // Save result to script's last_result
    let mut library = load_script_library();
    if let Some(s) = library.scripts.iter_mut().find(|s| s.id == id) {
        s.last_result = Some(result.clone());
        let _ = save_script_library(&library);
    }

    // Clean up temp file
    let _ = fs::remove_file(&script_file);

    info!(
        "Playwright execution complete: passed={}, tests_passed={}, tests_failed={}",
        result.passed, result.tests_passed, result.tests_failed
    );

    // Log to .dev-logs for AI Developer workflows
    let display_mode_str = match script.display_mode {
        DisplayMode::Headless => "headless",
        DisplayMode::Headed => "headed",
        DisplayMode::ConnectExisting => "connect_existing",
    };

    // Convert specs to tuple format for logging
    let spec_tuples: Vec<(String, String, u64, Option<String>)> = result
        .structured_output
        .as_ref()
        .map(|so| {
            so.specs
                .iter()
                .map(|s| {
                    (
                        s.title.clone(),
                        s.status.clone(),
                        s.duration_ms,
                        s.error.clone(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let console_output: Vec<String> = result
        .structured_output
        .as_ref()
        .map(|so| so.console_output.clone())
        .unwrap_or_default();

    let page_snapshot = result
        .structured_output
        .as_ref()
        .and_then(|so| so.page_snapshot.as_deref());

    let log_params = PlaywrightLogParams {
        script_id: &script.id,
        script_name: &script.name,
        target_url: Some(&script.target_url),
        display_mode: Some(display_mode_str),
        browser: Some(&script.browser),
        passed: result.passed,
        tests_passed: result.tests_passed,
        tests_failed: result.tests_failed,
        tests_skipped: result.tests_skipped,
        duration_ms: result.duration_ms,
        error: result.error.as_deref(),
        original_screenshots: &result.screenshots,
        console_output: &console_output,
        specs: &spec_tuples,
        page_snapshot,
        workflow_status: result.workflow_status.clone(),
    };
    FileLogger::log_playwright_execution(&log_params);

    Ok(result)
}

/// Execute inline Playwright script content (for combined scripts)
///
/// This is similar to run_script but takes the script content directly
/// instead of fetching it from the library by ID.
pub fn run_script_inline(
    content: &str,
    target_url: Option<&str>,
    script_name: &str,
) -> Result<PlaywrightResult, String> {
    let runner_dir = find_playwright_dir()?;

    info!("Running inline Playwright script: {}", script_name);

    // Create a user-scripts subdirectory for test files
    let user_scripts_dir = runner_dir.join(USER_SCRIPTS_DIR);
    fs::create_dir_all(&user_scripts_dir)
        .map_err(|e| format!("Failed to create user scripts directory: {}", e))?;

    // Generate a unique ID for this inline script
    let inline_id = format!("inline-{}", Uuid::new_v4());
    let script_file = user_scripts_dir.join(format!("{}.spec.ts", inline_id));

    // Prepare script content with potential URL override
    let mut final_content = content.to_string();
    if let Some(url) = target_url {
        if final_content.contains("baseURL:") {
            let re = regex::Regex::new(r#"baseURL:\s*['"`][^'"`]*['"`]"#)
                .map_err(|e| format!("Regex error: {}", e))?;
            final_content = re
                .replace(&final_content, format!(r#"baseURL: '{}'"#, url))
                .to_string();
        }
    }

    fs::write(&script_file, &final_content)
        .map_err(|e| format!("Failed to write script file: {}", e))?;

    // Prepare output directory for this run
    let results_dir = get_results_dir()?;
    let run_id = Uuid::new_v4().to_string();
    let output_dir = results_dir.join(&run_id);
    fs::create_dir_all(&output_dir)
        .map_err(|e| format!("Failed to create output directory: {}", e))?;

    info!("Executing inline playwright script: {}", script_name);

    let start_time = std::time::Instant::now();
    let system = std::env::consts::OS;

    // Build args
    let script_filename = format!("{}.spec.ts", inline_id);
    let args = vec![
        "playwright".to_string(),
        "test".to_string(),
        script_filename,
        "--reporter=json".to_string(),
        format!("--output={}", output_dir.to_string_lossy()),
        "--timeout=0".to_string(), // No timeout - run until completion
        "--headed".to_string(),    // Use headed mode for visibility
    ];

    // Load Playwright settings
    let playwright_settings = settings::get_playwright_settings();

    let output = if system == "windows" {
        let npx_args = std::iter::once("npx".to_string())
            .chain(args)
            .collect::<Vec<_>>()
            .join(" ");

        info!(
            "Running inline Playwright via cmd.exe in dir {}: {}",
            runner_dir.display(),
            npx_args
        );

        let mut cmd = crate::process_helpers::cmd_no_window();
        cmd.args(["/c", &npx_args]).current_dir(&runner_dir);

        // Set Playwright environment variables from settings
        if let Some(username) = &playwright_settings.test_username {
            cmd.env("PLAYWRIGHT_TEST_USERNAME", username);
        }
        if let Some(password) = &playwright_settings.test_password {
            cmd.env("PLAYWRIGHT_TEST_PASSWORD", password);
        }
        if let Some(base_url) = &playwright_settings.base_url {
            cmd.env("PLAYWRIGHT_BASE_URL", base_url);
        }
        if playwright_settings.skip_web_server {
            cmd.env("SKIP_WEB_SERVER", "1");
        }

        cmd.output()
            .map_err(|e| format!("Failed to execute playwright via cmd.exe: {}", e))?
    } else {
        info!(
            "Running inline Playwright in dir {}: npx {}",
            runner_dir.display(),
            args.join(" ")
        );

        let mut cmd = crate::process_helpers::no_window("npx");
        cmd.args(&args).current_dir(&runner_dir);

        if let Some(username) = &playwright_settings.test_username {
            cmd.env("PLAYWRIGHT_TEST_USERNAME", username);
        }
        if let Some(password) = &playwright_settings.test_password {
            cmd.env("PLAYWRIGHT_TEST_PASSWORD", password);
        }
        if let Some(base_url) = &playwright_settings.base_url {
            cmd.env("PLAYWRIGHT_BASE_URL", base_url);
        }
        if playwright_settings.skip_web_server {
            cmd.env("SKIP_WEB_SERVER", "1");
        }

        cmd.output()
            .map_err(|e| format!("Failed to execute playwright: {}", e))?
    };

    // Clean up the script file after execution
    let _ = fs::remove_file(&script_file);

    let duration_ms = start_time.elapsed().as_millis() as u64;
    let executed_at = chrono::Utc::now().to_rfc3339();

    // Parse JSON output
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    info!("Inline Playwright stdout length: {}", stdout.len());
    if !stderr.is_empty() {
        warn!("Inline Playwright stderr: {}", stderr);
    }

    // Parse results
    let (tests_passed, tests_failed, tests_skipped, specs, error) = parse_playwright_json(&stdout);
    let passed = tests_failed == 0 && output.status.success();

    // Collect screenshots
    let screenshots = collect_screenshots(&output_dir);

    // Build console output
    let mut console_lines: Vec<String> = Vec::new();
    for line in stderr.lines() {
        console_lines.push(line.to_string());
    }

    let page_snapshot = collect_error_context(&output_dir);

    let structured_output = StructuredTestOutput {
        specs,
        console_output: console_lines,
        network_requests: None,
        page_snapshot,
    };

    let result = PlaywrightResult {
        passed,
        tests_passed,
        tests_failed,
        tests_skipped,
        duration_ms,
        error,
        report_path: output_dir.to_str().map(|s| s.to_string()),
        screenshots,
        video_paths: find_video_files(&output_dir),
        trace_path: find_trace_file(&output_dir),
        executed_at,
        structured_output: Some(structured_output),
        workflow_status: None,
    };

    info!(
        "Inline Playwright execution complete: passed={}, tests_passed={}, tests_failed={}",
        result.passed, result.tests_passed, result.tests_failed
    );

    // Log to .dev-logs
    let log_params = PlaywrightLogParams {
        script_id: &inline_id,
        script_name,
        target_url,
        display_mode: Some("headed"),
        browser: Some("chromium"),
        passed: result.passed,
        tests_passed: result.tests_passed,
        tests_failed: result.tests_failed,
        tests_skipped: result.tests_skipped,
        duration_ms: result.duration_ms,
        error: result.error.as_deref(),
        original_screenshots: &result.screenshots,
        console_output: &result
            .structured_output
            .as_ref()
            .map(|s| s.console_output.clone())
            .unwrap_or_default(),
        specs: &result
            .structured_output
            .as_ref()
            .map(|so| {
                so.specs
                    .iter()
                    .map(|s| {
                        (
                            s.title.clone(),
                            s.status.clone(),
                            s.duration_ms,
                            s.error.clone(),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        page_snapshot: result
            .structured_output
            .as_ref()
            .and_then(|so| so.page_snapshot.as_deref()),
        workflow_status: None,
    };
    FileLogger::log_playwright_execution(&log_params);

    Ok(result)
}

/// How the run of a flow's `playwright_test` step ended.
#[derive(Debug)]
pub struct FlowScriptRun {
    pub exit_code: Option<i32>,
    /// Playwright's JSON report, unless it failed before it could write one.
    pub report: Option<String>,
    pub stdout: String,
    pub stderr: String,
    /// Why the run failed, if it did.
    pub error: Option<String>,
}

/// Run the script of a flow's `playwright_test` step once, in `browser`
/// (`chromium`, `firefox` or `webkit`). Its tests may take `time_limit`.
pub fn run_flow_script(
    content: &str,
    browser: &str,
    time_limit: Duration,
) -> Result<FlowScriptRun, String> {
    let results = get_results_dir()?.join(Uuid::new_v4().to_string());
    run_flow_script_in(
        &find_playwright_dir()?,
        &results,
        content,
        browser,
        time_limit,
        OWN_TIME,
    )
}

fn run_flow_script_in(
    playwright_dir: &Path,
    results: &Path,
    content: &str,
    browser: &str,
    time_limit: Duration,
    own_time: Duration,
) -> Result<FlowScriptRun, String> {
    let scripts_dir = playwright_dir.join(USER_SCRIPTS_DIR);
    fs::create_dir_all(&scripts_dir)
        .map_err(|e| format!("Failed to create user scripts directory: {}", e))?;
    // Playwright keeps what it compiles, with the text of the script, for the
    // next run. No other run has a script of this name.
    let compiled = tempfile::tempdir()
        .map_err(|e| format!("Failed to create a folder for the compiled script: {}", e))?;
    let script_name = format!("flow-{}.spec.ts", Uuid::new_v4());
    let script_file = scripts_dir.join(&script_name);
    fs::write(&script_file, content).map_err(|e| format!("Failed to write script file: {}", e))?;
    // Not read from stdout, where the script's own output would mix with it.
    let report_file = results.join("report.json");

    // `node` and not `npx`, which on Windows is a batch file that cannot be
    // started directly. `--browser` and not `--project`: the config defines no
    // projects. No retry, which would repeat what the script did before it
    // failed. No new snapshots, which would stay in the scripts directory under
    // a name that is never used again.
    //
    // The test's own limit comes first, because then the report says what the
    // test was waiting for.
    let run_limit = time_limit + own_time;
    let mut cmd = crate::process_helpers::no_window("node");
    cmd.arg(playwright_dir.join("node_modules/@playwright/test/cli.js"))
        .args(["test", &script_name, "--reporter=json"])
        .args(["--retries=0", "--update-snapshots=none"])
        .arg(format!("--browser={}", browser))
        .arg(format!("--output={}", results.display()))
        .arg(format!("--timeout={}", time_limit.as_millis()))
        .arg(format!("--global-timeout={}", run_limit.as_millis()))
        .env("PLAYWRIGHT_JSON_OUTPUT_FILE", &report_file)
        .env("PWTEST_CACHE_DIR", compiled.path())
        .current_dir(playwright_dir);

    // The whole tree: Playwright ends an overlong run itself, but a script that
    // is stuck in its own code, such as an endless loop, lives on with its
    // browser. On Linux and macOS, a runner that ends during the run leaves such
    // a script behind, unless systemd then ends its whole service.
    let run = crate::process_helpers::output_with_timeout_whole_tree(
        cmd,
        run_limit + WIND_DOWN,
        "playwright_test step",
    );
    let _ = fs::remove_file(&script_file);
    let output = run.map_err(|e| format!("Node.js: {}", e))?;

    let report = fs::read_to_string(&report_file).ok();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    // A script can end Playwright with exit code 0 before its tests have run.
    let error = (!output.status.success() || report.is_none()).then(|| {
        let why = report
            .as_deref()
            .and_then(|report| parse_playwright_json(report).4)
            .unwrap_or_else(|| {
                let unreported = report.as_ref().map_or(" without a report", |_| "");
                let stderr = strip_ansi(&stderr);
                format!("Playwright ended{unreported} ({}). {stderr}", output.status)
            });
        let mut why = truncate_str_ellipsis(why.trim_end(), 2000);
        if results.exists() {
            why.push_str(&format!("\nFiles of this run: {}", results.display()));
        }
        why
    });
    Ok(FlowScriptRun {
        exit_code: output.status.code(),
        report,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr,
        error,
    })
}

/// This checkout, for a test that runs Node with its packages, and the sandbox
/// that such a test holds until Node has ended (`session::npm_claude_fixture`
/// says why). Where that is not possible the test is skipped, except in CI.
/// There, only the nightly `census` job does not install the packages first.
#[cfg(test)]
pub fn checkout_with_playwright() -> Option<(PathBuf, crate::test_env::IsolatedAmbient)> {
    let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?;
    let packages = checkout.join("node_modules/@playwright/test").exists();
    // The `node` of a version manager can need the user's home, and the sandbox
    // has an empty one.
    let sandbox = crate::test_env::isolated_ambient();
    let mut node = crate::process_helpers::no_window("node");
    node.arg("--version");
    let node = crate::process_helpers::output_with_timeout(node, Duration::from_secs(60))
        .is_ok_and(|node| node.status.success());
    if packages && node {
        return Some((checkout.to_path_buf(), sandbox));
    }
    let missing = format!(
        "in {}: @playwright/test is there: {packages}, node runs: {node}",
        checkout.display()
    );
    let census = std::env::var("GITHUB_JOB").as_deref() == Ok("census");
    assert!(census || std::env::var_os("CI").is_none(), "{missing}");
    eprintln!("SKIP: {missing}");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Far longer than anything here takes, even on a loaded machine.
    const LONG: Duration = Duration::from_secs(120);

    /// Run one flow script for real. These scripts use no `page`, so they need
    /// no browser.
    fn run_flow(test: &str, time_limit: Duration) -> Option<FlowScriptRun> {
        let (checkout, _sandbox) = checkout_with_playwright()?;
        let dir = tempfile::tempdir().unwrap();
        let results = dir.path().join("results");
        let script = format!("import {{ test, expect }} from '@playwright/test';\n{test}");
        let run = run_flow_script_in(&checkout, &results, &script, "chromium", time_limit, LONG);
        Some(run.unwrap())
    }

    #[test]
    fn a_flow_script_runs() {
        let Some(run) = run_flow("test('t', () => {});", LONG) else {
            return;
        };
        assert_eq!(run.error, None);
        assert_eq!(parse_playwright_json(&run.report.unwrap()).0, 1);
    }

    #[test]
    fn a_failed_flow_script_says_why_whatever_it_prints() {
        let Some(run) = run_flow(
            "console.log('{');
             test.describe('d', () => { test('t', () => expect(1, 'one is two').toBe(2)); });",
            LONG,
        ) else {
            return;
        };
        let why = run.error.unwrap();
        assert!(why.contains("one is two"), "{why}");
        assert!(why.contains("Files of this run"), "{why}");
        let attempts = run.report.unwrap().matches("\"retry\":").count();
        assert_eq!(attempts, 1);
    }

    /// Also with exit code 0, and there are no files to name then.
    #[test]
    fn a_flow_script_that_ends_playwright_has_failed() {
        for code in [0, 5] {
            let Some(run) = run_flow(&format!("process.exit({code});"), LONG) else {
                return;
            };
            assert_eq!(run.exit_code, Some(code));
            let why = run.error.unwrap();
            assert!(why.contains("ended without a report"), "{why}");
            assert!(!why.contains("Files of this run"), "{why}");
        }
    }

    #[test]
    fn a_flow_script_ends_when_its_time_is_up() {
        let script = "test('t', () => new Promise(() => {}));";
        let Some(run) = run_flow(script, Duration::from_secs(1)) else {
            return;
        };
        let why = run.error.unwrap();
        assert!(why.contains("Test timeout of 1000ms exceeded"), "{why}");
    }

    /// Such as a test that is stuck in an endless loop, and its browser.
    #[test]
    fn what_a_flow_script_leaves_running_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("written-again-and-again");
        let script = format!(
            "import {{ spawn }} from 'child_process';
             import {{ existsSync }} from 'fs';
             test('t', async () => {{
               const file = {};
               const write = `require('fs').writeFileSync(${{JSON.stringify(file)}}, '')`;
               spawn(process.execPath, ['-e', `setInterval(() => ${{write}}, 20)`], {{ stdio: 'ignore' }});
               while (!existsSync(file)) await new Promise((r) => setTimeout(r, 20));
             }});",
            serde_json::json!(file)
        );
        let Some(run) = run_flow(&script, LONG) else {
            return;
        };
        assert_eq!(run.error, None);
        fs::remove_file(&file).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(!file.exists(), "the process that writes it still runs");
    }

    #[test]
    #[ignore = "requires Playwright's Chromium in $PLAYWRIGHT_BROWSERS_PATH; run manually"]
    fn a_flow_script_drives_a_real_browser() {
        let run = run_flow(
            "test('t', async ({ page }) => {
               await page.goto('data:text/html,<h1>hello</h1>');
               await expect(page.locator('h1')).toHaveText('hello');
             });",
            LONG,
        );
        assert_eq!(run.unwrap().error, None);
    }

    #[test]
    fn playwright_is_found_above_the_executable() {
        let checkout = tempfile::tempdir().unwrap();
        fs::create_dir_all(checkout.path().join("node_modules/@playwright/test")).unwrap();
        let exe = checkout.path().join("target/debug/qontinui-runner");
        assert_eq!(playwright_dir_above(&exe).unwrap(), checkout.path());

        let why = playwright_dir_above(Path::new("/no-such-place/qontinui-runner")).unwrap_err();
        assert!(why.contains("An installed runner carries no Node packages"));
    }

    #[test]
    fn test_extract_test_body_simple() {
        let script = r#"
import { test, expect } from '@playwright/test';

test('example', async ({ page }) => {
  await page.goto('/');
  await expect(page).toHaveTitle('Home');
});
"#;
        let body = extract_test_body(script);
        assert!(body.contains("await page.goto"));
        assert!(body.contains("await expect"));
    }

    #[test]
    fn test_extract_test_body_fallback() {
        let script = "not a valid test script";
        let body = extract_test_body(script);
        assert!(body.contains("Could not extract test body"));
    }

    #[test]
    fn test_generate_cdp_wrapper() {
        let script = r#"
import { test, expect } from '@playwright/test';

test('login', async ({ page }) => {
  await page.fill('#username', 'user');
});
"#;
        let wrapper = generate_cdp_wrapper_script(script, "http://localhost:3000");
        assert!(wrapper.contains("chromium.connectOverCDP"));
        assert!(wrapper.contains("CDP connection wrapper"));
    }
}
