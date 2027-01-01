# Analyze Automation Results

Review automation results, screenshots, and logs. Analyze for issues and fix them using parallel agents. Re-run the loaded automation to verify fixes.

**This command is triggered automatically by Qontinui automation workflows.**

## Instructions

**CRITICAL**: This command is FULLY AUTONOMOUS. Do NOT ask the user any questions. Analyze all data, fix all issues, and re-run automation.

---

## Phase 1: Review Collected Data

### Step 1.1: Read Execution Results
```bash
BASE="$PWD"

# Read main execution results
cat "$BASE/.automation-results/latest/execution.json" 2>/dev/null

# List all files in results directory
ls -la "$BASE/.automation-results/latest/" 2>/dev/null

# Check for screenshots
ls "$BASE/.automation-results/latest/screenshots/" 2>/dev/null
ls "$BASE/.automation-results/latest/" 2>/dev/null | grep -E "\.(png|jpg|jpeg)$"
```

### Step 1.2: View Screenshots
Use the Read tool to view any screenshots found:
- Failure screenshots (captured at error points)
- Checkpoint screenshots (captured at verification points)
- Step screenshots (captured during workflow execution)

**IMPORTANT**: Always view screenshots - they contain critical visual information about UI state, errors, and unexpected behavior.

### Step 1.3: Read Captured Log Snapshots
```bash
BASE="$PWD"

# Check for log snapshots captured during automation
ls "$BASE/.automation-results/latest/logs/" 2>/dev/null

# Read captured logs
cat "$BASE/.automation-results/latest/logs/backend.log" 2>/dev/null | tail -200
cat "$BASE/.automation-results/latest/logs/frontend.log" 2>/dev/null | tail -200
# The runner's own tracing sink is daily-rolled (`qontinui-runner.log.<date>`),
# so snapshots carry a dated name — read the newest one.
SNAP_RUNNER_LOG=$(ls -t "$BASE"/.automation-results/latest/logs/qontinui-runner.log.* 2>/dev/null | head -1)
if [ -n "$SNAP_RUNNER_LOG" ]; then
    tail -200 "$SNAP_RUNNER_LOG"
else
    echo "NO snapshot runner log matched .automation-results/latest/logs/qontinui-runner.log.*"
fi
```

### Step 1.4: Read Runner Event Logs (CRITICAL for workflow debugging)
```bash
BASE="$PWD"

# Runner event logs (JSONL format - structured workflow execution data)
# These contain detailed workflow execution information.
# The runner writes them next to its own sink, which is usually its app-data
# dev-logs dir, NOT the workspace .dev-logs/ — so read both locations.
# Exact dir: GET http://127.0.0.1:9876/log-sources/runner-log-sink
RDL="$LOCALAPPDATA/qontinui-runner/dev-logs"
tail -100 "$BASE"/.dev-logs/runner-general.jsonl "$RDL"/runner-general.jsonl 2>/dev/null
tail -100 "$BASE"/.dev-logs/runner-actions.jsonl "$RDL"/runner-actions.jsonl 2>/dev/null

# Image recognition logs (CRITICAL - shows all pattern match attempts)
tail -50 "$BASE"/.dev-logs/runner-image-recognition.jsonl "$RDL"/runner-image-recognition.jsonl 2>/dev/null

# Playwright test logs (test results, specs, console output, page snapshots)
tail -50 "$BASE"/.dev-logs/runner-playwright.jsonl "$RDL"/runner-playwright.jsonl 2>/dev/null

# AI output logs (Claude conversations during automation)
tail -100 "$BASE"/.dev-logs/ai-output.jsonl "$RDL"/ai-output.jsonl 2>/dev/null

# Annotated screenshots from image recognition (use Read tool to view these!)
ls -la "$BASE"/.dev-logs/screenshots/ "$RDL"/screenshots/ 2>/dev/null | tail -20

# Playwright test failure screenshots
ls -la "$BASE"/.dev-logs/playwright-screenshots/ "$RDL"/playwright-screenshots/ 2>/dev/null | tail -20

# Last loaded config (use Read tool to view full content)
cat "$BASE/.dev-logs/last-loaded-config.meta.json" 2>/dev/null
ls -la "$BASE/.dev-logs/last-loaded-config."* 2>/dev/null
```

