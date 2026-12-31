# Run Qontinui Automation

Execute a Qontinui automation workflow using the qontinui-http.py helper script.

## Usage

```
/run-automation <config_path> [workflow_name]
```

Arguments:
- `config_path` - Absolute path to the JSON configuration file
- `workflow_name` - (Optional) Name of specific workflow to run. If omitted, runs the first workflow.

## Instructions

Use the qontinui-http.py script to communicate directly with the qontinui-runner via HTTP.

**Script location:** `qontinui-http.py` is carried by the `command-scripts` skill. It
needs Python 3 and the `qontinui-mcp` package (it imports `qontinui_mcp.client`, which
brings `httpx`). `qontinui-mcp` is not on PyPI: install it from source with
`pip install -e <your qontinui-mcp checkout>`, as the helper's own error says.

### Step 1: Check Runner Status

First, find the helper and verify the runner is running. The block prints the
helper's path as `QH=<path>`; every later step runs that exact path:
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
QH=$(CS_REL=qontinui-http.py command_script) && echo "QH=$QH" && python3 "$QH" status
```

If the runner is not available, inform the user:
```
The qontinui-runner is not running. Start the Qontinui Runner app (or your
deployment's runner launcher), then re-run /run-automation.
```

### Step 2: Load the Configuration

Load the workflow configuration file:
```bash
python3 "<the QH path Step 1 printed>" load-config "<config_path>"
```

The script automatically converts WSL paths to Windows paths.

### Step 3: Run the Workflow

Run the specified workflow (or first workflow if none specified):
```bash
python3 "<the QH path Step 1 printed>" run-workflow "<workflow_name>"
```

Optional: specify a monitor:
```bash
python3 "<the QH path Step 1 printed>" run-workflow "<workflow_name>" --monitor left
```

Monitor options: `left`, `right`, `primary`, or an index (0, 1, 2).

### Step 4: Report Results

The `run-workflow` command returns JSON with the execution result:
```json
{
  "success": true,
  "data": {
    "success": true,
    "workflow_name": "MyWorkflow",
    "error": null
  }
}
```

Parse the JSON output and report:
- `data.success` - Whether the workflow completed successfully
- `data.workflow_name` - Name of the workflow that ran
- `data.error` - Error message if failed (null on success)

## Results Location

Automation results are saved to `.automation-results/` in versioned folders:
- Screenshots captured during execution
- Rich details of each action
- Execution logs and timing information

Check the latest results folder for debugging failed automations.

### Step 5: QA Follow-up (if failed)

If the automation failed, inform the user they can run `/qa` to analyze failures and fix issues:
```
Automation failed. Run /qa to analyze the failures and fix issues.
```

## Available Commands

The qontinui-http.py script supports these commands:

| Command | Description |
|---------|-------------|
| `status` | Get runner status |
| `health` | Health check |
| `monitors` | List available monitors |
| `load-config <path>` | Load a workflow configuration file |
| `load-last-config` | Reload the last config the runner saved (reports its saved workflow and monitor) |
| `run-workflow <name>` | Run a workflow by name |
| `stop` | Stop current execution |

## Example

```
/run-automation $PWD/qontinui-runner/configs/test-workflow.json
```

Or with a specific workflow:
```
/run-automation $PWD/qontinui-runner/configs/multi-workflow.json LoginWorkflow
```

## Arguments

$ARGUMENTS