**IMPORTANT**: Use the Read tool to view the annotated screenshots the listing above found (they are usually under the runner's own dev-logs dir, not the workspace `.dev-logs/`). These show:
- Match locations with colored boxes
- Confidence scores
- Why patterns failed to match

---

## Phase 2: Analyze for Issues

### Step 2.1: Parse Execution Results
From `execution.json`, extract:
- `success` - Overall success/failure
- `failed_steps` - List of steps that failed
- `errors` - Error messages
- `console_errors` - Browser/React console errors
- `network_failures` - Failed API calls
- `assertions` - Failed assertions/expectations
- `timing` - Steps that took too long

### Step 2.2: Analyze Screenshots
For each screenshot:
1. View the image using the Read tool
2. Look for:
   - Error dialogs or modals
   - Missing UI elements
   - Incorrect UI state
   - Layout/styling issues
   - Loading spinners stuck
   - Empty states where data should exist

### Step 2.3: Analyze Logs
Search for errors in the captured logs:
```bash
BASE="$PWD"

# Search for errors in captured logs
grep -iE "error|exception|failed|panic|traceback" "$BASE/.automation-results/latest/logs/"* 2>/dev/null | head -100

# If no captured logs, check live logs
grep -iE "error|exception|failed|panic" "$BASE/.dev-logs/backend.log" 2>/dev/null | tail -50
grep -iE "error|exception|failed" "$BASE/.dev-logs/frontend.log" 2>/dev/null | tail -50
# Runner's own tracing sink — daily-rolled, so resolve the newest file, and look
# in the runner's app-data dev-logs dir as well as the workspace one.
# (`runner-tauri.log` is retired as a runner log — it is only stdout capture.)
RDL="$LOCALAPPDATA/qontinui-runner/dev-logs"
RUNNER_LOG=$(ls -t "$BASE"/.dev-logs/qontinui-runner.log.* \
  "$RDL"/qontinui-runner.log.* 2>/dev/null | head -1)
if [ -n "$RUNNER_LOG" ]; then
    grep -iE "error|warn|panic" "$RUNNER_LOG" | tail -50
else
    echo "NO runner log matched qontinui-runner.log.* in .dev-logs/ or $RDL — runner errors NOT checked"
fi

# Check runner event logs for workflow execution issues (both dev-logs dirs)
grep -iE '"level":\s*"error"' "$BASE"/.dev-logs/runner-general.jsonl "$RDL"/runner-general.jsonl 2>/dev/null | tail -50
grep -iE '"error"|"failed"' "$BASE"/.dev-logs/runner-actions.jsonl "$RDL"/runner-actions.jsonl 2>/dev/null | tail -50
# Find failed image recognitions (pattern not found)
grep -iE '"found":\s*false' "$BASE"/.dev-logs/runner-image-recognition.jsonl "$RDL"/runner-image-recognition.jsonl 2>/dev/null | tail -50
# Find failed Playwright tests
grep -iE '"passed":\s*false|"error"' "$BASE"/.dev-logs/runner-playwright.jsonl "$RDL"/runner-playwright.jsonl 2>/dev/null | tail -50
```

### Step 2.4: View Annotated Screenshots
**CRITICAL**: For any image recognition failures, use the Read tool to view the annotated screenshots:
```bash
# List recent annotated screenshots (both dev-logs dirs)
ls -la "$BASE"/.dev-logs/screenshots/ "$LOCALAPPDATA"/qontinui-runner/dev-logs/screenshots/ 2>/dev/null | tail -10
```
Then use the Read tool on the PNG files to see visual debug info showing where the pattern was searched and why it failed.

### Step 2.5: Categorize Issues
Create a list of all issues found, categorized by:

| Category | Source | Examples |
|----------|--------|----------|
| **Backend** | execution.json, logs | API 500 errors, database errors, auth failures |
| **Frontend** | screenshots, console_errors | React errors, missing elements, UI bugs |
| **Runner** | logs, execution.json | Rust panics, IPC failures, Python errors |
| **Automation** | execution.json | Selector not found, timeout, assertion failed |

---

## Phase 3: Fix Issues with Parallel Agents

**CRITICAL**: Spawn one agent per issue for maximum parallelism.

### Agent Task Template

For each issue identified, spawn a Task agent with this prompt:

```
You are fixing a specific issue found during Qontinui automation testing.

## Issue Details
- **Category**: {CATEGORY}
- **Error**: {ERROR_MESSAGE}
- **Source**: {WHERE_ERROR_WAS_FOUND}
- **Screenshot**: {SCREENSHOT_PATH_IF_AVAILABLE}
- **Stack trace**: {STACK_TRACE_IF_AVAILABLE}

## Instructions
1. Read the relevant source code based on error location
2. Understand the root cause of the issue
3. Implement a fix
4. Verify the fix compiles/passes linting

## Fix Guidelines by Category

### Backend Issues (qontinui-web/backend)
- Check API endpoint handlers in `app/api/`
- Check models and schemas in `app/models/` and `app/schemas/`
- Check services in `app/services/`
- Run: `cd qontinui-web/backend && poetry run mypy --package app`

### Frontend Issues (qontinui-web/frontend)
- Check React components in `src/components/`
- Check pages in `src/app/`
- Check API calls in `src/lib/api/`
- Run: `cd qontinui-web/frontend && npm run typecheck`

### Runner Issues (qontinui-runner)
- Check Rust code in `src-tauri/src/`
- Check TypeScript in `src/`
- Run: `cd qontinui-runner && cargo check --all-targets` and `npm run typecheck`

### Automation Issues
- These may not require code fixes
- Could be timing issues (add waits)
- Could be selector issues (update selectors)
- Could be test data issues

## Report
Return:
- What the issue was
- Root cause identified
- Fix implemented (file:line)
- Verification passed (yes/no)
```

### Spawn Agents in Parallel

Use the Task tool to spawn multiple agents simultaneously:

```
Task 1: Fix backend issue X
Task 2: Fix frontend issue Y
Task 3: Fix runner issue Z
...
```

---

## Phase 4: Restart Services (Only If Code Changed)

**IMPORTANT**: Only restart services if code was actually changed in Phase 3.

- If **NO issues were found** or issues were **automation-only** (timing, selectors), skip this phase entirely.
- If issues were found but **no code changes were made**, skip this phase.
- Only restart the specific service whose code was modified (never the Qontinui runner — see below).

Restart only the service whose code changed, with the command your project
already uses to restart it (its dev script, `docker compose restart <service>`,
its process manager). This command does not ship a restart script: how services
are started is a property of your project, not of Qontinui.

**Never stop, kill, restart or rebuild the Qontinui runner yourself** — not even
when your change touched runner code. It may be hosting live agent sessions,
this one included. When the runner needs a restart, READ whether one is safe
and report it; the user restarts it:

```bash
curl -sS --max-time 15 http://127.0.0.1:9876/restart-readiness  # envelope-ok: a bare object, not an ApiResponse; its four fields are reported by name below and an absent one is UNKNOWN
```

Report `safe_to_restart`, `terminal_sessions.count`, `ai_sessions.count` and
`reason`. A read that fails or times out, or a body missing any of those
fields, is UNKNOWN, never "safe".

When runner code changed, stop after reporting readiness: do not reload the
config or start Phase 5 until the user confirms the restart — a re-run before
that reports on a build without your fix.

After the user restarts the runner, reload the last config the runner saved. The runner's
`POST /load-last-config` reloads that config and reports the workflow and
monitor it saved, but selects neither: Phase 5 takes `workflow_name` and
`monitor` from `execution.json` and passes them to `mcp__qontinui__run_workflow`.
`qontinui-http.py` is carried by the `command-scripts` skill and needs Python 3
with the `qontinui-mcp` package (it imports `qontinui_mcp.client`, which brings
`httpx`). `qontinui-mcp` is not on PyPI: install it from source with
`pip install -e <your qontinui-mcp checkout>`, as the helper's own error says.

```bash
command_script() {  # print the path of helper $CS_REL, carried by the command-scripts skill
  local d="$PWD" c
  while :; do
    c="$d/.claude/skills/command-scripts/_scripts/$CS_REL"
    [ -f "$c" ] && { printf '%s\n' "$c"; return 0; }
    [ "$d" = / ] && break; d=$(dirname "$d")
  done
  c="$HOME/.claude/skills/command-scripts/_scripts/$CS_REL"
  [ -f "$c" ] && { printf '%s\n' "$c"; return 0; }
  echo "command-scripts: _scripts/$CS_REL not found in .claude/skills/command-scripts/ under $PWD, any parent of it, or $HOME -- the command-scripts skill is not provisioned here" >&2
  return 1
}
QH=$(CS_REL=qontinui-http.py command_script) && python3 "$QH" load-last-config
```

**Note on the qontinui-runner:** it runs as a built executable, so neither its
frontend nor its Rust changes take effect until the user rebuilds and restarts it.

Wait for restarted services to be ready (only if services were restarted):
```bash
sleep 15
```

---

## Phase 5: Re-run the Automation

**CRITICAL**: After fixes, ALWAYS re-run the automation to verify.

### Step 5.1: Get execution info from execution.json
From the execution.json you read in Phase 1, extract:
- `workflow_name` - The name of the workflow that was executed
- `monitor` - The monitor that was used (if any)

### Step 5.2: Run the Workflow (Do NOT Reload Config)

**IMPORTANT**: Do NOT restart the runner, and do not reload the config again: Phase 4 already reloaded it if the user restarted the runner. Just re-run the workflow with current settings.

The runner already has the config loaded. Simply invoke `mcp__qontinui__run_workflow`:
- Set `workflow_name` to the workflow name from execution.json
- Set `monitor` to the monitor from execution.json (if specified)

Example MCP tool invocation:
```
mcp__qontinui__run_workflow with workflow_name="MyWorkflow" and monitor="left"
```

**IMPORTANT**: You must actually call the MCP tool, not just describe it!

### Step 5.3: Wait and Report
The automation will complete and write new results to `.automation-results/latest/`.
If it writes another `/analyze-automation` prompt, the cycle continues.
If all tests pass, report success.

---

## Phase 6: Summary Report

After the automation completes (success or failure), provide a summary:

```markdown
# Automation Analysis Complete

## Issues Found: X

### Backend Issues
- {issue 1}: {status}
- {issue 2}: {status}

### Frontend Issues
- {issue 1}: {status}

### Runner Issues
- {issue 1}: {status}

## Fixes Applied
1. {file}:{line} - {description}
2. {file}:{line} - {description}

## Services Restarted
- [x] Backend
- [x] Frontend
- [ ] Runner (user restart requested — readiness: safe_to_restart=<…>, terminal=<n>, ai=<n> / not needed)

## Automation Re-run Result
- Status: {SUCCESS/FAILED}
- Failed steps: {count}
- See: .automation-results/latest/

## Next Steps
{If still failing, describe remaining issues}
{If successful, confirm all issues resolved}
```

---

## Rules

- **ALWAYS** view screenshots - they contain critical visual information
- **ALWAYS** re-run automation after making fixes (after a runner-code fix, only once the user confirms the restart — Phase 4)
- **NEVER** ask the user questions - work autonomously (reporting runner restart readiness and waiting for the user's restart is not a question)
- **NEVER** skip issues - fix everything found
- **USE PARALLEL AGENTS** - one agent per issue for speed
- Focus on root causes, not symptoms
- Read source code before making changes

---

## No Results?

If `.automation-results/latest/` doesn't exist or is empty:

1. Check if runner is running:
   ```bash
   command_script() {  # print the path of helper $CS_REL, carried by the command-scripts skill
     local d="$PWD" c
     while :; do
       c="$d/.claude/skills/command-scripts/_scripts/$CS_REL"
       [ -f "$c" ] && { printf '%s\n' "$c"; return 0; }
       [ "$d" = / ] && break; d=$(dirname "$d")
     done
     c="$HOME/.claude/skills/command-scripts/_scripts/$CS_REL"
     [ -f "$c" ] && { printf '%s\n' "$c"; return 0; }
     echo "command-scripts: _scripts/$CS_REL not found in .claude/skills/command-scripts/ under $PWD, any parent of it, or $HOME -- the command-scripts skill is not provisioned here" >&2
     return 1
   }
   QH=$(CS_REL=qontinui-http.py command_script) && python3 "$QH" status
   ```

2. Check if a config is loaded:
   ```
   mcp__qontinui__get_loaded_config
   ```

3. Inform the user:
   ```
   No automation results found. Please run an automation first using /run-automation <config_path>
   or load a config and run it from the Qontinui Runner UI.
   ```
